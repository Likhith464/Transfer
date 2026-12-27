pub mod cli_fallback;
pub mod client;
pub mod sync_proto;

use crate::error::TransportError;
use crate::transport::{
    AuthState, DeleteToken, DeviceDescriptor, DeviceEvent, DeviceId, DeviceTransport, ProgressSink,
    PullResult, RemoteEntry, ResumeCapability, ScanScope, ScanStats, StorageRoot, TransferProgress,
    TransportCapabilities, TransportKind, TransportProvider, UsbMode, validate_delete_token,
};
use async_trait::async_trait;
use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::fs::OpenOptions;
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufWriter};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use usb_sync_sorter::should_prune_dir;

pub struct AdbProvider {
    addr: SocketAddr,
    adb_bin: Option<PathBuf>,
}

impl AdbProvider {
    pub fn new(explicit_adb: Option<PathBuf>) -> Self {
        let addr: SocketAddr = client::DEFAULT_ADB_ADDR
            .parse()
            .expect("valid default ADB addr");
        let adb_bin = cli_fallback::locate_adb_binary(explicit_adb.as_deref());
        Self { addr, adb_bin }
    }

    pub fn is_available(&self) -> bool {
        self.adb_bin.is_some()
    }

    async fn ensure_ready(&self) -> Result<(), TransportError> {
        if client::connect(self.addr).await.is_ok() {
            return Ok(());
        }
        if let Some(ref bin) = self.adb_bin {
            cli_fallback::ensure_server_running(bin).await?;
            tokio::time::sleep(Duration::from_millis(250)).await;
            return Ok(());
        }
        Err(TransportError::Unsupported(
            "ADB server not running and adb.exe not found on PATH or Android SDK".to_string(),
        ))
    }
}

#[async_trait]
impl TransportProvider for AdbProvider {
    fn kind(&self) -> TransportKind {
        TransportKind::Adb
    }

    async fn list_devices(&self) -> Result<Vec<DeviceDescriptor>, TransportError> {
        self.ensure_ready().await?;
        let mut stream = client::connect(self.addr).await?;
        client::send_request(&mut stream, "host:devices-l").await?;
        client::read_status(&mut stream).await?;
        let raw = client::read_len_prefixed_string(&mut stream).await?;
        Ok(parse_devices_long(&raw))
    }

    async fn watch_events(
        &self,
        tx: mpsc::Sender<DeviceEvent>,
        cancel: CancellationToken,
    ) -> Result<(), TransportError> {
        let mut last_states: HashMap<String, AuthState> = HashMap::new();

        loop {
            if cancel.is_cancelled() {
                return Ok(());
            }
            if let Err(err) = self.ensure_ready().await {
                tracing::debug!(error = %err, "ADB unavailable for watch_events; retrying");
                tokio::select! {
                    _ = cancel.cancelled() => return Ok(()),
                    _ = tokio::time::sleep(Duration::from_secs(3)) => continue,
                }
            }

            let mut stream = match client::connect(self.addr).await {
                Ok(s) => s,
                Err(_) => {
                    tokio::select! {
                        _ = cancel.cancelled() => return Ok(()),
                        _ = tokio::time::sleep(Duration::from_secs(2)) => continue,
                    }
                }
            };
            if client::send_request(&mut stream, "host:track-devices")
                .await
                .is_err()
                || client::read_status(&mut stream).await.is_err()
            {
                tokio::select! {
                    _ = cancel.cancelled() => return Ok(()),
                    _ = tokio::time::sleep(Duration::from_secs(2)) => continue,
                }
            }

            loop {
                let frame = tokio::select! {
                    _ = cancel.cancelled() => return Ok(()),
                    res = client::read_len_prefixed_string(&mut stream) => res,
                };
                let Ok(raw) = frame else {
                    break;
                };
                let current = parse_devices_short(&raw);
                let mut seen = std::collections::HashSet::new();
                let now = jiff::Timestamp::now().as_second();

                for mut dev in current {
                    seen.insert(dev.serial_or_hw_id.clone());
                    let prev = last_states.insert(dev.serial_or_hw_id.clone(), dev.auth_state);
                    if prev != Some(dev.auth_state) {
                        // Enrich display name once device becomes Ready.
                        if dev.auth_state == AuthState::Ready {
                            if let Ok(list) = self.list_devices().await {
                                if let Some(full) = list
                                    .into_iter()
                                    .find(|d| d.serial_or_hw_id == dev.serial_or_hw_id)
                                {
                                    dev = full;
                                }
                            }
                        }
                        let _ = tx
                            .send(DeviceEvent {
                                device: dev,
                                previous_auth: prev,
                                timestamp_epoch: now,
                            })
                            .await;
                    }
                }

                // Emit Disconnected for vanished serials.
                let vanished: Vec<String> = last_states
                    .keys()
                    .filter(|s| !seen.contains(*s))
                    .cloned()
                    .collect();
                for serial in vanished {
                    let prev = last_states.remove(&serial);
                    let _ = tx
                        .send(DeviceEvent {
                            device: DeviceDescriptor {
                                id: DeviceId(format!("adb:{serial}")),
                                serial_or_hw_id: serial.clone(),
                                display_name: serial,
                                manufacturer: None,
                                model: None,
                                transport: TransportKind::Adb,
                                mode: UsbMode::Adb,
                                auth_state: AuthState::Disconnected,
                                device_kind: None,
                                status_message: None,
                            },
                            previous_auth: prev,
                            timestamp_epoch: now,
                        })
                        .await;
                }
            }
        }
    }

