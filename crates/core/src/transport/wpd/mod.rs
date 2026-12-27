pub mod delete;
pub mod enumerate;
pub mod reader;
pub mod worker;

use crate::error::TransportError;
use crate::transport::{
    AuthState, DeleteToken, DeviceDescriptor, DeviceEvent, DeviceId, DeviceTransport, ProgressSink,
    PullResult, RemoteEntry, ResumeCapability, ScanScope, ScanStats, StorageRoot,
    TransportCapabilities, TransportKind, TransportProvider, UsbMode, validate_delete_token,
};
use async_trait::async_trait;
use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::sync::{Mutex, mpsc, oneshot};
use tokio_util::sync::CancellationToken;

/// Process-wide serialization lock guarding every WPD/MTP device operation
/// (`GetStream`, thumbnail extraction, directory listing, watcher polling, delete)
/// so two MTP streams can never contend and trigger `HRESULT 0x800700AA`.
pub fn wpd_operation_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

/// Windows Portable Devices (MTP/PTP) fallback provider using `winmtp` + `windows 0.52`.
/// All COM work runs on a dedicated MTA worker thread so COM pointers never cross Tokio threads,
/// and all operations serialize on `wpd_operation_lock()`.
pub struct WpdProvider {
    cmd_tx: mpsc::Sender<worker::WorkerCmd>,
    pause_flag: Option<Arc<AtomicBool>>,
    bg_cancel_flag: Option<Arc<AtomicBool>>,
}

impl Default for WpdProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl WpdProvider {
    pub fn new() -> Self {
        let cmd_tx = worker::spawn_wpd_worker();
        Self {
            cmd_tx,
            pause_flag: None,
            bg_cancel_flag: None,
        }
    }

    /// Creates a provider whose background `watch_events` polling pauses automatically
    /// whenever `pause_flag` (e.g. `transfer_in_progress`) is `true`.
    pub fn with_pause_flag(pause_flag: Arc<AtomicBool>) -> Self {
        let cmd_tx = worker::spawn_wpd_worker();
        Self {
            cmd_tx,
            pause_flag: Some(pause_flag),
            bg_cancel_flag: None,
        }
    }

    /// Creates a provider with both a watcher pause flag and a background-I/O preemption flag
    /// checked inside thumbnail chunk-read loops so transfers acquire WPD immediately.
    pub fn with_pause_and_cancel(
        pause_flag: Arc<AtomicBool>,
        bg_cancel_flag: Arc<AtomicBool>,
    ) -> Self {
        let cmd_tx = worker::spawn_wpd_worker();
        Self {
            cmd_tx,
            pause_flag: Some(pause_flag),
            bg_cancel_flag: Some(bg_cancel_flag),
        }
    }

    /// Explicitly closes all cached persistent WPD sessions (called on app exit).
    pub async fn close_all(&self) {
        let _guard = wpd_operation_lock().lock().await;
        let (tx, rx) = oneshot::channel();
        let _ = self
            .cmd_tx
            .send(worker::WorkerCmd::CloseAll { reply: tx })
            .await;
        let _ = rx.await;
    }

    pub fn is_paused(&self) -> bool {
        self.pause_flag
            .as_ref()
            .map(|f| f.load(Ordering::Acquire))
            .unwrap_or(false)
    }
}

#[async_trait]
impl TransportProvider for WpdProvider {
    fn kind(&self) -> TransportKind {
        TransportKind::WpdMtp
    }

    async fn list_devices(&self) -> Result<Vec<DeviceDescriptor>, TransportError> {
        let _guard = wpd_operation_lock().lock().await;
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(worker::WorkerCmd::ListDevices { reply: tx })
            .await
            .map_err(|_| TransportError::Disconnected("WPD worker stopped".to_string()))?;
        rx.await
            .map_err(|_| TransportError::Disconnected("WPD worker dropped reply".to_string()))?
    }

