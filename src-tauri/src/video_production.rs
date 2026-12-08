use std::{
    fs::{self, OpenOptions},
    io::{Read, Write},
    path::{Component, Path, PathBuf},
    process::{Child, Command},
    sync::{
        atomic::{AtomicU64, Ordering},
        Mutex, OnceLock,
    },
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

#[cfg(any(windows, target_os = "macos"))]
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use std::process::Stdio;
#[cfg(any(windows, target_os = "macos"))]
use std::sync::{atomic::AtomicBool, Arc};
#[cfg(any(windows, target_os = "macos"))]
use std::thread::JoinHandle;
use tauri::AppHandle;
#[cfg(any(windows, target_os = "macos"))]
use tauri::Manager;

use crate::{
    access::{resolve_workspace_path, AccessOperation},
    desktop_control,
    models::Workspace,
    video,
};

const VIDEO_PROJECTS_DIR: &str = "video-projects";
const MANIFEST_FILE: &str = "video-project.json";
const STANDALONE_MARKER_FILE: &str = ".repotunnel-video-project";
const SCHEMA_VERSION: u32 = 1;
static PROJECT_SEQUENCE: AtomicU64 = AtomicU64::new(1);
static RECORDING_SEQUENCE: AtomicU64 = AtomicU64::new(1);
static ACTIVE_RECORDING: OnceLock<Mutex<Option<ActiveRecording>>> = OnceLock::new();
// Serialize startup through active-recording publication so two requests
// cannot both launch an encoder before either sees the other's recording.
static RECORDING_START_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

const PROJECT_DIRECTORIES: &[&str] = &[
    "script",
    "storyboard",
    "storyboard/scenes",
    "recordings/raw",
    "recordings/selected",
    "animations/generated",
    "animations/source",
    "assets/images",
    "assets/video",
    "assets/audio",
    "narration",
    "subtitles",
    "timeline",
    "thumbnails",
    "renders/drafts",
    "renders/final",
    "qa",
    "licenses",
];

const STORY_DIRECTORIES: &[&str] = &[
    "story",
    "story/characters",
    "story/locations",
    "story/props",
    "story/shots",
    "story/animatic",
    "story/cache",
    "story/engines",
];

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct VideoProductionAsset {
    pub(crate) kind: String,
    pub(crate) relative_path: String,
    pub(crate) created_at: u64,
    #[serde(default)]
    pub(crate) label: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, rmcp::schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
pub(crate) struct VideoSceneSource {
    pub(crate) claim: String,
    pub(crate) source_url: String,
    #[serde(default)]
    pub(crate) verification_state: String,
    #[serde(default)]
    pub(crate) checked_at: Option<u64>,
}

#[derive(Clone, Debug, Deserialize, Serialize, rmcp::schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
pub(crate) struct VideoProductionSceneInput {
    pub(crate) id: String,
    pub(crate) order: u32,
    pub(crate) purpose: String,
    pub(crate) teaching_point: String,
    pub(crate) narration: String,
    #[serde(default = "default_scene_captions")]
    pub(crate) captions_enabled: bool,
    #[serde(default)]
    pub(crate) duration_seconds: Option<f64>,
    #[serde(default)]
    pub(crate) sources: Vec<VideoSceneSource>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct VideoProductionScene {
    pub(crate) id: String,
    pub(crate) order: u32,
    pub(crate) purpose: String,
    pub(crate) teaching_point: String,
    pub(crate) narration: String,
    pub(crate) captions_enabled: bool,
    pub(crate) duration_seconds: Option<f64>,
    #[serde(default)]
    pub(crate) sources: Vec<VideoSceneSource>,
    #[serde(default)]
    pub(crate) animation_source: Option<String>,
    #[serde(default)]
    pub(crate) rendered_clip: Option<String>,
    #[serde(default)]
    pub(crate) narration_audio: Option<String>,
    #[serde(default)]
    pub(crate) subtitle_path: Option<String>,
    #[serde(default = "default_scene_qa_status")]
    pub(crate) qa_status: String,
    pub(crate) updated_at: u64,
}

fn default_scene_captions() -> bool {
    true
}

fn default_scene_qa_status() -> String {
    "pending".to_string()
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct VideoProductionCheckpoint {
    pub(crate) stage: String,
    pub(crate) status: String,
    pub(crate) updated_at: u64,
    #[serde(default)]
    pub(crate) detail: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize, rmcp::schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
pub(crate) struct VideoProductionResourcePolicy {
    pub(crate) allow_local_model_downloads: bool,
    pub(crate) allow_automatic_package_install: bool,
    pub(crate) allow_cloud_services: bool,
    pub(crate) allow_paid_services: bool,
    pub(crate) max_temporary_disk_mb: u64,
}

impl Default for VideoProductionResourcePolicy {
    fn default() -> Self {
        Self {
            allow_local_model_downloads: false,
            allow_automatic_package_install: false,
            allow_cloud_services: true,
            allow_paid_services: false,
            max_temporary_disk_mb: 2048,
        }
    }
}

fn default_storage_mode() -> String {
    "legacy-workspace".to_string()
}

fn default_production_mode() -> String {
    "tutorial".to_string()
}

fn validate_production_mode(value: Option<&str>) -> Result<String, String> {
    match value
        .unwrap_or("tutorial")
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "tutorial" => Ok("tutorial".to_string()),
        "story" | "narrative" | "animation" => Ok("story".to_string()),
        _ => Err("Video production mode must be tutorial or story.".to_string()),
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct VideoProductionProject {
    pub(crate) schema_version: u32,
    pub(crate) id: String,
    pub(crate) workspace_id: String,
    pub(crate) name: String,
    pub(crate) slug: String,
    pub(crate) relative_path: String,
    #[serde(default = "default_storage_mode")]
    pub(crate) storage_mode: String,
    #[serde(default = "default_production_mode")]
    pub(crate) production_mode: String,
    pub(crate) status: String,
    #[serde(default)]
    pub(crate) pinned: bool,
    pub(crate) aspect_ratio: String,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) fps: u32,
    #[serde(default)]
    pub(crate) resource_policy: VideoProductionResourcePolicy,
    pub(crate) created_at: u64,
    pub(crate) updated_at: u64,
    #[serde(default)]
    pub(crate) script_path: Option<String>,
    #[serde(default)]
    pub(crate) storyboard_path: Option<String>,
    #[serde(default)]
    pub(crate) timeline_path: Option<String>,
    #[serde(default)]
    pub(crate) current_preview: Option<String>,
    #[serde(default)]
    pub(crate) latest_draft: Option<String>,
    #[serde(default)]
    pub(crate) final_export: Option<String>,
    #[serde(default)]
    pub(crate) current_subtitle: Option<String>,
    #[serde(default)]
    pub(crate) assets: Vec<VideoProductionAsset>,
    #[serde(default)]
    pub(crate) checkpoints: Vec<VideoProductionCheckpoint>,
    #[serde(default)]
    pub(crate) attention_required: bool,
    #[serde(default)]
    pub(crate) last_error: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct VideoProductionDocument {
    pub(crate) project_id: String,
    pub(crate) document: String,
    pub(crate) relative_path: String,
    pub(crate) content: String,
    pub(crate) updated_at: u64,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct VideoProjectFile {
    pub(crate) relative_path: String,
    pub(crate) name: String,
    pub(crate) kind: String,
    pub(crate) size_bytes: u64,
    pub(crate) modified_at: u64,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct VideoRecordingStatus {
    pub(crate) id: String,
    pub(crate) workspace_id: String,
    pub(crate) project_id: String,
    pub(crate) app_session_id: String,
    pub(crate) status: String,
    pub(crate) capture_target: String,
    pub(crate) relative_path: String,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) fps: u32,
    pub(crate) started_at: u64,
    pub(crate) stopped_at: Option<u64>,
    pub(crate) message: String,
}

struct ActiveRecording {
    workspace: Workspace,
    status: VideoRecordingStatus,
    child: Child,
    #[cfg(any(windows, target_os = "macos"))]
    native_stop: Option<Arc<AtomicBool>>,
    #[cfg(any(windows, target_os = "macos"))]
    native_worker: Option<JoinHandle<()>>,
    #[cfg(any(windows, target_os = "macos"))]
    native_error: Option<Arc<Mutex<Option<String>>>>,
}

fn recording_state() -> &'static Mutex<Option<ActiveRecording>> {
    ACTIVE_RECORDING.get_or_init(|| Mutex::new(None))
}

fn now_millis() -> Result<u64, String> {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| "System time is unavailable.".to_string())?
        .as_millis();
    Ok(u64::try_from(millis).unwrap_or(u64::MAX))
}

fn new_project_id() -> Result<String, String> {
    let timestamp = now_millis()?;
    let sequence = PROJECT_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    Ok(format!("video-{timestamp:x}-{sequence:x}"))
}

fn slugify(name: &str) -> String {
    let mut output = String::new();
    let mut pending_dash = false;
    for ch in name.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            if pending_dash && !output.is_empty() {
                output.push('-');
            }
            output.push(ch.to_ascii_lowercase());
            pending_dash = false;
        } else if ch.is_alphanumeric() {
            if pending_dash && !output.is_empty() {
                output.push('-');
            }
            for lower in ch.to_lowercase() {
                output.push(lower);
            }
            pending_dash = false;
        } else {
            pending_dash = true;
        }
        if output.chars().count() >= 64 {
            break;
        }
    }
    if output.is_empty() {
        "video-project".to_string()
    } else {
        output.trim_matches('-').to_string()
    }
}

fn validate_name(name: &str) -> Result<String, String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err("Video project name cannot be empty.".to_string());
    }
    if trimmed.chars().count() > 120 {
        return Err("Video project name must be 120 characters or fewer.".to_string());
    }
    if trimmed.chars().any(|ch| ch.is_control()) {
        return Err("Video project name contains unsupported control characters.".to_string());
    }
    Ok(trimmed.to_string())
}

fn validate_format(
    aspect_ratio: Option<&str>,
    width: Option<u32>,
    height: Option<u32>,
    fps: Option<u32>,
) -> Result<(String, u32, u32, u32), String> {
    let ratio = aspect_ratio.unwrap_or("16:9").trim();
    let default = match ratio {
        "16:9" => (1920, 1080),
        "9:16" => (1080, 1920),
        "1:1" => (1080, 1080),
        "4:5" => (1080, 1350),
        _ => {
            return Err("Video aspect ratio must be 16:9, 9:16, 1:1, or 4:5.".to_string());
        }
    };
    let width = width.unwrap_or(default.0);
    let height = height.unwrap_or(default.1);
    let fps = fps.unwrap_or(30);
    if !(320..=7680).contains(&width) || !(240..=4320).contains(&height) {
        return Err("Video dimensions are outside RepoTunnel's supported range.".to_string());
    }
    if !(12..=120).contains(&fps) {
        return Err("Video frame rate must be between 12 and 120 FPS.".to_string());
    }
    Ok((ratio.to_string(), width, height, fps))
}

fn projects_root(_workspace: &Workspace) -> Result<PathBuf, String> {
    #[cfg(test)]
    {
        Ok(PathBuf::from(&_workspace.path)
            .join(".repotunnel-video-test-home")
            .join("Projects"))
    }

    #[cfg(not(test))]
    {
        let home = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(PathBuf::from)
            .ok_or_else(|| {
                "RepoTunnel could not resolve your home directory for Video Project creation."
                    .to_string()
            })?;
        Ok(home.join("Projects"))
    }
}

fn check_workspace_access(workspace: &Workspace, operation: AccessOperation) -> Result<(), String> {
    let _ = resolve_workspace_path(workspace, "", operation, true)?;
    Ok(())
}

fn validate_project_child(
    root: &Path,
    relative: &str,
    must_exist: bool,
) -> Result<PathBuf, String> {
    let mut candidate = root.to_path_buf();
    let normalized = relative.trim().replace('\\', "/");
    if normalized.starts_with('/') {
        return Err("Video Project path must stay inside its project folder.".to_string());
    }
    for component in Path::new(&normalized).components() {
        match component {
            Component::Normal(part) => candidate.push(part),
            Component::CurDir => {}
            _ => {
                return Err("Video Project path must stay inside its project folder.".to_string());
            }
        }
        if candidate.exists() {
            let metadata = fs::symlink_metadata(&candidate)
                .map_err(|error| format!("Could not inspect Video Project path: {error}"))?;
            if metadata.file_type().is_symlink() {
                return Err("Video Project paths cannot traverse symbolic links.".to_string());
            }
        }
    }
    if must_exist && !candidate.exists() {
        return Err("Video Project path does not exist.".to_string());
    }
    Ok(candidate)
}

fn standalone_project_root(
    workspace: &Workspace,
    project: &VideoProductionProject,
) -> Result<PathBuf, String> {
    let root = projects_root(workspace)?;
    validate_project_child(&root, &project.slug, false)
}

fn standalone_identity_matches(root: &Path, project_id: &str) -> bool {
    let manifest = root.join(MANIFEST_FILE);
    let marker = root.join(STANDALONE_MARKER_FILE);
    let marker_matches =
        read_project_file_text(root, &marker, 128, "Video Project identity marker")
            .ok()
            .is_some_and(|(value, _)| value.trim() == project_id);
    marker_matches
        && load_manifest(&manifest)
            .map(|project| project.id == project_id)
            .unwrap_or(false)
}

pub(crate) fn project_root(
    workspace: &Workspace,
    project: &VideoProductionProject,
    operation: AccessOperation,
) -> Result<PathBuf, String> {
    check_workspace_access(workspace, operation)?;

    let standalone = standalone_project_root(workspace, project)?;
    if standalone_identity_matches(&standalone, &project.id) {
        let metadata = fs::symlink_metadata(&standalone)
            .map_err(|error| format!("Could not inspect Video Project folder: {error}"))?;
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return Err("Video Project path is not a regular directory.".to_string());
        }
        return Ok(standalone);
    }

    resolve_workspace_path(workspace, &project.relative_path, operation, true)
}

pub(crate) fn resolve_project_path(
    workspace: &Workspace,
    project: &VideoProductionProject,
    relative: &str,
    operation: AccessOperation,
    must_exist: bool,
) -> Result<PathBuf, String> {
    let normalized = relative.trim().replace('\\', "/");
    let prefix = format!("{}/", project.relative_path);
    let inside = if normalized == project.relative_path {
        ""
    } else {
        normalized
            .strip_prefix(&prefix)
            .ok_or_else(|| "Video Project path escaped its project root.".to_string())?
    };
    let root = project_root(workspace, project, operation)?;
    validate_project_child(&root, inside, must_exist)
}

