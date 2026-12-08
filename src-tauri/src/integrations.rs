use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    path::{Path, PathBuf},
    sync::Mutex,
};

use serde::{Deserialize, Serialize};
use tauri::{path::BaseDirectory, AppHandle, Manager};

use crate::{
    access::{resolve_workspace_path, AccessOperation},
    app_state::AppState,
    hardening, launcher,
    models::{
        LaunchActionOutcome, ManagedProcessRecord, ManagedProcessStatus, ManagedProcessWaitResult,
        TerminalCommandOutcome, Workspace,
    },
    phone, terminal,
};

const STORE_FILE: &str = "deep-integrations.json";
static STORE_LOCK: Mutex<()> = Mutex::new(());

#[derive(Clone, Copy)]
struct IntegrationSpec {
    id: &'static str,
    name: &'static str,
    application_id: &'static str,
    actions: &'static [&'static str],
}

const INTEGRATIONS: &[IntegrationSpec] = &[
    IntegrationSpec {
        id: "android-studio",
        name: "Android Studio",
        application_id: "android-studio",
        actions: &["open_project", "build", "test", "lint", "devices"],
    },
    IntegrationSpec {
        id: "unity",
        name: "Unity",
        application_id: "unity",
        actions: &["open"],
    },
    IntegrationSpec {
        id: "blender",
        name: "Blender",
        application_id: "blender",
        actions: &["open", "run_script", "render"],
    },
    IntegrationSpec {
        id: "godot",
        name: "Godot",
        application_id: "godot",
        actions: &["open_project", "check"],
    },
    IntegrationSpec {
        id: "docker",
        name: "Docker",
        application_id: "docker",
        actions: &[
            "version",
            "ps",
            "compose_config",
            "compose_up",
            "compose_down",
            "compose_logs",
        ],
    },
];

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DeepIntegration {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) available: bool,
    pub(crate) enabled: bool,
    pub(crate) actions: Vec<String>,
    pub(crate) message: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct IntegrationActionResult {
    pub(crate) integration_id: String,
    pub(crate) action: String,
    pub(crate) detail: String,
    pub(crate) launch: Option<LaunchActionOutcome>,
    pub(crate) command: Option<TerminalCommandOutcome>,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct IntegrationStore {
    #[serde(default)]
    enabled: BTreeSet<String>,
    #[serde(default)]
    workspaces: BTreeMap<String, BTreeSet<String>>,
}

impl IntegrationStore {
    fn enabled_ids(&self) -> BTreeSet<String> {
        let mut enabled = self.enabled.clone();
        for items in self.workspaces.values() {
            enabled.extend(items.iter().cloned());
        }
        enabled
    }

    fn migrate_to_global(&mut self) {
        self.enabled = self.enabled_ids();
        self.workspaces.clear();
    }
}

fn store_path(app: &AppHandle) -> Result<PathBuf, String> {
    app.path()
        .resolve(STORE_FILE, BaseDirectory::AppData)
        .map_err(|error| format!("Could not resolve RepoTunnel integration settings: {error}"))
}

fn load_store_unlocked(app: &AppHandle) -> Result<IntegrationStore, String> {
    let path = store_path(app)?;
    if !path.exists() {
        return Ok(IntegrationStore::default());
    }
    let contents = fs::read_to_string(path)
        .map_err(|error| format!("Could not read integration settings: {error}"))?;
    if contents.trim().is_empty() {
        return Ok(IntegrationStore::default());
    }
    serde_json::from_str(&contents)
        .map_err(|error| format!("Saved integration settings are invalid: {error}"))
}

fn save_store_unlocked(app: &AppHandle, store: &IntegrationStore) -> Result<(), String> {
    let path = store_path(app)?;
    let parent = path.parent().ok_or_else(|| {
        "Could not resolve RepoTunnel integration settings directory.".to_string()
    })?;
    fs::create_dir_all(parent)
        .map_err(|error| format!("Could not create integration settings directory: {error}"))?;
    let contents = serde_json::to_string_pretty(store)
        .map_err(|error| format!("Could not serialize integration settings: {error}"))?;
    fs::write(path, contents)
        .map_err(|error| format!("Could not save integration settings: {error}"))
}

fn spec(id: &str) -> Result<IntegrationSpec, String> {
    INTEGRATIONS
        .iter()
        .copied()
        .find(|spec| spec.id == id)
        .ok_or_else(|| "That deep integration is not supported by RepoTunnel.".to_string())
}

fn detected_application(application_id: &str) -> Option<crate::models::LaunchApplication> {
    launcher::list_applications()
        .into_iter()
        .find(|application| application.id == application_id)
}

fn is_enabled(app: &AppHandle, _workspace_id: &str, integration_id: &str) -> Result<bool, String> {
    let _guard = STORE_LOCK
        .lock()
        .map_err(|_| "Integration settings are unavailable.".to_string())?;
    Ok(load_store_unlocked(app)?
        .enabled_ids()
        .contains(integration_id))
}

pub(crate) fn list(app: &AppHandle, _workspace_id: &str) -> Result<Vec<DeepIntegration>, String> {
    let _guard = STORE_LOCK
        .lock()
        .map_err(|_| "Integration settings are unavailable.".to_string())?;
    let enabled = load_store_unlocked(app)?.enabled_ids();
    let applications = launcher::list_applications();

    Ok(INTEGRATIONS
        .iter()
        .map(|spec| {
            let available = applications
                .iter()
                .any(|application| application.id == spec.application_id);
            let allowed = available && enabled.contains(spec.id);
            DeepIntegration {
                id: spec.id.to_string(),
                name: spec.name.to_string(),
                available,
                enabled: allowed,
                actions: spec
                    .actions
                    .iter()
                    .map(|action| (*action).to_string())
                    .collect(),
                message: Some(if !available {
                    "Not installed or not detected".to_string()
                } else if allowed {
                    "ChatGPT access enabled for all approved projects".to_string()
                } else {
                    "Click to allow ChatGPT access for all approved projects".to_string()
                }),
            }
        })
        .collect())
}

pub(crate) fn set_enabled(
    app: &AppHandle,
    workspace_id: &str,
    integration_id: &str,
    enabled: bool,
) -> Result<Vec<DeepIntegration>, String> {
    let integration = spec(integration_id)?;
    if enabled && detected_application(integration.application_id).is_none() {
        return Err(format!(
            "{} is not installed or was not detected by RepoTunnel.",
            integration.name
        ));
    }

    {
        let _guard = STORE_LOCK
            .lock()
            .map_err(|_| "Integration settings are unavailable.".to_string())?;
        let mut store = load_store_unlocked(app)?;
        store.migrate_to_global();
        if enabled {
            store.enabled.insert(integration.id.to_string());
        } else {
            store.enabled.remove(integration.id);
        }
        save_store_unlocked(app, &store)?;
    }

    hardening::log_event(
        app,
        "INFO",
        "integration.access",
        &format!(
            "scope=global requested_workspace_id={} integration={} enabled={}",
            workspace_id, integration.id, enabled
        ),
    );
    list(app, workspace_id)
}

pub(crate) fn forget_workspace(app: &AppHandle, _workspace_id: &str) {
    let Ok(_guard) = STORE_LOCK.lock() else {
        return;
    };
    let Ok(mut store) = load_store_unlocked(app) else {
        return;
    };
    if !store.workspaces.is_empty() {
        store.migrate_to_global();
        let _ = save_store_unlocked(app, &store);
    }
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\"'\"'"))
}

