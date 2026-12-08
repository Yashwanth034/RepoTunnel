use std::{
    collections::{BTreeMap, HashMap},
    path::{Path, PathBuf},
    sync::{Arc, OnceLock, Weak},
    time::{Duration, Instant},
};

use rmcp::{
    model::{CallToolRequestParams, Tool},
    service::{RoleClient, RunningService},
    transport::TokioChildProcess,
    ServiceExt,
};
use serde_json::Value;
use sha2::Digest;
use tokio::{
    process::Command,
    sync::{Mutex as AsyncMutex, RwLock as AsyncRwLock},
};

use crate::models::Workspace;

const STARTUP_TIMEOUT: Duration = Duration::from_secs(30);
const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_CALL_TIMEOUT: u64 = 120;
const MAX_CALL_TIMEOUT: u64 = 600;
const MAX_ARGUMENTS: usize = 128;
const MAX_ARGUMENT_BYTES: usize = 64 * 1024;
const MAX_ENVIRONMENT_ENTRIES: usize = 64;
const MAX_RESULT_BYTES: usize = 1024 * 1024;
const MAX_TOOL_COUNT: usize = 512;
const SESSION_IDLE_TTL: Duration = Duration::from_secs(15 * 60);
const SESSION_REAPER_INTERVAL: Duration = Duration::from_secs(30);
const MAX_CACHED_SESSIONS: usize = 24;

type LocalMcpClient = RunningService<RoleClient, ()>;

#[derive(Clone)]
struct SessionSettings {
    program: String,
    args: Vec<String>,
    cwd: PathBuf,
    environment: BTreeMap<String, String>,
}

#[derive(Clone)]
struct CachedSession {
    client: Arc<AsyncMutex<Option<LocalMcpClient>>>,
    tools: Arc<AsyncRwLock<Vec<Tool>>>,
    settings: Arc<SessionSettings>,
    last_error: Arc<AsyncRwLock<Option<String>>>,
    last_used: Instant,
}

static SESSIONS: OnceLock<AsyncMutex<HashMap<String, CachedSession>>> = OnceLock::new();
static SESSION_CREATION_LOCKS: OnceLock<AsyncMutex<HashMap<String, Weak<AsyncMutex<()>>>>> =
    OnceLock::new();
static SESSION_REAPER: OnceLock<()> = OnceLock::new();

fn sessions() -> &'static AsyncMutex<HashMap<String, CachedSession>> {
    SESSIONS.get_or_init(|| AsyncMutex::new(HashMap::new()))
}

async fn session_creation_lock(key: &str) -> Arc<AsyncMutex<()>> {
    let locks = SESSION_CREATION_LOCKS.get_or_init(|| AsyncMutex::new(HashMap::new()));
    let mut locks = locks.lock().await;
    locks.retain(|_, lock| lock.strong_count() > 0);
    if let Some(lock) = locks.get(key).and_then(Weak::upgrade) {
        return lock;
    }

    let lock = Arc::new(AsyncMutex::new(()));
    locks.insert(key.to_string(), Arc::downgrade(&lock));
    lock
}

fn start_session_reaper() {
    SESSION_REAPER.get_or_init(|| {
        tokio::spawn(async {
            loop {
                tokio::time::sleep(SESSION_REAPER_INTERVAL).await;
                let mut store = sessions().lock().await;
                prune_sessions(&mut store);
            }
        });
    });
}