fn manifest_path(project_root: &Path) -> PathBuf {
    project_root.join(MANIFEST_FILE)
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| "Could not resolve video project parent directory.".to_string())?;
    fs::create_dir_all(parent)
        .map_err(|error| format!("Could not create video project directory: {error}"))?;
    let temporary = parent.join(format!(
        ".video-project-write-{}-{}.tmp",
        std::process::id(),
        PROJECT_SEQUENCE.fetch_add(1, Ordering::Relaxed)
    ));
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&temporary)
        .map_err(|error| format!("Could not create temporary video project file: {error}"))?;
    file.write_all(bytes)
        .and_then(|_| file.sync_all())
        .map_err(|error| format!("Could not save video project data: {error}"))?;
    fs::rename(&temporary, path)
        .map_err(|error| format!("Could not finalize video project data: {error}"))
}

fn save_manifest(root: &Path, project: &VideoProductionProject) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(project)
        .map_err(|error| format!("Could not serialize video project: {error}"))?;
    write_atomic(&manifest_path(root), &bytes)
}

const MAX_PROJECT_METADATA_BYTES: u64 = 8 * 1024 * 1024;

pub(crate) fn read_project_file_text(
    root: &Path,
    path: &Path,
    max_bytes: u64,
    label: &str,
) -> Result<(String, fs::Metadata), String> {
    let root = root
        .canonicalize()
        .map_err(|error| format!("Could not inspect Video Project root: {error}"))?;
    let before = fs::symlink_metadata(path)
        .map_err(|error| format!("Could not inspect {label}: {error}"))?;
    if before.file_type().is_symlink() || !before.is_file() || before.len() > max_bytes {
        return Err(format!(
            "{label} is not a safe regular file or exceeds its size limit."
        ));
    }

    let expected_path = path
        .canonicalize()
        .map_err(|error| format!("Could not resolve {label}: {error}"))?;
    let expected_relative = expected_path
        .strip_prefix(&root)
        .map_err(|_| format!("{label} escaped the Video Project directory."))?;
    if crate::access::is_sensitive_path(expected_relative) {
        return Err(format!("{label} resolves to a protected path."));
    }
    let expected_metadata = fs::metadata(&expected_path)
        .map_err(|error| format!("Could not inspect resolved {label}: {error}"))?;

    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(0x0020_0000);
    }
    let mut file = options
        .open(path)
        .map_err(|error| format!("Could not safely open {label}: {error}"))?;
    let opened = file
        .metadata()
        .map_err(|error| format!("Could not inspect opened {label}: {error}"))?;
    if !opened.is_file() || opened.len() > max_bytes {
        return Err(format!(
            "{label} is not a safe regular file or exceeds its size limit."
        ));
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if before.dev() != opened.dev()
            || before.ino() != opened.ino()
            || expected_metadata.dev() != opened.dev()
            || expected_metadata.ino() != opened.ino()
            || opened.nlink() != 1
        {
            return Err(format!(
                "{label} changed identity or has unsafe hard links."
            ));
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
        if before.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
            || opened.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
            || (before.file_index().is_some() && before.file_index() != opened.file_index())
            || (before.volume_serial_number().is_some()
                && before.volume_serial_number() != opened.volume_serial_number())
            || (expected_metadata.file_index().is_some()
                && expected_metadata.file_index() != opened.file_index())
            || (expected_metadata.volume_serial_number().is_some()
                && expected_metadata.volume_serial_number() != opened.volume_serial_number())
            || opened.number_of_links().is_some_and(|count| count != 1)
        {
            return Err(format!("{label} changed identity or is a reparse point."));
        }
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        let opened_path = fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd()))
            .map_err(|error| format!("Could not verify opened {label}: {error}"))?;
        let opened_path = opened_path
            .to_string_lossy()
            .strip_suffix(" (deleted)")
            .map(PathBuf::from)
            .unwrap_or(opened_path);
        let relative = opened_path
            .strip_prefix(&root)
            .map_err(|_| format!("Opened {label} escaped the Video Project directory."))?;
        if crate::access::is_sensitive_path(relative) {
            return Err(format!("Opened {label} resolves to a protected path."));
        }
    }

    let mut contents = String::new();
    (&mut file)
        .take(max_bytes.saturating_add(1))
        .read_to_string(&mut contents)
        .map_err(|error| format!("Could not read {label}: {error}"))?;
    let after = file
        .metadata()
        .map_err(|error| format!("Could not recheck opened {label}: {error}"))?;
    if contents.len() as u64 != opened.len()
        || after.len() != opened.len()
        || after.modified().ok() != opened.modified().ok()
        || contents.len() as u64 > max_bytes
    {
        return Err(format!("{label} changed while it was being read."));
    }
    Ok((contents, after))
}

fn load_manifest(path: &Path) -> Result<VideoProductionProject, String> {
    let root = path
        .parent()
        .ok_or_else(|| "Could not resolve Video Project manifest directory.".to_string())?;
    let (contents, _) = read_project_file_text(
        root,
        path,
        MAX_PROJECT_METADATA_BYTES,
        "Video Project manifest",
    )?;
    let project: VideoProductionProject = serde_json::from_str(&contents)
        .map_err(|error| format!("Video project manifest is invalid: {error}"))?;
    if project.schema_version != SCHEMA_VERSION {
        return Err(format!(
            "Unsupported video project schema version {}.",
            project.schema_version
        ));
    }
    Ok(project)
}

fn next_available_slug(root: &Path, preferred: &str) -> String {
    if !root.join(preferred).exists() {
        return preferred.to_string();
    }
    for suffix in 2..=9999 {
        let candidate = format!("{preferred}-{suffix}");
        if !root.join(&candidate).exists() {
            return candidate;
        }
    }
    format!(
        "{preferred}-{:x}",
        PROJECT_SEQUENCE.fetch_add(1, Ordering::Relaxed)
    )
}

pub(crate) fn create_project(
    workspace: &Workspace,
    name: &str,
    aspect_ratio: Option<&str>,
    width: Option<u32>,
    height: Option<u32>,
    fps: Option<u32>,
) -> Result<VideoProductionProject, String> {
    create_project_with_mode(workspace, name, None, aspect_ratio, width, height, fps)
}

pub(crate) fn create_project_with_mode(
    workspace: &Workspace,
    name: &str,
    production_mode: Option<&str>,
    aspect_ratio: Option<&str>,
    width: Option<u32>,
    height: Option<u32>,
    fps: Option<u32>,
) -> Result<VideoProductionProject, String> {
    let name = validate_name(name)?;
    let production_mode = validate_production_mode(production_mode)?;
    let (aspect_ratio, width, height, fps) = validate_format(aspect_ratio, width, height, fps)?;
    check_workspace_access(workspace, AccessOperation::Write)?;
    let root = projects_root(workspace)?;
    fs::create_dir_all(&root)
        .map_err(|error| format!("Could not create ~/Projects for Video Projects: {error}"))?;

    let slug = next_available_slug(&root, &slugify(&name));
    let relative_path = format!("{VIDEO_PROJECTS_DIR}/{slug}");
    let project_root = root.join(&slug);
    fs::create_dir(&project_root)
        .map_err(|error| format!("Could not create standalone Video Project: {error}"))?;

    let result = (|| {
        for directory in PROJECT_DIRECTORIES {
            fs::create_dir_all(project_root.join(directory))
                .map_err(|error| format!("Could not initialize video project folders: {error}"))?;
        }
        if production_mode == "story" {
            for directory in STORY_DIRECTORIES {
                fs::create_dir_all(project_root.join(directory)).map_err(|error| {
                    format!("Could not initialize story-animation project folders: {error}")
                })?;
            }
        }

        write_atomic(&project_root.join("script/script.md"), b"")?;
        write_atomic(
            &project_root.join("storyboard/storyboard.json"),
            br#"{
  "version": 1,
  "scenes": []
}
"#,
        )?;
        write_atomic(
            &project_root.join("timeline/timeline.json"),
            br#"{
  "version": 1,
  "tracks": []
}
"#,
        )?;

        let now = now_millis()?;
        let project = VideoProductionProject {
            schema_version: SCHEMA_VERSION,
            id: new_project_id()?,
            workspace_id: workspace.id.clone(),
            name,
            slug,
            relative_path: relative_path.clone(),
            storage_mode: "standalone".to_string(),
            production_mode: production_mode.clone(),
            status: "planning".to_string(),
            pinned: false,
            aspect_ratio,
            width,
            height,
            fps,
            resource_policy: VideoProductionResourcePolicy::default(),
            created_at: now,
            updated_at: now,
            script_path: Some(format!("{relative_path}/script/script.md")),
            storyboard_path: Some(format!("{relative_path}/storyboard/storyboard.json")),
            timeline_path: Some(format!("{relative_path}/timeline/timeline.json")),
            current_preview: None,
            latest_draft: None,
            final_export: None,
            current_subtitle: None,
            assets: Vec::new(),
            checkpoints: vec![VideoProductionCheckpoint {
                stage: "project".to_string(),
                status: "completed".to_string(),
                updated_at: now,
                detail: Some("Video Project initialized.".to_string()),
            }],
            attention_required: false,
            last_error: None,
        };
        save_manifest(&project_root, &project)?;
        write_atomic(
            &project_root.join(STANDALONE_MARKER_FILE),
            project.id.as_bytes(),
        )?;
        Ok(project)
    })();

    if result.is_err() {
        let _ = fs::remove_dir_all(&project_root);
    }
    result
}

fn collect_projects_from_root(
    root: &Path,
    workspace: &Workspace,
    standalone: bool,
    projects: &mut Vec<VideoProductionProject>,
) -> Result<(), String> {
    if !root.exists() {
        return Ok(());
    }
    if !root.is_dir() {
        return Err("Video Projects root exists but is not a directory.".to_string());
    }

    for entry in fs::read_dir(root)
        .map_err(|error| format!("Could not list Video Projects: {error}"))?
        .filter_map(Result::ok)
    {
        let path = entry.path();
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            continue;
        };
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            continue;
        }
        let manifest = path.join(MANIFEST_FILE);
        let Ok(manifest_metadata) = fs::symlink_metadata(&manifest) else {
            continue;
        };
        if manifest_metadata.file_type().is_symlink() || !manifest_metadata.is_file() {
            continue;
        }

        let mut project = match load_manifest(&manifest) {
            Ok(project) => project,
            Err(_) if standalone => continue,
            Err(error) => return Err(error),
        };
        project.storage_mode = if standalone {
            "standalone".to_string()
        } else {
            "legacy-workspace".to_string()
        };
        if project.workspace_id != workspace.id {
            continue;
        }
        if standalone {
            let folder_name = path.file_name().and_then(|value| value.to_str());
            let expected_relative = format!("{VIDEO_PROJECTS_DIR}/{}", project.slug);
            if folder_name != Some(project.slug.as_str())
                || project.relative_path != expected_relative
                || !standalone_identity_matches(&path, &project.id)
            {
                continue;
            }
        }
        if !projects.iter().any(|existing| existing.id == project.id) {
            projects.push(project);
        }
    }
    Ok(())
}

pub(crate) fn list_projects(workspace: &Workspace) -> Result<Vec<VideoProductionProject>, String> {
    check_workspace_access(workspace, AccessOperation::Read)?;

    let mut projects = Vec::new();
    let standalone_root = projects_root(workspace)?;
    collect_projects_from_root(&standalone_root, workspace, true, &mut projects)?;

    let legacy_root =
        resolve_workspace_path(workspace, VIDEO_PROJECTS_DIR, AccessOperation::Read, false)?;
    collect_projects_from_root(&legacy_root, workspace, false, &mut projects)?;

    projects.sort_by(|left, right| {
        right
            .pinned
            .cmp(&left.pinned)
            .then_with(|| right.updated_at.cmp(&left.updated_at))
    });
    Ok(projects)
}

pub(crate) fn get_project(
    workspace: &Workspace,
    project_id: &str,
) -> Result<VideoProductionProject, String> {
    list_projects(workspace)?
        .into_iter()
        .find(|project| project.id == project_id)
        .ok_or_else(|| "Video Project was not found in this approved workspace.".to_string())
}

pub(crate) fn set_project_pinned(
    workspace: &Workspace,
    project_id: &str,
    pinned: bool,
) -> Result<VideoProductionProject, String> {
    let mut project = get_project(workspace, project_id)?;
    let root = project_root(workspace, &project, AccessOperation::Write)?;
    project.pinned = pinned;
    project.updated_at = now_millis()?;
    save_manifest(&root, &project)?;
    Ok(project)
}

pub(crate) fn set_resource_policy(
    workspace: &Workspace,
    project_id: &str,
    policy: VideoProductionResourcePolicy,
) -> Result<VideoProductionProject, String> {
    if !(256..=32_768).contains(&policy.max_temporary_disk_mb) {
        return Err(
            "Video Project temporary-disk limit must be between 256 MB and 32768 MB.".to_string(),
        );
    }
    let mut project = get_project(workspace, project_id)?;
    let root = project_root(workspace, &project, AccessOperation::Write)?;
    project.resource_policy = policy;
    project.updated_at = now_millis()?;
    save_manifest(&root, &project)?;
    Ok(project)
}

fn validate_scene_id(id: &str) -> Result<String, String> {
    let id = id.trim();
    if id.is_empty() || id.len() > 80 || id == "." || id == ".." {
        return Err("Video scene ID must be 1..80 characters.".to_string());
    }
    if !id
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'))
    {
        return Err(
            "Video scene ID may contain only letters, digits, hyphen, underscore, and dot."
                .to_string(),
        );
    }
    Ok(id.to_string())
}

fn validate_scene_input(input: &VideoProductionSceneInput) -> Result<(), String> {
    validate_scene_id(&input.id)?;
    if input.purpose.trim().len() > 1000
        || input.teaching_point.trim().len() > 2000
        || input.narration.len() > 120_000
    {
        return Err("Video scene text exceeds RepoTunnel's bounded scene limits.".to_string());
    }
    if let Some(duration) = input.duration_seconds {
        if !duration.is_finite() || !(0.25..=3600.0).contains(&duration) {
            return Err("Video scene duration must be between 0.25 and 3600 seconds.".to_string());
        }
    }
    if input.sources.len() > 128 {
        return Err("Video scene source ledger is limited to 128 entries.".to_string());
    }
    for source in &input.sources {
        if source.claim.len() > 4000 || source.source_url.len() > 4096 {
            return Err("Video scene source metadata exceeds safe limits.".to_string());
        }
    }
    Ok(())
}

fn scene_directory(
    workspace: &Workspace,
    project: &VideoProductionProject,
    operation: AccessOperation,
) -> Result<PathBuf, String> {
    let relative = format!("{}/storyboard/scenes", project.relative_path);
    resolve_project_path(workspace, project, &relative, operation, false)
}