fn validated_target(
    workspace: &Workspace,
    target: Option<&str>,
    extension: &str,
) -> Result<String, String> {
    let target = target.unwrap_or_default().trim();
    if target.is_empty() {
        return Err(format!(
            "A workspace-relative {extension} file is required for this action."
        ));
    }
    if !target.to_ascii_lowercase().ends_with(extension) {
        return Err(format!(
            "This action requires a {extension} file inside the approved project."
        ));
    }
    resolve_workspace_path(workspace, target, AccessOperation::Read, true)?;
    Ok(target.replace('\\', "/"))
}

fn validated_directory_target(
    workspace: &Workspace,
    target: Option<&str>,
) -> Result<Option<String>, String> {
    let target = target.unwrap_or_default().trim();
    if target.is_empty() {
        return Ok(None);
    }
    let resolved = resolve_workspace_path(workspace, target, AccessOperation::Read, true)?;
    if !resolved.is_dir() {
        return Err("This action requires a workspace-relative project folder.".to_string());
    }
    Ok(Some(target.replace('\\', "/")))
}

#[allow(clippy::too_many_arguments)]
fn command_result_at(
    app: &AppHandle,
    workspace: &Workspace,
    integration_id: &str,
    action: &str,
    command: String,
    timeout_seconds: u64,
    cwd: Option<String>,
    task_binding: Option<&crate::task_integrity::command::TaskCommandBinding>,
) -> Result<IntegrationActionResult, String> {
    let outcome = terminal::request_terminal_command_with_task(
        app,
        workspace,
        command,
        cwd,
        Some(timeout_seconds),
        BTreeMap::new(),
        false,
        false,
        task_binding.cloned(),
    )?;
    Ok(IntegrationActionResult {
        integration_id: integration_id.to_string(),
        action: action.to_string(),
        detail: "Ran a fixed RepoTunnel integration action through the project's command policy."
            .to_string(),
        launch: None,
        command: Some(outcome),
    })
}

fn command_result(
    app: &AppHandle,
    workspace: &Workspace,
    integration_id: &str,
    action: &str,
    command: String,
    timeout_seconds: u64,
    task_binding: Option<&crate::task_integrity::command::TaskCommandBinding>,
) -> Result<IntegrationActionResult, String> {
    command_result_at(
        app,
        workspace,
        integration_id,
        action,
        command,
        timeout_seconds,
        None,
        task_binding,
    )
}

