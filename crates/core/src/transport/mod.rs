pub mod adb;
#[cfg(windows)]
pub mod wpd;

use crate::error::TransportError;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

pub use usb_sync_sorter::{RemoteEntry, UsbMode};

/// Stable logical identifier for a physical device across transports.
/// Examples: `"adb:R5CR123456X"`, `"wpd:\\\\?\\usb#vid_..."`, `"ios:<udid>"`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct DeviceId(pub String);

impl std::fmt::Display for DeviceId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum TransportKind {
    Adb,
    WpdMtp,
    WpdPtp,
    // Phase 2: IosAfc,
}

impl TransportKind {
    pub fn as_db_str(self) -> &'static str {
        match self {
            Self::Adb => "adb",
            Self::WpdMtp => "wpd_mtp",
            Self::WpdPtp => "wpd_ptp",
        }
    }

    pub fn display_label(self) -> &'static str {
        match self {
            Self::Adb => "ADB",
            Self::WpdMtp => "WPD/MTP",
            Self::WpdPtp => "WPD/PTP",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthState {
    Unauthorized,
    Authorizing,
    Ready,
    Offline,
    Disconnected,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResumeCapability {
    /// Transport can pull starting cleanly at an arbitrary byte offset.
    ExactByteOffset,
    /// Transport restarts a single incomplete file from byte 0 (completed files still resume).
    PerFileRestart,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransportCapabilities {
    pub resume: ResumeCapability,
    pub supports_delete: bool,
    pub supports_streaming_read: bool,
    pub supports_remote_blake3: bool,
    pub stable_object_ids: bool,
    pub recommended_concurrency: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceDescriptor {
    pub id: DeviceId,
    pub serial_or_hw_id: String,
    pub display_name: String,
    pub manufacturer: Option<String>,
    pub model: Option<String>,
    pub transport: TransportKind,
    pub mode: UsbMode,
    pub auth_state: AuthState,
    /// Optional device specialization (e.g. `"iphone_ptp"` for Apple iOS PTP devices).
    #[serde(default)]
    pub device_kind: Option<String>,
    /// Optional user-facing status hint (e.g. `"Unlock your iPhone and tap 'Trust This Computer'"`).
    #[serde(default)]
    pub status_message: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StorageRoot {
    pub storage_id: String,
    pub label: String,
    pub root_handle: String,
    pub total_bytes: Option<u64>,
    pub free_bytes: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct ScanScope {
    pub mode: UsbMode,
    pub storage_ids: Vec<String>,
    pub include_whatsapp_sent: bool,
    pub exclude_globs: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ScanStats {
    pub files_discovered: u64,
    pub total_bytes: u64,
    pub dirs_visited: u64,
    pub skipped_unreadable: u64,
}

#[derive(Debug, Clone, Copy)]
pub struct TransferProgress {
    pub bytes_done: u64,
    pub total_bytes: u64,
    pub resumed_from: u64,
}

pub type ProgressSink = Arc<dyn Fn(TransferProgress) + Send + Sync>;

#[derive(Debug, Clone)]
pub struct PullResult {
    pub bytes_written: u64,
    pub final_offset: u64,
    pub stream_blake3: Option<[u8; 32]>,
}

#[derive(Debug, Clone)]
pub struct DeviceEvent {
    pub device: DeviceDescriptor,
    pub previous_auth: Option<AuthState>,
    pub timestamp_epoch: i64,
}

/// Unforgeable proof token required to execute a destructive delete on the device.
///
/// Only constructible by `crate::engine::verifier::mint_delete_token` after:
/// 1. Destination file is written, fsynced, and atomically renamed.
/// 2. Independent source-stream BLAKE3 digest equals PC disk BLAKE3 digest.
/// 3. SQLite state is durably committed as `delete_pending`.
pub struct DeleteToken {
    transfer_id: i64,
    expected_source_identity: String,
    verified_blake3: [u8; 32],
}

impl DeleteToken {
    pub(crate) fn new_verified(
        transfer_id: i64,
        expected_source_identity: String,
        verified_blake3: [u8; 32],
    ) -> Self {
        Self {
            transfer_id,
            expected_source_identity,
            verified_blake3,
        }
    }

    pub fn transfer_id(&self) -> i64 {
        self.transfer_id
    }

    pub fn expected_source_identity(&self) -> &str {
        &self.expected_source_identity
    }

    pub fn verified_blake3(&self) -> &[u8; 32] {
        &self.verified_blake3
    }
}

/// Ensures a `DeleteToken` minted for file A can never be used to delete file B.
pub fn validate_delete_token(
    token: &DeleteToken,
    entry: &RemoteEntry,
) -> Result<(), TransportError> {
    let actual_identity = usb_sync_sorter::build_source_identity(entry);
    if token.expected_source_identity() != actual_identity {
        return Err(TransportError::InvalidDeleteToken(format!(
            "token bound to '{}', refusing delete for '{}'",
            token.expected_source_identity(),
            actual_identity
        )));
    }
    Ok(())
}

/// Shared provider registry that performs ADB-first auto-selection and serial correlation
/// across Windows+Android (and future Phase 2 iOS) transports.
pub struct TransportManager {
    providers: Vec<Arc<dyn TransportProvider>>,
}

impl TransportManager {
    pub fn new(providers: Vec<Arc<dyn TransportProvider>>) -> Self {
        Self { providers }
    }

    pub fn with_default_android(adb_path: Option<std::path::PathBuf>) -> Self {
        let mut providers: Vec<Arc<dyn TransportProvider>> =
            vec![Arc::new(adb::AdbProvider::new(adb_path))];
        #[cfg(windows)]
        providers.push(Arc::new(wpd::WpdProvider::new()));
        Self { providers }
    }

    pub fn providers(&self) -> &[Arc<dyn TransportProvider>] {
        &self.providers
    }

    pub async fn discover_all(&self) -> Vec<DeviceDescriptor> {
        let mut raw = Vec::new();
        for prov in &self.providers {
            match prov.list_devices().await {
                Ok(list) => raw.extend(list),
                Err(err) => {
                    tracing::debug!(
                        transport = %prov.kind().display_label(),
                        error = %err,
                        "provider list_devices skipped"
                    );
                }
            }
        }
        correlate_devices(raw)
    }

    pub async fn open_device(
        &self,
        desc: &DeviceDescriptor,
    ) -> Result<Arc<dyn DeviceTransport>, TransportError> {
        let provider = self
            .providers
            .iter()
            .find(|p| match desc.transport {
                TransportKind::Adb => p.kind() == TransportKind::Adb,
                _ => p.kind() != TransportKind::Adb,
            })
            .ok_or_else(|| TransportError::DeviceNotFound(desc.id.0.clone()))?;
        provider.open(&desc.id).await
    }
}

/// Discovers connected devices, watches authorization transitions, and opens active sessions.
#[async_trait]
pub trait TransportProvider: Send + Sync {
    fn kind(&self) -> TransportKind;

    async fn list_devices(&self) -> Result<Vec<DeviceDescriptor>, TransportError>;

    async fn watch_events(
        &self,
        tx: mpsc::Sender<DeviceEvent>,
        cancel: CancellationToken,
    ) -> Result<(), TransportError>;

    async fn open(&self, device_id: &DeviceId) -> Result<Arc<dyn DeviceTransport>, TransportError>;
}

/// Active, UI-agnostic session against a single connected and authorized device.
#[async_trait]
pub trait DeviceTransport: Send + Sync {
    fn descriptor(&self) -> &DeviceDescriptor;
    fn capabilities(&self) -> TransportCapabilities;

    async fn detect_mode(&self) -> Result<UsbMode, TransportError>;
    async fn list_storage_roots(&self) -> Result<Vec<StorageRoot>, TransportError>;

    async fn scan_files(
        &self,
        scope: ScanScope,
        tx: mpsc::Sender<RemoteEntry>,
        cancel: CancellationToken,
    ) -> Result<ScanStats, TransportError>;

    async fn pull_file(
        &self,
        entry: &RemoteEntry,
        dest_part_path: &Path,
        resume_offset: u64,
        progress: ProgressSink,
        cancel: CancellationToken,
    ) -> Result<PullResult, TransportError>;

    /// Optional fast embedded thumbnail extraction (e.g. `WPD_RESOURCE_THUMBNAIL` on MTP/PTP).
    /// Returns `Ok(None)` when the transport or item does not expose a native thumbnail.
    async fn pull_thumbnail(
        &self,
        _entry: &RemoteEntry,
        _dest_path: &Path,
    ) -> Result<Option<u64>, TransportError> {
        Ok(None)
    }

    async fn compute_source_blake3(
        &self,
        entry: &RemoteEntry,
        progress: ProgressSink,
        cancel: CancellationToken,
    ) -> Result<[u8; 32], TransportError>;

    async fn delete_file(
        &self,
        entry: &RemoteEntry,
        token: DeleteToken,
    ) -> Result<(), TransportError>;

    async fn close(&self) -> Result<(), TransportError>;
}

/// Deduplicates ADB + WPD descriptors representing the same physical phone,
/// keeping ADB as the preferred transport when ready.
pub fn correlate_devices(mut devices: Vec<DeviceDescriptor>) -> Vec<DeviceDescriptor> {
    use std::collections::HashMap;
    let mut best_by_serial: HashMap<String, DeviceDescriptor> = HashMap::new();
    let mut uncorrelated = Vec::new();

    for dev in devices.drain(..) {
        let serial = dev.serial_or_hw_id.trim().to_ascii_lowercase();
        if serial.is_empty() {
            uncorrelated.push(dev);
            continue;
        }
        match best_by_serial.get(&serial) {
            None => {
                best_by_serial.insert(serial, dev);
            }
            Some(existing) => {
                if rank_device(&dev) > rank_device(existing) {
                    best_by_serial.insert(serial, dev);
                }
            }
        }
    }

    let mut out: Vec<DeviceDescriptor> = best_by_serial.into_values().collect();
    out.extend(uncorrelated);
    out.sort_by(|a, b| {
        a.display_name
            .cmp(&b.display_name)
            .then(a.id.0.cmp(&b.id.0))
    });
    out
}

fn rank_device(dev: &DeviceDescriptor) -> (u8, u8) {
    let auth_score = match dev.auth_state {
        AuthState::Ready => 3,
        AuthState::Authorizing => 2,
        AuthState::Unauthorized => 1,
        AuthState::Offline => 0,
        AuthState::Disconnected => 0,
    };
    let transport_score = match dev.transport {
        TransportKind::Adb => 3,
        TransportKind::WpdMtp => 2,
        TransportKind::WpdPtp => 1,
    };
    (auth_score, transport_score)
}
