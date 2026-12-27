use crate::error::TransportError;
use crate::transport::wpd::{delete, enumerate, reader};
use crate::transport::{
    DeviceDescriptor, DeviceId, ProgressSink, PullResult, RemoteEntry, ScanScope, ScanStats,
    StorageRoot,
};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use windows::Win32::Devices::PortableDevices::IPortableDevice;
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};

pub enum WorkerCmd {
    ListDevices {
        reply: oneshot::Sender<Result<Vec<DeviceDescriptor>, TransportError>>,
    },
    OpenDevice {
        device_id: DeviceId,
        reply: oneshot::Sender<Result<DeviceDescriptor, TransportError>>,
    },
    ListStorages {
        device_id: DeviceId,
        reply: oneshot::Sender<Result<Vec<StorageRoot>, TransportError>>,
    },
    ScanFiles {
        device_id: DeviceId,
        scope: ScanScope,
        entry_tx: mpsc::Sender<RemoteEntry>,
        cancel: CancellationToken,
        reply: oneshot::Sender<Result<ScanStats, TransportError>>,
    },
    PullFile {
        device_id: DeviceId,
        object_id: String,
        expected_size: u64,
        dest_part_path: PathBuf,
        progress: ProgressSink,
        cancel: CancellationToken,
        reply: oneshot::Sender<Result<PullResult, TransportError>>,
    },
    PullThumbnail {
        device_id: DeviceId,
        object_id: String,
        dest_path: PathBuf,
        abort_flag: Option<Arc<AtomicBool>>,
        reply: oneshot::Sender<Result<Option<u64>, TransportError>>,
    },
    HashObject {
        device_id: DeviceId,
        object_id: String,
        expected_size: u64,
        progress: ProgressSink,
        cancel: CancellationToken,
        reply: oneshot::Sender<Result<[u8; 32], TransportError>>,
    },
    DeleteObject {
        device_id: DeviceId,
        object_id: String,
        reply: oneshot::Sender<Result<(), TransportError>>,
    },
    CloseDevice {
        device_id: DeviceId,
        reply: oneshot::Sender<()>,
    },
    CloseAll {
        reply: oneshot::Sender<()>,
    },
}

struct ComGuard;

impl Drop for ComGuard {
    fn drop(&mut self) {
        unsafe {
            CoUninitialize();
        }
    }
}

/// Spawns a dedicated OS thread initialized in COM MTA (`COINIT_MULTITHREADED`)
/// owning all `winmtp` / WPD COM interfaces.
pub fn spawn_wpd_worker() -> mpsc::Sender<WorkerCmd> {
    let (tx, mut rx) = mpsc::channel::<WorkerCmd>(64);
    std::thread::Builder::new()
        .name("wpd-com-worker".to_string())
        .spawn(move || {
            let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
            let _guard = hr.is_ok().then_some(ComGuard);
            let mut open_devices: HashMap<String, (IPortableDevice, DeviceDescriptor)> =
                HashMap::new();

            while let Some(cmd) = rx.blocking_recv() {
                match cmd {
                    WorkerCmd::ListDevices { reply } => {
                        let _ = reply.send(enumerate::enumerate_wpd_devices(&open_devices));
                    }
                    WorkerCmd::OpenDevice { device_id, reply } => {
                        // Reuse already-open session immediately (zero redundant MTP Open/scan).
                        if let Some((_, cached_desc)) = open_devices.get(&device_id.0) {
                            let _ = reply.send(Ok(cached_desc.clone()));
                            continue;
                        }
                        let raw_id = device_id.0.strip_prefix("wpd:").unwrap_or(&device_id.0);
                        let res = enumerate::open_com_device(raw_id).map(|(dev, desc)| {
                            open_devices.insert(device_id.0.clone(), (dev, desc.clone()));
                            desc
                        });
                        let _ = reply.send(res);
                    }
                    WorkerCmd::ListStorages { device_id, reply } => {
                        let res = with_reopen_on_stale(&mut open_devices, &device_id, |dev| {
                            enumerate::list_storage_roots(dev)
                        });
                        let _ = reply.send(res);
                    }
                    WorkerCmd::ScanFiles {
                        device_id,
                        scope,
                        entry_tx,
                        cancel,
                        reply,
                    } => {
                        let res = with_reopen_on_stale(&mut open_devices, &device_id, |dev| {
                            enumerate::scan_device_files(dev, &scope, &entry_tx, &cancel)
                        });
                        let _ = reply.send(res);
                    }
                    WorkerCmd::PullFile {
                        device_id,
                        object_id,
                        expected_size,
                        dest_part_path,
                        progress,
                        cancel,
                        reply,
                    } => {
                        let res = with_reopen_on_stale(&mut open_devices, &device_id, |dev| {
                            reader::pull_object_to_file(
                                dev,
                                &object_id,
                                expected_size,
                                &dest_part_path,
                                &progress,
                                &cancel,
                            )
                        });
                        let _ = reply.send(res);
                    }
                    WorkerCmd::PullThumbnail {
                        device_id,
                        object_id,
                        dest_path,
                        abort_flag,
                        reply,
                    } => {
                        let res = with_reopen_on_stale(&mut open_devices, &device_id, |dev| {
                            reader::pull_object_thumbnail(
                                dev,
                                &object_id,
                                &dest_path,
                                abort_flag.as_deref(),
                            )
                        });
                        let _ = reply.send(res);
                    }
                    WorkerCmd::HashObject {
                        device_id,
                        object_id,
                        expected_size,
                        progress,
                        cancel,
                        reply,
                    } => {
                        let res = with_reopen_on_stale(&mut open_devices, &device_id, |dev| {
                            reader::hash_object_blake3(
                                dev,
                                &object_id,
                                expected_size,
                                &progress,
                                &cancel,
                            )
                        });
                        let _ = reply.send(res);
                    }
                    WorkerCmd::DeleteObject {
                        device_id,
                        object_id,
                        reply,
                    } => {
                        let res = with_reopen_on_stale(&mut open_devices, &device_id, |dev| {
                            delete::delete_wpd_object(dev, &object_id)
                        });
                        let _ = reply.send(res);
                    }
                    WorkerCmd::CloseDevice { device_id, reply } => {
                        close_and_remove(&mut open_devices, &device_id.0);
                        let _ = reply.send(());
                    }
                    WorkerCmd::CloseAll { reply } => {
                        for (_, (dev, _)) in open_devices.drain() {
                            unsafe {
                                let _ = dev.Close();
                            }
                            drop(dev);
                        }
                        let _ = reply.send(());
                    }
                }
            }
        })
        .expect("failed to spawn WPD COM worker thread");
    tx
}