fn launch_result(
    integration_id: &str,
    action: &str,
    detail: &str,
    outcome: LaunchActionOutcome,
) -> IntegrationActionResult {
    IntegrationActionResult {
        integration_id: integration_id.to_string(),
        action: action.to_string(),
        detail: detail.to_string(),
        launch: Some(outcome),
        command: None,
    }
}

pub(crate) fn run_action(
    app: &AppHandle,
    workspace: &Workspace,
    integration_id: &str,
    action: &str,
    target: Option<&str>,
    task_binding: Option<crate::task_integrity::command::TaskCommandBinding>,
) -> Result<IntegrationActionResult, String> {
    let integration = spec(integration_id)?;
    let application = detected_application(integration.application_id).ok_or_else(|| {
        format!(
            "{} is not installed or was not detected by RepoTunnel.",
            integration.name
        )
    })?;
    if !is_enabled(app, &workspace.id, integration.id)? {
        return Err(format!(
            "{} access is off. Enable it locally in Commands → Applications & links first.",
            integration.name
        ));
    }
    if !integration.actions.contains(&action) {
        return Err(format!(
            "Action '{action}' is not allowed for {}. Allowed actions: {}.",
            integration.name,
            integration.actions.join(", ")
        ));
    }

    match (integration.id, action) {
        ("android-studio", "open_project") => {
            let relative_path = validated_directory_target(workspace, target)?.unwrap_or_default();
            let outcome = launcher::request_open_workspace_path(
                app,
                workspace,
                relative_path,
                Some(application.id),
            )?;
            Ok(launch_result(
                integration.id,
                action,
                "Opened the approved Android project in Android Studio.",
                outcome,
            ))
        }
        ("android-studio", "build") => command_result_at(
            app,
            workspace,
            integration.id,
            action,
            "if [ -x ./gradlew ]; then ./gradlew assembleDebug; else gradle assembleDebug; fi"
                .to_string(),
            3600,
            validated_directory_target(workspace, target)?,
            task_binding.as_ref(),
        ),
        ("android-studio", "test") => command_result_at(
            app,
            workspace,
            integration.id,
            action,
            "if [ -x ./gradlew ]; then ./gradlew test; else gradle test; fi".to_string(),
            3600,
            validated_directory_target(workspace, target)?,
            task_binding.as_ref(),
        ),
        ("android-studio", "lint") => command_result_at(
            app,
            workspace,
            integration.id,
            action,
            "if [ -x ./gradlew ]; then ./gradlew lint; else gradle lint; fi".to_string(),
            3600,
            validated_directory_target(workspace, target)?,
            task_binding.as_ref(),
        ),
        ("android-studio", "devices") => command_result(
            app,
            workspace,
            integration.id,
            action,
            "adb devices -l".to_string(),
            30,
            task_binding.as_ref(),
        ),
        ("unity", "open") => {
            let outcome = launcher::request_launch_application(app, workspace, application.id)?;
            Ok(launch_result(integration.id, action, "Opened Unity. Project scripts and files remain controlled through RepoTunnel's workspace tools.", outcome))
        }
        ("blender", "open") => {
            let outcome = launcher::request_launch_application(app, workspace, application.id)?;
            Ok(launch_result(
                integration.id,
                action,
                "Opened Blender.",
                outcome,
            ))
        }
        ("blender", "run_script") => {
            let script = validated_target(workspace, target, ".py")?;
            command_result(
                app,
                workspace,
                integration.id,
                action,
                format!(
                    "{} --background --python {}",
                    shell_quote(&application.executable),
                    shell_quote(&script)
                ),
                3600,
                task_binding.as_ref(),
            )
        }
        ("blender", "render") => {
            let blend = validated_target(workspace, target, ".blend")?;
            command_result(
                app,
                workspace,
                integration.id,
                action,
                format!(
                    "{} --background {} --render-frame 1",
                    shell_quote(&application.executable),
                    shell_quote(&blend)
                ),
                3600,
                task_binding.as_ref(),
            )
        }
        ("godot", "open_project") => {
            let outcome = launcher::request_open_workspace_path(
                app,
                workspace,
                String::new(),
                Some(application.id),
            )?;
            Ok(launch_result(
                integration.id,
                action,
                "Opened the approved project with Godot.",
                outcome,
            ))
        }
        ("godot", "check") => command_result(
            app,
            workspace,
            integration.id,
            action,
            format!(
                "{} --headless --editor --path . --quit",
                shell_quote(&application.executable)
            ),
            300,
            task_binding.as_ref(),
        ),
        ("docker", "version") => command_result(
            app,
            workspace,
            integration.id,
            action,
            format!("{} version", shell_quote(&application.executable)),
            30,
            task_binding.as_ref(),
        ),
        ("docker", "ps") => command_result(
            app,
            workspace,
            integration.id,
            action,
            format!("{} ps", shell_quote(&application.executable)),
            30,
            task_binding.as_ref(),
        ),
        ("docker", "compose_config") => command_result(
            app,
            workspace,
            integration.id,
            action,
            format!("{} compose config", shell_quote(&application.executable)),
            60,
            task_binding.as_ref(),
        ),
        ("docker", "compose_up") => command_result(
            app,
            workspace,
            integration.id,
            action,
            format!("{} compose up -d", shell_quote(&application.executable)),
            900,
            task_binding.as_ref(),
        ),
        ("docker", "compose_down") => command_result(
            app,
            workspace,
            integration.id,
            action,
            format!("{} compose down", shell_quote(&application.executable)),
            300,
            task_binding.as_ref(),
        ),
        ("docker", "compose_logs") => command_result(
            app,
            workspace,
            integration.id,
            action,
            format!(
                "{} compose logs --tail 200",
                shell_quote(&application.executable)
            ),
            60,
            task_binding.as_ref(),
        ),
        _ => Err("That integration action is not implemented.".to_string()),
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AndroidBuildInstallResult {
    pub(crate) project_path: String,
    pub(crate) module: Option<String>,
    pub(crate) variant: String,
    pub(crate) build: ManagedProcessRecord,
    pub(crate) build_wait: Option<ManagedProcessWaitResult>,
    pub(crate) apk_path: Option<String>,
    pub(crate) install: Option<crate::phone::PhonePackageMutationReceipt>,
    pub(crate) message: String,
}

fn valid_android_variant(value: &str) -> Result<String, String> {
    let value = value.trim();
    if value.is_empty()
        || value.len() > 48
        || !value.bytes().all(|byte| byte.is_ascii_alphanumeric())
        || !value.as_bytes()[0].is_ascii_alphabetic()
    {
        return Err("Android variant must contain only letters and numbers.".to_string());
    }
    let mut chars = value.chars();
    let first = chars
        .next()
        .ok_or_else(|| "Android variant is required.".to_string())?;
    Ok(first.to_ascii_uppercase().to_string() + chars.as_str())
}

fn valid_gradle_module(value: &str) -> Result<String, String> {
    let value = value.trim();
    let normalized = if value.starts_with(':') {
        value.to_string()
    } else {
        format!(":{value}")
    };
    if normalized.len() > 256
        || normalized == ":"
        || normalized.trim_start_matches(':').split(':').any(|part| {
            part.is_empty()
                || part == "."
                || part == ".."
                || !part
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
        })
    {
        return Err(
            "Android Gradle module must be a project path such as :app or :feature:login."
                .to_string(),
        );
    }
    Ok(normalized)
}

fn android_sdk_has_installed_platforms(sdk_root: &Path) -> bool {
    let Ok(entries) = fs::read_dir(sdk_root.join("platforms")) else {
        return false;
    };
    entries.flatten().any(|entry| {
        entry.file_type().is_ok_and(|kind| kind.is_dir())
            && entry.file_name().to_string_lossy().starts_with("android-")
            && entry.path().join("android.jar").is_file()
    })
}

fn android_sdk_has_build_tools(sdk_root: &Path) -> bool {
    let Ok(entries) = fs::read_dir(sdk_root.join("build-tools")) else {
        return false;
    };
    entries.flatten().any(|entry| {
        let Ok(kind) = entry.file_type() else {
            return false;
        };
        if !kind.is_dir() {
            return false;
        }
        let directory = entry.path();
        [
            ["aapt2", "aapt2.exe"],
            ["d8", "d8.bat"],
            ["zipalign", "zipalign.exe"],
            ["apksigner", "apksigner.bat"],
        ]
        .iter()
        .all(|names| names.iter().any(|name| directory.join(name).is_file()))
    })
}

fn android_sdk_missing_components(sdk_root: &Path) -> Vec<&'static str> {
    let mut missing = Vec::new();
    if !sdk_root.join("platform-tools/adb").is_file()
        && !sdk_root.join("platform-tools/adb.exe").is_file()
    {
        missing.push("platform-tools");
    }
    if !android_sdk_has_installed_platforms(sdk_root) {
        missing.push("an installed Android platform");
    }
    if !android_sdk_has_build_tools(sdk_root) {
        missing.push("Android build-tools");
    }
    missing
}

fn android_sdk_incomplete_error(sdk_root: &Path, missing: &[&str]) -> String {
    format!(
        "Android SDK at {} is incomplete. Missing: {}. Install a platform matching this project's compileSdk and the corresponding Android build-tools with Android Studio SDK Manager or sdkmanager, then retry. RepoTunnel will not silently install SDK components.",
        sdk_root.display(),
        missing.join(", ")
    )
}

fn android_sdk_for_project(project_root: &Path) -> Result<PathBuf, String> {
    let mut candidates = Vec::new();
    let mut incomplete = Vec::new();
    let properties_path = project_root.join("local.properties");
    match fs::read_to_string(&properties_path) {
        Ok(properties) => {
            if let Some(value) = properties
                .lines()
                .find_map(|line| line.trim().strip_prefix("sdk.dir="))
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                let decoded = value
                    .replace("\\:", ":")
                    .replace("\\\\", "\\")
                    .replace("\\ ", " ");
                let path = PathBuf::from(decoded);
                let candidate = if path.is_absolute() {
                    path
                } else {
                    project_root.join(path)
                };
                let canonical = candidate.canonicalize().map_err(|error| {
                    format!(
                        "Android SDK configured in {} could not be resolved at {}: {error}",
                        properties_path.display(),
                        candidate.display()
                    )
                })?;
                let missing = android_sdk_missing_components(&canonical);
                if !missing.is_empty() {
                    return Err(android_sdk_incomplete_error(&canonical, &missing));
                }
                return Ok(canonical);
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(format!(
                "Could not read Android SDK configuration {}: {error}",
                properties_path.display()
            ));
        }
    }
    for key in ["ANDROID_SDK_ROOT", "ANDROID_HOME"] {
        if let Some(value) = env::var_os(key) {
            if !value.is_empty() {
                candidates.push(PathBuf::from(value));
            }
        }
    }
    if let Some(home) = env::var_os("HOME") {
        candidates.push(PathBuf::from(home).join("Android/Sdk"));
    }
    candidates.extend([
        PathBuf::from("/usr/lib/android-sdk"),
        PathBuf::from("/opt/android-sdk"),
        PathBuf::from("/usr/local/android-sdk"),
    ]);

    for candidate in candidates {
        let Ok(canonical) = candidate.canonicalize() else {
            continue;
        };
        let missing = android_sdk_missing_components(&canonical);
        if missing.is_empty() {
            return Ok(canonical);
        }
        if canonical.join("platform-tools/adb").is_file()
            || canonical.join("platform-tools/adb.exe").is_file()
            || canonical.join("cmdline-tools").is_dir()
        {
            incomplete.push((canonical, missing));
        }
    }
    incomplete.sort_by_key(|(_, missing)| missing.len());
    if let Some((sdk_root, missing)) = incomplete.into_iter().next() {
        return Err(android_sdk_incomplete_error(&sdk_root, &missing));
    }
    Err("A complete Android SDK was not found. Set sdk.dir in local.properties or ANDROID_HOME/ANDROID_SDK_ROOT to an SDK containing platform-tools, an installed Android platform, and Android build-tools.".to_string())
}

fn android_java_home() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(value) = env::var_os("JAVA_HOME") {
        candidates.push(PathBuf::from(value));
    }
    if let Some(application) = detected_application("android-studio") {
        if let Ok(executable) = PathBuf::from(application.executable).canonicalize() {
            if let Some(root) = executable.parent().and_then(Path::parent) {
                candidates.push(root.join("jbr"));
                candidates.push(root.join("jre"));
            }
        }
    }
    candidates.extend([
        PathBuf::from("/opt/android-studio/jbr"),
        PathBuf::from("/usr/lib/android-studio/jbr"),
        PathBuf::from("/usr/lib/jvm/default-java"),
        PathBuf::from("/usr/lib/jvm/java-21-openjdk-amd64"),
        PathBuf::from("/usr/lib/jvm/java-17-openjdk-amd64"),
    ]);
    candidates
        .into_iter()
        .find(|path| path.join("bin/java").is_file() && path.join("bin/javac").is_file())
}