fn scene_file(
    workspace: &Workspace,
    project: &VideoProductionProject,
    scene_id: &str,
    operation: AccessOperation,
    must_exist: bool,
) -> Result<PathBuf, String> {
    let id = validate_scene_id(scene_id)?;
    let relative = format!("{}/storyboard/scenes/{id}.json", project.relative_path);
    resolve_project_path(workspace, project, &relative, operation, must_exist)
}

fn load_scene_file(root: &Path, path: &Path) -> Result<VideoProductionScene, String> {
    let (content, _) = read_project_file_text(root, path, 4 * 1024 * 1024, "Video Project scene")?;
    serde_json::from_str(&content)
        .map_err(|error| format!("Video Project scene JSON is invalid: {error}"))
}

#[allow(clippy::unnecessary_map_or)]
pub(crate) fn upsert_scene(
    workspace: &Workspace,
    project_id: &str,
    input: VideoProductionSceneInput,
) -> Result<VideoProductionScene, String> {
    validate_scene_input(&input)?;
    let project = get_project(workspace, project_id)?;
    let directory = scene_directory(workspace, &project, AccessOperation::Write)?;
    fs::create_dir_all(&directory)
        .map_err(|error| format!("Could not prepare Video Project scenes: {error}"))?;
    let path = scene_file(
        workspace,
        &project,
        &input.id,
        AccessOperation::Write,
        false,
    )?;
    let read_root = project_root(workspace, &project, AccessOperation::Read)?;
    let existing = if path.exists() {
        Some(load_scene_file(&read_root, &path)?)
    } else {
        None
    };
    let visual_changed = existing.as_ref().map_or(true, |value| {
        value.order != input.order
            || value.purpose != input.purpose
            || value.teaching_point != input.teaching_point
            || value.duration_seconds != input.duration_seconds
            || value.sources != input.sources
    });
    let narration_changed = existing.as_ref().map_or(true, |value| {
        value.narration != input.narration || value.captions_enabled != input.captions_enabled
    });
    let now = now_millis()?;
    let scene = VideoProductionScene {
        id: input.id,
        order: input.order,
        purpose: input.purpose,
        teaching_point: input.teaching_point,
        narration: input.narration,
        captions_enabled: input.captions_enabled,
        duration_seconds: input.duration_seconds,
        sources: input.sources,
        animation_source: (!visual_changed)
            .then(|| {
                existing
                    .as_ref()
                    .and_then(|value| value.animation_source.clone())
            })
            .flatten(),
        rendered_clip: (!visual_changed)
            .then(|| {
                existing
                    .as_ref()
                    .and_then(|value| value.rendered_clip.clone())
            })
            .flatten(),
        narration_audio: (!narration_changed)
            .then(|| {
                existing
                    .as_ref()
                    .and_then(|value| value.narration_audio.clone())
            })
            .flatten(),
        subtitle_path: (!narration_changed)
            .then(|| {
                existing
                    .as_ref()
                    .and_then(|value| value.subtitle_path.clone())
            })
            .flatten(),
        qa_status: if visual_changed || narration_changed {
            default_scene_qa_status()
        } else {
            existing
                .as_ref()
                .map(|value| value.qa_status.clone())
                .unwrap_or_else(default_scene_qa_status)
        },
        updated_at: now,
    };
    let bytes = serde_json::to_vec_pretty(&scene)
        .map_err(|error| format!("Could not serialize Video Project scene: {error}"))?;
    write_atomic(&path, &bytes)?;

    let root = project_root(workspace, &project, AccessOperation::Write)?;
    let mut refreshed = project;
    if visual_changed || narration_changed {
        invalidate_tutorial_review_state(
            &mut refreshed,
            &["preview", "design_qa", "frame_review", "ffprobe_verify"],
            narration_changed,
        );
    }
    refreshed.updated_at = now;
    save_manifest(&root, &refreshed)?;
    Ok(scene)
}

pub(crate) fn get_scene(
    workspace: &Workspace,
    project_id: &str,
    scene_id: &str,
) -> Result<VideoProductionScene, String> {
    let project = get_project(workspace, project_id)?;
    let root = project_root(workspace, &project, AccessOperation::Read)?;
    let path = scene_file(workspace, &project, scene_id, AccessOperation::Read, true)?;
    load_scene_file(&root, &path)
}

pub(crate) fn list_scenes(
    workspace: &Workspace,
    project_id: &str,
) -> Result<Vec<VideoProductionScene>, String> {
    let project = get_project(workspace, project_id)?;
    let root = project_root(workspace, &project, AccessOperation::Read)?;
    let directory = scene_directory(workspace, &project, AccessOperation::Read)?;
    if !directory.exists() {
        return Ok(Vec::new());
    }
    let metadata = fs::symlink_metadata(&directory)
        .map_err(|error| format!("Could not inspect Video Project scenes: {error}"))?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err("Video Project scene storage is not a regular directory.".to_string());
    }
    let mut scenes = Vec::new();
    for entry in fs::read_dir(&directory)
        .map_err(|error| format!("Could not list Video Project scenes: {error}"))?
        .filter_map(Result::ok)
    {
        let path = entry.path();
        if path.extension().and_then(|value| value.to_str()) != Some("json") {
            continue;
        }
        if let Ok(scene) = load_scene_file(&root, &path) {
            scenes.push(scene);
        }
    }
    scenes.sort_by(|left, right| {
        left.order
            .cmp(&right.order)
            .then_with(|| left.id.cmp(&right.id))
    });
    Ok(scenes)
}

fn invalidate_after_scene_change(
    workspace: &Workspace,
    project_id: &str,
    clear_subtitle: bool,
) -> Result<(), String> {
    let mut project = get_project(workspace, project_id)?;
    if project.production_mode == "story" {
        return Ok(());
    }
    let root = project_root(workspace, &project, AccessOperation::Write)?;
    invalidate_tutorial_review_state(
        &mut project,
        &["preview", "design_qa", "frame_review", "ffprobe_verify"],
        clear_subtitle,
    );
    project.updated_at = now_millis()?;
    save_manifest(&root, &project)
}

fn mutate_scene(
    workspace: &Workspace,
    project_id: &str,
    scene_id: &str,
    mutate: impl FnOnce(&mut VideoProductionScene),
) -> Result<Option<VideoProductionScene>, String> {
    let project = get_project(workspace, project_id)?;
    let root = project_root(workspace, &project, AccessOperation::Read)?;
    let path = scene_file(workspace, &project, scene_id, AccessOperation::Write, false)?;
    if !path.exists() {
        return Ok(None);
    }
    let mut scene = load_scene_file(&root, &path)?;
    mutate(&mut scene);
    scene.updated_at = now_millis()?;
    let bytes = serde_json::to_vec_pretty(&scene)
        .map_err(|error| format!("Could not serialize Video Project scene: {error}"))?;
    write_atomic(&path, &bytes)?;
    Ok(Some(scene))
}

pub(crate) fn record_scene_render(
    workspace: &Workspace,
    project_id: &str,
    scene_id: &str,
    duration_seconds: f64,
    animation_source: &str,
    rendered_clip: &str,
) -> Result<Option<VideoProductionScene>, String> {
    let updated = mutate_scene(workspace, project_id, scene_id, |scene| {
        scene.duration_seconds = Some(duration_seconds);
        scene.animation_source = Some(animation_source.to_string());
        scene.rendered_clip = Some(rendered_clip.to_string());
        scene.qa_status = "layout-pass".to_string();
    })?;
    if updated.is_some() {
        invalidate_after_scene_change(workspace, project_id, false)?;
    }
    Ok(updated)
}

pub(crate) fn record_scene_narration(
    workspace: &Workspace,
    project_id: &str,
    scene_id: &str,
    narration: &str,
    duration_seconds: f64,
    narration_audio: &str,
    subtitle_path: &str,
) -> Result<Option<VideoProductionScene>, String> {
    let updated = mutate_scene(workspace, project_id, scene_id, |scene| {
        scene.narration = narration.to_string();
        scene.duration_seconds = Some(duration_seconds);
        scene.narration_audio = Some(narration_audio.to_string());
        scene.subtitle_path = Some(subtitle_path.to_string());
    })?;
    if updated.is_some() {
        invalidate_after_scene_change(workspace, project_id, true)?;
    }
    Ok(updated)
}

fn project_file_kind(path: &Path) -> &'static str {
    let extension = path
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    match extension.as_str() {
        "mp4" | "m4v" | "webm" | "mov" | "mkv" | "avi" | "mpg" | "mpeg" | "wmv" | "3gp" | "ts"
        | "mts" | "m2ts" => "video",
        "wav" | "mp3" | "m4a" | "aac" | "flac" | "ogg" | "opus" | "wma" => "audio",
        "vtt" | "srt" | "ass" | "ssa" => "subtitle",
        "png" | "jpg" | "jpeg" | "webp" | "gif" | "bmp" => "image",
        "md" | "txt" | "json" | "csv" | "yaml" | "yml" => "text",
        _ => "file",
    }
}

fn collect_project_files(
    root: &Path,
    directory: &Path,
    project_relative: &str,
    depth: usize,
    output: &mut Vec<VideoProjectFile>,
) -> Result<(), String> {
    if depth > 12 || output.len() >= 4000 {
        return Ok(());
    }
    for entry in fs::read_dir(directory)
        .map_err(|error| format!("Could not list Video Project files: {error}"))?
    {
        let entry =
            entry.map_err(|error| format!("Could not inspect Video Project file: {error}"))?;
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path)
            .map_err(|error| format!("Could not inspect Video Project file: {error}"))?;
        if metadata.file_type().is_symlink() {
            continue;
        }
        if metadata.is_dir() {
            collect_project_files(root, &path, project_relative, depth + 1, output)?;
            continue;
        }
        if !metadata.is_file() {
            continue;
        }
        let inside = path
            .strip_prefix(root)
            .map_err(|_| "Video Project file escaped its project directory.".to_string())?
            .to_string_lossy()
            .replace('\\', "/");
        if inside == MANIFEST_FILE
            || inside == STANDALONE_MARKER_FILE
            || inside.contains("/.render-")
        {
            continue;
        }
        let name = path
            .file_name()
            .and_then(|value| value.to_str())
            .unwrap_or("file")
            .to_string();
        let modified_at = metadata
            .modified()
            .ok()
            .and_then(|value| value.duration_since(UNIX_EPOCH).ok())
            .map(|duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX))
            .unwrap_or(0);
        output.push(VideoProjectFile {
            relative_path: format!("{project_relative}/{inside}"),
            name,
            kind: project_file_kind(&path).to_string(),
            size_bytes: metadata.len(),
            modified_at,
        });
    }
    Ok(())
}

pub(crate) fn list_project_files(
    workspace: &Workspace,
    project_id: &str,
) -> Result<Vec<VideoProjectFile>, String> {
    let project = get_project(workspace, project_id)?;
    let root = project_root(workspace, &project, AccessOperation::Read)?;
    let mut files = Vec::new();
    collect_project_files(&root, &root, &project.relative_path, 0, &mut files)?;
    files.sort_by(|left, right| left.relative_path.cmp(&right.relative_path));
    Ok(files)
}

pub(crate) fn read_project_text_file(
    workspace: &Workspace,
    project_id: &str,
    relative_path: &str,
) -> Result<String, String> {
    let project = get_project(workspace, project_id)?;
    let root = project_root(workspace, &project, AccessOperation::Read)?;
    let path = resolve_project_path(
        workspace,
        &project,
        relative_path,
        AccessOperation::Read,
        true,
    )?;
    if project_file_kind(&path) != "text" && project_file_kind(&path) != "subtitle" {
        return Err("This Video Project file is not a text-editable format.".to_string());
    }
    let (contents, _) = read_project_file_text(
        &root,
        &path,
        MAX_PROJECT_METADATA_BYTES,
        "Video Project text file",
    )?;
    Ok(contents)
}

const IMPORT_MAX_FILES: usize = 256;
const IMPORT_MAX_BYTES: u64 = 20 * 1024 * 1024 * 1024;

fn import_kind(path: &Path) -> Option<(&'static str, &'static str)> {
    let extension = path.extension()?.to_str()?.to_ascii_lowercase();
    match extension.as_str() {
        "mp4" | "m4v" | "webm" | "mov" | "mkv" | "avi" | "mpg" | "mpeg" | "wmv" | "3gp" | "ts"
        | "mts" | "m2ts" => Some(("video", "assets/video")),
        "wav" | "mp3" | "m4a" | "aac" | "flac" | "ogg" | "opus" | "wma" => {
            Some(("audio", "assets/audio"))
        }
        "vtt" | "srt" | "ass" | "ssa" => Some(("subtitle", "subtitles")),
        "png" | "jpg" | "jpeg" | "webp" | "gif" | "bmp" => Some(("image", "assets/images")),
        _ => None,
    }
}

fn collect_import_files(
    directory: &Path,
    depth: usize,
    output: &mut Vec<(PathBuf, &'static str, &'static str, u64)>,
    total_bytes: &mut u64,
) -> Result<(), String> {
    if depth > 6 {
        return Ok(());
    }
    for entry in fs::read_dir(directory)
        .map_err(|error| format!("Could not read selected media folder: {error}"))?
    {
        let entry =
            entry.map_err(|error| format!("Could not inspect selected media folder: {error}"))?;
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path)
            .map_err(|error| format!("Could not inspect selected media item: {error}"))?;
        if metadata.file_type().is_symlink() {
            continue;
        }
        if metadata.is_dir() {
            collect_import_files(&path, depth + 1, output, total_bytes)?;
            continue;
        }
        if !metadata.is_file() {
            continue;
        }
        let Some((kind, destination)) = import_kind(&path) else {
            continue;
        };
        if output.len() >= IMPORT_MAX_FILES {
            return Err(format!(
                "Selected folder contains more than {IMPORT_MAX_FILES} supported media files."
            ));
        }
        *total_bytes = total_bytes.saturating_add(metadata.len());
        if *total_bytes > IMPORT_MAX_BYTES {
            return Err(
                "Selected media exceeds RepoTunnel's 20 GiB import safety limit.".to_string(),
            );
        }
        output.push((path, kind, destination, metadata.len()));
    }
    Ok(())
}

