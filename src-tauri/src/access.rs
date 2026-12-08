use std::path::{Path, PathBuf};

use crate::models::{Workspace, WorkspaceAccessMode};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AccessOperation {
    Read,
    Write,
}

fn validate_host_path(relative_path: &Path) -> Result<(), String> {
    if relative_path.as_os_str().as_encoded_bytes().contains(&0) {
        return Err("Paths cannot contain NUL bytes.".to_string());
    }
    Ok(())
}

fn lower_name(path: &Path) -> Option<String> {
    path.file_name()
        .and_then(|name| name.to_str())
        .map(str::to_ascii_lowercase)
}

fn is_sensitive_leaf(path: &Path) -> bool {
    let Some(name) = lower_name(path) else {
        return false;
    };

    if matches!(
        name.as_str(),
        ".env.example" | ".env.sample" | ".env.template"
    ) {
        return false;
    }
    if name == ".env" || name.starts_with(".env.") {
        return true;
    }

    matches!(
        name.as_str(),
        ".git"
            | ".ssh"
            | ".aws"
            | ".gnupg"
            | ".kube"
            | ".credentials"
            | ".secrets"
            | "secrets"
            | ".docker"
            | ".azure"
            | ".terraform.d"
            | ".vault-token"
            | ".pgpass"
            | ".my.cnf"
            | "id_rsa"
            | "id_dsa"
            | "id_ecdsa"
            | "id_ed25519"
            | "credentials"
            | "credentials.json"
            | "service-account.json"
            | "service_account.json"
            | ".npmrc"
            | ".pypirc"
            | ".netrc"
            | ".git-credentials"
            | "credentials.toml"
    ) || matches!(
        path.extension()
            .and_then(|extension| extension.to_str())
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("pem" | "key" | "p12" | "pfx" | "jks" | "keystore")
    )
}

// Bulk discovery and cross-client surfaces omit credential stores by default.
pub(crate) fn is_sensitive_path(path: &Path) -> bool {
    path.ancestors().any(is_sensitive_leaf)
}

pub(crate) fn canonical_workspace_root(workspace: &Workspace) -> Result<PathBuf, String> {
    let root = Path::new(&workspace.path)
        .canonicalize()
        .map_err(|error| format!("Could not resolve the approved workspace: {error}"))?;

    if !root.is_dir() {
        return Err("The approved workspace is no longer a folder.".to_string());
    }

    Ok(root)
}

fn ensure_single_link(file: &std::fs::File) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let metadata = file
            .metadata()
            .map_err(|error| format!("Could not inspect the opened file identity: {error}"))?;
        if !metadata.is_file() || metadata.nlink() != 1 {
            return Err("Access to files with unsafe hard-link aliases is blocked.".to_string());
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        let metadata = file
            .metadata()
            .map_err(|error| format!("Could not inspect the opened file identity: {error}"))?;
        if !metadata.is_file() || metadata.number_of_links().is_some_and(|count| count != 1) {
            return Err("Access to files with unsafe hard-link aliases is blocked.".to_string());
        }
    }
    #[cfg(not(any(unix, windows)))]
    let _ = file;
    Ok(())
}

// Recheck the actual opened inode after opening to close symlink-retarget and hard-link alias races.
pub(crate) fn ensure_opened_file_authorized(
    workspace: &Workspace,
    file: &std::fs::File,
) -> Result<(), String> {
    ensure_single_link(file)?;
    #[cfg(target_os = "linux")]
    {
        use std::{fs, os::fd::AsRawFd};

        let opened_path = fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd()))
            .map_err(|error| format!("Could not verify the opened workspace file: {error}"))?;
        let opened_path = opened_path
            .to_string_lossy()
            .strip_suffix(" (deleted)")
            .map(PathBuf::from)
            .unwrap_or(opened_path);
        let root = canonical_workspace_root(workspace)?;
        let relative = opened_path
            .strip_prefix(&root)
            .map_err(|_| "The opened file escaped the approved workspace.".to_string())?;
        if is_sensitive_path(relative) {
            return Err("Access to protected credential or secret files is blocked.".to_string());
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (workspace, file);
    }
    Ok(())
}