fn android_build_wait_seconds(value: Option<u64>) -> u64 {
    value.unwrap_or(10).clamp(1, 60)
}

fn android_build_process_matches(
    process: &ManagedProcessRecord,
    workspace_id: &str,
    cwd: &str,
    command: &str,
    label: &str,
) -> bool {
    process.workspace_id == workspace_id
        && process.cwd == cwd
        && process.command == command
        && process.label == label
}

fn collect_variant_apks(directory: &Path, variant: &str) -> Result<Vec<PathBuf>, String> {
    fn walk(
        root: &Path,
        directory: &Path,
        variant: &str,
        depth: usize,
        found: &mut Vec<PathBuf>,
    ) -> Result<(), String> {
        if depth > 6 {
            return Ok(());
        }
        let entries = fs::read_dir(directory)
            .map_err(|error| format!("Could not inspect Android APK outputs: {error}"))?;
        for entry in entries {
            let entry =
                entry.map_err(|error| format!("Could not read Android APK output: {error}"))?;
            let path = entry.path();
            let kind = entry
                .file_type()
                .map_err(|error| format!("Could not inspect Android APK output: {error}"))?;
            if kind.is_dir() {
                walk(root, &path, variant, depth + 1, found)?;
            } else if kind.is_file()
                && path
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("apk"))
                && path
                    .strip_prefix(root)
                    .ok()
                    .and_then(Path::parent)
                    .map(|parent| {
                        let variant_path = parent
                            .components()
                            .map(|part| part.as_os_str().to_string_lossy())
                            .collect::<String>()
                            .to_ascii_lowercase();
                        variant_path == variant
                    })
                    .unwrap_or(false)
                && !path
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .to_ascii_lowercase()
                    .contains("androidtest")
            {
                found.push(path);
            }
        }
        Ok(())
    }

    let mut found = Vec::new();
    if directory.is_dir() {
        walk(directory, directory, variant, 0, &mut found)?;
    }
    found.sort();
    found.dedup();
    Ok(found)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn build_install_android(
    app: &AppHandle,
    workspace: &Workspace,
    project_path: &str,
    module: Option<&str>,
    variant: &str,
    package_name: Option<&str>,
    build_process_id: Option<&str>,
    wait_seconds: Option<u64>,
) -> Result<AndroidBuildInstallResult, String> {
    let project_path = project_path.trim();
    let project_dir = resolve_workspace_path(workspace, project_path, AccessOperation::Read, true)?;
    if !project_dir.is_dir() {
        return Err(
            "Android project path must be a folder inside the approved workspace.".to_string(),
        );
    }
    if !project_dir.join("settings.gradle").is_file()
        && !project_dir.join("settings.gradle.kts").is_file()
    {
        return Err("No settings.gradle or settings.gradle.kts was found in that folder. Select the Android Gradle project root.".to_string());
    }
    if !project_dir.join("build.gradle").is_file()
        && !project_dir.join("build.gradle.kts").is_file()
        && !project_dir.join("app/build.gradle").is_file()
        && !project_dir.join("app/build.gradle.kts").is_file()
    {
        return Err("No Android Gradle build file was found in the selected project.".to_string());
    }

    let device_id = phone::access_status(app)?
        .selected_device_id
        .ok_or_else(|| "No Android phone is selected in RepoTunnel Phone Access.".to_string())?;
    app.state::<AppState>()
        .phone
        .preflight_apk_install(app, &device_id)?;

    let sdk = android_sdk_for_project(&project_dir)?;
    let java_home = android_java_home()
        .ok_or_else(|| "A full JDK was not found. RepoTunnel needs a JDK (javac included); it can use Android Studio's bundled JBR without opening the IDE.".to_string())?;
    let variant_name = valid_android_variant(variant)?;
    let module = module
        .map(valid_gradle_module)
        .transpose()?
        .or_else(|| project_dir.join("app").is_dir().then(|| ":app".to_string()));
    let task = match module.as_deref() {
        Some(module) => format!("{module}:assemble{variant_name}"),
        None => format!("assemble{variant_name}"),
    };
    let module_directory = module
        .as_deref()
        .map(|value| value.trim_start_matches(':').replace(':', "/"))
        .filter(|value| !value.is_empty())
        .map(|value| project_dir.join(value))
        .unwrap_or_else(|| project_dir.clone());
    let output_directory = module_directory.join("build/outputs/apk");

    let gradle_args = format!(
        "--console=plain --build-cache --parallel {}",
        shell_quote(&task)
    );
    let command = format!(
        "set -e; if [ -x ./gradlew ]; then ./gradlew {gradle_args}; elif [ -f ./gradlew ]; then bash ./gradlew {gradle_args}; elif command -v gradle >/dev/null 2>&1; then gradle {gradle_args}; else echo 'ANDROID_GRADLE_NOT_FOUND: Add the Gradle wrapper (gradlew) to this project.' >&2; exit 127; fi"
    );
    let mut environment = BTreeMap::new();
    environment.insert(
        "ANDROID_HOME".to_string(),
        sdk.to_string_lossy().into_owned(),
    );
    environment.insert(
        "ANDROID_SDK_ROOT".to_string(),
        sdk.to_string_lossy().into_owned(),
    );
    environment.insert(
        "JAVA_HOME".to_string(),
        java_home.to_string_lossy().into_owned(),
    );
    let expected_cwd = if project_path.is_empty() {
        "."
    } else {
        project_path
    };
    let build_label = format!("Android Gradle {task}");
    let (build, queued) = if let Some(process_id) = build_process_id {
        let process = terminal::get_process(app, process_id)?;
        if !android_build_process_matches(
            &process,
            &workspace.id,
            expected_cwd,
            &command,
            &build_label,
        ) {
            return Err(
                "The supplied build_process_id does not identify this exact Android project, module, and variant build."
                    .to_string(),
            );
        }
        (process, false)
    } else {
        let outcome = terminal::request_process_start_with_task(
            app,
            workspace,
            command,
            Some(project_path.to_string()),
            Some(build_label),
            environment,
            false,
            None,
        )?;
        (outcome.process, outcome.queued)
    };

    if queued || build.status == ManagedProcessStatus::Pending {
        return Ok(AndroidBuildInstallResult {
            project_path: project_path.to_string(),
            module,
            variant: variant.to_string(),
            build,
            build_wait: None,
            apk_path: None,
            install: None,
            message: "Android Gradle build is queued for local review; no APK was installed. After accepting it, resume with build_process_id set to build.id.".to_string(),
        });
    }

    let build_wait = terminal::wait_process(
        app,
        &build.id,
        Vec::new(),
        Vec::new(),
        android_build_wait_seconds(wait_seconds),
        0,
        0,
        32 * 1024,
    )?;
    let build = build_wait.process.clone();
    if build_wait.reason == crate::models::ManagedProcessWaitReason::Timeout
        || build.status == ManagedProcessStatus::Running
    {
        return Ok(AndroidBuildInstallResult {
            project_path: project_path.to_string(),
            module,
            variant: variant.to_string(),
            build: build.clone(),
            build_wait: Some(build_wait),
            apk_path: None,
            install: None,
            message: format!(
                "Android Gradle build is still running. Resume this exact build with build_process_id=\"{}\"; RepoTunnel will not start a duplicate.",
                build.id
            ),
        });
    }
    if build.status != ManagedProcessStatus::Exited || build.exit_code != Some(0) {
        let detail = if !build_wait.output.stderr.trim().is_empty() {
            build_wait.output.stderr.trim().to_string()
        } else if !build_wait.output.stdout.trim().is_empty() {
            build_wait.output.stdout.trim().to_string()
        } else {
            build.error.clone().unwrap_or_else(|| {
                format!(
                    "Gradle exited with status {:?} and code {:?}.",
                    build.status, build.exit_code
                )
            })
        };
        return Err(format!(
            "Android Gradle build {} failed: {detail}",
            build.id
        ));
    }

    let apks = collect_variant_apks(&output_directory, &variant.to_ascii_lowercase())?;
    let apk = match apks.as_slice() {
        [apk] => apk.clone(),
        [] => return Err(format!(
            "Gradle completed successfully but no {} APK was found under {}.",
            variant,
            output_directory.display()
        )),
        _ => return Err(format!(
            "Gradle produced {} APK splits. Select a universal APK or install the matching split set explicitly; RepoTunnel will not guess which split combination to install.",
            apks.len()
        )),
    };
    let workspace_root = Path::new(&workspace.path)
        .canonicalize()
        .map_err(|error| format!("Could not resolve the approved workspace: {error}"))?;
    let relative_apk = apk
        .strip_prefix(&workspace_root)
        .map_err(|_| "The Android APK output escaped the approved project.".to_string())?
        .to_string_lossy()
        .replace('\\', "/");

    let state = app.state::<AppState>();
    let install = state.phone.install_apk_from_workspace(
        app,
        &device_id,
        workspace,
        &relative_apk,
        package_name,
    )?;

    let build_duration_ms = build
        .started_at
        .zip(build.exited_at)
        .map(|(started, exited)| exited.saturating_sub(started))
        .unwrap_or_default();
    Ok(AndroidBuildInstallResult {
        project_path: project_path.to_string(),
        module,
        variant: variant.to_string(),
        build,
        build_wait: Some(build_wait),
        apk_path: Some(relative_apk),
        install: Some(install),
        message: format!(
            "Built and installed the {} variant without opening Android Studio (build: {} ms).",
            variant, build_duration_ms
        ),
    })
}