fn copy_selected_media_file(
    selected_root: &Path,
    source: &Path,
    destination: &Path,
    expected_size: u64,
) -> Result<(), String> {
    let root = selected_root
        .canonicalize()
        .map_err(|error| format!("Could not verify selected media folder: {error}"))?;
    let before = fs::symlink_metadata(source)
        .map_err(|error| format!("Could not inspect selected media file: {error}"))?;
    if before.file_type().is_symlink() || !before.is_file() || before.len() != expected_size {
        return Err("Selected media file changed or is not a regular file.".to_string());
    }

    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(0x0020_0000);
    }
    let mut input = options
        .open(source)
        .map_err(|error| format!("Could not safely open selected media file: {error}"))?;
    let opened = input
        .metadata()
        .map_err(|error| format!("Could not inspect opened selected media file: {error}"))?;
    if !opened.is_file() || opened.len() != expected_size {
        return Err("Selected media file changed while it was being opened.".to_string());
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if before.dev() != opened.dev() || before.ino() != opened.ino() || opened.nlink() != 1 {
            return Err("Selected media file changed identity or has unsafe hard links.".into());
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
        if before.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
            || opened.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
            || (before.file_index().is_some() && before.file_index() != opened.file_index())
            || (before.volume_serial_number().is_some()
                && before.volume_serial_number() != opened.volume_serial_number())
            || opened.number_of_links().is_some_and(|count| count != 1)
        {
            return Err("Selected media file changed identity or is a reparse point.".into());
        }
    }

    let named = source
        .canonicalize()
        .map_err(|error| format!("Could not recheck selected media path: {error}"))?;
    let named_relative = named
        .strip_prefix(&root)
        .map_err(|_| "Selected media file escaped the chosen folder.".to_string())?;
    if crate::access::is_sensitive_path(named_relative) {
        return Err("Selected media file resolves to a protected path.".to_string());
    }

    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        let opened_path = fs::read_link(format!("/proc/self/fd/{}", input.as_raw_fd()))
            .map_err(|error| format!("Could not verify opened selected media file: {error}"))?;
        let opened_path = opened_path
            .to_string_lossy()
            .strip_suffix(" (deleted)")
            .map(PathBuf::from)
            .unwrap_or(opened_path);
        let opened_relative = opened_path
            .strip_prefix(&root)
            .map_err(|_| "Opened media file escaped the chosen folder.".to_string())?;
        if crate::access::is_sensitive_path(opened_relative) {
            return Err("Opened media file resolves to a protected path.".to_string());
        }
    }
    crate::access::ensure_opened_host_file_not_sensitive(&input)?;

    let mut destination_options = OpenOptions::new();
    destination_options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        destination_options
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    }

    let result = (|| -> Result<(), String> {
        let mut output = destination_options
            .open(destination)
            .map_err(|error| format!("Could not create imported media file: {error}"))?;
        let copied = std::io::copy(&mut input, &mut output)
            .map_err(|error| format!("Could not import selected media file: {error}"))?;
        let after = input
            .metadata()
            .map_err(|error| format!("Could not recheck selected media file: {error}"))?;
        if copied != expected_size
            || after.len() != expected_size
            || after.modified().ok() != opened.modified().ok()
            || after.len() != opened.len()
        {
            return Err("Selected media file changed while being imported.".to_string());
        }
        output
            .set_permissions(opened.permissions())
            .map_err(|error| format!("Could not preserve imported media permissions: {error}"))?;
        output
            .sync_all()
            .map_err(|error| format!("Could not flush imported media file: {error}"))?;
        Ok(())
    })();

    if result.is_err() {
        let _ = fs::remove_file(destination);
    }
    result
}

fn safe_import_filename(path: &Path, fallback: &str) -> String {
    let original = path
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or(fallback);
    let mut output = String::with_capacity(original.len());
    for ch in original.chars().take(180) {
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_' | ' ') {
            output.push(ch);
        } else {
            output.push('_');
        }
    }
    let trimmed = output.trim().trim_matches('.').trim().to_string();
    if trimmed.is_empty() {
        fallback.to_string()
    } else {
        trimmed
    }
}

fn next_import_target(directory: &Path, filename: &str) -> PathBuf {
    let candidate = directory.join(filename);
    if !candidate.exists() {
        return candidate;
    }
    let path = Path::new(filename);
    let stem = path
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or("media");
    let extension = path.extension().and_then(|value| value.to_str());
    for suffix in 2..=9999 {
        let next = match extension {
            Some(extension) => format!("{stem}-{suffix}.{extension}"),
            None => format!("{stem}-{suffix}"),
        };
        let candidate = directory.join(next);
        if !candidate.exists() {
            return candidate;
        }
    }
    directory.join(format!(
        "{stem}-{:x}{}",
        PROJECT_SEQUENCE.fetch_add(1, Ordering::Relaxed),
        extension
            .map(|value| format!(".{value}"))
            .unwrap_or_default()
    ))
}

fn srt_to_vtt(source: &str) -> String {
    let mut output = String::from("WEBVTT\n\n");
    for line in source.lines() {
        if line.contains("-->") {
            output.push_str(&line.replace(',', "."));
        } else {
            output.push_str(line);
        }
        output.push('\n');
    }
    output
}

pub(crate) fn import_folder(
    workspace: &Workspace,
    folder_path: &str,
) -> Result<VideoProductionProject, String> {
    let source = PathBuf::from(folder_path);
    let metadata = fs::symlink_metadata(&source)
        .map_err(|error| format!("Could not inspect selected folder: {error}"))?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(
            "Select a regular folder containing video, audio, or subtitle files.".to_string(),
        );
    }
    let source = source
        .canonicalize()
        .map_err(|error| format!("Could not resolve selected folder: {error}"))?;

    let mut files = Vec::new();
    let mut total_bytes = 0_u64;
    collect_import_files(&source, 0, &mut files, &mut total_bytes)?;
    if files.is_empty() {
        return Err(
            "No supported video, audio, or subtitle files were found in the selected folder."
                .to_string(),
        );
    }
    files.sort_by(|left, right| left.0.cmp(&right.0));

    let name = source
        .file_name()
        .and_then(|value| value.to_str())
        .filter(|value| !value.trim().is_empty())
        .unwrap_or("Imported Video Project");
    let mut project = create_project(workspace, name, None, None, None, None)?;
    let root = project_root(workspace, &project, AccessOperation::Write)?;

    let result = (|| {
        let mut preview_relative: Option<String> = None;
        let mut audio_preview_relative: Option<String> = None;
        let mut subtitle_relative: Option<String> = None;

        for (source_path, kind, destination, expected_size) in files {
            let destination_dir = root.join(destination);
            fs::create_dir_all(&destination_dir)
                .map_err(|error| format!("Could not prepare imported media folder: {error}"))?;
            let fallback = match kind {
                "video" => "video.mp4",
                "audio" => "audio.wav",
                "subtitle" => "subtitles.vtt",
                "image" => "image.png",
                _ => "asset.bin",
            };
            let filename = safe_import_filename(&source_path, fallback);
            let target = next_import_target(&destination_dir, &filename);
            copy_selected_media_file(&source, &source_path, &target, expected_size).map_err(
                |error| format!("Could not import '{}': {error}", source_path.display()),
            )?;

            let relative_inside_project = target
                .strip_prefix(&root)
                .map_err(|_| "Imported media escaped the Video Project directory.".to_string())?
                .to_string_lossy()
                .replace('\\', "/");
            project = register_asset(
                workspace,
                &project.id,
                &format!("imported-{kind}"),
                &relative_inside_project,
                source_path.file_name().and_then(|value| value.to_str()),
            )?;

            let extension = target
                .extension()
                .and_then(|value| value.to_str())
                .unwrap_or_default()
                .to_ascii_lowercase();
            if kind == "video" && preview_relative.is_none() {
                preview_relative = Some(relative_inside_project.clone());
            }
            if kind == "audio" && audio_preview_relative.is_none() {
                audio_preview_relative = Some(relative_inside_project.clone());
            }
            if kind == "subtitle" && subtitle_relative.is_none() {
                if extension == "vtt" {
                    subtitle_relative = Some(relative_inside_project.clone());
                } else if extension == "srt" {
                    let (source_text, _) = read_project_file_text(
                        &root,
                        &target,
                        8 * 1024 * 1024,
                        "Imported SRT subtitles",
                    )?;
                    let vtt_target = next_import_target(&root.join("subtitles"), "imported.vtt");
                    write_atomic(&vtt_target, srt_to_vtt(&source_text).as_bytes())?;
                    let vtt_relative = vtt_target
                        .strip_prefix(&root)
                        .map_err(|_| {
                            "Imported subtitles escaped the Video Project directory.".to_string()
                        })?
                        .to_string_lossy()
                        .replace('\\', "/");
                    project = register_asset(
                        workspace,
                        &project.id,
                        "imported-subtitle",
                        &vtt_relative,
                        Some("Converted from imported SRT"),
                    )?;
                    subtitle_relative = Some(vtt_relative);
                } else if matches!(extension.as_str(), "ass" | "ssa") {
                    subtitle_relative = Some(relative_inside_project.clone());
                }
            }
        }

        let preferred_preview = preview_relative
            .as_deref()
            .or(audio_preview_relative.as_deref());
        project = set_render_outputs(
            workspace,
            &project.id,
            preferred_preview,
            None,
            None,
            subtitle_relative.as_deref(),
        )?;
        Ok(project)
    })();

    if result.is_err() {
        let _ = fs::remove_dir_all(&root);
    }
    result
}

pub(crate) fn delete_project(workspace: &Workspace, project_id: &str) -> Result<(), String> {
    {
        let guard = recording_state()
            .lock()
            .map_err(|_| "Video recording state is unavailable.".to_string())?;
        if guard
            .as_ref()
            .is_some_and(|recording| recording.status.project_id == project_id)
        {
            return Err(
                "Stop the active recording before deleting this Video Project.".to_string(),
            );
        }
    }
    let project = get_project(workspace, project_id)?;
    let root = project_root(workspace, &project, AccessOperation::Write)?;
    let metadata = fs::symlink_metadata(&root)
        .map_err(|error| format!("Could not inspect Video Project before deletion: {error}"))?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err("Video Project path is not a regular directory.".to_string());
    }
    fs::remove_dir_all(&root).map_err(|error| format!("Could not delete Video Project: {error}"))
}

pub(crate) fn update_project_status(
    workspace: &Workspace,
    project_id: &str,
    status: &str,
    detail: Option<&str>,
) -> Result<VideoProductionProject, String> {
    let allowed = [
        "planning",
        "recording",
        "generating",
        "editing",
        "review",
        "completed",
        "failed",
    ];
    if !allowed.contains(&status) {
        return Err("Unsupported Video Project status.".to_string());
    }
    let mut project = get_project(workspace, project_id)?;
    let root = project_root(workspace, &project, AccessOperation::Write)?;
    let now = now_millis()?;
    project.status = status.to_string();
    project.updated_at = now;
    project.checkpoints.push(VideoProductionCheckpoint {
        stage: status.to_string(),
        status: match status {
            "failed" => "failed".to_string(),
            "completed" => "completed".to_string(),
            _ => "in_progress".to_string(),
        },
        updated_at: now,
        detail: detail.map(str::to_string),
    });
    project.attention_required = status == "failed";
    project.last_error =
        (status == "failed").then(|| detail.unwrap_or("Video Project failed.").to_string());
    save_manifest(&root, &project)?;
    Ok(project)
}

fn document_location(document: &str) -> Result<(&'static str, &'static str), String> {
    match document {
        "script" => Ok(("script/script.md", "script")),
        "storyboard" => Ok(("storyboard/storyboard.json", "storyboard")),
        "timeline" => Ok(("timeline/timeline.json", "timeline")),
        _ => Err("Video Project document must be script, storyboard, or timeline.".to_string()),
    }
}

fn invalidate_tutorial_review_state(
    project: &mut VideoProductionProject,
    stages: &[&str],
    clear_subtitle: bool,
) {
    if project.production_mode == "story" {
        return;
    }
    project
        .checkpoints
        .retain(|checkpoint| !stages.contains(&checkpoint.stage.as_str()));
    project.current_preview = None;
    project.latest_draft = None;
    project.final_export = None;
    if clear_subtitle {
        project.current_subtitle = None;
    }
    if project.status == "review" || project.status == "completed" {
        project.status = "editing".to_string();
    }
    project.attention_required = false;
    project.last_error = None;
}

fn write_document_inner(
    workspace: &Workspace,
    project_id: &str,
    document: &str,
    content: &str,
    invalidate_workflow: bool,
) -> Result<VideoProductionDocument, String> {
    if content.len() > 8 * 1024 * 1024 {
        return Err("Video Project document exceeds the 8 MiB safety limit.".to_string());
    }
    let (relative_document, field) = document_location(document)?;
    let mut project = get_project(workspace, project_id)?;
    let root = project_root(workspace, &project, AccessOperation::Write)?;
    let target = root.join(relative_document);
    write_atomic(&target, content.as_bytes())?;

    let now = now_millis()?;
    let project_relative = format!("{}/{relative_document}", project.relative_path);
    match field {
        "script" => project.script_path = Some(project_relative.clone()),
        "storyboard" => project.storyboard_path = Some(project_relative.clone()),
        "timeline" => project.timeline_path = Some(project_relative.clone()),
        _ => {}
    }
    if invalidate_workflow {
        match field {
            "script" => invalidate_tutorial_review_state(
                &mut project,
                &[
                    "template_theme",
                    "assets_voice",
                    "preview",
                    "design_qa",
                    "frame_review",
                    "ffprobe_verify",
                ],
                true,
            ),
            "storyboard" => invalidate_tutorial_review_state(
                &mut project,
                &[
                    "template_theme",
                    "assets_voice",
                    "preview",
                    "design_qa",
                    "frame_review",
                    "ffprobe_verify",
                ],
                false,
            ),
            "timeline" => invalidate_tutorial_review_state(
                &mut project,
                &["preview", "design_qa", "frame_review", "ffprobe_verify"],
                false,
            ),
            _ => {}
        }
    }
    project.updated_at = now;
    if !project
        .checkpoints
        .iter()
        .any(|checkpoint| checkpoint.stage == field && checkpoint.status == "completed")
    {
        project.checkpoints.push(VideoProductionCheckpoint {
            stage: field.to_string(),
            status: "completed".to_string(),
            updated_at: now,
            detail: Some(format!("{field} saved.")),
        });
    }
    save_manifest(&root, &project)?;

    Ok(VideoProductionDocument {
        project_id: project.id,
        document: document.to_string(),
        relative_path: project_relative,
        content: content.to_string(),
        updated_at: now,
    })
}

pub(crate) fn write_document(
    workspace: &Workspace,
    project_id: &str,
    document: &str,
    content: &str,
) -> Result<VideoProductionDocument, String> {
    write_document_inner(workspace, project_id, document, content, true)
}

pub(crate) fn write_rendered_timeline(
    workspace: &Workspace,
    project_id: &str,
    content: &str,
) -> Result<VideoProductionDocument, String> {
    write_document_inner(workspace, project_id, "timeline", content, false)
}