fn session_key(
    program: &str,
    args: &[String],
    cwd: &Path,
    environment: &BTreeMap<String, String>,
) -> Result<String, String> {
    let material = serde_json::to_vec(&(program.trim(), args, cwd, environment))
        .map_err(|error| format!("Could not fingerprint local MCP server settings: {error}"))?;
    Ok(sha2::Sha256::digest(material)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

fn resolve_working_directory(
    workspace: &Workspace,
    requested: Option<&str>,
) -> Result<PathBuf, String> {
    let workspace_root = Path::new(&workspace.path)
        .canonicalize()
        .map_err(|error| format!("Could not resolve the approved project directory: {error}"))?;

    let Some(requested) = requested.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(workspace_root);
    };

    let requested = if requested == "~" || requested.starts_with("~/") {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .ok_or_else(|| "The desktop user's home directory is unavailable.".to_string())?;
        if requested == "~" {
            home
        } else {
            home.join(&requested[2..])
        }
    } else {
        PathBuf::from(requested)
    };

    let path = if requested.is_absolute() {
        requested
    } else {
        workspace_root.join(requested)
    };
    let canonical = path
        .canonicalize()
        .map_err(|error| format!("Could not resolve MCP server working directory: {error}"))?;
    if !canonical.is_dir() {
        return Err("The MCP server working directory must be an existing directory.".to_string());
    }
    Ok(canonical)
}

fn validate_server_request(
    program: &str,
    args: &[String],
    environment: &BTreeMap<String, String>,
) -> Result<(), String> {
    let program = program.trim();
    if program.is_empty() || program.len() > 4096 || program.contains('\0') {
        return Err(
            "MCP server command must be a non-empty executable path or command name.".to_string(),
        );
    }
    if args.len() > MAX_ARGUMENTS {
        return Err(format!(
            "MCP server accepts at most {MAX_ARGUMENTS} command arguments."
        ));
    }

    let argument_bytes = args
        .iter()
        .try_fold(0usize, |total, value| {
            if value.contains('\0') {
                return None;
            }
            total.checked_add(value.len())
        })
        .ok_or_else(|| {
            "MCP server arguments contain an invalid NUL byte or are too large.".to_string()
        })?;
    if argument_bytes > MAX_ARGUMENT_BYTES {
        return Err(format!(
            "MCP server arguments exceed {MAX_ARGUMENT_BYTES} bytes."
        ));
    }

    if environment.len() > MAX_ENVIRONMENT_ENTRIES {
        return Err(format!(
            "MCP server accepts at most {MAX_ENVIRONMENT_ENTRIES} environment overrides."
        ));
    }
    let mut environment_bytes = 0usize;
    for (key, value) in environment {
        let valid_key = !key.is_empty()
            && key.len() <= 256
            && key
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
            && !key.as_bytes()[0].is_ascii_digit();
        if !valid_key || value.contains('\0') || value.len() > 32 * 1024 {
            return Err(
                "MCP server environment contains an invalid variable name or value.".to_string(),
            );
        }
        environment_bytes = environment_bytes
            .checked_add(key.len())
            .and_then(|total| total.checked_add(value.len()))
            .ok_or_else(|| "MCP server environment is too large.".to_string())?;
    }
    if environment_bytes > MAX_ARGUMENT_BYTES {
        return Err(format!(
            "MCP server environment exceeds {MAX_ARGUMENT_BYTES} bytes."
        ));
    }
    Ok(())
}

async fn connect(
    program: &str,
    args: &[String],
    cwd: &Path,
    environment: &BTreeMap<String, String>,
) -> Result<LocalMcpClient, String> {
    let mut command = Command::new(program.trim());
    command
        .args(args)
        .current_dir(cwd)
        .envs(environment)
        .kill_on_drop(true);

    let transport = TokioChildProcess::new(command)
        .map_err(|error| format!("Could not start the local MCP server: {error}"))?;
    tokio::time::timeout(STARTUP_TIMEOUT, ().serve(transport))
        .await
        .map_err(|_| "Local MCP server initialization timed out after 30 seconds.".to_string())?
        .map_err(|error| format!("Local MCP server initialization failed: {error}"))
}

async fn discover_tools(client: &LocalMcpClient) -> Result<Vec<Tool>, String> {
    let tools = tokio::time::timeout(DISCOVERY_TIMEOUT, client.list_all_tools())
        .await
        .map_err(|_| "Local MCP server tools/list timed out after 30 seconds.".to_string())?
        .map_err(|error| format!("Local MCP server tools/list failed: {error}"))?;
    if tools.len() > MAX_TOOL_COUNT {
        return Err(format!(
            "Local MCP server exposes more than {MAX_TOOL_COUNT} tools."
        ));
    }
    Ok(tools)
}

fn prune_sessions(store: &mut HashMap<String, CachedSession>) {
    store.retain(|_, session| session.last_used.elapsed() <= SESSION_IDLE_TTL);
    while store.len() > MAX_CACHED_SESSIONS {
        let Some(oldest) = store
            .iter()
            .min_by_key(|(_, session)| session.last_used)
            .map(|(key, _)| key.clone())
        else {
            break;
        };
        store.remove(&oldest);
    }
}

async fn get_cached_session(
    workspace: &Workspace,
    program: &str,
    args: &[String],
    working_directory: Option<&str>,
    environment: &BTreeMap<String, String>,
) -> Result<(String, CachedSession), String> {
    start_session_reaper();
    validate_server_request(program, args, environment)?;
    let cwd = resolve_working_directory(workspace, working_directory)?;
    let key = session_key(program, args, &cwd, environment)?;

    {
        let mut store = sessions().lock().await;
        prune_sessions(&mut store);
        if let Some(session) = store.get_mut(&key) {
            session.last_used = Instant::now();
            return Ok((key, session.clone()));
        }
    }

    let creation_lock = session_creation_lock(&key).await;
    let _creation_guard = creation_lock.lock().await;
    {
        let mut store = sessions().lock().await;
        prune_sessions(&mut store);
        if let Some(session) = store.get_mut(&key) {
            session.last_used = Instant::now();
            return Ok((key, session.clone()));
        }
    }

    let client = connect(program, args, &cwd, environment).await?;
    let tools = match discover_tools(&client).await {
        Ok(tools) => tools,
        Err(error) => {
            let _ = close_client(client).await;
            return Err(error);
        }
    };
    let candidate = CachedSession {
        client: Arc::new(AsyncMutex::new(Some(client))),
        tools: Arc::new(AsyncRwLock::new(tools)),
        settings: Arc::new(SessionSettings {
            program: program.trim().to_string(),
            args: args.to_vec(),
            cwd: cwd.clone(),
            environment: environment.clone(),
        }),
        last_error: Arc::new(AsyncRwLock::new(None)),
        last_used: Instant::now(),
    };

    let mut store = sessions().lock().await;
    prune_sessions(&mut store);
    if let Some(session) = store.get_mut(&key) {
        session.last_used = Instant::now();
        return Ok((key, session.clone()));
    }
    if store.len() >= MAX_CACHED_SESSIONS {
        if let Some(oldest) = store
            .iter()
            .min_by_key(|(_, session)| session.last_used)
            .map(|(key, _)| key.clone())
        {
            store.remove(&oldest);
        }
    }
    store.insert(key.clone(), candidate.clone());
    Ok((key, candidate))
}

async fn close_client(mut client: LocalMcpClient) -> Result<(), String> {
    match tokio::time::timeout(Duration::from_secs(5), client.close()).await {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(error)) => {
            client.cancellation_token().cancel();
            Err(format!("Local MCP server shutdown failed: {error}"))
        }
        Err(_) => {
            client.cancellation_token().cancel();
            Err("Local MCP server shutdown timed out after 5 seconds.".to_string())
        }
    }
}