#[cfg(test)]
mod tests {
    use super::{
        android_build_process_matches, android_build_wait_seconds, android_sdk_for_project,
        collect_variant_apks, shell_quote, valid_android_variant, valid_gradle_module,
        IntegrationStore, INTEGRATIONS,
    };
    use crate::models::{ManagedProcessRecord, ManagedProcessStatus};
    use std::fs;

    #[test]
    fn exposes_exactly_five_integrations() {
        assert_eq!(INTEGRATIONS.len(), 5);
    }

    #[test]
    fn shell_quotes_workspace_targets() {
        assert_eq!(shell_quote("a'b.py"), "'a'\"'\"'b.py'");
    }

    #[test]
    fn android_build_wait_is_bounded_and_returns_quickly_by_default() {
        assert_eq!(android_build_wait_seconds(None), 10);
        assert_eq!(android_build_wait_seconds(Some(1)), 1);
        assert_eq!(android_build_wait_seconds(Some(30)), 30);
        assert_eq!(android_build_wait_seconds(Some(600)), 60);
        assert_eq!(android_build_wait_seconds(Some(0)), 1);
    }

    #[test]
    fn android_build_resume_requires_same_workspace_project_command_and_variant() {
        let process = ManagedProcessRecord {
            id: "process-android-test".to_string(),
            workspace_id: "workspace-a".to_string(),
            workspace_name: "A".to_string(),
            label: "Android Gradle :app:assembleDebug".to_string(),
            command: "./gradlew --console=plain --build-cache --parallel ':app:assembleDebug'"
                .to_string(),
            cwd: "mobile".to_string(),
            status: ManagedProcessStatus::Running,
            pid: Some(1234),
            created_at: 1,
            started_at: Some(2),
            updated_at: 3,
            exited_at: None,
            exit_code: None,
            restart_count: 0,
            error: None,
        };

        assert!(android_build_process_matches(
            &process,
            "workspace-a",
            "mobile",
            &process.command,
            &process.label,
        ));
        assert!(!android_build_process_matches(
            &process,
            "workspace-b",
            "mobile",
            &process.command,
            &process.label,
        ));
        assert!(!android_build_process_matches(
            &process,
            "workspace-a",
            "other-project",
            &process.command,
            &process.label,
        ));
        assert!(!android_build_process_matches(
            &process,
            "workspace-a",
            "mobile",
            "./gradlew assembleRelease",
            &process.label,
        ));
        assert!(!android_build_process_matches(
            &process,
            "workspace-a",
            "mobile",
            &process.command,
            "Android Gradle :app:assembleRelease",
        ));
    }