pub(crate) fn read_document(
    workspace: &Workspace,
    project_id: &str,
    document: &str,
) -> Result<VideoProductionDocument, String> {
    let (relative_document, _) = document_location(document)?;
    let project = get_project(workspace, project_id)?;
    let root = project_root(workspace, &project, AccessOperation::Read)?;
    let target = root.join(relative_document);
    let (content, metadata) = read_project_file_text(
        &root,
        &target,
        MAX_PROJECT_METADATA_BYTES,
        &format!("Video Project {document}"),
    )?;
    let updated_at = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(project.updated_at);

    Ok(VideoProductionDocument {
        project_id: project.id,
        document: document.to_string(),
        relative_path: format!("{}/{relative_document}", project.relative_path),
        content,
        updated_at,
    })
}

pub(crate) fn register_asset(
    workspace: &Workspace,
    project_id: &str,
    kind: &str,
    project_relative_asset_path: &str,
    label: Option<&str>,
) -> Result<VideoProductionProject, String> {
    let mut project = get_project(workspace, project_id)?;
    let root = project_root(workspace, &project, AccessOperation::Write)?;
    let relative_to_workspace =
        format!("{}/{}", project.relative_path, project_relative_asset_path);
    let asset_path = resolve_project_path(
        workspace,
        &project,
        &relative_to_workspace,
        AccessOperation::Read,
        true,
    )?;
    if !asset_path.is_file() {
        return Err("Video Project asset must be a regular file.".to_string());
    }
    let now = now_millis()?;
    if !project
        .assets
        .iter()
        .any(|asset| asset.relative_path == relative_to_workspace)
    {
        project.assets.push(VideoProductionAsset {
            kind: kind.to_string(),
            relative_path: relative_to_workspace,
            created_at: now,
            label: label.map(str::to_string),
        });
    }
    project.updated_at = now;
    save_manifest(&root, &project)?;
    Ok(project)
}

pub(crate) fn prune_asset_records(
    workspace: &Workspace,
    project_id: &str,
    removed_paths: &[String],
) -> Result<VideoProductionProject, String> {
    let mut project = get_project(workspace, project_id)?;
    let root = project_root(workspace, &project, AccessOperation::Write)?;
    project.assets.retain(|asset| {
        !removed_paths
            .iter()
            .any(|path| path == &asset.relative_path)
    });
    project.updated_at = now_millis()?;
    save_manifest(&root, &project)?;
    Ok(project)
}

pub(crate) fn record_workflow_checkpoint(
    workspace: &Workspace,
    project_id: &str,
    stage: &str,
    passed: bool,
    detail: &str,
) -> Result<VideoProductionProject, String> {
    let allowed = [
        "spec_check",
        "template_theme",
        "assets_voice",
        "preview",
        "design_qa",
        "frame_review",
        "ffprobe_verify",
    ];
    if !allowed.contains(&stage) {
        return Err("Unsupported Video Production workflow checkpoint.".to_string());
    }
    let mut project = get_project(workspace, project_id)?;
    if passed {
        if stage == "spec_check" {
            let detail_lower = detail.to_ascii_lowercase();
            for required in ["cpu", "ram", "gpu", "disk", "method", "why"] {
                if !detail_lower.contains(required) {
                    return Err(format!(
                        "A passing spec_check must include observed CPU, RAM, GPU, disk, selected method, and why it fits the machine; missing '{required}'."
                    ));
                }
            }
        }
        let predecessor = match stage {
            "spec_check" => None,
            "template_theme" => Some("spec_check"),
            "assets_voice" => Some("template_theme"),
            "preview" => Some("assets_voice"),
            "design_qa" => Some("preview"),
            "frame_review" => Some("design_qa"),
            "ffprobe_verify" => Some("frame_review"),
            _ => None,
        };
        if stage == "template_theme"
            && (project.script_path.is_none() || project.storyboard_path.is_none())
        {
            return Err(
                "Template/theme selection requires the Video script and storyboard first."
                    .to_string(),
            );
        }
        if stage == "ffprobe_verify" && project.final_export.is_none() {
            return Err(
                "FFprobe verification cannot pass before a final Video export exists.".to_string(),
            );
        }
        if let Some(required) = predecessor {
            if !latest_checkpoint_passed(&project, required) {
                return Err(format!(
                    "Video workflow stage '{stage}' cannot pass before '{required}' passes."
                ));
            }
        }
    }

    let descendants: &[&str] = match stage {
        "spec_check" => &[
            "template_theme",
            "assets_voice",
            "preview",
            "design_qa",
            "frame_review",
            "ffprobe_verify",
        ],
        "template_theme" => &[
            "assets_voice",
            "preview",
            "design_qa",
            "frame_review",
            "ffprobe_verify",
        ],
        "assets_voice" => &["preview", "design_qa", "frame_review", "ffprobe_verify"],
        "preview" => &["design_qa", "frame_review", "ffprobe_verify"],
        "design_qa" => &["frame_review", "ffprobe_verify"],
        "frame_review" => &["ffprobe_verify"],
        _ => &[],
    };
    if !descendants.is_empty() {
        project
            .checkpoints
            .retain(|checkpoint| !descendants.contains(&checkpoint.stage.as_str()));
        project.final_export = None;
        if matches!(stage, "spec_check" | "template_theme" | "assets_voice") {
            project.current_preview = None;
            project.latest_draft = None;
        }
    }

    let root = project_root(workspace, &project, AccessOperation::Write)?;
    let now = now_millis()?;
    project.updated_at = now;
    project.attention_required = !passed;
    if passed {
        project.last_error = None;
    }
    project.checkpoints.push(VideoProductionCheckpoint {
        stage: stage.to_string(),
        status: if passed { "completed" } else { "failed" }.to_string(),
        updated_at: now,
        detail: Some(detail.to_string()),
    });
    save_manifest(&root, &project)?;
    Ok(project)
}

pub(crate) fn latest_checkpoint_passed(project: &VideoProductionProject, stage: &str) -> bool {
    project
        .checkpoints
        .iter()
        .rev()
        .find(|checkpoint| checkpoint.stage == stage)
        .is_some_and(|checkpoint| checkpoint.status == "completed")
}

pub(crate) fn record_ai_workflow_checkpoint(
    workspace: &Workspace,
    project_id: &str,
    stage: &str,
    passed: bool,
    detail: &str,
) -> Result<VideoProductionProject, String> {
    if !matches!(
        stage,
        "spec_check" | "template_theme" | "assets_voice" | "frame_review"
    ) {
        return Err(
            "This Video workflow stage is system-recorded by rendering/QA and cannot be manually marked by the AI."
                .to_string(),
        );
    }
    if stage == "frame_review" && passed {
        let lower = detail.to_ascii_lowercase();
        let mentions_frames = lower.contains("frame");
        let mentions_count = lower.contains('4') || lower.contains('5');
        let professional = lower.contains("professional");
        if !(mentions_frames && mentions_count && professional) {
            return Err(
                "A passing frame_review must state that 4 or 5 sampled preview frames were actually inspected and judged professional."
                    .to_string(),
            );
        }
    }
    record_workflow_checkpoint(workspace, project_id, stage, passed, detail)
}

pub(crate) fn record_qa_result(
    workspace: &Workspace,
    project_id: &str,
    passed: bool,
    detail: &str,
) -> Result<VideoProductionProject, String> {
    let mut project = get_project(workspace, project_id)?;
    let root = project_root(workspace, &project, AccessOperation::Write)?;
    let now = now_millis()?;
    project.status = if passed {
        "completed".to_string()
    } else {
        "review".to_string()
    };
    project.attention_required = !passed;
    project.last_error = None;
    project.updated_at = now;
    project.checkpoints.push(VideoProductionCheckpoint {
        stage: "qa".to_string(),
        status: if passed {
            "completed".to_string()
        } else {
            "failed".to_string()
        },
        updated_at: now,
        detail: Some(detail.to_string()),
    });
    save_manifest(&root, &project)?;
    Ok(project)
}

pub(crate) fn set_render_outputs(
    workspace: &Workspace,
    project_id: &str,
    current_preview: Option<&str>,
    latest_draft: Option<&str>,
    final_export: Option<&str>,
    current_subtitle: Option<&str>,
) -> Result<VideoProductionProject, String> {
    let mut project = get_project(workspace, project_id)?;
    let root = project_root(workspace, &project, AccessOperation::Write)?;

    for value in [
        current_preview,
        latest_draft,
        final_export,
        current_subtitle,
    ]
    .into_iter()
    .flatten()
    {
        let relative = format!("{}/{}", project.relative_path, value);
        let path =
            resolve_project_path(workspace, &project, &relative, AccessOperation::Read, true)?;
        if !path.is_file() {
            return Err("Video render output must be a regular file.".to_string());
        }
    }

    project.current_preview =
        current_preview.map(|value| format!("{}/{}", project.relative_path, value));
    project.latest_draft = latest_draft.map(|value| format!("{}/{}", project.relative_path, value));
    project.final_export = final_export.map(|value| format!("{}/{}", project.relative_path, value));
    project.current_subtitle =
        current_subtitle.map(|value| format!("{}/{}", project.relative_path, value));
    project.updated_at = now_millis()?;
    project.attention_required = false;
    project.last_error = None;
    if project.final_export.is_some() {
        project.status = "review".to_string();
        project.checkpoints.push(VideoProductionCheckpoint {
            stage: "qa".to_string(),
            status: "pending".to_string(),
            updated_at: project.updated_at,
            detail: Some(
                "Final video export registered. Full Video Project QA must pass before completion."
                    .to_string(),
            ),
        });
    }
    save_manifest(&root, &project)?;
    Ok(project)
}

fn recording_fps(value: Option<u32>) -> Result<u32, String> {
    let fps = value.unwrap_or(30);
    if !(12..=60).contains(&fps) {
        return Err("Video recording frame rate must be between 12 and 60 FPS.".to_string());
    }
    Ok(fps)
}

fn recording_max_seconds(value: Option<u32>) -> Result<u32, String> {
    let seconds = value.unwrap_or(900);
    if !(1..=3600).contains(&seconds) {
        return Err("Video recording duration must be between 1 and 3600 seconds.".to_string());
    }
    Ok(seconds)
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
struct AiWorkspaceCapture<'a> {
    display: &'a str,
    xauth_path: &'a Path,
    x: u32,
    y: u32,
    width: u32,
    height: u32,
    fps: u32,
    max_seconds: u32,
    output: &'a Path,
}

#[cfg(target_os = "linux")]
fn build_ai_workspace_capture_command(
    ffmpeg: &Path,
    capture: &AiWorkspaceCapture<'_>,
) -> Result<Command, String> {
    if capture.display.trim().is_empty() {
        return Err("AI Workspace display is unavailable for recording.".to_string());
    }
    if !capture.xauth_path.is_file() {
        return Err("AI Workspace X11 authorization is unavailable for recording.".to_string());
    }
    let mut command = Command::new(ffmpeg);
    command
        .args([
            "-hide_banner",
            "-nostats",
            "-loglevel",
            "warning",
            "-y",
            "-f",
            "x11grab",
            "-draw_mouse",
            "1",
            "-framerate",
            &capture.fps.to_string(),
            "-video_size",
            &format!("{}x{}", capture.width, capture.height),
            "-i",
            &format!("{}+{},{}", capture.display, capture.x, capture.y),
            "-t",
            &capture.max_seconds.to_string(),
            "-an",
            "-c:v",
            "libx264",
            "-preset",
            "veryfast",
            "-crf",
            "18",
            "-pix_fmt",
            "yuv420p",
        ])
        .env("DISPLAY", capture.display)
        .env("XAUTHORITY", capture.xauth_path)
        .arg(capture.output);
    video::configure_background_command(&mut command);
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    Ok(command)
}

// Native recording consumes individually signed, window-only PNG frames
// through stdin. Never use gdigrab, avfoundation screen capture or host-wide
// desktop input devices: they could expose unrelated personal applications.
#[cfg(any(windows, target_os = "macos"))]
fn build_ai_workspace_capture_command(
    ffmpeg: &Path,
    capture: &AiWorkspaceCapture<'_>,
) -> Result<Command, String> {
    let _ = (
        capture.display,
        capture.xauth_path,
        capture.x,
        capture.y,
        capture.max_seconds,
    );
    let mut command = Command::new(ffmpeg);
    command
        .args([
            "-hide_banner",
            "-nostats",
            "-loglevel",
            "warning",
            "-y",
            "-f",
            "image2pipe",
            "-framerate",
            &capture.fps.to_string(),
            // Accessibility capture may run slower than nominal FPS.
            // Use frame arrival time so a ten-second recording does not
            // play back as one compressed second after slow PNG captures.
            "-use_wallclock_as_timestamps",
            "1",
            "-vcodec",
            "png",
            "-i",
            "pipe:0",
            // The owned-frame worker ends the input stream at the wall-clock
            // duration. Do not let ffmpeg close pipe:0 early via -t, which
            // would look like a capture error during a legitimate finish.
            "-an",
            "-vf",
            "pad=ceil(iw/2)*2:ceil(ih/2)*2",
            "-c:v",
            "libx264",
            "-preset",
            "veryfast",
            "-crf",
            "18",
            "-pix_fmt",
            "yuv420p",
            "-fps_mode",
            "vfr",
        ])
        .arg(capture.output);
    video::configure_background_command(&mut command);
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    Ok(command)
}

// Pure contract shared by native recording and Linux-hosted regressions.
// Refuse missing/stale signed windows, global-screen images, changing frame
// dimensions or oversized data before anything enters the encoder pipe.
#[cfg(any(windows, target_os = "macos", test))]
#[allow(clippy::too_many_arguments)]
pub(crate) fn native_owned_frame_contract(
    expected_session: &str,
    actual_session: &str,
    expected_window: &str,
    actual_window: &str,
    mime: &str,
    width: u32,
    height: u32,
    expected_width: u32,
    expected_height: u32,
    size_bytes: u64,
    encoded_len: usize,
) -> bool {
    !expected_session.is_empty()
        && expected_session.len() <= 256
        && actual_session == expected_session
        && !expected_window.is_empty()
        && expected_window.len() <= 256
        && actual_window == expected_window
        && mime == "image/png"
        && width > 0
        && height > 0
        && width == expected_width
        && height == expected_height
        && (8..=16 * 1024 * 1024).contains(&size_bytes)
        && (12..=24 * 1024 * 1024).contains(&encoded_len)
}

