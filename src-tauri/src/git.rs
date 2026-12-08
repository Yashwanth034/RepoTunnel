use std::{
    env,
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tauri::{path::BaseDirectory, AppHandle, Manager};

use crate::{
    access::{resolve_workspace_path, AccessOperation},
    changes, github,
    models::{
        ChangeOutcome, ChangeTaskBinding, GitActionKind, GitActionRecord, GitActionStatus,
        GitCommitSummary, GitDiff, GitDiffCheck, GitDiffCheckIssue, GitDiffStats, GitFileChange,
        GitRepositoryStatus, Workspace, WorkspaceAccessMode, WorkspaceChangePolicy,
    },
    secret_guard,
    storage::load_workspaces,
    task_integrity::{gateway as task_integrity_gateway, model::TaskOperationClass},
};

const ACTION_HISTORY_FILE: &str = "git-history.json";
const ACTION_REQUEST_DIRECTORY: &str = "git-requests";
const MAX_HISTORY: usize = 200;
const MAX_DIFF_BYTES: usize = 256 * 1024;
const MAX_DIFF_SUMMARY_PATHS: usize = 100;
const MAX_DIFF_CHECK_ISSUES: usize = 200;
const MAX_COMMIT_MESSAGE_BYTES: usize = 5 * 1024;
static ACTION_SEQUENCE: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
enum GitRequest {
    Stage {
        workspace_id: String,
        paths: Vec<String>,
        expected_fingerprint: String,
    },
    Commit {
        workspace_id: String,
        message: String,
        expected_head: Option<String>,
        staged_fingerprint: String,
    },
}

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

fn new_action_id() -> String {
    format!(
        "git-{:x}-{:x}",
        now_millis(),
        ACTION_SEQUENCE.fetch_add(1, Ordering::Relaxed)
    )
}

fn app_data_path(app: &AppHandle, relative: &str) -> Result<PathBuf, String> {
    app.path()
        .resolve(relative, BaseDirectory::AppData)
        .map_err(|error| format!("Could not resolve RepoTunnel Git storage: {error}"))
}

fn ensure_parent(path: &Path) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| "Could not resolve RepoTunnel Git storage directory.".to_string())?;
    fs::create_dir_all(parent)
        .map_err(|error| format!("Could not create RepoTunnel Git storage directory: {error}"))
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), String> {
    ensure_parent(path)?;
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("git-data");
    let temporary = path.with_file_name(format!(".{file_name}.{:x}.tmp", now_millis()));

    let result = (|| -> Result<(), String> {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options
            .open(&temporary)
            .map_err(|error| format!("Could not create temporary Git data: {error}"))?;
        file.write_all(bytes)
            .map_err(|error| format!("Could not write Git data: {error}"))?;
        file.sync_all()
            .map_err(|error| format!("Could not flush Git data: {error}"))?;
        fs::rename(&temporary, path)
            .map_err(|error| format!("Could not replace Git data safely: {error}"))?;
        Ok(())
    })();

    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

fn history_path(app: &AppHandle) -> Result<PathBuf, String> {
    app_data_path(app, ACTION_HISTORY_FILE)
}

fn request_path(app: &AppHandle, id: &str) -> Result<PathBuf, String> {
    app_data_path(app, &format!("{ACTION_REQUEST_DIRECTORY}/{id}.json"))
}

fn load_history(app: &AppHandle) -> Result<Vec<GitActionRecord>, String> {
    let path = history_path(app)?;
    if !path.exists() {
        return Ok(Vec::new());
    }
    let contents = fs::read_to_string(path)
        .map_err(|error| format!("Could not read Git activity history: {error}"))?;
    if contents.trim().is_empty() {
        return Ok(Vec::new());
    }
    serde_json::from_str(&contents)
        .map_err(|error| format!("Saved Git activity history is invalid: {error}"))
}

fn save_history(app: &AppHandle, history: &[GitActionRecord]) -> Result<(), String> {
    let contents = serde_json::to_vec_pretty(history)
        .map_err(|error| format!("Could not serialize Git activity history: {error}"))?;
    atomic_write(&history_path(app)?, &contents)
}

fn persist_record(app: &AppHandle, record: &GitActionRecord) -> Result<(), String> {
    let mut history = load_history(app)?;
    if let Some(existing) = history.iter_mut().find(|item| item.id == record.id) {
        *existing = record.clone();
    } else {
        history.push(record.clone());
    }
    history.sort_by_key(|record| std::cmp::Reverse(record.created_at));
    history.truncate(MAX_HISTORY);
    save_history(app, &history)
}

fn write_request(app: &AppHandle, id: &str, request: &GitRequest) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(request)
        .map_err(|error| format!("Could not serialize pending Git request: {error}"))?;
    atomic_write(&request_path(app, id)?, &bytes)
}

fn read_request(app: &AppHandle, id: &str) -> Result<GitRequest, String> {
    let path = request_path(app, id)?;
    let bytes =
        fs::read(&path).map_err(|error| format!("Could not read pending Git request: {error}"))?;
    serde_json::from_slice(&bytes).map_err(|error| format!("Saved Git request is invalid: {error}"))
}

fn remove_request(app: &AppHandle, id: &str) {
    if let Ok(path) = request_path(app, id) {
        let _ = fs::remove_file(path);
    }
}