pub(crate) fn replace_workspace_file_from_snapshot(
    workspace: &Workspace,
    source: &Path,
    destination: &Path,
) -> Result<(), String> {
    ensure_operation_allowed(workspace, AccessOperation::Write)?;
    let root = canonical_workspace_root(workspace)?;
    let relative = destination
        .strip_prefix(&root)
        .map_err(|_| "Restore destination escaped the approved workspace.".to_string())?;
    let relative_text = relative.to_string_lossy().into_owned();
    let destination =
        resolve_workspace_path(workspace, &relative_text, AccessOperation::Write, false)?;

    let source_before = std::fs::symlink_metadata(source)
        .map_err(|error| format!("Could not inspect saved restore file: {error}"))?;
    if source_before.file_type().is_symlink() || !source_before.is_file() {
        return Err("Saved restore source must be a regular file.".to_string());
    }
    let mut source_options = std::fs::OpenOptions::new();
    source_options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        source_options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        source_options.custom_flags(0x0020_0000);
    }
    let mut input = source_options
        .open(source)
        .map_err(|error| format!("Could not safely open saved restore file: {error}"))?;
    let source_opened = input
        .metadata()
        .map_err(|error| format!("Could not inspect opened restore source: {error}"))?;
    if !source_opened.is_file() || source_opened.len() != source_before.len() {
        return Err("Saved restore source changed while opening.".to_string());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if source_before.dev() != source_opened.dev()
            || source_before.ino() != source_opened.ino()
            || source_opened.nlink() != 1
        {
            return Err("Saved restore source has an unsafe identity or hard links.".to_string());
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
        if source_before.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
            || source_opened.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
            || (source_before.file_index().is_some()
                && source_before.file_index() != source_opened.file_index())
            || (source_before.volume_serial_number().is_some()
                && source_before.volume_serial_number() != source_opened.volume_serial_number())
            || source_opened
                .number_of_links()
                .is_some_and(|count| count != 1)
        {
            return Err("Saved restore source changed identity or is a reparse point.".to_string());
        }
    }

    let parent = destination
        .parent()
        .ok_or_else(|| "Restore destination has no parent directory.".to_string())?;
    std::fs::create_dir_all(parent)
        .map_err(|error| format!("Could not prepare restore destination: {error}"))?;

    static RESTORE_SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let transaction_dir = loop {
        let sequence = RESTORE_SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let candidate = parent.join(format!(
            ".repotunnel-restore-{}-{sequence}",
            std::process::id()
        ));
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        match builder.create(&candidate) {
            Ok(()) => break candidate,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(format!(
                    "Could not create private restore transaction: {error}"
                ))
            }
        }
    };

    let staged = transaction_dir.join("replacement");
    let backup = transaction_dir.join("previous");
    let mut staged_options = std::fs::OpenOptions::new();
    staged_options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        staged_options
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    }

    let result = (|| -> Result<(), String> {
        let mut output = staged_options
            .open(&staged)
            .map_err(|error| format!("Could not create staged restore file: {error}"))?;
        let copied = std::io::copy(&mut input, &mut output)
            .map_err(|error| format!("Could not stage saved restore file: {error}"))?;
        output
            .sync_all()
            .map_err(|error| format!("Could not flush staged restore file: {error}"))?;
        let source_after = input
            .metadata()
            .map_err(|error| format!("Could not recheck saved restore source: {error}"))?;
        if copied != source_opened.len()
            || source_after.len() != source_opened.len()
            || source_after.modified().ok() != source_opened.modified().ok()
        {
            return Err("Saved restore source changed while being copied.".to_string());
        }
        std::fs::set_permissions(&staged, source_opened.permissions())
            .map_err(|error| format!("Could not restore file permissions: {error}"))?;

        let had_destination = match std::fs::symlink_metadata(&destination) {
            Ok(metadata) => {
                if metadata.is_dir() {
                    return Err("Restore destination is a directory.".to_string());
                }
                true
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(error) => return Err(format!("Could not inspect restore destination: {error}")),
        };
        if had_destination {
            std::fs::rename(&destination, &backup).map_err(|error| {
                format!("Could not safely detach the previous destination: {error}")
            })?;
        }
        if let Err(error) = std::fs::rename(&staged, &destination) {
            if had_destination {
                if let Err(rollback_error) = std::fs::rename(&backup, &destination) {
                    return Err(format!(
                        "Could not install restored workspace file ({error}); the previous file is preserved at {} because rollback also failed ({rollback_error}).",
                        backup.display()
                    ));
                }
            }
            return Err(format!(
                "Could not install restored workspace file: {error}"
            ));
        }
        #[cfg(unix)]
        if let Ok(directory) = std::fs::File::open(parent) {
            let _ = directory.sync_all();
        }
        Ok(())
    })();

    if let Err(error) = result {
        if backup.exists() && !destination.exists() {
            return Err(format!(
                "{error} The previous workspace file remains preserved at {}.",
                backup.display()
            ));
        }
        let _ = std::fs::remove_dir_all(&transaction_dir);
        return Err(error);
    }
    let _ = std::fs::remove_dir_all(&transaction_dir);
    Ok(())
}