    async fn open(&self, device_id: &DeviceId) -> Result<Arc<dyn DeviceTransport>, TransportError> {
        let devices = self.list_devices().await?;
        let found = devices
            .into_iter()
            .find(|d| d.id == *device_id || d.serial_or_hw_id == device_id.0)
            .ok_or_else(|| TransportError::DeviceNotFound(device_id.0.clone()))?;
        if found.auth_state != AuthState::Ready {
            return Err(TransportError::Unauthorized(found.display_name));
        }
        Ok(Arc::new(AdbTransport {
            addr: self.addr,
            adb_bin: self.adb_bin.clone(),
            descriptor: found,
        }))
    }
}

pub struct AdbTransport {
    addr: SocketAddr,
    adb_bin: Option<PathBuf>,
    descriptor: DeviceDescriptor,
}

impl AdbTransport {
    fn serial(&self) -> &str {
        &self.descriptor.serial_or_hw_id
    }

    async fn pull_exact_offset(
        &self,
        remote_path: &str,
        dest_part_path: &Path,
        resume_offset: u64,
        expected_size: u64,
        progress: &ProgressSink,
        cancel: &CancellationToken,
    ) -> Result<u64, TransportError> {
        // 1-indexed tail byte offset streams remaining bytes over the ADB socket without pulling twice.
        let cmd = format!(
            "tail -c +{} -- {}",
            resume_offset + 1,
            cli_fallback::shell_quote(remote_path)
        );
        let mut stream =
            client::open_device_service(self.addr, self.serial(), &format!("exec:{cmd}")).await?;
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(dest_part_path)
            .await?;
        let mut writer = BufWriter::with_capacity(1024 * 1024, file);

        let mut buf = vec![0u8; 1024 * 1024];
        let mut total = resume_offset;
        loop {
            if cancel.is_cancelled() {
                return Err(TransportError::Cancelled);
            }
            let n = stream.read(&mut buf).await?;
            if n == 0 {
                break;
            }
            writer.write_all(&buf[..n]).await?;
            total += n as u64;
            progress(TransferProgress {
                bytes_done: total,
                total_bytes: expected_size,
                resumed_from: resume_offset,
            });
        }
        writer.flush().await?;
        Ok(total)
    }
}

#[async_trait]
impl DeviceTransport for AdbTransport {
    fn descriptor(&self) -> &DeviceDescriptor {
        &self.descriptor
    }