// Capture only the currently signed window of this exact app session. Every
// frame revalidates PID, ownership and window identity through AI Workspace.
// A failed capture stops the stream: never replace an unavailable frame with
// a screenshot of the user's active personal desktop.
#[cfg(any(windows, target_os = "macos"))]
#[allow(clippy::too_many_arguments)]
fn stream_native_ai_workspace_frames(
    app: AppHandle,
    workspace_id: String,
    app_session_id: String,
    signed_window: String,
    signed_session: String,
    expected_width: u32,
    expected_height: u32,
    fps: u32,
    max_seconds: u32,
    stop: Arc<AtomicBool>,
    mut stdin: std::process::ChildStdin,
) -> Result<(), String> {
    use std::time::Instant;

    let start = Instant::now();
    let spacing = Duration::from_secs_f64(1.0 / f64::from(fps));
    let mut next = start;
    let mut frames = 0u64;
    loop {
        if stop.load(Ordering::Acquire)
            || start.elapsed() >= Duration::from_secs(u64::from(max_seconds))
        {
            break;
        }
        if !desktop_control::is_enabled(&app, &workspace_id)? {
            return Err(
                "Desktop Control permission was revoked; native app-only recording stopped.".into(),
            );
        }
        let state = app.state::<crate::app_state::AppState>();
        let frame = state.ai_workspace.frame_app_session(
            &app,
            &workspace_id,
            &app_session_id,
            Some(&signed_window),
            1280,
            true,
        )?;
        // Stop may have been requested while native accessibility capture
        // was in flight. Discard that result rather than encoding a frame
        // after recording permission/session ownership has been revoked.
        if stop.load(Ordering::Acquire) {
            break;
        }
        if !desktop_control::is_enabled(&app, &workspace_id)? {
            return Err(
                "Desktop Control was revoked during native window capture; frame discarded.".into(),
            );
        }
        if !native_owned_frame_contract(
            &signed_session,
            &frame.session_id,
            &signed_window,
            &frame.window_id,
            &frame.mime_type,
            frame.width,
            frame.height,
            expected_width,
            expected_height,
            frame.size_bytes,
            frame.data_base64.len(),
        ) {
            return Err(
                "Native recording frame changed window identity, encoding or dimensions.".into(),
            );
        }
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(frame.data_base64.as_bytes())
            .map_err(|error| format!("Could not decode owned window recording frame: {error}"))?;
        if bytes.len() < 8
            || bytes[..8] != [137, 80, 78, 71, 13, 10, 26, 10]
            || bytes.len() as u64 != frame.size_bytes
        {
            return Err("Native recording frame is not the verified bounded PNG.".into());
        }
        if stop.load(Ordering::Acquire) {
            break;
        }
        if !desktop_control::is_enabled(&app, &workspace_id)? {
            return Err(
                "Desktop Control was revoked before writing the native recording frame.".into(),
            );
        }
        stdin.write_all(&bytes).map_err(|error| {
            format!("Native window recorder could not stream an owned frame: {error}")
        })?;
        frames += 1;
        next += spacing;
        if let Some(delay) = next.checked_duration_since(Instant::now()) {
            thread::sleep(delay);
        }
    }
    if frames == 0 {
        return Err("No authenticated native window frame was recorded.".into());
    }
    stdin.flush().map_err(|error| {
        format!("Could not flush native owned-window recording stream: {error}")
    })?;
    Ok(())
}

// Native capture can block inside accessibility APIs or while writing to a
// stalled encoder pipe. Never wait indefinitely for its thread during Stop,
// rollback or app shutdown. The encoder is killed if graceful cancellation
// does not complete, and the recording is marked failed rather than saved.
#[cfg(any(windows, target_os = "macos"))]
fn stop_native_capture_worker(
    child: &mut Child,
    stop: Option<&Arc<AtomicBool>>,
    worker: Option<JoinHandle<()>>,
) -> Result<(), String> {
    if let Some(stop) = stop {
        stop.store(true, Ordering::Release);
    }
    let Some(worker) = worker else {
        return Ok(());
    };
    for _ in 0..50 {
        if worker.is_finished() {
            return worker
                .join()
                .map_err(|_| "Native recorder worker panicked.".to_string());
        }
        thread::sleep(Duration::from_millis(20));
    }
    // If the worker is blocked on pipe output, closing the encoder can
    // release it. A blocked native accessibility call is not safe to join.
    video::terminate_child(child);
    for _ in 0..50 {
        if worker.is_finished() {
            return worker
                .join()
                .map_err(|_| "Native recorder worker panicked.".to_string());
        }
        thread::sleep(Duration::from_millis(20));
    }
    Err("Native recording worker did not stop within the bounded shutdown window; encoder terminated and the recording is not trusted.".into())
}

fn graceful_stop_recording(child: &mut Child) {
    if child.try_wait().ok().flatten().is_some() {
        return;
    }
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(b"q\n");
        let _ = stdin.flush();
    }
    for _ in 0..50 {
        if child.try_wait().ok().flatten().is_some() {
            return;
        }
        thread::sleep(Duration::from_millis(40));
    }
    video::terminate_child(child);
}