fn bounded_payload(value: Value) -> Result<Value, String> {
    let size = serde_json::to_vec(&value)
        .map_err(|error| format!("Could not serialize local MCP response: {error}"))?
        .len();
    if size > MAX_RESULT_BYTES {
        return Err(format!(
            "Local MCP response is too large ({size} bytes; limit {MAX_RESULT_BYTES}). Narrow the request."
        ));
    }
    Ok(value)
}

pub(crate) async fn list_tools(
    workspace: &Workspace,
    program: &str,
    args: &[String],
    working_directory: Option<&str>,
    environment: &BTreeMap<String, String>,
) -> Result<Value, String> {
    let (_, session) =
        get_cached_session(workspace, program, args, working_directory, environment).await?;
    let tools = session.tools.read().await.clone();
    let session_state = if session.client.lock().await.is_some() {
        "cached; transport liveness is checked on the next tool call"
    } else {
        "disconnected; the next tool call reconnects"
    };
    let last_error = session.last_error.read().await.clone();
    bounded_payload(serde_json::json!({
        "transport": "stdio",
        "serverCommand": program,
        "persistent": true,
        "sessionState": session_state,
        "catalogCached": true,
        "idleExpirySeconds": SESSION_IDLE_TTL.as_secs(),
        "maxCachedSessions": MAX_CACHED_SESSIONS,
        "lastError": last_error,
        "toolCount": tools.len(),
        "tools": tools,
    }))
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn call_tool(
    workspace: &Workspace,
    program: &str,
    args: &[String],
    working_directory: Option<&str>,
    environment: &BTreeMap<String, String>,
    tool_name: &str,
    arguments: Value,
    timeout_seconds: Option<u64>,
) -> Result<Value, String> {
    let name = tool_name.trim();
    if name.is_empty() || name.len() > 256 || name.chars().any(char::is_control) {
        return Err(
            "Use the exact non-empty tool name returned by local_mcp_list_tools.".to_string(),
        );
    }
    let arguments = arguments
        .as_object()
        .cloned()
        .ok_or_else(|| "Local MCP tool arguments must be a JSON object.".to_string())?;
    let (_, session) =
        get_cached_session(workspace, program, args, working_directory, environment).await?;

    let mut client_slot = session.client.lock().await;
    if client_slot.is_none() {
        let settings = &session.settings;
        let client = match connect(
            &settings.program,
            &settings.args,
            &settings.cwd,
            &settings.environment,
        )
        .await
        {
            Ok(client) => client,
            Err(error) => {
                *session.last_error.write().await = Some(error.clone());
                return Err(error);
            }
        };
        let tools = match discover_tools(&client).await {
            Ok(tools) => tools,
            Err(error) => {
                let _ = close_client(client).await;
                *session.last_error.write().await = Some(error.clone());
                return Err(error);
            }
        };
        *session.tools.write().await = tools;
        *session.last_error.write().await = None;
        *client_slot = Some(client);
    }

    let tools = session.tools.read().await.clone();
    if !tools.iter().any(|tool| tool.name.as_ref() == name) {
        return Err(format!(
            "Local MCP tool '{name}' is not in the current server catalog. Call local_mcp_list_tools to inspect the refreshed tool list."
        ));
    }

    let timeout = Duration::from_secs(
        timeout_seconds
            .unwrap_or(DEFAULT_CALL_TIMEOUT)
            .clamp(1, MAX_CALL_TIMEOUT),
    );
    let request = CallToolRequestParams::new(name.to_string()).with_arguments(arguments);
    let call = {
        let client = client_slot
            .as_ref()
            .expect("MCP client is connected after reconnect");
        tokio::time::timeout(timeout, client.call_tool(request)).await
    };

    let (result, connection_broken) = match call {
        Ok(Ok(result)) => {
            let value = serde_json::to_value(result)
                .map_err(|error| format!("Could not serialize local MCP tool result: {error}"))?;
            (bounded_payload(value), false)
        }
        Ok(Err(error)) => (
            Err(format!("Local MCP tool '{name}' failed: {error}")),
            true,
        ),
        Err(_) => (Err(format!("Local MCP tool '{name}' timed out.")), true),
    };

    if connection_broken {
        client_slot.take();
        *session.last_error.write().await = result.as_ref().err().cloned();
    } else if result.is_ok() {
        *session.last_error.write().await = None;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_direct_command_arguments_without_shell_interpretation() {
        let args = vec![
            "--stdio".to_string(),
            "value; touch /tmp/should-not-run".to_string(),
        ];
        assert!(validate_server_request("node", &args, &BTreeMap::new()).is_ok());
    }

    #[test]
    fn rejects_nul_bytes_and_oversized_arguments() {
        assert!(
            validate_server_request("node", &["bad\0argument".to_string()], &BTreeMap::new(),)
                .is_err()
        );

        let oversized = vec!["x".repeat(MAX_ARGUMENT_BYTES + 1)];
        assert!(validate_server_request("node", &oversized, &BTreeMap::new()).is_err());
    }

    #[test]
    fn rejects_invalid_environment_names_and_values() {
        let invalid_name = BTreeMap::from([("bad-name".to_string(), "value".to_string())]);
        assert!(validate_server_request("node", &[], &invalid_name).is_err());

        let invalid_value = BTreeMap::from([("VALID_NAME".to_string(), "bad\0value".to_string())]);
        assert!(validate_server_request("node", &[], &invalid_value).is_err());
    }

    #[test]
    fn session_key_is_stable_and_does_not_expose_environment_values() {
        let cwd = Path::new("/workspace/project");
        let mut first = BTreeMap::new();
        first.insert("API_KEY".to_string(), "very-sensitive-token".to_string());
        let mut second = first.clone();
        second.insert("API_KEY".to_string(), "another-token".to_string());

        let key = session_key("node", &["server.js".to_string()], cwd, &first).unwrap();
        let same = session_key("node", &["server.js".to_string()], cwd, &first).unwrap();
        let different = session_key("node", &["server.js".to_string()], cwd, &second).unwrap();

        assert_eq!(key, same);
        assert_ne!(key, different);
        assert!(!key.contains("very-sensitive-token"));
    }

    #[test]
    fn accepts_environment_overrides_without_echoing_values() {
        let environment = BTreeMap::from([
            ("NODE_ENV".to_string(), "production".to_string()),
            ("API_KEY".to_string(), "sensitive-value".to_string()),
        ]);
        assert!(validate_server_request("node", &[], &environment).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn concurrent_first_discovery_starts_only_one_local_mcp_server() {
        use crate::models::{CommandPolicy, WorkspaceAccessMode, WorkspaceChangePolicy};

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let python = match std::process::Command::new("python3")
                .arg("--version")
                .output()
            {
                Ok(output) if output.status.success() => "python3",
                _ => return,
            };
            let root = tempfile::tempdir().unwrap();
            let workspace = Workspace {
                id: "local-mcp-concurrent-discovery-test".to_string(),
                name: "local-mcp-concurrent-discovery-test".to_string(),
                path: root.path().to_string_lossy().into_owned(),
                added_at: 0,
                access_mode: WorkspaceAccessMode::ReadWrite,
                change_policy: WorkspaceChangePolicy::Automatic,
                command_policy: CommandPolicy::Automatic,
            };
            let start_count = root.path().join("server-starts.txt");
            let server = r#"
import json, os, sys
with open(os.environ["START_COUNT_FILE"], "a", encoding="utf-8") as handle:
    handle.write("1")
    handle.flush()
def send(value):
    sys.stdout.write(json.dumps(value, separators=(",", ":")) + "\n")
    sys.stdout.flush()
for line in sys.stdin:
    try:
        request = json.loads(line)
    except Exception:
        continue
    method = request.get("method")
    request_id = request.get("id")
    if method == "initialize":
        params = request.get("params") or {}
        send({"jsonrpc":"2.0","id":request_id,"result":{
            "protocolVersion":params.get("protocolVersion","2025-03-26"),
            "capabilities":{"tools":{}},
            "serverInfo":{"name":"concurrent-test","version":"1"}
        }})
    elif method == "tools/list":
        send({"jsonrpc":"2.0","id":request_id,"result":{"tools":[{
            "name":"ping","description":"Return pong",
            "inputSchema":{"type":"object","properties":{},"additionalProperties":False}
        }]}})
        break
"#;
            let args = vec!["-u".to_string(), "-c".to_string(), server.to_string()];
            let environment = BTreeMap::from([(
                "START_COUNT_FILE".to_string(),
                start_count.to_string_lossy().into_owned(),
            )]);

            let (first, second) = tokio::join!(
                list_tools(&workspace, python, &args, None, &environment),
                list_tools(&workspace, python, &args, None, &environment),
            );
            assert_eq!(first.unwrap()["toolCount"], 1);
            assert_eq!(second.unwrap()["toolCount"], 1);
            assert_eq!(std::fs::read_to_string(start_count).unwrap().len(), 1);
        });
    }

    #[cfg(unix)]
    #[test]
    fn cached_tool_catalog_survives_disconnect_and_reconnects_on_next_call() {
        use crate::models::{CommandPolicy, WorkspaceAccessMode, WorkspaceChangePolicy};

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let python = match std::process::Command::new("python3")
                .arg("--version")
                .output()
            {
                Ok(output) if output.status.success() => "python3",
                _ => return,
            };
            let root = tempfile::tempdir().unwrap();
            let workspace = Workspace {
                id: "local-mcp-reconnect-test".to_string(),
                name: "local-mcp-reconnect-test".to_string(),
                path: root.path().to_string_lossy().into_owned(),
                added_at: 0,
                access_mode: WorkspaceAccessMode::ReadWrite,
                change_policy: WorkspaceChangePolicy::Automatic,
                command_policy: CommandPolicy::Automatic,
            };
            let server = r#"
import json, sys
def send(value):
    sys.stdout.write(json.dumps(value, separators=(",", ":")) + "\n")
    sys.stdout.flush()
for line in sys.stdin:
    try:
        request = json.loads(line)
    except Exception:
        continue
    method = request.get("method")
    request_id = request.get("id")
    if method == "initialize":
        params = request.get("params") or {}
        send({"jsonrpc":"2.0","id":request_id,"result":{
            "protocolVersion":params.get("protocolVersion","2025-03-26"),
            "capabilities":{"tools":{}},
            "serverInfo":{"name":"reconnect-test","version":"1"}
        }})
    elif method == "tools/list":
        send({"jsonrpc":"2.0","id":request_id,"result":{"tools":[{
            "name":"ping","description":"Return pong",
            "inputSchema":{"type":"object","properties":{},"additionalProperties":False}
        }]}})
    elif method == "tools/call":
        send({"jsonrpc":"2.0","id":request_id,"result":{
            "content":[{"type":"text","text":"pong"}],"isError":False
        }})
        break
"#;
            let args = vec!["-u".to_string(), "-c".to_string(), server.to_string()];
            let environment = BTreeMap::new();

            let listed = list_tools(&workspace, python, &args, None, &environment)
                .await
                .unwrap();
            assert_eq!(listed["toolCount"], 1);

            call_tool(
                &workspace,
                python,
                &args,
                None,
                &environment,
                "ping",
                serde_json::json!({}),
                Some(5),
            )
            .await
            .unwrap();

            let disconnected = call_tool(
                &workspace,
                python,
                &args,
                None,
                &environment,
                "ping",
                serde_json::json!({}),
                Some(2),
            )
            .await;
            assert!(disconnected.is_err());

            let cached = list_tools(&workspace, python, &args, None, &environment)
                .await
                .unwrap();
            assert_eq!(
                cached["sessionState"],
                "disconnected; the next tool call reconnects"
            );
            assert_eq!(cached["catalogCached"], true);
            assert_eq!(cached["toolCount"], 1);
            assert!(cached["lastError"].is_string());

            let reconnected = call_tool(
                &workspace,
                python,
                &args,
                None,
                &environment,
                "ping",
                serde_json::json!({}),
                Some(5),
            )
            .await
            .unwrap();
            assert_eq!(reconnected["isError"], false);
        });
    }
}