    #[test]
    fn android_sdk_selection_rejects_platform_tools_only_installations() {
        let sdk = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        fs::create_dir_all(sdk.path().join("platform-tools")).unwrap();
        fs::write(sdk.path().join("platform-tools/adb"), b"").unwrap();
        fs::write(
            project.path().join("local.properties"),
            format!("sdk.dir={}\n", sdk.path().display()),
        )
        .unwrap();

        let error = android_sdk_for_project(project.path()).unwrap_err();
        assert!(error.contains("incomplete"));
        assert!(error.contains("Android platform"));
        assert!(error.contains("Android build-tools"));
    }

    #[test]
    fn android_sdk_selection_rejects_partial_build_tools() {
        let sdk = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        fs::create_dir_all(sdk.path().join("platform-tools")).unwrap();
        fs::write(sdk.path().join("platform-tools/adb"), b"").unwrap();
        fs::create_dir_all(sdk.path().join("platforms/android-35")).unwrap();
        fs::write(sdk.path().join("platforms/android-35/android.jar"), b"").unwrap();
        fs::create_dir_all(sdk.path().join("build-tools/35.0.0")).unwrap();
        fs::write(sdk.path().join("build-tools/35.0.0/aapt2"), b"").unwrap();
        fs::write(
            project.path().join("local.properties"),
            format!("sdk.dir={}\n", sdk.path().display()),
        )
        .unwrap();

        let error = android_sdk_for_project(project.path()).unwrap_err();
        assert!(error.contains("Android build-tools"));
    }