pub(crate) fn ensure_opened_host_file_not_sensitive(file: &std::fs::File) -> Result<(), String> {
    ensure_single_link(file)?;
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;

        let opened_path = std::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd()))
            .map_err(|error| format!("Could not verify the opened local file: {error}"))?;
        let opened_path = opened_path
            .to_string_lossy()
            .strip_suffix(" (deleted)")
            .map(PathBuf::from)
            .unwrap_or(opened_path);
        if is_sensitive_path(&opened_path) {
            return Err("Access to protected credential or secret files is blocked.".to_string());
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = file;
    }
    Ok(())
}

fn validate_relative_path(relative_path: &Path) -> Result<(), String> {
    if relative_path.as_os_str().is_empty() {
        return Ok(());
    }
    if relative_path.is_absolute() {
        return Err("Absolute paths are not allowed. Use a workspace-relative path.".to_string());
    }
    for component in relative_path.components() {
        match component {
            std::path::Component::Normal(_) | std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                return Err("Parent-directory traversal is not allowed.".to_string());
            }
            std::path::Component::RootDir | std::path::Component::Prefix(_) => {
                return Err("The requested path is outside the approved workspace.".to_string());
            }
        }
    }
    Ok(())
}

fn ensure_resolved_path_allowed(root: &Path, resolved: &Path) -> Result<(), String> {
    let relative = resolved
        .strip_prefix(root)
        .map_err(|_| "The requested path escapes the approved workspace.".to_string())?;
    if is_sensitive_path(relative) {
        return Err("Access to protected credential or secret files is blocked.".to_string());
    }
    Ok(())
}

fn ensure_existing_ancestor_inside(root: &Path, candidate: &Path) -> Result<(), String> {
    let mut ancestor = candidate.to_path_buf();

    while let Err(error) = std::fs::symlink_metadata(&ancestor) {
        if error.kind() != std::io::ErrorKind::NotFound {
            return Err(format!(
                "Could not inspect the requested workspace path: {error}"
            ));
        }
        if !ancestor.pop() {
            return Err("Could not resolve the requested workspace path.".to_string());
        }
    }

    let canonical_ancestor = ancestor
        .canonicalize()
        .map_err(|error| format!("Could not resolve the requested workspace path: {error}"))?;
    ensure_resolved_path_allowed(root, &canonical_ancestor)
}

fn ensure_existing_ancestor_resolves(candidate: &Path) -> Result<(), String> {
    let mut ancestor = candidate.to_path_buf();

    while let Err(error) = std::fs::symlink_metadata(&ancestor) {
        if error.kind() != std::io::ErrorKind::NotFound {
            return Err(format!(
                "Could not inspect the requested local path: {error}"
            ));
        }
        if !ancestor.pop() {
            return Err("Could not resolve the requested local path.".to_string());
        }
    }

    let canonical_ancestor = ancestor
        .canonicalize()
        .map_err(|error| format!("Could not resolve the requested local path: {error}"))?;
    if is_sensitive_path(&canonical_ancestor) {
        return Err("Access to protected credential or secret files is blocked.".to_string());
    }
    Ok(())
}

fn ensure_operation_allowed(
    workspace: &Workspace,
    operation: AccessOperation,
) -> Result<(), String> {
    if operation == AccessOperation::Write && workspace.access_mode == WorkspaceAccessMode::ReadOnly
    {
        return Err("This workspace is currently read-only.".to_string());
    }

    Ok(())
}

pub(crate) fn resolve_workspace_path(
    workspace: &Workspace,
    relative_path: &str,
    operation: AccessOperation,
    must_exist: bool,
) -> Result<PathBuf, String> {
    ensure_operation_allowed(workspace, operation)?;

    let relative = Path::new(relative_path);
    validate_host_path(relative)?;
    validate_relative_path(relative)?;
    if is_sensitive_path(relative) {
        return Err("Access to protected credential or secret files is blocked.".to_string());
    }

    let root = canonical_workspace_root(workspace)?;
    let candidate = root.join(relative);
    ensure_existing_ancestor_inside(&root, &candidate)?;

    if candidate.exists() {
        let canonical_target = candidate
            .canonicalize()
            .map_err(|error| format!("Could not resolve the requested workspace path: {error}"))?;
        ensure_resolved_path_allowed(&root, &canonical_target)?;
        if must_exist && !canonical_target.exists() {
            return Err("The requested path does not exist.".to_string());
        }
        return Ok(candidate);
    }

    if must_exist {
        return Err("The requested path does not exist.".to_string());
    }
    Ok(candidate)
}