    fn capabilities(&self) -> TransportCapabilities {
        TransportCapabilities {
            resume: ResumeCapability::ExactByteOffset,
            supports_delete: true,
            supports_streaming_read: true,
            supports_remote_blake3: false,
            stable_object_ids: true,
            recommended_concurrency: 2,
        }
    }

    async fn detect_mode(&self) -> Result<UsbMode, TransportError> {
        Ok(UsbMode::Adb)
    }

    async fn list_storage_roots(&self) -> Result<Vec<StorageRoot>, TransportError> {
        let mut roots = vec![StorageRoot {
            storage_id: "primary".to_string(),
            label: "Internal shared storage".to_string(),
            root_handle: "/sdcard".to_string(),
            total_bytes: None,
            free_bytes: None,
        }];

        // Best-effort discovery of removable SD cards under /storage/<XXXX-XXXX>.
        if let Ok(mut sync) = sync_proto::open_sync_stream(self.addr, self.serial()).await {
            if let Ok(entries) = sync_proto::sync_list(&mut sync, "/storage").await {
                for e in entries {
                    if e.is_dir() && e.name != "emulated" && e.name != "self" {
                        roots.push(StorageRoot {
                            storage_id: e.name.clone(),
                            label: format!("External storage ({})", e.name),
                            root_handle: format!("/storage/{}", e.name),
                            total_bytes: None,
                            free_bytes: None,
                        });
                    }
                }
            }
            sync_proto::sync_quit(&mut sync).await;
        }
        Ok(roots)
    }

    async fn scan_files(
        &self,
        scope: ScanScope,
        tx: mpsc::Sender<RemoteEntry>,
        cancel: CancellationToken,
    ) -> Result<ScanStats, TransportError> {
        let roots = self.list_storage_roots().await?;
        let mut sync = sync_proto::open_sync_stream(self.addr, self.serial()).await?;
        let mut stats = ScanStats::default();

        for root in roots {
            if !scope.storage_ids.is_empty() && !scope.storage_ids.contains(&root.storage_id) {
                continue;
            }
            let mut queue = VecDeque::new();
            queue.push_back(String::new());

            while let Some(rel_dir) = queue.pop_front() {
                if cancel.is_cancelled() {
                    sync_proto::sync_quit(&mut sync).await;
                    return Err(TransportError::Cancelled);
                }
                if should_prune_dir(&rel_dir, scope.include_whatsapp_sent) {
                    continue;
                }
                let abs_dir = if rel_dir.is_empty() {
                    root.root_handle.clone()
                } else {
                    format!("{}/{}", root.root_handle, rel_dir)
                };
                stats.dirs_visited += 1;
                let children = match sync_proto::sync_list(&mut sync, &abs_dir).await {
                    Ok(c) => c,
                    Err(err) => {
                        tracing::debug!(dir = %abs_dir, error = %err, "ADB LIST skipped");
                        stats.skipped_unreadable += 1;
                        continue;
                    }
                };

                for child in children {
                    let child_rel = if rel_dir.is_empty() {
                        child.name.clone()
                    } else {
                        format!("{rel_dir}/{}", child.name)
                    };
                    if child.is_dir() {
                        if !should_prune_dir(&child_rel, scope.include_whatsapp_sent) {
                            queue.push_back(child_rel);
                        }
                    } else if child.is_file() {
                        let abs_path = format!("{}/{}", root.root_handle, child_rel);
                        stats.files_discovered += 1;
                        stats.total_bytes += child.size;
                        let entry = RemoteEntry {
                            storage_id: root.storage_id.clone(),
                            logical_rel_path: child_rel,
                            backend_handle: abs_path,
                            file_name: child.name,
                            size_bytes: child.size,
                            modified_at_epoch: if child.mtime > 0 {
                                Some(child.mtime)
                            } else {
                                None
                            },
                            mime_hint: None,
                        };
                        if tx.send(entry).await.is_err() {
                            sync_proto::sync_quit(&mut sync).await;
                            return Ok(stats);
                        }
                    }
                }
            }
        }

        sync_proto::sync_quit(&mut sync).await;
        Ok(stats)
    }

