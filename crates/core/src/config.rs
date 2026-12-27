use directories::{ProjectDirs, UserDirs};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use usb_sync_sorter::PlannerConfig;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransferMode {
    /// Default: strictly read-only on the phone.
    Copy,
    /// Move: verify PC BLAKE3 == independent source BLAKE3, commit SQLite, only then delete.
    Cut,
}

impl TransferMode {
    pub fn as_db_str(self) -> &'static str {
        match self {
            Self::Copy => "copy",
            Self::Cut => "cut",
        }
    }
}

#[derive(Debug, Clone)]
pub struct EngineConfig {
    pub dest_root: PathBuf,
    pub state_db_path: PathBuf,
    pub staging_dir: PathBuf,
    pub transfer_mode: TransferMode,
    pub dry_run: bool,
    pub resume_existing: bool,
    pub planner: PlannerConfig,
    /// Optional explicit override path for `adb.exe`.
    pub adb_path: Option<PathBuf>,
    /// Optional extra directory/glob exclusions.
    pub extra_excludes: Vec<String>,
    /// Optional cap on how many new files to transfer in this run (`--limit <N>`).
    pub max_files: Option<usize>,
    /// Free-space safety buffer preserved on `--dest` drive (defaults to 2 GiB).
    pub disk_buffer_bytes: u64,
    /// Optional override for detected available free space (primarily for deterministic tests).
    pub free_space_override: Option<u64>,
    /// Optional explicit set of `source_identity` values to transfer (`None` = all planned items).
    pub selected_source_identities: Option<std::collections::HashSet<String>>,
}

impl EngineConfig {
    pub fn new(dest_root: PathBuf) -> Self {
        Self {
            dest_root,
            state_db_path: default_state_db_path(),
            staging_dir: default_staging_dir(),
            transfer_mode: TransferMode::Copy,
            dry_run: false,
            resume_existing: true,
            planner: PlannerConfig::default(),
            adb_path: None,
            extra_excludes: Vec::new(),
            max_files: None,
            disk_buffer_bytes: crate::engine::disk::DEFAULT_DISK_BUFFER_BYTES,
            free_space_override: None,
            selected_source_identities: None,
        }
    }
}

/// Default local app data directory (`%LOCALAPPDATA%\usb-sync\`), intentionally kept
/// outside OneDrive so SQLite WAL files and `.part` staging files are never cloud-synced.
pub fn default_app_data_dir() -> PathBuf {
    if let Some(proj) = ProjectDirs::from("dev", "usb-sync", "usb-sync") {
        proj.data_local_dir().to_path_buf()
    } else if let Ok(local) = std::env::var("LOCALAPPDATA") {
        PathBuf::from(local).join("usb-sync")
    } else {
        std::env::temp_dir().join("usb-sync")
    }
}

pub fn default_state_db_path() -> PathBuf {
    default_app_data_dir().join("state.db")
}

pub fn default_staging_dir() -> PathBuf {
    default_app_data_dir().join("staging")
}

pub fn default_dest_root() -> PathBuf {
    if let Some(user_dirs) = UserDirs::new() {
        if let Some(pics) = user_dirs.picture_dir() {
            return pics.join("PhoneSync");
        }
        return user_dirs.home_dir().join("Pictures").join("PhoneSync");
    }
    PathBuf::from("PhoneSync")
}

/// Heuristic check used to warn when state DB, staging, or destination sits inside OneDrive.
pub fn is_inside_onedrive(path: &Path) -> bool {
    let norm = path
        .to_string_lossy()
        .to_ascii_lowercase()
        .replace('/', "\\");
    for env_key in ["OneDrive", "OneDriveConsumer", "OneDriveCommercial"] {
        if let Ok(od) = std::env::var(env_key) {
            let od_norm = od.to_ascii_lowercase().replace('/', "\\");
            if !od_norm.is_empty() && norm.starts_with(&od_norm) {
                return true;
            }
        }
    }
    norm.contains("\\onedrive\\") || norm.contains("\\onedrive - ")
}