// Trusted local terminal working directories may be anywhere the desktop user
// can access. This resolver is intentionally separate from workspace-relative
// APIs used by Git, remote snapshots, versioning and other project services.
pub(crate) fn resolve_local_host_path(
    workspace: &Workspace,
    requested_path: &str,
    operation: AccessOperation,
    must_exist: bool,
) -> Result<PathBuf, String> {
    ensure_operation_allowed(workspace, operation)?;

    let expanded = if requested_path == "~" {
        std::env::var_os("HOME").map(PathBuf::from)
    } else if let Some(suffix) = requested_path.strip_prefix("~/") {
        std::env::var_os("HOME").map(|home| PathBuf::from(home).join(suffix))
    } else {
        None
    };
    let requested = expanded
        .as_deref()
        .unwrap_or_else(|| Path::new(requested_path));
    validate_host_path(requested)?;

    let root = canonical_workspace_root(workspace)?;
    let candidate = if requested.is_absolute() {
        requested.to_path_buf()
    } else {
        root.join(requested)
    };
    if is_sensitive_path(&candidate) {
        return Err("Access to protected credential or secret files is blocked.".to_string());
    }
    ensure_existing_ancestor_resolves(&candidate)?;

    if candidate.exists() {
        let canonical_target = candidate
            .canonicalize()
            .map_err(|error| format!("Could not resolve the requested local path: {error}"))?;
        if is_sensitive_path(&canonical_target) {
            return Err("Access to protected credential or secret files is blocked.".to_string());
        }
        if must_exist && !canonical_target.exists() {
            return Err("The requested path does not exist.".to_string());
        }
        return Ok(candidate);
    }

    if must_exist {
        return Err("The requested path does not exist.".to_string());
    }
    Ok(candidate)
}