    async fn pull_file(
        &self,
        entry: &RemoteEntry,
        dest_part_path: &Path,
        resume_offset: u64,
        progress: ProgressSink,
        cancel: CancellationToken,
    ) -> Result<PullResult, TransportError> {
        if resume_offset > 0 && resume_offset < entry.size_bytes {
            match self
                .pull_exact_offset(
                    &entry.backend_handle,
                    dest_part_path,
                    resume_offset,
                    entry.size_bytes,
                    &progress,
                    &cancel,
                )
                .await
            {
                Ok(final_offset) if final_offset == entry.size_bytes => {
                    return Ok(PullResult {
                        bytes_written: final_offset - resume_offset,
                        final_offset,
                        stream_blake3: None,
                    });
                }
                Ok(_) => {
                    tracing::debug!(file = %entry.logical_rel_path, "offset resume short read; restarting full RECV");
                }
                Err(TransportError::Cancelled) => return Err(TransportError::Cancelled),
                Err(err) => {
                    tracing::debug!(file = %entry.logical_rel_path, error = %err, "offset resume failed; restarting full RECV");
                }
            }
        }

        let mut sync = sync_proto::open_sync_stream(self.addr, self.serial()).await?;
        let res = sync_proto::sync_recv_to_file(
            &mut sync,
            &entry.backend_handle,
            dest_part_path,
            entry.size_bytes,
            &progress,
            &cancel,
        )
        .await;
        sync_proto::sync_quit(&mut sync).await;
        let (written, stream_blake3) = match res {
            Ok((w, hash)) => (w, Some(hash)),
            Err(TransportError::Cancelled) => return Err(TransportError::Cancelled),
            Err(sync_err) => {
                if let Some(ref bin) = self.adb_bin {
                    tracing::debug!(
                        file = %entry.logical_rel_path,
                        error = %sync_err,
                        "ADB sync RECV failed; falling back to adb.exe pull"
                    );
                    let w = cli_fallback::adb_pull_file(
                        bin,
                        self.serial(),
                        &entry.backend_handle,
                        dest_part_path,
                    )
                    .await
                    .map_err(|fb_err| TransportError::Protocol {
                        backend: "adb",
                        message: format!("{sync_err}; fallback {fb_err}"),
                    })?;
                    (w, None)
                } else {
                    return Err(sync_err);
                }
            }
        };
        Ok(PullResult {
            bytes_written: written,
            final_offset: written,
            stream_blake3,
        })
    }

    async fn compute_source_blake3(
        &self,
        entry: &RemoteEntry,
        progress: ProgressSink,
        cancel: CancellationToken,
    ) -> Result<[u8; 32], TransportError> {
        let mut sync = sync_proto::open_sync_stream(self.addr, self.serial()).await?;
        let res = sync_proto::sync_recv_blake3(
            &mut sync,
            &entry.backend_handle,
            entry.size_bytes,
            &progress,
            &cancel,
        )
        .await;
        sync_proto::sync_quit(&mut sync).await;
        res
    }

    async fn delete_file(
        &self,
        entry: &RemoteEntry,
        token: DeleteToken,
    ) -> Result<(), TransportError> {
        validate_delete_token(&token, entry)?;
        let mut sync = sync_proto::open_sync_stream(self.addr, self.serial()).await?;
        let pre = sync_proto::sync_stat(&mut sync, &entry.backend_handle).await?;
        sync_proto::sync_quit(&mut sync).await;

        let Some(meta) = pre else {
            // Already absent (idempotent recovery from delete_pending crash).
            return Ok(());
        };
        if meta.size != entry.size_bytes {
            return Err(TransportError::Protocol {
                backend: "adb",
                message: format!(
                    "refusing delete: remote file size changed ({} != {})",
                    meta.size, entry.size_bytes
                ),
            });
        }

        let cmd = format!(
            "rm -f -- {}",
            cli_fallback::shell_quote(&entry.backend_handle)
        );
        let _ = client::exec_shell_text(self.addr, self.serial(), &cmd).await?;

        // Confirm removal via STAT.
        let mut sync = sync_proto::open_sync_stream(self.addr, self.serial()).await?;
        let post = sync_proto::sync_stat(&mut sync, &entry.backend_handle).await?;
        sync_proto::sync_quit(&mut sync).await;
        if post.is_some() {
            return Err(TransportError::PermissionDenied(format!(
                "file still present after rm: {}",
                entry.backend_handle
            )));
        }
        Ok(())
    }