    async fn watch_events(
        &self,
        tx: mpsc::Sender<DeviceEvent>,
        cancel: CancellationToken,
    ) -> Result<(), TransportError> {
        let mut last_states: HashMap<String, (AuthState, UsbMode)> = HashMap::new();
        loop {
            if cancel.is_cancelled() {
                return Ok(());
            }
            // Immediately skip WPD polling while a transfer owns the MTP endpoint.
            if self.is_paused() {
                tokio::select! {
                    _ = cancel.cancelled() => return Ok(()),
                    _ = tokio::time::sleep(Duration::from_millis(500)) => continue,
                }
            }
            if let Ok(devices) = self.list_devices().await {
                let mut seen = std::collections::HashSet::new();
                let now = jiff::Timestamp::now().as_second();
                for dev in devices {
                    seen.insert(dev.id.0.clone());
                    let prev = last_states.insert(dev.id.0.clone(), (dev.auth_state, dev.mode));
                    if prev != Some((dev.auth_state, dev.mode)) {
                        let _ = tx
                            .send(DeviceEvent {
                                device: dev,
                                previous_auth: prev.map(|(a, _)| a),
                                timestamp_epoch: now,
                            })
                            .await;
                    }
                }
                let vanished: Vec<String> = last_states
                    .keys()
                    .filter(|k| !seen.contains(*k))
                    .cloned()
                    .collect();
                for id in vanished {
                    let prev = last_states.remove(&id);
                    let _ = tx
                        .send(DeviceEvent {
                            device: DeviceDescriptor {
                                id: DeviceId(id.clone()),
                                serial_or_hw_id: String::new(),
                                display_name: id,
                                manufacturer: None,
                                model: None,
                                transport: TransportKind::WpdMtp,
                                mode: UsbMode::FileTransferMtp,
                                auth_state: AuthState::Disconnected,
                                device_kind: None,
                                status_message: None,
                            },
                            previous_auth: prev.map(|(a, _)| a),
                            timestamp_epoch: now,
                        })
                        .await;
                }
            }
            tokio::select! {
                _ = cancel.cancelled() => return Ok(()),
                _ = tokio::time::sleep(Duration::from_millis(1500)) => {}
            }
        }
    }

    async fn open(&self, device_id: &DeviceId) -> Result<Arc<dyn DeviceTransport>, TransportError> {
        let _guard = wpd_operation_lock().lock().await;
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(worker::WorkerCmd::OpenDevice {
                device_id: device_id.clone(),
                reply: tx,
            })
            .await
            .map_err(|_| TransportError::Disconnected("WPD worker stopped".to_string()))?;
        let descriptor = rx
            .await
            .map_err(|_| TransportError::Disconnected("WPD worker dropped reply".to_string()))??;
        Ok(Arc::new(WpdTransport {
            cmd_tx: self.cmd_tx.clone(),
            descriptor,
            bg_cancel_flag: self.bg_cancel_flag.clone(),
        }))
    }
}

pub struct WpdTransport {
    cmd_tx: mpsc::Sender<worker::WorkerCmd>,
    descriptor: DeviceDescriptor,
    bg_cancel_flag: Option<Arc<AtomicBool>>,
}

#[async_trait]
impl DeviceTransport for WpdTransport {
    fn descriptor(&self) -> &DeviceDescriptor {
        &self.descriptor
    }

    fn capabilities(&self) -> TransportCapabilities {
        TransportCapabilities {
            resume: ResumeCapability::PerFileRestart,
            supports_delete: true,
            supports_streaming_read: true,
            supports_remote_blake3: false,
            stable_object_ids: false,
            recommended_concurrency: 1,
        }
    }

    async fn detect_mode(&self) -> Result<UsbMode, TransportError> {
        Ok(self.descriptor.mode)
    }

    async fn list_storage_roots(&self) -> Result<Vec<StorageRoot>, TransportError> {
        let _guard = wpd_operation_lock().lock().await;
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(worker::WorkerCmd::ListStorages {
                device_id: self.descriptor.id.clone(),
                reply: tx,
            })
            .await
            .map_err(|_| TransportError::Disconnected("WPD worker stopped".to_string()))?;
        rx.await
            .map_err(|_| TransportError::Disconnected("WPD worker dropped reply".to_string()))?
    }