fn close_and_remove(
    cache: &mut HashMap<String, (IPortableDevice, DeviceDescriptor)>,
    key: &str,
) {
    if let Some((dev, _)) = cache.remove(key) {
        unsafe {
            let _ = dev.Close();
        }
        drop(dev);
    }
}

fn is_stale_or_disconnected(err: &TransportError) -> bool {
    match err {
        TransportError::Disconnected(_) => true,
        TransportError::Protocol { message, .. } => {
            // E_HANDLE, ERROR_NOT_READY, ERROR_GEN_FAILURE, ERROR_DEVICE_NOT_CONNECTED,
            // RPC_S_SERVER_UNAVAILABLE, ERROR_WPD_DEVICE_IS_HUNG
            message.contains("0x80070006")
                || message.contains("0x80070015")
                || message.contains("0x8007001F")
                || message.contains("0x8007048F")
                || message.contains("0x800706BA")
                || message.contains("0x80042006")
        }
        _ => false,
    }
}

fn get_or_open<'a>(
    cache: &'a mut HashMap<String, (IPortableDevice, DeviceDescriptor)>,
    device_id: &DeviceId,
) -> Result<&'a IPortableDevice, TransportError> {
    if !cache.contains_key(&device_id.0) {
        let raw_id = device_id.0.strip_prefix("wpd:").unwrap_or(&device_id.0);
        let (dev, desc) = enumerate::open_com_device(raw_id)?;
        cache.insert(device_id.0.clone(), (dev, desc));
    }
    Ok(&cache.get(&device_id.0).expect("just inserted").0)
}

/// Runs a WPD operation on the persistent cached `IPortableDevice` handle;
/// only tears down and reconnects once if Windows reports a stale/disconnected handle.
fn with_reopen_on_stale<T>(
    cache: &mut HashMap<String, (IPortableDevice, DeviceDescriptor)>,
    device_id: &DeviceId,
    mut op: impl FnMut(&IPortableDevice) -> Result<T, TransportError>,
) -> Result<T, TransportError> {
    let first = {
        let dev = get_or_open(cache, device_id)?;
        op(dev)
    };
    match first {
        Err(ref err) if is_stale_or_disconnected(err) => {
            tracing::debug!(device = %device_id, error = %err, "WPD handle stale/disconnected; reopening once");
            close_and_remove(cache, &device_id.0);
            let dev = get_or_open(cache, device_id)?;
            op(dev)
        }
        other => other,
    }
}