    #[test]
    fn android_sdk_selection_accepts_platform_and_build_tools() {
        let sdk = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        fs::create_dir_all(sdk.path().join("platform-tools")).unwrap();
        fs::write(sdk.path().join("platform-tools/adb"), b"").unwrap();
        fs::create_dir_all(sdk.path().join("platforms/android-35")).unwrap();
        fs::write(sdk.path().join("platforms/android-35/android.jar"), b"").unwrap();
        fs::create_dir_all(sdk.path().join("build-tools/35.0.0")).unwrap();
        for name in ["aapt2", "d8", "zipalign", "apksigner"] {
            fs::write(sdk.path().join("build-tools/35.0.0").join(name), b"").unwrap();
        }
        fs::write(
            project.path().join("local.properties"),
            format!("sdk.dir={}\n", sdk.path().display()),
        )
        .unwrap();

        assert_eq!(
            android_sdk_for_project(project.path()).unwrap(),
            sdk.path().canonicalize().unwrap()
        );
    }

    #[test]
    fn accepts_android_variants_and_rejects_gradle_task_injection() {
        assert_eq!(valid_android_variant("debug").unwrap(), "Debug");
        assert_eq!(valid_android_variant("freeDebug").unwrap(), "FreeDebug");
        assert!(valid_android_variant("debug; touch /tmp/pwned").is_err());
        assert_eq!(valid_gradle_module(":app").unwrap(), ":app");
        assert_eq!(
            valid_gradle_module("feature:login").unwrap(),
            ":feature:login"
        );
        assert!(valid_gradle_module(":app;rm -rf /").is_err());
        assert!(valid_gradle_module(":../outside").is_err());
    }

