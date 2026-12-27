use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use usb_sync_core::StateStore;
use usb_sync_core::transport::{DeviceTransport, RemoteEntry, ScanScope};
use usb_sync_sorter::{
    DedupeLookup, UsbMode, build_source_identity, classify_entry, is_excluded_path,
};

#[derive(Debug, Clone)]
pub struct DevicePreview {
    pub usb_mode: UsbMode,
    pub storage_accessible: bool,
    pub total_in_scope: u64,
    pub new_items: u64,
    pub scan_truncated: bool,
}

/// Performs a lightweight, bounded-time read-only preview scan so the toast notification
/// can report accurate mode + new item count without stalling on giant phones.
pub async fn inspect_device_preview(
    transport: Arc<dyn DeviceTransport>,
    store: &StateStore,
    destination: &std::path::Path,
    include_whatsapp_sent: bool,
    timeout: Duration,
    cancel: CancellationToken,
) -> DevicePreview {
    let device_id = transport.descriptor().id.0.clone();
    let lookup = store.device_scoped_lookup(&device_id, &destination.display().to_string());
    let usb_mode = transport
        .detect_mode()
        .await
        .unwrap_or(transport.descriptor().mode);
    let roots = transport.list_storage_roots().await.unwrap_or_default();
    if roots.is_empty() {
        return DevicePreview {
            usb_mode,
            storage_accessible: false,
            total_in_scope: 0,
            new_items: 0,
            scan_truncated: false,
        };
    }

    let (tx, mut rx) = mpsc::channel::<RemoteEntry>(256);
    let scope = ScanScope {
        mode: usb_mode,
        storage_ids: Vec::new(),
        include_whatsapp_sent,
        exclude_globs: Vec::new(),
    };
    let child_cancel = cancel.child_token();
    let t_scan = Arc::clone(&transport);
    let c_scan = child_cancel.clone();
    let scan_task = tokio::spawn(async move { t_scan.scan_files(scope, tx, c_scan).await });

    let mut total_in_scope = 0u64;
    let mut new_items = 0u64;
    let mut scan_truncated = false;
    let deadline = tokio::time::sleep(timeout);
    tokio::pin!(deadline);

    loop {
        tokio::select! {
            _ = &mut deadline => {
                child_cancel.cancel();
                scan_truncated = true;
                break;
            }
            _ = cancel.cancelled() => {
                child_cancel.cancel();
                scan_truncated = true;
                break;
            }
            maybe = rx.recv() => {
                let Some(entry) = maybe else {
                    break;
                };
                if is_excluded_path(&entry.logical_rel_path, include_whatsapp_sent) {
                    continue;
                }
                if !classify_entry(&entry, usb_mode).include_in_mode {
                    continue;
                }
                total_in_scope += 1;
                let source_id = build_source_identity(&entry);
                let synced = lookup
                    .is_source_synced(&source_id)
                    .unwrap_or(false);
                if !synced {
                    new_items += 1;
                }
            }
        }
    }
    // A producer awaiting a full channel cannot observe cancellation until the
    // receiver is dropped. Do not wait indefinitely for a stalled scan.
    drop(rx);
    let mut accessible = true;
    if scan_truncated {
        scan_task.abort();
    } else if !matches!(scan_task.await, Ok(Ok(_))) {
        scan_truncated = true;
        accessible = total_in_scope > 0;
    }

    DevicePreview {
        usb_mode,
        storage_accessible: accessible,
        total_in_scope,
        new_items,
        scan_truncated,
    }
}