fn git_binary() -> Result<PathBuf, String> {
    let path_value = env::var_os("PATH").unwrap_or_default();
    for directory in env::split_paths(&path_value) {
        // Windows executables require the .exe suffix for is_file(), even
        // though process launching can resolve "git" through PATHEXT.
        #[cfg(windows)]
        let names = ["git.exe", "git"];
        #[cfg(not(windows))]
        let names = ["git"];
        for name in names {
            let candidate = directory.join(name);
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }
    Err("Git was not found in PATH.".to_string())
}

fn workspace_root(workspace: &Workspace) -> Result<PathBuf, String> {
    let root = Path::new(&workspace.path)
        .canonicalize()
        .map_err(|error| format!("Could not resolve the approved workspace: {error}"))?;
    let git_directory = root.join(".git");
    if !git_directory.is_dir() {
        return Err(
            "This workspace is not a supported Git repository. RepoTunnel currently requires the .git directory to live inside the approved workspace root."
                .to_string(),
        );
    }
    let canonical_git = git_directory
        .canonicalize()
        .map_err(|error| format!("Could not resolve this repository's .git directory: {error}"))?;
    if !canonical_git.starts_with(&root) {
        return Err(
            "This repository's Git metadata resolves outside the approved workspace.".to_string(),
        );
    }

    let binary = git_binary()?;
    let output = Command::new(&binary)
        .current_dir(&root)
        .args(["rev-parse", "--show-toplevel"])
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .map_err(|error| format!("Could not validate the Git workspace boundary: {error}"))?;
    if !output.status.success() {
        return Err("The approved folder is not a valid Git worktree.".to_string());
    }
    let reported_root = PathBuf::from(String::from_utf8_lossy(&output.stdout).trim().to_string())
        .canonicalize()
        .map_err(|error| format!("Could not validate the Git worktree root: {error}"))?;
    if reported_root != root {
        return Err(
            "Git reports a worktree root outside the approved workspace boundary.".to_string(),
        );
    }

    let git_dir_output = Command::new(binary)
        .current_dir(&root)
        .args(["rev-parse", "--absolute-git-dir"])
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .map_err(|error| format!("Could not validate the Git metadata boundary: {error}"))?;
    if !git_dir_output.status.success() {
        return Err("Git metadata could not be validated.".to_string());
    }
    let reported_git = PathBuf::from(
        String::from_utf8_lossy(&git_dir_output.stdout)
            .trim()
            .to_string(),
    )
    .canonicalize()
    .map_err(|error| format!("Could not validate the Git metadata directory: {error}"))?;
    if !reported_git.starts_with(&root) {
        return Err("Git metadata resolves outside the approved workspace boundary.".to_string());
    }
    Ok(root)
}

fn base_git_command(workspace: &Workspace) -> Result<Command, String> {
    let root = workspace_root(workspace)?;
    let binary = git_binary()?;
    let mut command = Command::new(binary);
    command
        .current_dir(root)
        .arg("--no-pager")
        .arg("-c")
        .arg("core.fsmonitor=false")
        .arg("-c")
        .arg("core.hooksPath=/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_PAGER", "cat")
        .env("PAGER", "cat")
        .env("TERM", "dumb")
        .env_remove("GIT_EXTERNAL_DIFF")
        .env_remove("GIT_DIFF_OPTS");
    Ok(command)
}

fn run_git(workspace: &Workspace, args: &[&str]) -> Result<Output, String> {
    let output = base_git_command(workspace)?
        .args(args)
        .output()
        .map_err(|error| format!("Could not start Git: {error}"))?;
    Ok(output)
}

pub(crate) fn head_hash(workspace: &Workspace) -> Result<Option<String>, String> {
    let output = run_git(workspace, &["rev-parse", "--verify", "HEAD"])?;
    if output.status.success() {
        let value = String::from_utf8_lossy(&output.stdout).trim().to_string();
        return Ok((!value.is_empty()).then_some(value));
    }
    Ok(None)
}

pub(crate) fn path_has_worktree_changes(
    workspace: &Workspace,
    relative_path: &str,
) -> Result<bool, String> {
    resolve_workspace_path(workspace, relative_path, AccessOperation::Read, false)?;
    let output = base_git_command(workspace)?
        .args([
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--",
            relative_path,
        ])
        .output()
        .map_err(|error| format!("Could not inspect targeted Git dirty state: {error}"))?;
    if !output.status.success() {
        let detail = secret_guard::redact_text(String::from_utf8_lossy(&output.stderr).trim());
        return Err(if detail.is_empty() {
            "Git could not inspect targeted dirty state.".to_string()
        } else {
            format!("Git could not inspect targeted dirty state: {detail}")
        });
    }
    Ok(!output.stdout.is_empty())
}

fn branch_name(workspace: &Workspace) -> Result<(Option<String>, bool), String> {
    let output = run_git(workspace, &["symbolic-ref", "--quiet", "--short", "HEAD"])?;
    if output.status.success() {
        let branch = String::from_utf8_lossy(&output.stdout).trim().to_string();
        return Ok(((!branch.is_empty()).then_some(branch), false));
    }
    Ok((None, head_hash(workspace)?.is_some()))
}

fn upstream_counts(workspace: &Workspace) -> (usize, usize) {
    let Ok(output) = run_git(
        workspace,
        &["rev-list", "--left-right", "--count", "HEAD...@{upstream}"],
    ) else {
        return (0, 0);
    };
    if !output.status.success() {
        return (0, 0);
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let mut values = text
        .split_whitespace()
        .filter_map(|value| value.parse::<usize>().ok());
    (values.next().unwrap_or(0), values.next().unwrap_or(0))
}

fn path_is_visible(workspace: &Workspace, relative_path: &str) -> bool {
    resolve_workspace_path(workspace, relative_path, AccessOperation::Read, false).is_ok()
}

fn parse_status(workspace: &Workspace) -> Result<Vec<GitFileChange>, String> {
    let output = run_git(
        workspace,
        &["status", "--porcelain=v1", "-z", "--untracked-files=normal"],
    )?;
    if !output.status.success() {
        let detail = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(if detail.is_empty() {
            "Git could not read repository status.".to_string()
        } else {
            format!("Git could not read repository status: {detail}")
        });
    }

    let parts = output.stdout.split(|byte| *byte == 0).collect::<Vec<_>>();
    let mut changes = Vec::new();
    let mut index = 0usize;
    while index < parts.len() {
        let item = parts[index];
        index += 1;
        if item.is_empty() || item.len() < 3 {
            continue;
        }
        let x = item[0] as char;
        let y = item[1] as char;
        let current_path = String::from_utf8_lossy(&item[3..]).into_owned();
        let mut display_path = current_path.clone();
        let mut visible = path_is_visible(workspace, &current_path);
        if (matches!(x, 'R' | 'C') || matches!(y, 'R' | 'C'))
            && index < parts.len()
            && !parts[index].is_empty()
        {
            let old_path = String::from_utf8_lossy(parts[index]).into_owned();
            index += 1;
            visible = visible && path_is_visible(workspace, &old_path);
            display_path = format!("{old_path} → {current_path}");
        }
        if !visible {
            continue;
        }
        let conflicted = matches!(
            (x, y),
            ('D', 'D')
                | ('A', 'U')
                | ('U', 'D')
                | ('U', 'A')
                | ('D', 'U')
                | ('A', 'A')
                | ('U', 'U')
        );
        changes.push(GitFileChange {
            path: display_path,
            index_status: x.to_string(),
            worktree_status: y.to_string(),
            staged: x != ' ' && x != '?',
            unstaged: y != ' ' && y != '?',
            untracked: x == '?' && y == '?',
            conflicted,
        });
    }
    Ok(changes)
}

// Complete, path-exact Git status for test-impact planning. Unlike the normal
// UI status (untracked-files=normal), this expands new directories so no new
// Rust source/test file is silently skipped. The caller must fail conservatively
// if the bounded set is too large or Git cannot enumerate it.
pub(crate) fn changed_paths_for_test_impact(
    workspace: &Workspace,
    max_paths: usize,
) -> Result<Vec<String>, String> {
    let output = run_git(
        workspace,
        &["status", "--porcelain=v1", "-z", "--untracked-files=all"],
    )?;
    if !output.status.success() {
        return Err("Git could not enumerate the changed files for test impact.".to_string());
    }
    parse_impact_status(&output.stdout, max_paths, |path| {
        path_is_visible(workspace, path)
    })
}

fn parse_impact_status(
    bytes: &[u8],
    max_paths: usize,
    visible: impl Fn(&str) -> bool,
) -> Result<Vec<String>, String> {
    let mut paths = std::collections::BTreeSet::new();
    let mut items = bytes.split(|byte| *byte == 0);
    while let Some(record) = items.next() {
        if record.is_empty() {
            continue;
        }
        if record.len() < 4 || record[2] != b' ' {
            return Err("Git returned an unexpected changed-file status record.".to_string());
        }
        let status = (record[0], record[1]);
        if status.0 == b'U' || status.1 == b'U' || status == (b'A', b'A') || status == (b'D', b'D')
        {
            return Err("Git reports unresolved conflicts; full regression and conflict review are necessary.".to_string());
        }
        let primary = std::str::from_utf8(&record[3..])
            .map_err(|_| "A changed Git pathname is not valid UTF-8.".to_string())?;
        if !visible(primary) {
            return Err(
                "A changed path cannot be inspected safely; test impact is uncertain.".to_string(),
            );
        }
        paths.insert(primary.to_string());
        if matches!(status.0, b'R' | b'C') || matches!(status.1, b'R' | b'C') {
            let old = items
                .next()
                .filter(|item| !item.is_empty())
                .ok_or_else(|| "Git returned an incomplete rename/copy record.".to_string())?;
            let old = std::str::from_utf8(old)
                .map_err(|_| "A renamed Git pathname is not valid UTF-8.".to_string())?;
            if !visible(old) {
                return Err(
                    "A renamed path cannot be inspected safely; test impact is uncertain."
                        .to_string(),
                );
            }
            paths.insert(old.to_string());
        }
        if paths.len() > max_paths {
            return Err(format!(
                "More than {max_paths} paths changed. Use the full regression gate instead of a partial impact plan."
            ));
        }
    }
    Ok(paths.into_iter().collect())
}

pub(crate) fn repository_status(workspace: &Workspace) -> GitRepositoryStatus {
    let root = match workspace_root(workspace) {
        Ok(root) => root,
        Err(message) => {
            return GitRepositoryStatus {
                available: false,
                message: Some(message),
                branch: None,
                head: None,
                detached: false,
                ahead: 0,
                behind: 0,
                staged_count: 0,
                unstaged_count: 0,
                untracked_count: 0,
                conflicted_count: 0,
                changes: Vec::new(),
            }
        }
    };
    if git_binary().is_err() {
        return GitRepositoryStatus {
            available: false,
            message: Some("Git was not found in PATH.".to_string()),
            branch: None,
            head: None,
            detached: false,
            ahead: 0,
            behind: 0,
            staged_count: 0,
            unstaged_count: 0,
            untracked_count: 0,
            conflicted_count: 0,
            changes: Vec::new(),
        };
    }
    let _ = root;

    match parse_status(workspace) {
        Ok(changes) => {
            let (branch, detached) = branch_name(workspace).unwrap_or((None, false));
            let head = head_hash(workspace).ok().flatten();
            let (ahead, behind) = upstream_counts(workspace);
            GitRepositoryStatus {
                available: true,
                message: Some(
                    "Git access is limited to this approved repository. Commits require local approval and use staged changes only."
                        .to_string(),
                ),
                branch,
                head,
                detached,
                ahead,
                behind,
                staged_count: changes.iter().filter(|change| change.staged).count(),
                unstaged_count: changes.iter().filter(|change| change.unstaged).count(),
                untracked_count: changes.iter().filter(|change| change.untracked).count(),
                conflicted_count: changes.iter().filter(|change| change.conflicted).count(),
                changes,
            }
        }
        Err(message) => GitRepositoryStatus {
            available: false,
            message: Some(message),
            branch: None,
            head: None,
            detached: false,
            ahead: 0,
            behind: 0,
            staged_count: 0,
            unstaged_count: 0,
            untracked_count: 0,
            conflicted_count: 0,
            changes: Vec::new(),
        },
    }
}

fn limit_text(mut bytes: Vec<u8>) -> (String, bool) {
    if bytes.len() <= MAX_DIFF_BYTES {
        return (String::from_utf8_lossy(&bytes).into_owned(), false);
    }
    bytes.truncate(MAX_DIFF_BYTES);
    (String::from_utf8_lossy(&bytes).into_owned(), true)
}

fn diff_paths(workspace: &Workspace, staged: bool) -> Result<(Vec<String>, usize), String> {
    let mut command = base_git_command(workspace)?;
    command.arg("diff");
    if staged {
        command.arg("--cached");
    }
    let output = command
        .args(["--name-status", "-z", "--", "."])
        .output()
        .map_err(|error| format!("Could not inspect Git diff paths: {error}"))?;
    if !output.status.success() {
        return Err("Git could not inspect changed paths.".to_string());
    }

    let fields = output.stdout.split(|byte| *byte == 0).collect::<Vec<_>>();
    let mut safe = Vec::new();
    let mut blocked = 0usize;
    let mut index = 0usize;
    while index < fields.len() {
        if fields[index].is_empty() {
            index += 1;
            continue;
        }
        let status = String::from_utf8_lossy(fields[index]).into_owned();
        index += 1;
        if index >= fields.len() || fields[index].is_empty() {
            break;
        }
        let first_path = String::from_utf8_lossy(fields[index]).into_owned();
        index += 1;
        let is_rename_or_copy = status.starts_with('R') || status.starts_with('C');
        let second_path = if is_rename_or_copy && index < fields.len() && !fields[index].is_empty()
        {
            let value = String::from_utf8_lossy(fields[index]).into_owned();
            index += 1;
            Some(value)
        } else {
            None
        };

        let visible = path_is_visible(workspace, &first_path)
            && second_path
                .as_deref()
                .is_none_or(|path| path_is_visible(workspace, path));
        if visible {
            safe.push(second_path.unwrap_or(first_path));
        } else {
            blocked += 1;
        }
    }
    Ok((safe, blocked))
}

pub(crate) fn diff_stats(workspace: &Workspace, staged: bool) -> Result<GitDiffStats, String> {
    workspace_root(workspace)?;
    let (paths, blocked_path_count) = diff_paths(workspace, staged)?;
    let changed_path_count = paths.len();
    let paths_truncated = changed_path_count > MAX_DIFF_SUMMARY_PATHS;
    let summary_paths = paths
        .iter()
        .take(MAX_DIFF_SUMMARY_PATHS)
        .cloned()
        .collect::<Vec<_>>();

    if paths.is_empty() {
        return Ok(GitDiffStats {
            staged,
            changed_path_count,
            paths: summary_paths,
            paths_truncated,
            insertions: 0,
            deletions: 0,
            binary_path_count: 0,
            blocked_path_count,
        });
    }

    let mut command = base_git_command(workspace)?;
    command.arg("diff");
    if staged {
        command.arg("--cached");
    }
    command.args(["--numstat", "--no-ext-diff", "--no-textconv", "--"]);
    for path in &paths {
        command.arg(path);
    }
    let output = command
        .output()
        .map_err(|error| format!("Could not start Git diff summary: {error}"))?;
    if !output.status.success() {
        let detail = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(if detail.is_empty() {
            "Git could not produce the diff summary.".to_string()
        } else {
            format!("Git could not produce the diff summary: {detail}")
        });
    }

    let mut insertions = 0usize;
    let mut deletions = 0usize;
    let mut binary_path_count = 0usize;
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        let mut fields = line.splitn(3, '\t');
        let added = fields.next().unwrap_or("");
        let deleted = fields.next().unwrap_or("");
        let _path = fields.next();
        match (added.parse::<usize>(), deleted.parse::<usize>()) {
            (Ok(added), Ok(deleted)) => {
                insertions = insertions.saturating_add(added);
                deletions = deletions.saturating_add(deleted);
            }
            _ if added == "-" || deleted == "-" => {
                binary_path_count = binary_path_count.saturating_add(1);
            }
            _ => {}
        }
    }

    Ok(GitDiffStats {
        staged,
        changed_path_count,
        paths: summary_paths,
        paths_truncated,
        insertions,
        deletions,
        binary_path_count,
        blocked_path_count,
    })
}

pub(crate) fn diff(workspace: &Workspace, staged: bool) -> Result<GitDiff, String> {
    workspace_root(workspace)?;
    let (paths, _) = diff_paths(workspace, staged)?;
    if paths.is_empty() {
        return Ok(GitDiff {
            staged,
            content: String::new(),
            truncated: false,
        });
    }
    let mut command = base_git_command(workspace)?;
    command.arg("diff");
    if staged {
        command.arg("--cached");
    }
    command.args(["--no-ext-diff", "--no-textconv", "--unified=3", "--"]);
    for path in &paths {
        command.arg(path);
    }
    let output = command
        .output()
        .map_err(|error| format!("Could not start Git diff: {error}"))?;
    if !output.status.success() {
        let detail = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(if detail.is_empty() {
            "Git could not produce the diff.".to_string()
        } else {
            format!("Git could not produce the diff: {detail}")
        });
    }
    let (content, truncated) = limit_text(output.stdout);
    Ok(GitDiff {
        staged,
        content: secret_guard::redact_text(&content),
        truncated,
    })
}

fn parse_diff_check_issues(content: &str) -> Vec<GitDiffCheckIssue> {
    let mut issues = Vec::new();
    let mut pending_context: Option<usize> = None;

    for raw_line in content.lines() {
        if issues.len() >= MAX_DIFF_CHECK_ISSUES {
            break;
        }

        if let Some((location, message)) = raw_line.rsplit_once(": ") {
            if let Some((path, line_text)) = location.rsplit_once(':') {
                if let Ok(line) = line_text.parse::<usize>() {
                    issues.push(GitDiffCheckIssue {
                        path: path.to_string(),
                        line: Some(line),
                        message: secret_guard::redact_text(message),
                        context: None,
                    });
                    pending_context = Some(issues.len() - 1);
                    continue;
                }
            }
        }

        if let Some(index) = pending_context.take() {
            let context = raw_line.strip_prefix('+').unwrap_or(raw_line);
            if !context.is_empty() {
                issues[index].context = Some(secret_guard::redact_text(context));
            }
        }
    }

    issues
}

pub(crate) fn diff_check(workspace: &Workspace, staged: bool) -> Result<GitDiffCheck, String> {
    workspace_root(workspace)?;
    let (paths, _) = diff_paths(workspace, staged)?;
    if paths.is_empty() {
        return Ok(GitDiffCheck {
            staged,
            passed: true,
            issue_count: 0,
            issues: Vec::new(),
            truncated: false,
        });
    }

    let mut command = base_git_command(workspace)?;
    command.arg("diff");
    if staged {
        command.arg("--cached");
    }
    command.args(["--check", "--no-ext-diff", "--no-textconv", "--"]);
    for path in &paths {
        command.arg(path);
    }

    let output = command
        .output()
        .map_err(|error| format!("Could not start Git diff check: {error}"))?;
    let mut raw = output.stdout;
    if !output.stderr.is_empty() {
        if !raw.is_empty() && !raw.ends_with(b"\n") {
            raw.push(b'\n');
        }
        raw.extend_from_slice(&output.stderr);
    }
    let (content, truncated) = limit_text(raw);
    let issues = parse_diff_check_issues(&content);
    let issue_count = issues.len();

    if output.status.success() {
        return Ok(GitDiffCheck {
            staged,
            passed: true,
            issue_count,
            issues,
            truncated,
        });
    }

    if issue_count > 0 {
        return Ok(GitDiffCheck {
            staged,
            passed: false,
            issue_count,
            issues,
            truncated,
        });
    }

    let detail = secret_guard::redact_text(content.trim());
    Err(if detail.is_empty() {
        "Git diff check failed without reporting a whitespace/conflict-marker issue.".to_string()
    } else {
        format!("Git diff check could not complete: {detail}")
    })
}

pub(crate) fn recent_commits(
    workspace: &Workspace,
    limit: usize,
) -> Result<Vec<GitCommitSummary>, String> {
    workspace_root(workspace)?;
    let limit = limit.clamp(1, 50).to_string();
    let output = run_git(
        workspace,
        &[
            "log",
            "-n",
            &limit,
            "--pretty=format:%H%x1f%h%x1f%an%x1f%ct%x1f%s%x1e",
        ],
    )?;
    if !output.status.success() {
        if head_hash(workspace)?.is_none() {
            return Ok(Vec::new());
        }
        let detail = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(if detail.is_empty() {
            "Git could not read commit history.".to_string()
        } else {
            format!("Git could not read commit history: {detail}")
        });
    }

    let text = String::from_utf8_lossy(&output.stdout);
    let mut commits = Vec::new();
    for record in text.split('\x1e') {
        let record = record.trim_matches(|character| character == '\r' || character == '\n');
        if record.is_empty() {
            continue;
        }
        let fields = record.split('\x1f').collect::<Vec<_>>();
        if fields.len() < 5 {
            continue;
        }
        commits.push(GitCommitSummary {
            hash: fields[0].to_string(),
            short_hash: fields[1].to_string(),
            author: fields[2].to_string(),
            timestamp: fields[3].parse::<u64>().unwrap_or(0).saturating_mul(1000),
            subject: fields[4..].join(" "),
        });
    }
    Ok(commits)
}

pub(crate) fn staged_paths_for_task(workspace: &Workspace) -> Result<Vec<String>, String> {
    let output = run_git(
        workspace,
        &[
            "diff",
            "--cached",
            "--name-status",
            "-z",
            "--find-renames",
            "--find-copies",
            "--",
            ".",
        ],
    )?;
    if !output.status.success() {
        return Err("Git could not inspect staged paths for Task Integrity.".to_string());
    }

    let fields = output.stdout.split(|byte| *byte == 0).collect::<Vec<_>>();
    let mut paths = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    let mut blocked = 0usize;
    let mut index = 0usize;
    while index < fields.len() {
        if fields[index].is_empty() {
            index += 1;
            continue;
        }
        let status = String::from_utf8_lossy(fields[index]).into_owned();
        index += 1;
        if index >= fields.len() || fields[index].is_empty() {
            break;
        }
        let first_path = String::from_utf8_lossy(fields[index]).into_owned();
        index += 1;
        let is_rename_or_copy = status.starts_with('R') || status.starts_with('C');
        let second_path = if is_rename_or_copy && index < fields.len() && !fields[index].is_empty()
        {
            let value = String::from_utf8_lossy(fields[index]).into_owned();
            index += 1;
            Some(value)
        } else {
            None
        };

        let visible = path_is_visible(workspace, &first_path)
            && second_path
                .as_deref()
                .is_none_or(|path| path_is_visible(workspace, path));
        if !visible {
            blocked = blocked.saturating_add(1);
            continue;
        }

        if seen.insert(first_path.clone()) {
            paths.push(first_path);
        }
        if let Some(second_path) = second_path {
            if seen.insert(second_path.clone()) {
                paths.push(second_path);
            }
        }
    }

    if blocked > 0 {
        return Err("The staged set contains one or more RepoTunnel-protected paths.".to_string());
    }
    Ok(paths)
}

fn scan_staged_secrets(workspace: &Workspace) -> Result<(), String> {
    let (paths, blocked) = diff_paths(workspace, true)?;
    if blocked > 0 {
        return Err("The staged set contains one or more RepoTunnel-protected paths.".to_string());
    }
    for path in paths {
        let spec = format!(":{path}");
        let output = run_git(workspace, &["show", &spec])?;
        if output.status.success() {
            secret_guard::scan_bytes(&path, &output.stdout)?;
        }
    }
    Ok(())
}

fn staged_fingerprint(workspace: &Workspace) -> Result<(String, GitDiff), String> {
    let (paths, blocked) = diff_paths(workspace, true)?;
    if blocked > 0 {
        return Err("The staged set contains one or more RepoTunnel-protected paths. Unstage those protected files before requesting a commit.".to_string());
    }
    if paths.is_empty() {
        return Err("There are no staged changes to commit. Stage the files you want included, then request the commit again.".to_string());
    }
    scan_staged_secrets(workspace)?;
    let staged = diff(workspace, true)?;
    let output = run_git(
        workspace,
        &["diff", "--cached", "--raw", "-z", "--no-abbrev", "--", "."],
    )?;
    if !output.status.success() || output.stdout.is_empty() {
        return Err("Git could not fingerprint the staged changes.".to_string());
    }
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in &output.stdout {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    Ok((format!("{hash:016x}:{}", output.stdout.len()), staged))
}

fn has_unmerged_paths(workspace: &Workspace) -> Result<bool, String> {
    let output = run_git(
        workspace,
        &["diff", "--name-only", "--diff-filter=U", "-z", "--", "."],
    )?;
    Ok(!output.stdout.is_empty())
}

fn validate_stage_path(workspace: &Workspace, relative_path: &str) -> Result<(), String> {
    if relative_path.trim().is_empty() || relative_path == "." || relative_path.contains(" → ") {
        return Err(
            "Git staging requires an exact file path relative to the workspace root.".to_string(),
        );
    }
    let resolved = resolve_workspace_path(workspace, relative_path, AccessOperation::Read, false)?;
    if resolved.exists() {
        let metadata = fs::symlink_metadata(&resolved).map_err(|error| {
            format!("Could not inspect '{relative_path}' before staging: {error}")
        })?;
        if metadata.file_type().is_symlink() {
            return Err("RepoTunnel does not stage symlink entries.".to_string());
        }
        if metadata.is_dir() {
            return Err("Git staging requests must name files, not directories.".to_string());
        }
        secret_guard::scan_file(&resolved, relative_path)?;
    }

    let attribute = run_git(
        workspace,
        &["check-attr", "-z", "filter", "--", relative_path],
    )?;
    if !attribute.status.success() {
        return Err(format!(
            "Git could not inspect attributes for '{relative_path}'."
        ));
    }
    let fields = attribute
        .stdout
        .split(|byte| *byte == 0)
        .collect::<Vec<_>>();
    if fields.len() >= 3 {
        let value = String::from_utf8_lossy(fields[2]).trim().to_string();
        if value != "unspecified" && value != "unset" && !value.is_empty() {
            return Err(format!(
                "'{relative_path}' uses a Git clean filter. RepoTunnel refuses to stage filtered files because filters may execute external programs."
            ));
        }
    }
    Ok(())
}

fn stage_fingerprint(workspace: &Workspace, paths: &[String]) -> Result<String, String> {
    let mut sorted = paths.to_vec();
    sorted.sort();
    sorted.dedup();
    if sorted.is_empty() || sorted.len() > 100 {
        return Err("Git staging requires between 1 and 100 explicit file paths.".to_string());
    }

    let mut material = Vec::new();
    material.extend_from_slice(head_hash(workspace)?.unwrap_or_default().as_bytes());
    material.push(0);
    for path in &sorted {
        validate_stage_path(workspace, path)?;
        material.extend_from_slice(path.as_bytes());
        material.push(0);

        let index = run_git(workspace, &["ls-files", "-s", "--", path])?;
        material.extend_from_slice(&index.stdout);
        material.push(0);

        let resolved = resolve_workspace_path(workspace, path, AccessOperation::Read, false)?;
        if resolved.is_file() {
            let hash = run_git(workspace, &["hash-object", "--no-filters", "--", path])?;
            if !hash.status.success() {
                return Err(format!(
                    "Git could not fingerprint '{path}' before staging."
                ));
            }
            material.extend_from_slice(&hash.stdout);
        } else {
            material.extend_from_slice(b"<missing>");
        }
        material.push(0xff);
    }

    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in &material {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    Ok(format!("{hash:016x}:{}", material.len()))
}

fn has_git_action(command: &str, action: &str) -> bool {
    let words = shlex::split(command)
        .unwrap_or_else(|| command.split_whitespace().map(str::to_string).collect());

    for (position, word) in words.iter().enumerate() {
        let executable = word.rsplit(['/', '\\']).next().unwrap_or(word);
        if !executable.eq_ignore_ascii_case("git") && !executable.eq_ignore_ascii_case("git.exe") {
            continue;
        }

        let mut index = position + 1;
        while index < words.len() {
            let argument = words[index].as_str();
            if argument == "--" {
                break;
            }
            if matches!(
                argument,
                "-C" | "-c"
                    | "--git-dir"
                    | "--work-tree"
                    | "--namespace"
                    | "--exec-path"
                    | "--config-env"
                    | "--super-prefix"
            ) {
                index += 2;
                continue;
            }
            if argument.starts_with('-') {
                index += 1;
                continue;
            }
            if argument.eq_ignore_ascii_case(action) {
                return true;
            }
            break;
        }
    }
    false
}

fn command_contains_git_action(command: &str, action: &str) -> bool {
    has_git_action(command, action)
        || command
            .to_ascii_lowercase()
            .contains(&format!("git {action}"))
}

fn is_github_repo_create_push(command: &str) -> bool {
    let lower = command.to_ascii_lowercase();
    if lower.contains("gh repo create") && lower.contains("--push") {
        return true;
    }
    let words = shlex::split(command)
        .unwrap_or_else(|| command.split_whitespace().map(str::to_string).collect());
    words.windows(3).any(|window| {
        let executable = window[0].rsplit(['/', '\\']).next().unwrap_or(&window[0]);
        (executable.eq_ignore_ascii_case("gh") || executable.eq_ignore_ascii_case("gh.exe"))
            && window[1].eq_ignore_ascii_case("repo")
            && window[2].eq_ignore_ascii_case("create")
    }) && words.iter().any(|word| word == "--push")
}

pub(crate) fn validate_ai_terminal_git_command(
    workspace: &Workspace,
    command: &str,
    user_requested_push: bool,
) -> Result<(), String> {
    if command_contains_git_action(command, "add") || command_contains_git_action(command, "commit")
    {
        return Err("Use RepoTunnel's dedicated Git stage/commit tools instead of raw git add/git commit. This keeps AI Auto behavior auditable and ensures the secret guard runs before Git history changes.".to_string());
    }

    if command_contains_git_action(command, "push") || is_github_repo_create_push(command) {
        if !user_requested_push {
            return Err("Publishing local commits is blocked until the user explicitly asks for the current work to be pushed. AI Auto removes approval popups; it does not grant standing permission to publish changes to a remote repository.".to_string());
        }
        preflight_ai_push(workspace)?;
    }
    Ok(())
}

pub(crate) fn preflight_ai_push(workspace: &Workspace) -> Result<(), String> {
    workspace_root(workspace)?;
    let names = run_git(workspace, &["ls-tree", "-r", "--name-only", "-z", "HEAD"])?;
    if !names.status.success() {
        return Err("RepoTunnel could not inspect the committed project before push.".to_string());
    }
    let mut count = 0usize;
    for raw in names
        .stdout
        .split(|byte| *byte == 0)
        .filter(|value| !value.is_empty())
    {
        count = count.saturating_add(1);
        if count > 5_000 {
            return Err("RepoTunnel secret guard refused to preflight more than 5,000 tracked files for one push.".to_string());
        }
        let path = String::from_utf8_lossy(raw).into_owned();
        let spec = format!("HEAD:{path}");
        let blob = run_git(workspace, &["show", &spec])?;
        if blob.status.success() && blob.stdout.len() <= 2 * 1024 * 1024 {
            secret_guard::scan_bytes(&path, &blob.stdout)?;
        }
    }
    Ok(())
}

pub(crate) fn push(
    workspace: &Workspace,
    remote: Option<String>,
    branch: Option<String>,
    set_upstream: bool,
    force_with_lease: bool,
) -> Result<Value, String> {
    if workspace.access_mode != WorkspaceAccessMode::ReadWrite {
        return Err(
            "This project is read-only. Git push is disabled until read/write access is enabled."
                .to_string(),
        );
    }
    workspace_root(workspace)?;
    preflight_ai_push(workspace)?;

    let remote = remote
        .unwrap_or_else(|| "origin".to_string())
        .trim()
        .to_string();
    if remote.is_empty() || remote.starts_with('-') || remote.chars().any(char::is_whitespace) {
        return Err("Git remote name is invalid.".to_string());
    }
    let remotes = run_git(workspace, &["remote"])?;
    if !remotes.status.success() {
        return Err("RepoTunnel could not inspect Git remotes before push.".to_string());
    }
    let known_remote = String::from_utf8_lossy(&remotes.stdout)
        .lines()
        .any(|candidate| candidate.trim() == remote);
    if !known_remote {
        return Err(format!(
            "Git remote '{remote}' does not exist in this repository."
        ));
    }

    let branch = match branch {
        Some(value) => value.trim().to_string(),
        None => branch_name(workspace)?
            .0
            .ok_or_else(|| "Git push requires a named branch; HEAD is detached.".to_string())?,
    };
    if branch.is_empty() || branch.starts_with('-') {
        return Err("Git branch name is invalid.".to_string());
    }
    let branch_check = run_git(workspace, &["check-ref-format", "--branch", &branch])?;
    if !branch_check.status.success() {
        return Err(format!("Git branch name '{branch}' is invalid."));
    }

    let mut command = base_git_command(workspace)?;
    github::configure_cli_command(&mut command);
    command.arg("push");
    if set_upstream {
        command.arg("--set-upstream");
    }
    if force_with_lease {
        command.arg("--force-with-lease");
    }
    command.arg(&remote).arg(&branch);
    let output = command
        .output()
        .map_err(|error| format!("Could not start Git push: {error}"))?;
    if !output.status.success() {
        let detail = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(if detail.is_empty() {
            "Git push failed.".to_string()
        } else {
            format!("Git push failed: {detail}")
        });
    }

    Ok(json!({
        "pushed": true,
        "remote": remote,
        "branch": branch,
        "setUpstream": set_upstream,
        "forceWithLease": force_with_lease,
        "output": String::from_utf8_lossy(&output.stderr).trim(),
    }))
}

pub(crate) fn request_stage(
    app: &AppHandle,
    workspace: &Workspace,
    mut paths: Vec<String>,
    task_binding: Option<ChangeTaskBinding>,
) -> Result<GitActionRecord, String> {
    if workspace.access_mode != WorkspaceAccessMode::ReadWrite {
        return Err("This project is read-only. Git staging is disabled until read/write access is enabled.".to_string());
    }
    workspace_root(workspace)?;
    paths.sort();
    paths.dedup();
    let expected_fingerprint = stage_fingerprint(workspace, &paths)?;
    let id = new_action_id();
    let created_at = now_millis();
    let detail = paths.join("\n");
    let request = GitRequest::Stage {
        workspace_id: workspace.id.clone(),
        paths: paths.clone(),
        expected_fingerprint,
    };
    let record = GitActionRecord {
        id: id.clone(),
        workspace_id: workspace.id.clone(),
        workspace_name: workspace.name.clone(),
        kind: GitActionKind::Stage,
        summary: if paths.len() == 1 {
            format!("Stage {}", paths[0])
        } else {
            format!("Stage {} files", paths.len())
        },
        detail: Some(detail),
        task_binding,
        status: GitActionStatus::Pending,
        created_at,
        updated_at: created_at,
        commit_hash: None,
        error: None,
    };
    write_request(app, &id, &request)?;
    if let Err(error) = persist_record(app, &record) {
        remove_request(app, &id);
        return Err(error);
    }
    if workspace.change_policy == WorkspaceChangePolicy::Automatic {
        approve_action(app, &id)
    } else {
        Ok(record)
    }
}

pub(crate) fn request_commit(
    app: &AppHandle,
    workspace: &Workspace,
    message: String,
    task_binding: Option<ChangeTaskBinding>,
) -> Result<GitActionRecord, String> {
    if workspace.access_mode != WorkspaceAccessMode::ReadWrite {
        return Err("This project is read-only. Git commits are disabled until read/write access is enabled.".to_string());
    }
    workspace_root(workspace)?;
    if has_unmerged_paths(workspace)? {
        return Err("Resolve all Git conflicts before requesting a commit.".to_string());
    }
    let message = message.trim().to_string();
    if message.is_empty() {
        return Err("Commit message cannot be empty.".to_string());
    }
    if message.len() > MAX_COMMIT_MESSAGE_BYTES {
        return Err("Commit message is too large.".to_string());
    }
    let (fingerprint, staged) = staged_fingerprint(workspace)?;
    let id = new_action_id();
    let created_at = now_millis();
    let request = GitRequest::Commit {
        workspace_id: workspace.id.clone(),
        message: message.clone(),
        expected_head: head_hash(workspace)?,
        staged_fingerprint: fingerprint,
    };
    let record = GitActionRecord {
        id: id.clone(),
        workspace_id: workspace.id.clone(),
        workspace_name: workspace.name.clone(),
        kind: GitActionKind::Commit,
        summary: format!("Commit staged changes: {message}"),
        detail: Some(staged.content),
        task_binding,
        status: GitActionStatus::Pending,
        created_at,
        updated_at: created_at,
        commit_hash: None,
        error: None,
    };
    write_request(app, &id, &request)?;
    if let Err(error) = persist_record(app, &record) {
        remove_request(app, &id);
        return Err(error);
    }
    if workspace.change_policy == WorkspaceChangePolicy::Automatic {
        approve_action(app, &id)
    } else {
        Ok(record)
    }
}

fn approved_workspace(app: &AppHandle, id: &str) -> Result<Workspace, String> {
    load_workspaces(app)?
        .into_iter()
        .find(|workspace| workspace.id == id)
        .ok_or_else(|| "That project is no longer approved in RepoTunnel.".to_string())
}

#[cfg(test)]
fn revalidate_git_action_task_binding_with_loader<F>(
    record: &GitActionRecord,
    operation: TaskOperationClass,
    paths: &[String],
    loader: F,
) -> Result<(), String>
where
    F: FnOnce(
        &crate::task_integrity::model::TaskId,
    ) -> Result<crate::task_integrity::model::TaskContract, String>,
{
    let path_refs = paths.iter().map(String::as_str).collect::<Vec<_>>();
    task_integrity_gateway::revalidate_queued_task_binding_with_loader(
        record.task_binding.as_ref(),
        &record.workspace_id,
        operation,
        &path_refs,
        loader,
    )
}

fn revalidate_git_action_task_binding(
    app: &AppHandle,
    record: &GitActionRecord,
    operation: TaskOperationClass,
    paths: &[String],
) -> Result<(), String> {
    let path_refs = paths.iter().map(String::as_str).collect::<Vec<_>>();
    task_integrity_gateway::revalidate_queued_task_binding(
        app,
        record.task_binding.as_ref(),
        &record.workspace_id,
        operation,
        &path_refs,
    )
}

fn fail_action(
    app: &AppHandle,
    action_id: &str,
    mut record: GitActionRecord,
    message: String,
) -> Result<GitActionRecord, String> {
    record.status = GitActionStatus::Failed;
    record.updated_at = now_millis();
    record.error = Some(message.clone());
    persist_record(app, &record)?;
    remove_request(app, action_id);
    Err(message)
}

pub(crate) fn approve_action(app: &AppHandle, action_id: &str) -> Result<GitActionRecord, String> {
    let mut record = load_history(app)?
        .into_iter()
        .find(|record| record.id == action_id)
        .ok_or_else(|| "That Git request no longer exists.".to_string())?;
    if record.status != GitActionStatus::Pending {
        return Err("Only pending Git requests can be approved.".to_string());
    }
    let request = read_request(app, action_id)?;
    let workspace_id = match &request {
        GitRequest::Stage { workspace_id, .. } | GitRequest::Commit { workspace_id, .. } => {
            workspace_id
        }
    };
    let workspace = approved_workspace(app, workspace_id)?;
    if workspace.access_mode != WorkspaceAccessMode::ReadWrite {
        return fail_action(
            app,
            action_id,
            record,
            "This project is now read-only, so the Git request cannot be applied.".to_string(),
        );
    }
    workspace_root(&workspace)?;

    match request {
        GitRequest::Stage {
            paths,
            expected_fingerprint,
            ..
        } => {
            if record.kind != GitActionKind::Stage {
                return fail_action(
                    app,
                    action_id,
                    record,
                    "The saved Git staging request does not match its history record.".to_string(),
                );
            }
            if let Err(error) = revalidate_git_action_task_binding(
                app,
                &record,
                TaskOperationClass::GitStage,
                &paths,
            ) {
                return fail_action(app, action_id, record, error);
            }
            let current_fingerprint = stage_fingerprint(&workspace, &paths)?;
            if current_fingerprint != expected_fingerprint {
                return fail_action(
                    app,
                    action_id,
                    record,
                    "One or more files changed after this staging request was prepared. Request staging again so the current files can be reviewed.".to_string(),
                );
            }
            for path in &paths {
                validate_stage_path(&workspace, path)?;
            }
            let output = base_git_command(&workspace)?
                .arg("add")
                .arg("--all")
                .arg("--")
                .args(&paths)
                .output()
                .map_err(|error| {
                    format!("Could not start the approved Git staging action: {error}")
                })?;
            if !output.status.success() {
                let detail = String::from_utf8_lossy(&output.stderr).trim().to_string();
                return fail_action(
                    app,
                    action_id,
                    record,
                    if detail.is_empty() {
                        "Git staging failed.".to_string()
                    } else {
                        format!("Git staging failed: {detail}")
                    },
                );
            }
            record.status = GitActionStatus::Applied;
            record.updated_at = now_millis();
            record.error = None;
            persist_record(app, &record)?;
            remove_request(app, action_id);
            Ok(record)
        }
        GitRequest::Commit {
            message,
            expected_head,
            staged_fingerprint: expected_fingerprint,
            ..
        } => {
            if record.kind != GitActionKind::Commit {
                return fail_action(
                    app,
                    action_id,
                    record,
                    "The saved Git commit request does not match its history record.".to_string(),
                );
            }
            let current_staged_paths = staged_paths_for_task(&workspace)?;
            if let Err(error) = revalidate_git_action_task_binding(
                app,
                &record,
                TaskOperationClass::GitCommit,
                &current_staged_paths,
            ) {
                return fail_action(app, action_id, record, error);
            }
            let current_head = head_hash(&workspace)?;
            if current_head != expected_head {
                return fail_action(
                    app,
                    action_id,
                    record,
                    "HEAD changed after this commit was prepared. Request a fresh commit so the staged diff can be reviewed again.".to_string(),
                );
            }
            let (current_fingerprint, _) = staged_fingerprint(&workspace)?;
            if current_fingerprint != expected_fingerprint {
                return fail_action(
                    app,
                    action_id,
                    record,
                    "The staged changes changed after this commit was prepared. Request a fresh commit so the current staged diff can be reviewed.".to_string(),
                );
            }

            let output = base_git_command(&workspace)?
                .arg("-c")
                .arg("commit.gpgSign=false")
                .args(["commit", "--no-verify", "--no-gpg-sign", "-m", &message])
                .output()
                .map_err(|error| format!("Could not start the approved Git commit: {error}"))?;

            if !output.status.success() {
                let detail = String::from_utf8_lossy(&output.stderr).trim().to_string();
                return fail_action(
                    app,
                    action_id,
                    record,
                    if detail.is_empty() {
                        "Git commit failed. Check that this repository has a valid author identity and staged changes.".to_string()
                    } else {
                        format!("Git commit failed: {detail}")
                    },
                );
            }

            record.status = GitActionStatus::Applied;
            record.updated_at = now_millis();
            record.commit_hash = head_hash(&workspace)?;
            record.error = None;
            persist_record(app, &record)?;
            remove_request(app, action_id);
            Ok(record)
        }
    }
}

pub(crate) fn reject_action(app: &AppHandle, action_id: &str) -> Result<GitActionRecord, String> {
    let mut record = load_history(app)?
        .into_iter()
        .find(|record| record.id == action_id)
        .ok_or_else(|| "That Git request no longer exists.".to_string())?;
    if record.status != GitActionStatus::Pending {
        return Err("Only pending Git requests can be rejected.".to_string());
    }
    record.status = GitActionStatus::Rejected;
    record.updated_at = now_millis();
    record.error = None;
    persist_record(app, &record)?;
    remove_request(app, action_id);
    Ok(record)
}

pub(crate) fn clear_workspace_history(
    app: &AppHandle,
    workspace_id: &str,
) -> Result<usize, String> {
    let mut history = load_history(app)?;
    let removed = history
        .iter()
        .filter(|record| {
            record.workspace_id == workspace_id && record.status != GitActionStatus::Pending
        })
        .map(|record| record.id.clone())
        .collect::<Vec<_>>();
    history.retain(|record| {
        record.workspace_id != workspace_id || record.status == GitActionStatus::Pending
    });
    save_history(app, &history)?;
    for id in &removed {
        if let Ok(path) = request_path(app, id) {
            let _ = fs::remove_file(path);
        }
    }
    Ok(removed.len())
}

pub(crate) fn get_action(app: &AppHandle, action_id: &str) -> Result<GitActionRecord, String> {
    load_history(app)?
        .into_iter()
        .find(|record| record.id == action_id)
        .ok_or_else(|| "That Git action no longer exists.".to_string())
}

pub(crate) fn task_actions_for_integrity(
    app: &AppHandle,
    contract: &crate::task_integrity::model::TaskContract,
) -> Result<Vec<GitActionRecord>, String> {
    let mut task_actions = Vec::new();
    for record in load_history(app)? {
        if record.workspace_id != contract.workspace_id {
            continue;
        }
        let Some(binding) = record.task_binding.as_ref() else {
            continue;
        };
        if binding.task_id != contract.task_id.as_str() {
            continue;
        }
        if binding.principal_fingerprint != contract.principal.as_str() {
            return Err(format!(
                "Task Integrity Git receipt '{}' has a principal mismatch.",
                record.id
            ));
        }
        if binding.scope_revision > contract.scope_revision().get() {
            return Err(format!(
                "Task Integrity Git receipt '{}' references future scope revision {}.",
                record.id, binding.scope_revision
            ));
        }
        task_actions.push(record);
    }
    task_actions.sort_by_key(|record| record.created_at);
    Ok(task_actions)
}

pub(crate) fn list_actions(
    app: &AppHandle,
    workspace_id: Option<&str>,
    limit: usize,
) -> Result<Vec<GitActionRecord>, String> {
    let approved_ids = load_workspaces(app)?
        .into_iter()
        .map(|workspace| workspace.id)
        .collect::<std::collections::HashSet<_>>();
    let mut history = load_history(app)?
        .into_iter()
        .filter(|record| approved_ids.contains(&record.workspace_id))
        .filter(|record| workspace_id.is_none_or(|id| record.workspace_id == id))
        .collect::<Vec<_>>();
    history.sort_by(|left, right| {
        let left_pending = left.status == GitActionStatus::Pending;
        let right_pending = right.status == GitActionStatus::Pending;
        right_pending
            .cmp(&left_pending)
            .then_with(|| right.created_at.cmp(&left.created_at))
    });
    history.truncate(limit.clamp(1, 100));
    Ok(history)
}

pub(crate) fn request_restore_file(
    app: &AppHandle,
    workspace: &Workspace,
    actor: changes::ChangeActor,
    relative_path: String,
    edit_group_id: Option<&str>,
) -> Result<ChangeOutcome, String> {
    if workspace.access_mode != WorkspaceAccessMode::ReadWrite {
        return Err("This project is read-only. Git restore is disabled until read/write access is enabled.".to_string());
    }
    workspace_root(workspace)?;
    let resolved = resolve_workspace_path(workspace, &relative_path, AccessOperation::Write, true)?;
    if !resolved.is_file() {
        return Err("Git restore currently supports tracked text files only.".to_string());
    }

    let tracked = run_git(
        workspace,
        &["ls-files", "--error-unmatch", "--", &relative_path],
    )?;
    if !tracked.status.success() {
        return Err("That path is not tracked by Git.".to_string());
    }
    let object = format!("HEAD:{relative_path}");
    let output = run_git(workspace, &["show", &object])?;
    if !output.status.success() {
        let detail = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(if detail.is_empty() {
            "Git could not read the HEAD version of that file.".to_string()
        } else {
            format!("Git could not read the HEAD version of that file: {detail}")
        });
    }
    let content = String::from_utf8(output.stdout).map_err(|_| {
        "Git restore through RepoTunnel currently supports UTF-8 text files only.".to_string()
    })?;
    changes::write_file(app, workspace, actor, relative_path, content, edit_group_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn impact_status_includes_staged_unstaged_new_files_and_rename_origins() {
        let bytes = b" M src-tauri/src/access.rs\0M  src-tauri/src/git.rs\0?? src-tauri/src/new.rs\0R  src-tauri/src/new_name.rs\0src-tauri/src/old_name.rs\0";
        let paths = parse_impact_status(bytes, 16, |_| true).unwrap();
        assert_eq!(
            paths,
            vec![
                "src-tauri/src/access.rs",
                "src-tauri/src/git.rs",
                "src-tauri/src/new.rs",
                "src-tauri/src/new_name.rs",
                "src-tauri/src/old_name.rs",
            ]
        );
    }

    #[test]
    fn impact_status_refuses_incomplete_or_uninspectable_changes() {
        assert!(parse_impact_status(b"R  new.rs\0", 16, |_| true).is_err());
        assert!(parse_impact_status(b"UU conflict.rs\0", 16, |_| true).is_err());
        assert!(parse_impact_status(b"AA conflict.rs\0", 16, |_| true).is_err());
        assert!(parse_impact_status(b"DD conflict.rs\0", 16, |_| true).is_err());
        assert!(parse_impact_status(b"?? file.rs\0", 16, |_| false).is_err());
        assert!(parse_impact_status(b"?? one.rs\0?? two.rs\0", 1, |_| true).is_err());
        assert!(parse_impact_status(b"?? \xff\0", 16, |_| true).is_err());
    }

    #[test]
    fn commit_message_limit_is_reasonable() {
        const { assert!(MAX_COMMIT_MESSAGE_BYTES >= 1024) };
    }

    #[test]
    fn git_action_ids_are_distinct() {
        assert_ne!(new_action_id(), new_action_id());
    }

    #[test]
    fn git_action_task_binding_is_backward_compatible_and_round_trips() {
        let legacy = r#"{
            "id":"git-legacy",
            "workspaceId":"workspace-test",
            "workspaceName":"Test",
            "kind":"stage",
            "summary":"Stage one file",
            "detail":"src/main.rs",
            "status":"pending",
            "createdAt":1,
            "updatedAt":1,
            "commitHash":null,
            "error":null
        }"#;
        let legacy_record: GitActionRecord =
            serde_json::from_str(legacy).expect("legacy Git action record");
        assert!(legacy_record.task_binding.is_none());

        let mut bound_record = legacy_record;
        bound_record.task_binding = Some(crate::models::ChangeTaskBinding {
            task_id: "task-git-binding".to_string(),
            scope_revision: 3,
            principal_fingerprint: "principal-git-binding".to_string(),
        });
        let json = serde_json::to_string(&bound_record).expect("serialize bound Git action");
        let round_trip: GitActionRecord =
            serde_json::from_str(&json).expect("deserialize bound Git action");
        let binding = round_trip.task_binding.expect("task binding");
        assert_eq!(binding.task_id, "task-git-binding");
        assert_eq!(binding.scope_revision, 3);
        assert_eq!(binding.principal_fingerprint, "principal-git-binding");
    }

    #[test]
    fn queued_git_action_revalidation_uses_bound_task_revision_principal_and_paths() {
        use crate::task_integrity::model::{
            TaskAcceptanceCriterion, TaskChangeBudget, TaskContract, TaskId, TaskIntegrityStatus,
            TaskOperationClass, TaskPrincipal, TaskScopeRule, TaskVerificationContract,
            VerificationLevel,
        };
        use std::collections::BTreeSet;

        let principal = TaskPrincipal::from_opaque_id("principal-git-review").expect("principal");
        let stage = BTreeSet::from([TaskOperationClass::GitStage]);
        let mut contract = TaskContract::new(
            TaskId::new("task-git-review").expect("task id"),
            "workspace-test".to_string(),
            principal.clone(),
            "Queue one scoped Git stage action for local Review.".to_string(),
            vec![
                TaskAcceptanceCriterion::new("criterion", "Only the approved file is staged")
                    .expect("criterion"),
            ],
            stage.clone(),
            vec![TaskScopeRule::allow_exact("src/main.rs", stage.clone()).expect("scope rule")],
            TaskChangeBudget::default(),
            TaskVerificationContract::new(VerificationLevel::ChangeSpecific),
            1_700_000_000_000,
        )
        .expect("contract");
        contract
            .transition_to(TaskIntegrityStatus::Active, 1_700_000_000_100)
            .expect("activate task");

        let record = GitActionRecord {
            id: "git-review-test".to_string(),
            workspace_id: "workspace-test".to_string(),
            workspace_name: "Test".to_string(),
            kind: GitActionKind::Stage,
            summary: "Stage src/main.rs".to_string(),
            detail: Some("src/main.rs".to_string()),
            task_binding: Some(ChangeTaskBinding {
                task_id: contract.task_id.as_str().to_string(),
                scope_revision: contract.scope_revision.get(),
                principal_fingerprint: principal.as_str().to_string(),
            }),
            status: GitActionStatus::Pending,
            created_at: 1,
            updated_at: 1,
            commit_hash: None,
            error: None,
        };
        let paths = vec!["src/main.rs".to_string()];

        revalidate_git_action_task_binding_with_loader(
            &record,
            TaskOperationClass::GitStage,
            &paths,
            |_| Ok(contract.clone()),
        )
        .expect("unchanged task authority should remain valid");

        let mut changed_revision = contract.clone();
        changed_revision
            .advance_scope_revision()
            .expect("advance revision");
        assert!(revalidate_git_action_task_binding_with_loader(
            &record,
            TaskOperationClass::GitStage,
            &paths,
            |_| Ok(changed_revision),
        )
        .expect_err("changed revision must invalidate queued Git authority")
        .contains("scope revision"));

        let mut changed_principal = contract.clone();
        changed_principal.principal =
            TaskPrincipal::from_opaque_id("principal-git-review-other").expect("other principal");
        assert!(revalidate_git_action_task_binding_with_loader(
            &record,
            TaskOperationClass::GitStage,
            &paths,
            |_| Ok(changed_principal),
        )
        .expect_err("changed principal must invalidate queued Git authority")
        .contains("principal"));

        assert!(revalidate_git_action_task_binding_with_loader(
            &record,
            TaskOperationClass::GitStage,
            &["src/unrelated.rs".to_string()],
            |_| Ok(contract),
        )
        .expect_err("changed paths must invalidate queued Git authority")
        .contains("no longer authorizes"));
    }

    #[test]
    fn diff_check_parser_returns_file_line_message_and_context() {
        let issues = parse_diff_check_issues(
            "src/app.rs:12: trailing whitespace.\n+let value = 2;   \nsrc/lib.rs:9: leftover conflict marker\n+<<<<<<< ours\n",
        );
        assert_eq!(issues.len(), 2);
        assert_eq!(issues[0].path, "src/app.rs");
        assert_eq!(issues[0].line, Some(12));
        assert_eq!(issues[0].message, "trailing whitespace.");
        assert_eq!(issues[0].context.as_deref(), Some("let value = 2;   "));
        assert_eq!(issues[1].path, "src/lib.rs");
        assert_eq!(issues[1].line, Some(9));
        assert_eq!(issues[1].message, "leftover conflict marker");
        assert_eq!(issues[1].context.as_deref(), Some("<<<<<<< ours"));
    }

    #[test]
    fn task_staged_paths_include_both_sides_of_a_rename() {
        if git_binary().is_err() {
            return;
        }
        let nonce = now_millis();
        let root = std::env::temp_dir().join(format!(
            "repotunnel-git-task-rename-{}-{nonce}",
            std::process::id()
        ));
        fs::create_dir_all(root.join("src")).expect("create temp repository");
        let git = git_binary().expect("git binary");
        let run = |args: &[&str]| {
            let output = Command::new(&git)
                .current_dir(&root)
                .args(args)
                .output()
                .expect("run git");
            assert!(
                output.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&output.stderr)
            );
        };
        run(&["init", "-q"]);
        fs::write(root.join("src/old.rs"), "fn old() {}\n").expect("write baseline");
        run(&["add", "--", "src/old.rs"]);
        run(&[
            "-c",
            "user.name=RepoTunnel Test",
            "-c",
            "user.email=repotunnel@example.invalid",
            "commit",
            "-q",
            "-m",
            "baseline",
        ]);
        run(&["mv", "src/old.rs", "src/new.rs"]);

        let workspace = Workspace {
            id: "git-task-rename-test".to_string(),
            name: "git-task-rename-test".to_string(),
            path: root.to_string_lossy().into_owned(),
            added_at: 0,
            access_mode: WorkspaceAccessMode::ReadWrite,
            change_policy: WorkspaceChangePolicy::Automatic,
            command_policy: crate::models::CommandPolicy::Automatic,
        };
        let paths = staged_paths_for_task(&workspace).expect("task staged paths");
        assert_eq!(
            paths,
            vec!["src/old.rs".to_string(), "src/new.rs".to_string()]
        );

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn targeted_dirty_probe_checks_only_the_requested_path_and_includes_untracked_files() {
        if git_binary().is_err() {
            return;
        }
        let nonce = now_millis();
        let root = std::env::temp_dir().join(format!(
            "repotunnel-git-targeted-dirty-{}-{nonce}",
            std::process::id()
        ));
        fs::create_dir_all(&root).expect("create temp repository");
        let git = git_binary().expect("git binary");
        let init = Command::new(&git)
            .current_dir(&root)
            .args(["init", "-q"])
            .output()
            .expect("git init");
        assert!(init.status.success());

        let workspace = Workspace {
            id: "git-targeted-dirty-test".to_string(),
            name: "git-targeted-dirty-test".to_string(),
            path: root.to_string_lossy().into_owned(),
            added_at: 0,
            access_mode: WorkspaceAccessMode::ReadWrite,
            change_policy: WorkspaceChangePolicy::Automatic,
            command_policy: crate::models::CommandPolicy::Automatic,
        };
        assert!(run_git(
            &workspace,
            &["config", "user.email", "test@example.invalid"]
        )
        .expect("configure email")
        .status
        .success());
        assert!(
            run_git(&workspace, &["config", "user.name", "RepoTunnel Test"])
                .expect("configure name")
                .status
                .success()
        );
        fs::write(root.join("tracked.txt"), "tracked\n").expect("write tracked");
        fs::write(root.join("other.txt"), "other\n").expect("write other");
        assert!(run_git(&workspace, &["add", "tracked.txt", "other.txt"])
            .expect("git add")
            .status
            .success());
        assert!(run_git(&workspace, &["commit", "-q", "-m", "baseline"])
            .expect("git commit")
            .status
            .success());

        assert!(!path_has_worktree_changes(&workspace, "tracked.txt").expect("clean tracked"));
        fs::write(root.join("tracked.txt"), "changed\n").expect("modify tracked");
        assert!(path_has_worktree_changes(&workspace, "tracked.txt").expect("dirty tracked"));
        assert!(!path_has_worktree_changes(&workspace, "other.txt").expect("unrelated clean path"));
        fs::write(root.join("new.txt"), "untracked\n").expect("write untracked");
        assert!(path_has_worktree_changes(&workspace, "new.txt").expect("untracked path"));

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn native_diff_check_detects_whitespace_without_shell_git_access() {
        if git_binary().is_err() {
            return;
        }
        let nonce = now_millis();
        let root = std::env::temp_dir().join(format!(
            "repotunnel-git-diff-check-{}-{nonce}",
            std::process::id()
        ));
        fs::create_dir_all(&root).expect("create temp repository");
        let git = git_binary().expect("git binary");

        let run = |args: &[&str]| {
            let output = Command::new(&git)
                .current_dir(&root)
                .args(args)
                .output()
                .expect("run git");
            assert!(
                output.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&output.stderr)
            );
        };
        run(&["init", "-q"]);
        fs::write(root.join("sample.txt"), "clean\n").expect("write baseline");
        run(&["add", "--", "sample.txt"]);
        run(&[
            "-c",
            "user.name=RepoTunnel Test",
            "-c",
            "user.email=repotunnel@example.invalid",
            "commit",
            "-q",
            "-m",
            "baseline",
        ]);
        fs::write(root.join("sample.txt"), "bad whitespace   \n").expect("write dirty file");

        let workspace = Workspace {
            id: "git-diff-check-test".to_string(),
            name: "git-diff-check-test".to_string(),
            path: root.to_string_lossy().into_owned(),
            added_at: 0,
            access_mode: WorkspaceAccessMode::ReadWrite,
            change_policy: WorkspaceChangePolicy::Automatic,
            command_policy: crate::models::CommandPolicy::Automatic,
        };
        let check = diff_check(&workspace, false).expect("native diff check");
        assert!(!check.passed);
        assert_eq!(check.issue_count, 1);
        assert_eq!(check.issues[0].path, "sample.txt");
        assert_eq!(check.issues[0].line, Some(1));
        assert!(check.issues[0].message.contains("trailing whitespace"));

        let stats = diff_stats(&workspace, false).expect("native diff summary");
        assert_eq!(stats.changed_path_count, 1);
        assert_eq!(stats.paths, vec!["sample.txt".to_string()]);
        assert!(!stats.paths_truncated);
        assert_eq!(stats.insertions, 1);
        assert_eq!(stats.deletions, 1);
        assert_eq!(stats.binary_path_count, 0);
        assert_eq!(stats.blocked_path_count, 0);

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn native_git_push_publishes_current_branch_without_exposing_credentials() {
        if git_binary().is_err() {
            return;
        }
        let nonce = now_millis();
        let root = std::env::temp_dir().join(format!(
            "repotunnel-git-push-{}-{nonce}",
            std::process::id()
        ));
        let remote = std::env::temp_dir().join(format!(
            "repotunnel-git-push-remote-{}-{nonce}.git",
            std::process::id()
        ));
        fs::create_dir_all(&root).expect("create temp repository");
        let git = git_binary().expect("git binary");

        let run = |cwd: &Path, args: &[&str]| {
            let output = Command::new(&git)
                .current_dir(cwd)
                .args(args)
                .output()
                .expect("run git");
            assert!(
                output.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&output.stderr)
            );
        };
        run(&root, &["init", "-q", "-b", "main"]);
        fs::write(root.join("sample.txt"), "safe content\n").expect("write baseline");
        run(&root, &["add", "--", "sample.txt"]);
        run(
            &root,
            &[
                "-c",
                "user.name=RepoTunnel Test",
                "-c",
                "user.email=repotunnel@example.invalid",
                "commit",
                "-q",
                "-m",
                "baseline",
            ],
        );
        run(
            std::env::temp_dir().as_path(),
            &["init", "--bare", "-q", remote.to_string_lossy().as_ref()],
        );
        run(
            &root,
            &["remote", "add", "origin", remote.to_string_lossy().as_ref()],
        );

        let workspace = Workspace {
            id: "git-push-test".to_string(),
            name: "git-push-test".to_string(),
            path: root.to_string_lossy().into_owned(),
            added_at: 0,
            access_mode: WorkspaceAccessMode::ReadWrite,
            change_policy: WorkspaceChangePolicy::Automatic,
            command_policy: crate::models::CommandPolicy::Automatic,
        };
        let result = push(&workspace, None, None, true, false).expect("native push");
        assert_eq!(result.get("pushed").and_then(Value::as_bool), Some(true));

        let verify = Command::new(&git)
            .args([
                "--git-dir",
                remote.to_string_lossy().as_ref(),
                "rev-parse",
                "--verify",
                "refs/heads/main",
            ])
            .output()
            .expect("verify remote branch");
        assert!(
            verify.status.success(),
            "remote branch missing: {}",
            String::from_utf8_lossy(&verify.stderr)
        );

        let _ = fs::remove_dir_all(root);
        let _ = fs::remove_dir_all(remote);
    }
}