    #[test]
    fn selects_only_the_requested_android_variant_apk() {
        let root = tempfile::tempdir().unwrap();
        let output = root.path().join("app/build/outputs/apk");
        let debug = output.join("debug");
        let free_debug = output.join("free/debug");
        fs::create_dir_all(&debug).unwrap();
        fs::create_dir_all(&free_debug).unwrap();
        fs::write(debug.join("app-debug.apk"), b"debug").unwrap();
        fs::write(free_debug.join("app-free-debug.apk"), b"free-debug").unwrap();
        fs::write(debug.join("app-debug-androidTest.apk"), b"test").unwrap();

        let debug_apks = collect_variant_apks(&output, "debug").unwrap();
        assert_eq!(debug_apks.len(), 1);
        assert_eq!(
            debug_apks[0].file_name().unwrap().to_string_lossy(),
            "app-debug.apk"
        );

        let free_apks = collect_variant_apks(&output, "freedebug").unwrap();
        assert_eq!(free_apks.len(), 1);
        assert_eq!(
            free_apks[0].file_name().unwrap().to_string_lossy(),
            "app-free-debug.apk"
        );
    }

    #[test]
    fn legacy_workspace_integrations_migrate_to_global() {
        let mut store = IntegrationStore::default();
        store
            .workspaces
            .entry("workspace-a".to_string())
            .or_default()
            .insert("android-studio".to_string());
        store
            .workspaces
            .entry("workspace-b".to_string())
            .or_default()
            .insert("docker".to_string());

        assert_eq!(
            store.enabled_ids().into_iter().collect::<Vec<_>>(),
            vec!["android-studio".to_string(), "docker".to_string()]
        );

        store.migrate_to_global();

        assert!(store.workspaces.is_empty());
        assert!(store.enabled.contains("android-studio"));
        assert!(store.enabled.contains("docker"));
    }
}