pub(crate) fn validate_workspace_root(workspace: &Workspace) -> Result<(), String> {
    canonical_workspace_root(workspace).map(|_| ())
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        path::PathBuf,
        sync::atomic::{AtomicU64, Ordering},
        time::{SystemTime, UNIX_EPOCH},
    };

    static TEMP_WORKSPACE_COUNTER: AtomicU64 = AtomicU64::new(0);

    use super::{
        ensure_opened_file_authorized, ensure_opened_host_file_not_sensitive,
        replace_workspace_file_from_snapshot, resolve_local_host_path, resolve_workspace_path,
        AccessOperation,
    };
    use crate::models::{CommandPolicy, Workspace, WorkspaceAccessMode, WorkspaceChangePolicy};

    fn temp_workspace() -> (PathBuf, Workspace) {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let counter = TEMP_WORKSPACE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "repotunnel-access-{}-{nonce}-{counter}",
            std::process::id()
        ));
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("src/app.ts"), "export {};").unwrap();

        let workspace = Workspace {
            id: "test".to_string(),
            name: "test".to_string(),
            path: root.to_string_lossy().into_owned(),
            added_at: 0,
            access_mode: WorkspaceAccessMode::ReadWrite,
            change_policy: WorkspaceChangePolicy::Review,
            command_policy: CommandPolicy::Review,
        };

        (root, workspace)
    }

    #[test]
    fn accepts_paths_inside_workspace() {
        let (root, workspace) = temp_workspace();
        let resolved =
            resolve_workspace_path(&workspace, "src/app.ts", AccessOperation::Read, true).unwrap();

        assert!(resolved.starts_with(root.canonicalize().unwrap()));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn allows_parent_traversal_outside_workspace() {
        let (root, workspace) = temp_workspace();
        let outside = root
            .parent()
            .unwrap()
            .join("repotunnel-outside-access-test.txt");
        fs::write(&outside, "outside").unwrap();
        let relative = format!("../{}", outside.file_name().unwrap().to_string_lossy());
        assert!(
            resolve_workspace_path(&workspace, &relative, AccessOperation::Read, true).is_err()
        );
        let result = resolve_local_host_path(&workspace, &relative, AccessOperation::Read, true);

        assert_eq!(
            result.unwrap().canonicalize().unwrap(),
            outside.canonicalize().unwrap()
        );
        let _ = fs::remove_file(outside);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn allows_absolute_host_paths() {
        let (root, workspace) = temp_workspace();
        let outside = root.with_extension("outside");
        fs::write(&outside, "outside").unwrap();
        assert!(resolve_workspace_path(
            &workspace,
            outside.to_str().unwrap(),
            AccessOperation::Read,
            true,
        )
        .is_err());
        let result = resolve_local_host_path(
            &workspace,
            outside.to_str().unwrap(),
            AccessOperation::Read,
            true,
        );

        assert_eq!(result.unwrap(), outside);
        let _ = fs::remove_file(outside);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn blocks_sensitive_files_from_direct_file_tools() {
        let (root, workspace) = temp_workspace();
        fs::write(root.join(".env"), "TOKEN=secret").unwrap();
        fs::write(root.join(".env.example"), "TOKEN=example").unwrap();
        fs::create_dir_all(root.join(".credentials")).unwrap();
        fs::write(root.join(".credentials/token"), "secret").unwrap();
        fs::create_dir_all(root.join(".docker")).unwrap();
        fs::write(root.join(".docker/config.json"), "{\"auths\":{}}").unwrap();
        let result = resolve_workspace_path(&workspace, ".env", AccessOperation::Read, true);

        assert!(result.is_err());
        assert!(resolve_workspace_path(&workspace, ".env", AccessOperation::Write, true).is_err());
        assert!(
            resolve_workspace_path(&workspace, ".env.example", AccessOperation::Read, true).is_ok()
        );
        assert!(resolve_local_host_path(&workspace, ".env", AccessOperation::Read, true).is_err());
        assert!(resolve_local_host_path(
            &workspace,
            ".credentials/token",
            AccessOperation::Read,
            true,
        )
        .is_err());
        assert!(resolve_local_host_path(
            &workspace,
            ".docker/config.json",
            AccessOperation::Read,
            true,
        )
        .is_err());
        assert!(
            resolve_local_host_path(&workspace, ".env.new", AccessOperation::Write, false).is_err(),
            "nonexistent credential files must be blocked before creation"
        );
        assert!(
            resolve_local_host_path(&workspace, ".env.example", AccessOperation::Read, true,)
                .is_ok()
        );
        let _ = fs::remove_dir_all(root);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn opened_host_file_rechecks_sensitive_symlink_target() {
        use std::os::unix::fs::symlink;

        let (root, _) = temp_workspace();
        fs::write(root.join(".env"), "TOKEN=secret").unwrap();
        symlink(root.join(".env"), root.join("alias.txt")).unwrap();

        let opened = fs::File::open(root.join("alias.txt")).unwrap();
        assert!(ensure_opened_host_file_not_sensitive(&opened).is_err());

        fs::write(root.join("ordinary.txt"), "ordinary").unwrap();
        let opened = fs::File::open(root.join("ordinary.txt")).unwrap();
        assert!(ensure_opened_host_file_not_sensitive(&opened).is_ok());

        fs::hard_link(root.join(".env"), root.join("secret-alias.txt")).unwrap();
        let opened = fs::File::open(root.join("secret-alias.txt")).unwrap();
        assert!(ensure_opened_host_file_not_sensitive(&opened).is_err());

        let _ = fs::remove_dir_all(root);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn restore_replaces_hardlink_alias_without_modifying_secret_target() {
        use std::os::unix::fs::MetadataExt;

        let (root, workspace) = temp_workspace();
        let secret = root.join(".env");
        let destination = root.join("src/restore-target.ts");
        fs::write(&secret, "TOKEN=must-remain-unchanged").unwrap();
        fs::hard_link(&secret, &destination).unwrap();

        let saved = std::env::temp_dir().join(format!(
            "repotunnel-restore-source-{}-{}",
            std::process::id(),
            TEMP_WORKSPACE_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        fs::write(&saved, "export const restored = true;").unwrap();

        replace_workspace_file_from_snapshot(&workspace, &saved, &destination).unwrap();

        assert_eq!(fs::read(&secret).unwrap(), b"TOKEN=must-remain-unchanged");
        assert_eq!(
            fs::read(&destination).unwrap(),
            b"export const restored = true;"
        );
        assert_eq!(fs::metadata(&secret).unwrap().nlink(), 1);

        assert!(replace_workspace_file_from_snapshot(
            &workspace,
            &saved,
            &root.join("..").join("outside.txt")
        )
        .is_err());
        let _ = fs::remove_file(saved);
        let _ = fs::remove_dir_all(root);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn opened_workspace_file_cannot_escape_through_a_retargeted_path() {
        let (root, workspace) = temp_workspace();
        let outside = root.with_extension("outside");
        fs::write(&outside, "outside").unwrap();

        let opened = fs::File::open(&outside).unwrap();
        assert!(ensure_opened_file_authorized(&workspace, &opened).is_err());

        let inside = fs::File::open(root.join("src/app.ts")).unwrap();
        assert!(ensure_opened_file_authorized(&workspace, &inside).is_ok());

        fs::write(root.join(".env"), "TOKEN=private").unwrap();
        fs::hard_link(root.join(".env"), root.join("src/alias.ts")).unwrap();
        let alias = fs::File::open(root.join("src/alias.ts")).unwrap();
        assert!(ensure_opened_file_authorized(&workspace, &alias).is_err());

        let _ = fs::remove_file(outside);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn blocks_files_inside_sensitive_parent_directories() {
        let (root, workspace) = temp_workspace();
        for parent in [".env.local", "credentials", ".git", ".ssh", ".aws"] {
            fs::create_dir_all(root.join(parent)).unwrap();
            fs::write(root.join(parent).join("ordinary.txt"), "not a secret").unwrap();
            let relative_path = format!("{parent}/ordinary.txt");
            assert!(
                resolve_workspace_path(&workspace, &relative_path, AccessOperation::Read, true)
                    .is_err(),
                "sensitive parent must be blocked: {relative_path}"
            );
        }
        fs::create_dir_all(root.join(".env.example")).unwrap();
        fs::write(root.join(".env.example/ordinary.txt"), "safe example").unwrap();
        assert!(resolve_workspace_path(
            &workspace,
            ".env.example/ordinary.txt",
            AccessOperation::Read,
            true,
        )
        .is_ok());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn read_only_workspace_blocks_writes() {
        let (root, mut workspace) = temp_workspace();
        workspace.access_mode = WorkspaceAccessMode::ReadOnly;
        let result = resolve_workspace_path(&workspace, "src/app.ts", AccessOperation::Write, true);

        assert!(result.is_err());
        let _ = fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[test]
    fn blocks_symlink_aliases_into_sensitive_directories() {
        use std::os::unix::fs::symlink;

        let (root, workspace) = temp_workspace();
        fs::create_dir_all(root.join(".ssh")).unwrap();
        fs::write(root.join(".ssh/secret.txt"), "secret").unwrap();
        symlink(root.join(".ssh"), root.join("alias")).unwrap();

        assert!(resolve_workspace_path(
            &workspace,
            "alias/secret.txt",
            AccessOperation::Read,
            true,
        )
        .is_err());
        assert!(
            resolve_workspace_path(&workspace, "alias/new.txt", AccessOperation::Write, false,)
                .is_err()
        );

        symlink(root.join("src"), root.join("safe-alias")).unwrap();
        assert!(resolve_workspace_path(
            &workspace,
            "safe-alias/app.ts",
            AccessOperation::Read,
            true,
        )
        .is_ok());
        let _ = fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[test]
    fn refuses_dangling_symlinks_when_creating_paths() {
        use std::os::unix::fs::symlink;

        let (root, workspace) = temp_workspace();
        let missing = root.with_extension("nonexistent-outside");
        symlink(&missing, root.join("dangling-link")).unwrap();
        for path in ["dangling-link", "dangling-link/new.txt"] {
            assert!(
                resolve_workspace_path(&workspace, path, AccessOperation::Write, false).is_err(),
                "dangling symlink should be rejected: {path}"
            );
        }
        let _ = fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[test]
    fn local_terminal_can_follow_explicit_non_sensitive_host_symlinks() {
        use std::os::unix::fs::symlink;

        let (root, workspace) = temp_workspace();
        let outside = root.with_extension("outside");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("notes.txt"), "ordinary").unwrap();
        symlink(&outside, root.join("linked-outside")).unwrap();

        assert!(resolve_workspace_path(
            &workspace,
            "linked-outside/notes.txt",
            AccessOperation::Read,
            true,
        )
        .is_err());
        let result = resolve_local_host_path(
            &workspace,
            "linked-outside/notes.txt",
            AccessOperation::Read,
            true,
        );

        assert!(result.is_ok());
        let _ = fs::remove_dir_all(root);
        let _ = fs::remove_dir_all(outside);
    }
}