    async fn close(&self) -> Result<(), TransportError> {
        Ok(())
    }
}

fn parse_auth(state: &str) -> AuthState {
    match state {
        "device" => AuthState::Ready,
        "unauthorized" => AuthState::Unauthorized,
        "authorizing" => AuthState::Authorizing,
        "offline" => AuthState::Offline,
        _ => AuthState::Offline,
    }
}

fn parse_devices_short(raw: &str) -> Vec<DeviceDescriptor> {
    let mut out = Vec::new();
    for line in raw.lines() {
        let mut parts = line.split_whitespace();
        let (Some(serial), Some(state)) = (parts.next(), parts.next()) else {
            continue;
        };
        out.push(DeviceDescriptor {
            id: DeviceId(format!("adb:{serial}")),
            serial_or_hw_id: serial.to_string(),
            display_name: serial.to_string(),
            manufacturer: None,
            model: None,
            transport: TransportKind::Adb,
            mode: UsbMode::Adb,
            auth_state: parse_auth(state),
            device_kind: None,
            status_message: None,
        });
    }
    out
}

fn parse_devices_long(raw: &str) -> Vec<DeviceDescriptor> {
    let mut out = Vec::new();
    for line in raw.lines() {
        let mut parts = line.split_whitespace();
        let (Some(serial), Some(state)) = (parts.next(), parts.next()) else {
            continue;
        };
        let mut model: Option<String> = None;
        let mut device_code: Option<String> = None;
        for token in parts {
            if let Some(m) = token.strip_prefix("model:") {
                model = Some(m.replace('_', " "));
            } else if let Some(d) = token.strip_prefix("device:") {
                device_code = Some(d.to_string());
            }
        }
        let display_name = model
            .clone()
            .or(device_code)
            .unwrap_or_else(|| serial.to_string());
        out.push(DeviceDescriptor {
            id: DeviceId(format!("adb:{serial}")),
            serial_or_hw_id: serial.to_string(),
            display_name,
            manufacturer: None,
            model,
            transport: TransportKind::Adb,
            mode: UsbMode::Adb,
            auth_state: parse_auth(state),
            device_kind: None,
            status_message: None,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_adb_devices_long_and_short_output() {
        let long = "R5CR123456X device product:dm3q model:SM_S918B device:dm3q transport_id:4\n\
                    ZY22ABCDEF unauthorized transport_id:5\n";
        let devs = parse_devices_long(long);
        assert_eq!(devs.len(), 2);
        assert_eq!(devs[0].id.0, "adb:R5CR123456X");
        assert_eq!(devs[0].display_name, "SM S918B");
        assert_eq!(devs[0].auth_state, AuthState::Ready);
        assert_eq!(devs[0].mode, UsbMode::Adb);
        assert_eq!(devs[1].auth_state, AuthState::Unauthorized);

        let short = "R5CR123456X\tdevice\nOLD123\toffline\n";
        let sdevs = parse_devices_short(short);
        assert_eq!(sdevs.len(), 2);
        assert_eq!(sdevs[0].auth_state, AuthState::Ready);
        assert_eq!(sdevs[1].auth_state, AuthState::Offline);
    }

    #[test]
    fn quotes_posix_paths_safely() {
        assert_eq!(
            cli_fallback::shell_quote("/sdcard/DCIM/Bob's Photo (1).jpg"),
            "'/sdcard/DCIM/Bob'\\''s Photo (1).jpg'"
        );
    }
}