fn finish_recording(mut active: ActiveRecording, completion_message: &str) -> VideoRecordingStatus {
    #[cfg(any(windows, target_os = "macos"))]
    {
        let stop_result = stop_native_capture_worker(
            &mut active.child,
            active.native_stop.as_ref(),
            active.native_worker.take(),
        );
        if let Err(failure) = stop_result {
            if let Some(error) = &active.native_error {
                if let Ok(mut slot) = error.lock() {
                    *slot = Some(failure);
                }
            }
        }
    }
    graceful_stop_recording(&mut active.child);
    let now = now_millis().unwrap_or(active.status.started_at);
    active.status.stopped_at = Some(now);
    #[cfg(any(windows, target_os = "macos"))]
    if let Some(error) = active
        .native_error
        .as_ref()
        .and_then(|state| state.lock().ok())
        .and_then(|state| state.clone())
    {
        active.status.status = "failed".into();
        active.status.message = format!("Native owned-window recording failed: {error}");
        let _ = update_project_status(
            &active.workspace,
            &active.status.project_id,
            "failed",
            Some(&active.status.message),
        );
        return active.status;
    }

    #[cfg(any(windows, target_os = "macos"))]
    {
        let exit = active.child.try_wait().map_err(|error| error.to_string());
        let encoder_ok = matches!(exit, Ok(Some(code)) if code.success());
        if !encoder_ok {
            active.status.status = "failed".into();
            active.status.message =
                "Native owned-window encoder did not finish successfully; refusing to mark the recording completed.".into();
            let _ = update_project_status(
                &active.workspace,
                &active.status.project_id,
                "failed",
                Some(&active.status.message),
            );
            return active.status;
        }
    }
    let project = match get_project(&active.workspace, &active.status.project_id) {
        Ok(project) => project,
        Err(error) => {
            active.status.status = "failed".to_string();
            active.status.message = error;
            return active.status;
        }
    };
    let file_path = resolve_project_path(
        &active.workspace,
        &project,
        &active.status.relative_path,
        AccessOperation::Read,
        true,
    );
    let usable = file_path
        .as_ref()
        .ok()
        .and_then(|path| fs::metadata(path).ok())
        .is_some_and(|metadata| metadata.is_file() && metadata.len() > 0);

    if !usable {
        active.status.status = "failed".to_string();
        active.status.message =
            "Recording stopped but no usable video file was produced.".to_string();
        let _ = update_project_status(
            &active.workspace,
            &active.status.project_id,
            "failed",
            Some(&active.status.message),
        );
        return active.status;
    }
    let prefix = format!("{}/", project.relative_path);
    let Some(project_asset_path) = active.status.relative_path.strip_prefix(&prefix) else {
        active.status.status = "failed".to_string();
        active.status.message = "Recorded video path is outside its Video Project.".to_string();
        return active.status;
    };
    if let Err(error) = register_asset(
        &active.workspace,
        &active.status.project_id,
        "recording",
        project_asset_path,
        Some("AI Workspace screen recording"),
    ) {
        active.status.status = "failed".to_string();
        active.status.message = error;
        return active.status;
    }
    let _ = update_project_status(
        &active.workspace,
        &active.status.project_id,
        "editing",
        Some(completion_message),
    );
    active.status.status = "completed".to_string();
    active.status.message = completion_message.to_string();
    active.status
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn start_ai_workspace_recording(
    app: &AppHandle,
    workspace: &Workspace,
    project_id: &str,
    app_session_id: &str,
    display: &str,
    xauth_path: &Path,
    x: u32,
    y: u32,
    width: u32,
    height: u32,
    fps: Option<u32>,
    max_seconds: Option<u32>,
    native_window_id: Option<&str>,
    native_session_id: Option<&str>,
) -> Result<VideoRecordingStatus, String> {
    #[cfg(target_os = "linux")]
    let _ = (native_window_id, native_session_id);
    #[cfg(any(windows, target_os = "macos"))]
    let native_signed_window = native_window_id
        .filter(|value| !value.is_empty() && value.len() <= 256)
        .ok_or_else(|| "Native recording requires an exact signed owned-window ID.".to_string())?;
    #[cfg(any(windows, target_os = "macos"))]
    let native_signed_session = native_session_id
        .filter(|value| !value.is_empty() && value.len() <= 256)
        .ok_or_else(|| {
            "Native recording requires an exact owned AI Workspace session.".to_string()
        })?;
    if !desktop_control::is_enabled(app, &workspace.id)? {
        return Err(
            "Video recording requires Desktop Control. Enable it locally in Commands → Applications & links."
                .to_string(),
        );
    }
    let project = get_project(workspace, project_id)?;
    let _ = project_root(workspace, &project, AccessOperation::Write)?;
    if width == 0 || height == 0 || width > 7680 || height > 4320 {
        return Err("AI Workspace recording dimensions are invalid.".to_string());
    }
    let fps = recording_fps(fps)?;
    let max_seconds = recording_max_seconds(max_seconds)?;
    let _start_guard = RECORDING_START_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .map_err(|_| "Recording startup coordination is unavailable.".to_string())?;

    {
        let guard = recording_state()
            .lock()
            .map_err(|_| "Video recording state is unavailable.".to_string())?;
        if let Some(active) = guard.as_ref() {
            return Err(format!(
                "Another RepoTunnel video recording is already active for Video Project {}.",
                active.status.project_id
            ));
        }
    }

    let ffmpeg =
        video::ffmpeg_program(app, project.resource_policy.allow_automatic_package_install)?;
    let started_at = now_millis()?;
    let sequence = RECORDING_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let asset_path = format!("recordings/raw/recording-{started_at}-{sequence}.mkv");
    let relative_path = format!("{}/{}", project.relative_path, asset_path);
    let output = resolve_project_path(
        workspace,
        &project,
        &relative_path,
        AccessOperation::Write,
        false,
    )?;
    if output.exists() {
        return Err("Video recording output path already exists.".to_string());
    }

    let capture = AiWorkspaceCapture {
        display,
        xauth_path,
        x,
        y,
        width: width & !1,
        height: height & !1,
        fps,
        max_seconds,
        output: &output,
    };
    let mut command = build_ai_workspace_capture_command(&ffmpeg, &capture)?;
    let mut child = command
        .spawn()
        .map_err(|error| format!("Could not start background screen recording: {error}"))?;
    #[cfg(any(windows, target_os = "macos"))]
    let (native_stop, native_worker, native_error) = {
        let stdin = child.stdin.take().ok_or_else(|| {
            video::terminate_child(&mut child);
            "Native recording encoder did not accept a window-only frame stream.".to_string()
        })?;
        let stop = Arc::new(AtomicBool::new(false));
        let error = Arc::new(Mutex::new(None::<String>));
        let worker_stop = Arc::clone(&stop);
        let worker_error = Arc::clone(&error);
        let task_app = app.clone();
        let task_workspace = workspace.id.clone();
        let task_session = app_session_id.to_string();
        let task_window = native_signed_window.to_string();
        let task_native_session = native_signed_session.to_string();
        let worker = match thread::Builder::new()
            .name("repotunnel-owned-window-recorder".into())
            .spawn(move || {
                if let Err(failure) = stream_native_ai_workspace_frames(
                    task_app,
                    task_workspace,
                    task_session,
                    task_window,
                    task_native_session,
                    width,
                    height,
                    fps,
                    max_seconds,
                    worker_stop,
                    stdin,
                ) {
                    if let Ok(mut slot) = worker_error.lock() {
                        *slot = Some(failure);
                    }
                }
            }) {
            Ok(worker) => worker,
            Err(failure) => {
                video::terminate_child(&mut child);
                let _ = fs::remove_file(&output);
                return Err(format!(
                    "Could not start owned-window recording worker: {failure}"
                ));
            }
        };
        (Some(stop), Some(worker), Some(error))
    };
    thread::sleep(Duration::from_millis(220));
    let startup_exit = match child.try_wait() {
        Ok(exit) => exit,
        Err(error) => {
            #[cfg(any(windows, target_os = "macos"))]
            let _ = stop_native_capture_worker(&mut child, native_stop.as_ref(), native_worker);
            video::terminate_child(&mut child);
            let _ = fs::remove_file(&output);
            return Err(format!(
                "Could not verify screen recording startup: {error}"
            ));
        }
    };
    if let Some(exit) = startup_exit {
        #[cfg(any(windows, target_os = "macos"))]
        let _ = stop_native_capture_worker(&mut child, native_stop.as_ref(), native_worker);
        let _ = fs::remove_file(&output);
        return Err(format!(
            "FFmpeg screen recording exited immediately with status {exit}."
        ));
    }

    let status = VideoRecordingStatus {
        id: format!("recording-{started_at:x}-{sequence:x}"),
        workspace_id: workspace.id.clone(),
        project_id: project.id.clone(),
        app_session_id: app_session_id.to_string(),
        status: "recording".to_string(),
        capture_target: "aiWorkspaceApp".to_string(),
        relative_path,
        width,
        height,
        fps,
        started_at,
        stopped_at: None,
        message: if native_window_id.is_some() {
            format!("Recording only the signed native app window at {width}×{height}, {fps} FPS. Camera, microphone and personal desktop are excluded.")
        } else {
            format!("Recording isolated AI Workspace at {width}×{height}, {fps} FPS. Camera and microphone are not captured.")
        },
    };

    let setup = update_project_status(
        workspace,
        &project.id,
        "recording",
        Some("AI Workspace recording started."),
    );
    if let Err(error) = setup {
        #[cfg(any(windows, target_os = "macos"))]
        let _ = stop_native_capture_worker(&mut child, native_stop.as_ref(), native_worker);
        video::terminate_child(&mut child);
        let _ = fs::remove_file(&output);
        return Err(error);
    }

    let mut guard = match recording_state().lock() {
        Ok(guard) => guard,
        Err(_) => {
            #[cfg(any(windows, target_os = "macos"))]
            let _ = stop_native_capture_worker(&mut child, native_stop.as_ref(), native_worker);
            video::terminate_child(&mut child);
            let _ = fs::remove_file(&output);
            return Err("Video recording state is unavailable.".to_string());
        }
    };
    *guard = Some(ActiveRecording {
        workspace: workspace.clone(),
        status: status.clone(),
        child,
        #[cfg(any(windows, target_os = "macos"))]
        native_stop,
        #[cfg(any(windows, target_os = "macos"))]
        native_worker,
        #[cfg(any(windows, target_os = "macos"))]
        native_error,
    });
    Ok(status)
}

pub(crate) fn get_recording_status(
    workspace_id: &str,
    project_id: Option<&str>,
) -> Result<Option<VideoRecordingStatus>, String> {
    let _lifecycle_guard = RECORDING_START_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .map_err(|_| "Recording lifecycle coordination is unavailable.".to_string())?;
    let finished = {
        let mut guard = recording_state()
            .lock()
            .map_err(|_| "Video recording state is unavailable.".to_string())?;
        let Some(active) = guard.as_mut() else {
            return Ok(None);
        };
        if active.status.workspace_id != workspace_id {
            return Ok(None);
        }
        if project_id.is_some_and(|id| active.status.project_id != id) {
            return Ok(None);
        }
        let encoder_exited = active
            .child
            .try_wait()
            .map_err(|error| format!("Could not inspect screen recording: {error}"))?
            .is_some();
        #[cfg(any(windows, target_os = "macos"))]
        let capture_failed = active
            .native_error
            .as_ref()
            .and_then(|error| error.lock().ok())
            .is_some_and(|error| error.is_some());
        #[cfg(not(any(windows, target_os = "macos")))]
        let capture_failed = false;
        if encoder_exited || capture_failed {
            guard.take()
        } else {
            return Ok(Some(active.status.clone()));
        }
    };

    Ok(finished.map(|active| {
        finish_recording(
            active,
            "Recording reached its configured duration and was saved.",
        )
    }))
}

pub(crate) fn stop_recording(
    workspace_id: &str,
    project_id: &str,
) -> Result<VideoRecordingStatus, String> {
    let _lifecycle_guard = RECORDING_START_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .map_err(|_| "Recording lifecycle coordination is unavailable.".to_string())?;
    let active = {
        let mut guard = recording_state()
            .lock()
            .map_err(|_| "Video recording state is unavailable.".to_string())?;
        let active = guard
            .as_ref()
            .ok_or_else(|| "No RepoTunnel video recording is active.".to_string())?;
        if active.status.workspace_id != workspace_id || active.status.project_id != project_id {
            return Err("The active recording belongs to a different Video Project.".to_string());
        }
        guard
            .take()
            .ok_or_else(|| "No RepoTunnel video recording is active.".to_string())?
    };
    Ok(finish_recording(
        active,
        "Recording stopped and saved to the Video Project.",
    ))
}

// UI, MCP and recovery can stop an AI Workspace app without passing
// through the Video Project panel. Never leave a window recorder capturing
// after its exact owned app session has been requested to stop. Global
// recorder lifecycle serialization prevents Stop racing a new Start.
fn recording_belongs_to_app(
    status: &VideoRecordingStatus,
    workspace_id: &str,
    app_session_id: &str,
) -> bool {
    status.workspace_id == workspace_id && status.app_session_id == app_session_id
}

pub(crate) fn stop_ai_workspace_app_recording(
    workspace_id: &str,
    app_session_id: &str,
) -> Result<Option<VideoRecordingStatus>, String> {
    let _lifecycle_guard = RECORDING_START_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .map_err(|_| "Recording lifecycle coordination is unavailable.".to_string())?;
    let active = {
        let mut guard = recording_state()
            .lock()
            .map_err(|_| "Video recording state is unavailable.".to_string())?;
        if !guard.as_ref().is_some_and(|active| {
            recording_belongs_to_app(&active.status, workspace_id, app_session_id)
        }) {
            return Ok(None);
        }
        guard.take()
    };
    Ok(active.map(|active| {
        finish_recording(
            active,
            "Owned app recording stopped with its AI Workspace session.",
        )
    }))
}

fn recording_app_is_orphaned(
    status: &VideoRecordingStatus,
    workspace_id: &str,
    active_app_sessions: &[String],
) -> bool {
    status.workspace_id == workspace_id
        && !active_app_sessions
            .iter()
            .any(|session| session == &status.app_session_id)
}

// Called only after the AI Workspace runtime mutex is released, so a native
// frame worker blocked on PID verification can stop safely. Losing a
// nonprimary app must also terminate its recorder even while other apps run.
pub(crate) fn stop_orphaned_ai_workspace_recording(
    workspace_id: &str,
    active_app_sessions: &[String],
) {
    let _lifecycle_guard = RECORDING_START_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let active = recording_state().lock().ok().and_then(|mut guard| {
        if guard.as_ref().is_some_and(|active| {
            recording_app_is_orphaned(&active.status, workspace_id, active_app_sessions)
        }) {
            guard.take()
        } else {
            None
        }
    });
    if let Some(active) = active {
        let _ = finish_recording(active, "Owned AI Workspace app exited; recording stopped.");
    }
}

pub(crate) fn stop_ai_workspace_recording_for_workspace(workspace_id: &str) {
    let _lifecycle_guard = RECORDING_START_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let active = recording_state().lock().ok().and_then(|mut guard| {
        if guard
            .as_ref()
            .is_some_and(|active| active.status.workspace_id == workspace_id)
        {
            guard.take()
        } else {
            None
        }
    });
    if let Some(active) = active {
        let _ = finish_recording(
            active,
            "App recording stopped because its AI Workspace ended.",
        );
    }
}

pub(crate) fn stop_all_activity() {
    // Shutdown must still tear down active captures even after a prior
    // lifecycle panic; acquiring the poisoned mutex's guard is exclusive.
    let _lifecycle_guard = RECORDING_START_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let active = recording_state()
        .lock()
        .ok()
        .and_then(|mut guard| guard.take());
    if let Some(active) = active {
        let _ = finish_recording(
            active,
            "Recording stopped because RepoTunnel paused or exited.",
        );
    }
}

#[cfg(test)]
mod tests {
    #[cfg(target_os = "linux")]
    #[test]
    fn selected_media_import_copies_only_the_opened_file_inside_the_chosen_folder() {
        use std::os::unix::fs::MetadataExt;

        let selected = tempfile::tempdir().unwrap();
        let output = tempfile::tempdir().unwrap();
        let source = selected.path().join("clip.mp4");
        std::fs::write(&source, b"video-data").unwrap();
        let destination = output.path().join("clip.mp4");

        super::copy_selected_media_file(
            selected.path(),
            &source,
            &destination,
            b"video-data".len() as u64,
        )
        .unwrap();
        assert_eq!(std::fs::read(&destination).unwrap(), b"video-data");

        let secret = selected.path().join(".env");
        std::fs::write(&secret, b"TOKEN=private").unwrap();
        let alias = selected.path().join("movie.mp4");
        std::fs::hard_link(&secret, &alias).unwrap();
        let rejected_alias = output.path().join("alias.mp4");
        assert!(super::copy_selected_media_file(
            selected.path(),
            &alias,
            &rejected_alias,
            b"TOKEN=private".len() as u64,
        )
        .is_err());
        assert!(!rejected_alias.exists());
        assert_eq!(std::fs::metadata(&secret).unwrap().nlink(), 2);

        let outside = tempfile::tempdir().unwrap();
        let outside_file = outside.path().join("outside.mp4");
        std::fs::write(&outside_file, b"outside").unwrap();
        let rejected_outside = output.path().join("outside.mp4");
        assert!(super::copy_selected_media_file(
            selected.path(),
            &outside_file,
            &rejected_outside,
            b"outside".len() as u64,
        )
        .is_err());
        assert!(!rejected_outside.exists());
    }

    #[test]
    fn owned_app_recording_shutdown_matches_only_exact_workspace_and_session() {
        let status = super::VideoRecordingStatus {
            id: "rec-1".into(),
            workspace_id: "workspace-a".into(),
            project_id: "video-1".into(),
            app_session_id: "session-a".into(),
            status: "recording".into(),
            capture_target: "aiWorkspaceApp".into(),
            relative_path: "recordings/owned.mp4".into(),
            width: 640,
            height: 480,
            fps: 12,
            started_at: 1,
            stopped_at: None,
            message: String::new(),
        };
        assert!(super::recording_belongs_to_app(
            &status,
            "workspace-a",
            "session-a"
        ));
        assert!(!super::recording_belongs_to_app(
            &status,
            "workspace-b",
            "session-a"
        ));
        assert!(!super::recording_belongs_to_app(
            &status,
            "workspace-a",
            "session-b"
        ));
        assert!(!super::recording_belongs_to_app(&status, "workspace-a", ""));

        // A status poll after a nonprimary app crashes must remove only that
        // app's recorder, never a surviving session or a different project.
        assert!(super::recording_app_is_orphaned(
            &status,
            "workspace-a",
            &["session-b".to_string()],
        ));
        assert!(super::recording_app_is_orphaned(
            &status,
            "workspace-a",
            &[]
        ));
        assert!(!super::recording_app_is_orphaned(
            &status,
            "workspace-a",
            &["session-a".to_string()],
        ));
        assert!(!super::recording_app_is_orphaned(
            &status,
            "workspace-b",
            &[],
        ));
    }

    #[test]
    fn native_recorder_never_accepts_unowned_or_oversized_window_frames() {
        let signed = "uia-window-a1b2c3d4e5f6";
        let accepts = |actual: &str, mime: &str, width, height, bytes, base64_bytes| {
            super::native_owned_frame_contract(
                "owned-session-1",
                "owned-session-1",
                signed,
                actual,
                mime,
                width,
                height,
                640,
                480,
                bytes,
                base64_bytes,
            )
        };
        assert!(accepts(signed, "image/png", 640, 480, 4096, 6000));
        assert!(
            !super::native_owned_frame_contract(
                "owned-session-1",
                "restarted-session-2",
                signed,
                signed,
                "image/png",
                640,
                480,
                640,
                480,
                4096,
                6000,
            ),
            "a replaced AI Workspace session must not inherit the original recording"
        );
        assert!(!accepts("", "image/png", 640, 480, 4096, 6000));
        assert!(!accepts(
            "uia-window-another",
            "image/png",
            640,
            480,
            4096,
            6000
        ));
        assert!(!accepts(signed, "image/jpeg", 640, 480, 4096, 6000));
        assert!(!accepts(signed, "image/png", 800, 480, 4096, 6000));
        assert!(!accepts(signed, "image/png", 640, 0, 4096, 6000));
        assert!(!accepts(signed, "image/png", 640, 480, 0, 6000));
        assert!(!accepts(
            signed,
            "image/png",
            640,
            480,
            20 * 1024 * 1024,
            6000
        ));
        assert!(!accepts(
            signed,
            "image/png",
            640,
            480,
            4096,
            30 * 1024 * 1024
        ));
        assert!(!super::native_owned_frame_contract(
            "owned-session-1",
            "owned-session-1",
            "",
            "",
            "image/png",
            640,
            480,
            640,
            480,
            4096,
            6000,
        ));
    }

    use std::{
        fs,
        path::PathBuf,
        sync::atomic::{AtomicU64, Ordering},
        time::{SystemTime, UNIX_EPOCH},
    };

    #[cfg(target_os = "linux")]
    use std::{
        env,
        path::Path,
        process::{Command, Stdio},
        thread,
        time::Duration,
    };

    use crate::{
        access::AccessOperation,
        models::{CommandPolicy, Workspace, WorkspaceAccessMode, WorkspaceChangePolicy},
    };

    use super::{
        create_project, create_project_with_mode, delete_project, get_scene, import_folder,
        list_project_files, list_projects, list_scenes, project_root as resolve_project_root,
        read_document, read_project_file_text, record_scene_narration, record_scene_render,
        set_project_pinned, set_resource_policy, upsert_scene, write_document,
        VideoProductionResourcePolicy, VideoProductionSceneInput, PROJECT_DIRECTORIES,
        STORY_DIRECTORIES,
    };

    #[cfg(target_os = "linux")]
    use super::{build_ai_workspace_capture_command, AiWorkspaceCapture};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_workspace(read_only: bool) -> (PathBuf, Workspace) {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "repotunnel-video-production-{}-{nonce}-{counter}",
            std::process::id()
        ));
        fs::create_dir_all(&root).unwrap();
        let workspace = Workspace {
            id: format!("test-{counter}"),
            name: "Video test".to_string(),
            path: root.to_string_lossy().into_owned(),
            added_at: 0,
            access_mode: if read_only {
                WorkspaceAccessMode::ReadOnly
            } else {
                WorkspaceAccessMode::ReadWrite
            },
            change_policy: WorkspaceChangePolicy::Automatic,
            command_policy: CommandPolicy::Automatic,
        };
        (root, workspace)
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn project_text_reader_rejects_sensitive_aliases_and_outside_paths() {
        use std::os::unix::fs::symlink;

        let (root, _workspace) = temp_workspace(false);
        let ordinary = root.join("script.md");
        fs::write(&ordinary, "safe project text").unwrap();
        let (content, metadata) =
            read_project_file_text(&root, &ordinary, 1024, "test document").unwrap();
        assert_eq!(content, "safe project text");
        assert_eq!(metadata.len(), content.len() as u64);

        let secret = root.join(".env");
        fs::write(&secret, "TOKEN=private").unwrap();
        let symlink_path = root.join("symlink.md");
        symlink(&secret, &symlink_path).unwrap();
        assert!(read_project_file_text(&root, &symlink_path, 1024, "test document").is_err());

        let hardlink_path = root.join("hardlink.md");
        fs::hard_link(&secret, &hardlink_path).unwrap();
        assert!(read_project_file_text(&root, &hardlink_path, 1024, "test document").is_err());

        let outside = std::env::temp_dir().join(format!(
            "repotunnel-video-outside-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        fs::write(&outside, "outside project").unwrap();
        assert!(read_project_file_text(&root, &outside, 1024, "test document").is_err());
        let _ = fs::remove_file(outside);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn creates_durable_project_tree_and_manifest() {
        let (root, workspace) = temp_workspace(false);
        let project = create_project(&workspace, "MCP Explained", None, None, None, None).unwrap();

        assert_eq!(project.name, "MCP Explained");
        assert_eq!(project.slug, "mcp-explained");
        assert_eq!(project.storage_mode, "standalone");
        assert_eq!(project.aspect_ratio, "16:9");
        assert_eq!(project.width, 1920);
        assert_eq!(project.height, 1080);
        assert_eq!(project.fps, 30);
        assert!(!project.resource_policy.allow_local_model_downloads);
        assert!(!project.resource_policy.allow_automatic_package_install);
        assert!(project.resource_policy.allow_cloud_services);
        assert!(!project.resource_policy.allow_paid_services);
        assert_eq!(project.resource_policy.max_temporary_disk_mb, 2048);

        let project_root =
            resolve_project_root(&workspace, &project, AccessOperation::Read).unwrap();
        assert_eq!(
            project_root,
            root.join(".repotunnel-video-test-home")
                .join("Projects")
                .join("mcp-explained")
        );
        assert!(!root.join(&project.relative_path).exists());
        assert!(project_root.join("video-project.json").is_file());
        for directory in PROJECT_DIRECTORIES {
            assert!(project_root.join(directory).is_dir(), "{directory} missing");
        }

        let listed = list_projects(&workspace).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, project.id);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn story_mode_uses_separate_director_folders_without_changing_tutorial_defaults() {
        let (root, workspace) = temp_workspace(false);
        let tutorial =
            create_project(&workspace, "Tutorial Default", None, None, None, None).unwrap();
        let story = create_project_with_mode(
            &workspace,
            "Story Animation",
            Some("story"),
            None,
            None,
            None,
            None,
        )
        .unwrap();

        assert_eq!(tutorial.production_mode, "tutorial");
        assert_eq!(story.production_mode, "story");

        let tutorial_root =
            resolve_project_root(&workspace, &tutorial, AccessOperation::Read).unwrap();
        let story_root = resolve_project_root(&workspace, &story, AccessOperation::Read).unwrap();

        for directory in STORY_DIRECTORIES {
            assert!(
                !tutorial_root.join(directory).exists(),
                "tutorial unexpectedly contains story folder {directory}"
            );
            assert!(
                story_root.join(directory).is_dir(),
                "story folder {directory} missing"
            );
        }

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn older_manifests_default_to_safe_resource_policy() {
        let (root, workspace) = temp_workspace(false);
        let project = create_project(&workspace, "Legacy Policy", None, None, None, None).unwrap();
        let project_root =
            resolve_project_root(&workspace, &project, AccessOperation::Write).unwrap();
        let manifest = project_root.join("video-project.json");
        let mut value: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&manifest).unwrap()).unwrap();
        let object = value.as_object_mut().unwrap();
        object.remove("resourcePolicy");
        object.remove("storageMode");
        fs::write(&manifest, serde_json::to_vec_pretty(&value).unwrap()).unwrap();

        let loaded = list_projects(&workspace).unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].storage_mode, "standalone");
        assert!(!loaded[0].resource_policy.allow_local_model_downloads);
        assert!(!loaded[0].resource_policy.allow_automatic_package_install);
        assert!(loaded[0].resource_policy.allow_cloud_services);
        assert!(!loaded[0].resource_policy.allow_paid_services);
        assert_eq!(loaded[0].resource_policy.max_temporary_disk_mb, 2048);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn resource_policy_is_explicit_and_bounded() {
        let (root, workspace) = temp_workspace(false);
        let project = create_project(&workspace, "Policy", None, None, None, None).unwrap();
        let updated = set_resource_policy(
            &workspace,
            &project.id,
            VideoProductionResourcePolicy {
                allow_local_model_downloads: true,
                allow_automatic_package_install: false,
                allow_cloud_services: false,
                allow_paid_services: false,
                max_temporary_disk_mb: 4096,
            },
        )
        .unwrap();
        assert!(updated.resource_policy.allow_local_model_downloads);
        assert!(!updated.resource_policy.allow_cloud_services);
        assert_eq!(updated.resource_policy.max_temporary_disk_mb, 4096);

        let invalid = set_resource_policy(
            &workspace,
            &project.id,
            VideoProductionResourcePolicy {
                max_temporary_disk_mb: 64,
                ..VideoProductionResourcePolicy::default()
            },
        );
        assert!(invalid.is_err());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn scene_records_keep_semantics_and_generated_assets_together() {
        let (root, workspace) = temp_workspace(false);
        let project =
            create_project(&workspace, "Scenes", None, Some(640), Some(360), Some(30)).unwrap();

        let scene = upsert_scene(
            &workspace,
            &project.id,
            VideoProductionSceneInput {
                id: "scene-07".to_string(),
                order: 7,
                purpose: "Explain one refinement cycle".to_string(),
                teaching_point: "Confidence controls which tokens commit.".to_string(),
                narration: "Predict candidates, score confidence, then commit a subset."
                    .to_string(),
                captions_enabled: true,
                duration_seconds: Some(8.0),
                sources: Vec::new(),
            },
        )
        .unwrap();
        assert_eq!(scene.qa_status, "pending");
        assert_eq!(list_scenes(&workspace, &project.id).unwrap().len(), 1);

        record_scene_render(
            &workspace,
            &project.id,
            "scene-07",
            8.4,
            "video-projects/scenes/animations/source/scene-07.json",
            "video-projects/scenes/animations/generated/scene-07.mp4",
        )
        .unwrap();
        record_scene_narration(
            &workspace,
            &project.id,
            "scene-07",
            "Updated scene narration.",
            8.4,
            "video-projects/scenes/narration/scene-07.wav",
            "video-projects/scenes/subtitles/scene-07.srt",
        )
        .unwrap();

        let loaded = get_scene(&workspace, &project.id, "scene-07").unwrap();
        assert_eq!(loaded.narration, "Updated scene narration.");
        assert_eq!(loaded.duration_seconds, Some(8.4));
        assert!(loaded
            .rendered_clip
            .as_deref()
            .unwrap()
            .ends_with("scene-07.mp4"));
        assert!(loaded
            .narration_audio
            .as_deref()
            .unwrap()
            .ends_with("scene-07.wav"));
        assert!(loaded
            .subtitle_path
            .as_deref()
            .unwrap()
            .ends_with("scene-07.srt"));
        assert_eq!(loaded.qa_status, "layout-pass");

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn supports_neutral_four_by_five_projects() {
        let (root, workspace) = temp_workspace(false);
        let project =
            create_project(&workspace, "Portrait Feed", Some("4:5"), None, None, None).unwrap();
        assert_eq!(project.aspect_ratio, "4:5");
        assert_eq!((project.width, project.height), (1080, 1350));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn pinned_projects_sort_first_and_project_files_are_listed() {
        let (root, workspace) = temp_workspace(false);
        let first = create_project(&workspace, "First", None, None, None, None).unwrap();
        let second = create_project(&workspace, "Second", None, None, None, None).unwrap();
        set_project_pinned(&workspace, &first.id, true).unwrap();

        let listed = list_projects(&workspace).unwrap();
        assert_eq!(
            listed.first().map(|item| item.id.as_str()),
            Some(first.id.as_str())
        );
        assert!(listed[0].pinned);
        assert!(listed.iter().any(|item| item.id == second.id));

        let files = list_project_files(&workspace, &first.id).unwrap();
        assert!(files
            .iter()
            .any(|file| file.relative_path.ends_with("script/script.md")));
        assert!(files
            .iter()
            .any(|file| file.relative_path.ends_with("storyboard/storyboard.json")));
        assert!(files
            .iter()
            .any(|file| file.relative_path.ends_with("timeline/timeline.json")));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn duplicate_names_get_distinct_project_folders() {
        let (root, workspace) = temp_workspace(false);
        let first = create_project(&workspace, "Install Docker", None, None, None, None).unwrap();
        let second = create_project(&workspace, "Install Docker", None, None, None, None).unwrap();
        assert_eq!(first.slug, "install-docker");
        assert_eq!(second.slug, "install-docker-2");
        assert_ne!(first.id, second.id);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn normal_projects_with_unrelated_video_manifest_do_not_break_listing() {
        let (root, workspace) = temp_workspace(false);
        let project = create_project(&workspace, "Real Video", None, None, None, None).unwrap();
        let normal = root
            .join(".repotunnel-video-test-home")
            .join("Projects")
            .join("ordinary-project");
        fs::create_dir_all(&normal).unwrap();
        fs::write(normal.join("video-project.json"), b"{ not our manifest }").unwrap();

        let listed = list_projects(&workspace).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, project.id);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn standalone_project_slug_cannot_escape_projects_root() {
        let (root, workspace) = temp_workspace(false);
        let mut project = create_project(&workspace, "Safe Video", None, None, None, None).unwrap();
        project.slug = "../outside".to_string();
        assert!(resolve_project_root(&workspace, &project, AccessOperation::Write).is_err());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn script_storyboard_and_timeline_are_persistent() {
        let (root, workspace) = temp_workspace(false);
        let project = create_project(&workspace, "Persistence", None, None, None, None).unwrap();

        write_document(&workspace, &project.id, "script", "# Hello\nNarration").unwrap();
        write_document(
            &workspace,
            &project.id,
            "storyboard",
            r#"{"scenes":[{"id":"scene-1","visual":"diagram"}]}"#,
        )
        .unwrap();
        write_document(&workspace, &project.id, "timeline", r#"{"tracks":[]}"#).unwrap();

        assert_eq!(
            read_document(&workspace, &project.id, "script")
                .unwrap()
                .content,
            "# Hello\nNarration"
        );
        let reloaded = list_projects(&workspace).unwrap().remove(0);
        assert!(reloaded.script_path.is_some());
        assert!(reloaded.storyboard_path.is_some());
        assert!(reloaded.timeline_path.is_some());
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(target_os = "linux")]
    fn program_on_path(name: &str) -> Option<PathBuf> {
        env::var_os("PATH")
            .into_iter()
            .flat_map(|value| env::split_paths(&value).collect::<Vec<_>>())
            .map(|directory| directory.join(name))
            .find(|path| path.is_file())
    }

    #[test]
    fn read_only_workspace_cannot_create_video_project() {
        let (root, workspace) = temp_workspace(true);
        assert!(create_project(&workspace, "Blocked", None, None, None, None).is_err());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn imports_audio_only_folder_as_preview() {
        let (root, workspace) = temp_workspace(false);
        let source = root.join("audio-project");
        fs::create_dir_all(&source).unwrap();
        fs::write(source.join("narration.mp3"), b"fake-mp3-for-import-test").unwrap();

        let project = import_folder(&workspace, source.to_str().unwrap()).unwrap();
        assert!(project
            .current_preview
            .as_deref()
            .is_some_and(|value| value.ends_with("narration.mp3")));
        assert!(project
            .assets
            .iter()
            .any(|asset| asset.kind == "imported-audio"));

        delete_project(&workspace, &project.id).unwrap();
        assert!(source.join("narration.mp3").is_file());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn imports_images_and_non_native_video_as_project_media() {
        let (root, workspace) = temp_workspace(false);
        let source = root.join("mixed-media");
        fs::create_dir_all(&source).unwrap();
        fs::write(source.join("camera.mov"), b"fake-mov-for-import-test").unwrap();
        fs::write(source.join("poster.png"), b"fake-png-for-import-test").unwrap();

        let project = import_folder(&workspace, source.to_str().unwrap()).unwrap();
        assert!(project
            .current_preview
            .as_deref()
            .is_some_and(|value| value.ends_with("camera.mov")));
        assert!(project
            .assets
            .iter()
            .any(|asset| asset.kind == "imported-image"));
        assert!(list_project_files(&workspace, &project.id)
            .unwrap()
            .iter()
            .any(|file| file.kind == "image" && file.name == "poster.png"));

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn imports_media_folder_and_deletes_only_project_copy() {
        let (root, workspace) = temp_workspace(false);
        let source = root.join("outside-media");
        fs::create_dir_all(source.join("nested")).unwrap();
        fs::write(source.join("tutorial.mp4"), b"fake-mp4-for-import-test").unwrap();
        fs::write(
            source.join("nested/captions.srt"),
            b"1\n00:00:00,000 --> 00:00:01,000\nHello\n",
        )
        .unwrap();
        fs::write(source.join("notes.txt"), b"ignore me").unwrap();

        let project = import_folder(&workspace, source.to_str().unwrap()).unwrap();
        assert_eq!(project.name, "outside-media");
        assert!(project
            .current_preview
            .as_deref()
            .is_some_and(|value| value.ends_with("tutorial.mp4")));
        assert!(project
            .current_subtitle
            .as_deref()
            .is_some_and(|value| value.ends_with(".vtt")));
        assert_eq!(
            project
                .assets
                .iter()
                .filter(|asset| asset.kind == "imported-video")
                .count(),
            1
        );
        assert!(project
            .assets
            .iter()
            .any(|asset| asset.kind == "imported-subtitle"));

        let copied_root =
            resolve_project_root(&workspace, &project, AccessOperation::Read).unwrap();
        assert!(copied_root.is_dir());
        assert!(source.join("tutorial.mp4").is_file());

        delete_project(&workspace, &project.id).unwrap();
        assert!(!copied_root.exists());
        assert!(source.join("tutorial.mp4").is_file());
        assert!(source.join("nested/captions.srt").is_file());

        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn ai_workspace_capture_command_records_real_x11_video_when_tools_exist() {
        let Some(xvfb) = program_on_path("Xvfb") else {
            return;
        };
        let Some(ffmpeg) = program_on_path("ffmpeg") else {
            return;
        };
        let Some(ffprobe) = program_on_path("ffprobe") else {
            return;
        };

        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = env::temp_dir().join(format!(
            "repotunnel-video-record-smoke-{}-{nonce}",
            std::process::id()
        ));
        fs::create_dir_all(&root).unwrap();
        let xauth = root.join("xauth");
        fs::write(&xauth, b"").unwrap();
        let output = root.join("capture.mkv");
        let display = format!(":{}", 200 + (nonce % 2000));

        let mut xvfb_child = Command::new(xvfb)
            .args([
                &display,
                "-screen",
                "0",
                "640x360x24",
                "-nolisten",
                "tcp",
                "-ac",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        thread::sleep(Duration::from_millis(350));
        assert!(xvfb_child.try_wait().unwrap().is_none());

        let capture_settings = AiWorkspaceCapture {
            display: &display,
            xauth_path: &xauth,
            x: 0,
            y: 0,
            width: 640,
            height: 360,
            fps: 12,
            max_seconds: 1,
            output: &output,
        };
        let mut capture =
            build_ai_workspace_capture_command(Path::new(&ffmpeg), &capture_settings).unwrap();
        let status = capture.status().unwrap();

        let _ = xvfb_child.kill();
        let _ = xvfb_child.wait();

        assert!(status.success());
        assert!(fs::metadata(&output).unwrap().len() > 1_000);

        let probe = Command::new(ffprobe)
            .args([
                "-v",
                "error",
                "-show_entries",
                "format=duration",
                "-of",
                "default=noprint_wrappers=1:nokey=1",
            ])
            .arg(&output)
            .output()
            .unwrap();
        assert!(probe.status.success());
        let duration = String::from_utf8_lossy(&probe.stdout)
            .trim()
            .parse::<f64>()
            .unwrap();
        assert!((0.7..=1.4).contains(&duration));

        fs::remove_dir_all(root).unwrap();
    }
}
