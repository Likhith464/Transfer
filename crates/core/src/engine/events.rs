use serde::{Deserialize, Serialize};
use usb_sync_sorter::{Blake3Digest, PlanSummary, UsbMode};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SyncEvent {
    SessionStarted {
        session_id: String,
        device_id: String,
        device_name: String,
        usb_mode: UsbMode,
        dry_run: bool,
    },
    ScanProgress {
        files_discovered: u64,
        total_bytes: u64,
    },
    PlanReady {
        summary: PlanSummary,
    },
    FileStarted {
        logical_rel_path: String,
        size_bytes: u64,
        resumed_from: u64,
    },
    FileProgress {
        logical_rel_path: String,
        bytes_done: u64,
        total_bytes: u64,
    },
    FileCommitted {
        logical_rel_path: String,
        dest_rel_path: String,
        blake3: Blake3Digest,
        size_bytes: u64,
        collision_renamed: bool,
    },
    FileDeduplicated {
        logical_rel_path: String,
        canonical_rel_path: String,
        blake3: Blake3Digest,
    },
    FileVerifyingSource {
        logical_rel_path: String,
    },
    FileDeleted {
        logical_rel_path: String,
    },
    FileFailed {
        logical_rel_path: String,
        error: String,
    },
    SessionFinished {
        session_id: String,
        status: String,
    },
}