    async fn scan_files(
        &self,
        scope: ScanScope,
        entry_tx: mpsc::Sender<RemoteEntry>,
        cancel: CancellationToken,
    ) -> Result<ScanStats, TransportError> {
        let _guard = wpd_operation_lock().lock().await;
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(worker::WorkerCmd::ScanFiles {
                device_id: self.descriptor.id.clone(),
                scope,
                entry_tx,
                cancel,
                reply: tx,
            })
            .await
            .map_err(|_| TransportError::Disconnected("WPD worker stopped".to_string()))?;
        rx.await
            .map_err(|_| TransportError::Disconnected("WPD worker dropped reply".to_string()))?
    }

    async fn pull_file(
        &self,
        entry: &RemoteEntry,
        dest_part_path: &Path,
        _resume_offset: u64,
        progress: ProgressSink,
        cancel: CancellationToken,
    ) -> Result<PullResult, TransportError> {
        let _guard = wpd_operation_lock().lock().await;
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(worker::WorkerCmd::PullFile {
                device_id: self.descriptor.id.clone(),
                object_id: entry.backend_handle.clone(),
                expected_size: entry.size_bytes,
                dest_part_path: dest_part_path.to_path_buf(),
                progress,
                cancel,
                reply: tx,
            })
            .await
            .map_err(|_| TransportError::Disconnected("WPD worker stopped".to_string()))?;
        rx.await
            .map_err(|_| TransportError::Disconnected("WPD worker dropped reply".to_string()))?
    }

    async fn pull_thumbnail(
        &self,
        entry: &RemoteEntry,
        dest_path: &Path,
    ) -> Result<Option<u64>, TransportError> {
        let _guard = wpd_operation_lock().lock().await;
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(worker::WorkerCmd::PullThumbnail {
                device_id: self.descriptor.id.clone(),
                object_id: entry.backend_handle.clone(),
                dest_path: dest_path.to_path_buf(),
                abort_flag: self.bg_cancel_flag.clone(),
                reply: tx,
            })
            .await
            .map_err(|_| TransportError::Disconnected("WPD worker stopped".to_string()))?;
        rx.await
            .map_err(|_| TransportError::Disconnected("WPD worker dropped reply".to_string()))?
    }

    async fn compute_source_blake3(
        &self,
        entry: &RemoteEntry,
        progress: ProgressSink,
        cancel: CancellationToken,
    ) -> Result<[u8; 32], TransportError> {
        let _guard = wpd_operation_lock().lock().await;
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(worker::WorkerCmd::HashObject {
                device_id: self.descriptor.id.clone(),
                object_id: entry.backend_handle.clone(),
                expected_size: entry.size_bytes,
                progress,
                cancel,
                reply: tx,
            })
            .await
            .map_err(|_| TransportError::Disconnected("WPD worker stopped".to_string()))?;
        rx.await
            .map_err(|_| TransportError::Disconnected("WPD worker dropped reply".to_string()))?
    }

    async fn delete_file(
        &self,
        entry: &RemoteEntry,
        token: DeleteToken,
    ) -> Result<(), TransportError> {
        validate_delete_token(&token, entry)?;
        let _guard = wpd_operation_lock().lock().await;
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(worker::WorkerCmd::DeleteObject {
                device_id: self.descriptor.id.clone(),
                object_id: entry.backend_handle.clone(),
                reply: tx,
            })
            .await
            .map_err(|_| TransportError::Disconnected("WPD worker stopped".to_string()))?;
        rx.await
            .map_err(|_| TransportError::Disconnected("WPD worker dropped reply".to_string()))?
    }

    async fn close(&self) -> Result<(), TransportError> {
        // Keep the active WPD PortableDevice session open in the singleton worker
        // so subsequent clicks avoid Open() + teardown overhead. Stale handles reconnect
        // automatically inside `with_reopen_on_stale`, and `close_all()` runs on app exit.
        Ok(())
    }
}
