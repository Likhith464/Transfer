use async_trait::async_trait;
use std::collections::{HashMap, HashSet};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::Path;
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use usb_sync_core::transport::{
    AuthState, DeleteToken, DeviceDescriptor, DeviceId, DeviceTransport, ProgressSink, PullResult,
    ResumeCapability, ScanScope, ScanStats, StorageRoot, TransportCapabilities, TransportKind,
    TransportProvider,
};
use usb_sync_core::{EngineConfig, StateStore, SyncEngine, TransferMode, TransportError};
use usb_sync_sorter::{RemoteEntry, UsbMode};

struct MockDevice {
    desc: DeviceDescriptor,
    files: Mutex<HashMap<String, Vec<u8>>>,
    deleted: Mutex<HashSet<String>>,
    scan_calls: Mutex<usize>,
    verify_calls: Mutex<usize>,
    /// Optional byte cap on the next `pull_file` call to simulate USB cable yank.
    fail_after_bytes: Mutex<Option<usize>>,
    /// Optional bit-flip during `compute_source_blake3` to verify Cut refuses deletion.
    corrupt_source_verify: Mutex<bool>,
    resume: ResumeCapability,
}

#[async_trait]
impl DeviceTransport for MockDevice {
    fn descriptor(&self) -> &DeviceDescriptor {
        &self.desc
    }

    fn capabilities(&self) -> TransportCapabilities {
        TransportCapabilities {
            resume: self.resume,
            supports_delete: true,
            supports_streaming_read: true,
            supports_remote_blake3: false,
            stable_object_ids: true,
            recommended_concurrency: 1,
        }
    }

    async fn detect_mode(&self) -> Result<UsbMode, TransportError> {
        Ok(self.desc.mode)
    }

    async fn list_storage_roots(&self) -> Result<Vec<StorageRoot>, TransportError> {
        Ok(vec![StorageRoot {
            storage_id: "primary".to_string(),
            label: "Internal".to_string(),
            root_handle: "/sdcard".to_string(),
            total_bytes: Some(1_000_000),
            free_bytes: Some(500_000),
        }])
    }

    async fn scan_files(
        &self,
        _scope: ScanScope,
        tx: mpsc::Sender<RemoteEntry>,
        _cancel: CancellationToken,
    ) -> Result<ScanStats, TransportError> {
        *self.scan_calls.lock().unwrap() += 1;
        let entries: Vec<RemoteEntry> = self
            .files
            .lock()
            .unwrap()
            .iter()
            .map(|(path, bytes)| RemoteEntry {
                storage_id: "primary".to_string(),
                logical_rel_path: path.clone(),
                backend_handle: format!("/sdcard/{path}"),
                file_name: path.rsplit('/').next().unwrap_or(path).to_string(),
                size_bytes: bytes.len() as u64,
                modified_at_epoch: Some(1_766_800_000),
                mime_hint: None,
            })
            .collect();
        let mut stats = ScanStats::default();
        for e in entries {
            stats.files_discovered += 1;
            stats.total_bytes += e.size_bytes;
            let _ = tx.send(e).await;
        }
        Ok(stats)
    }

    async fn pull_file(
        &self,
        entry: &RemoteEntry,
        dest_part_path: &Path,
        resume_offset: u64,
        _progress: ProgressSink,
        _cancel: CancellationToken,
    ) -> Result<PullResult, TransportError> {
        let data = self
            .files
            .lock()
            .unwrap()
            .get(&entry.logical_rel_path)
            .cloned()
            .ok_or_else(|| TransportError::RemoteNotFound(entry.logical_rel_path.clone()))?;

        let fail_cap = self.fail_after_bytes.lock().unwrap().take();
        let start = if self.resume == ResumeCapability::ExactByteOffset {
            resume_offset as usize
        } else {
            0
        };
        let end = match fail_cap {
            Some(cap) => (start + cap).min(data.len()),
            None => data.len(),
        };

        let mut file = if start > 0 {
            OpenOptions::new()
                .create(true)
                .append(true)
                .open(dest_part_path)?
        } else {
            OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(dest_part_path)?
        };
        file.write_all(&data[start..end])?;
        file.flush()?;

        if fail_cap.is_some() && end < data.len() {
            return Err(TransportError::Disconnected(
                "simulated USB yank".to_string(),
            ));
        }

        Ok(PullResult {
            bytes_written: (end - start) as u64,
            final_offset: end as u64,
            stream_blake3: None,
        })
    }

    async fn compute_source_blake3(
        &self,
        entry: &RemoteEntry,
        _progress: ProgressSink,
        _cancel: CancellationToken,
    ) -> Result<[u8; 32], TransportError> {
        *self.verify_calls.lock().unwrap() += 1;
        let mut data = self
            .files
            .lock()
            .unwrap()
            .get(&entry.logical_rel_path)
            .cloned()
            .ok_or_else(|| TransportError::RemoteNotFound(entry.logical_rel_path.clone()))?;
        if *self.corrupt_source_verify.lock().unwrap() && !data.is_empty() {
            data[0] ^= 0xFF;
        }
        Ok(*blake3::hash(&data).as_bytes())
    }

    async fn delete_file(
        &self,
        entry: &RemoteEntry,
        _token: DeleteToken,
    ) -> Result<(), TransportError> {
        self.files.lock().unwrap().remove(&entry.logical_rel_path);
        self.deleted
            .lock()
            .unwrap()
            .insert(entry.logical_rel_path.clone());
        Ok(())
    }

    async fn close(&self) -> Result<(), TransportError> {
        Ok(())
    }
}

fn make_mock(files: HashMap<String, Vec<u8>>) -> Arc<MockDevice> {
    Arc::new(MockDevice {
        desc: DeviceDescriptor {
            id: DeviceId("adb:MOCK001".to_string()),
            serial_or_hw_id: "MOCK001".to_string(),
            display_name: "Mock Android".to_string(),
            manufacturer: Some("Test".to_string()),
            model: Some("Phone".to_string()),
            transport: TransportKind::Adb,
            mode: UsbMode::Adb,
            auth_state: AuthState::Ready,
            device_kind: None,
            status_message: None,
        },
        files: Mutex::new(files),
        deleted: Mutex::new(HashSet::new()),
        scan_calls: Mutex::new(0),
        verify_calls: Mutex::new(0),
        fail_after_bytes: Mutex::new(None),
        corrupt_source_verify: Mutex::new(false),
        resume: ResumeCapability::ExactByteOffset,
    })
}

#[tokio::test]
async fn dry_run_leaves_dest_and_phone_untouched() {
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("dest");
    let store = StateStore::open(&tmp.path().join("state.db")).unwrap();

    let mut files = HashMap::new();
    files.insert(
        "DCIM/Camera/IMG_20261227_100000.jpg".to_string(),
        b"hello-photo".to_vec(),
    );
    let dev = make_mock(files);

    let mut cfg = EngineConfig::new(dest.clone());
    cfg.staging_dir = tmp.path().join("staging");
    cfg.transfer_mode = TransferMode::Cut;
    cfg.dry_run = true;

    let report = SyncEngine::new(store, cfg)
        .run(dev.clone(), None, CancellationToken::new())
        .await
        .unwrap();

    assert!(report.dry_run);
    assert_eq!(report.plan.summary.to_copy, 1);
    assert!(!dest.exists());
    assert!(dev.deleted.lock().unwrap().is_empty());
    assert_eq!(dev.files.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn resumes_after_mid_stream_disconnect_and_deduplicates_second_file() {
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("dest");
    let store = StateStore::open(&tmp.path().join("state.db")).unwrap();

    let payload = vec![42u8; 4096];
    let mut files = HashMap::new();
    files.insert(
        "DCIM/Camera/IMG_20261227_100000.jpg".to_string(),
        payload.clone(),
    );
    let dev = make_mock(files);
    *dev.fail_after_bytes.lock().unwrap() = Some(1500);

    let mut cfg = EngineConfig::new(dest.clone());
    cfg.staging_dir = tmp.path().join("staging");

    // First run disconnects after 1500 bytes (< 4 MiB); verify exact byte checkpoint persisted!
    let r1 = SyncEngine::new(store.clone(), cfg.clone())
        .run(dev.clone(), None, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(r1.status, "interrupted");
    assert_eq!(r1.files_copied, 0);
    let pending = store
        .list_incomplete_transfers(Some(&dev.desc.id.0))
        .unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].bytes_transferred, 1500);

    // Add duplicate content under a second name, then reconnect and resume.
    dev.files.lock().unwrap().insert(
        "DCIM/Camera/IMG_20261227_100001_dup.jpg".to_string(),
        payload,
    );

    let r2 = SyncEngine::new(store, cfg)
        .run(dev, None, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(r2.status, "completed");
    assert_eq!(r2.files_copied, 1);
    assert_eq!(r2.files_deduped, 1);
}

#[tokio::test]
async fn cut_mode_preserves_source_on_hash_mismatch_and_deletes_on_match() {
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("dest");
    let store = StateStore::open(&tmp.path().join("state.db")).unwrap();

    let mut files = HashMap::new();
    files.insert(
        "DCIM/Camera/IMG_20261227_120000.jpg".to_string(),
        b"verify-me-bytes".to_vec(),
    );
    let dev = make_mock(files);
    *dev.corrupt_source_verify.lock().unwrap() = true;

    let mut cfg = EngineConfig::new(dest.clone());
    cfg.staging_dir = tmp.path().join("staging");
    cfg.transfer_mode = TransferMode::Cut;

    // Hash mismatch MUST abort deletion.
    let r_bad = SyncEngine::new(store.clone(), cfg.clone())
        .run(dev.clone(), None, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(r_bad.files_deleted, 0);
    assert_eq!(r_bad.files_failed, 1);
    assert!(dev.deleted.lock().unwrap().is_empty());
    assert_eq!(dev.files.lock().unwrap().len(), 1);
    assert!(!store.find_delete_audit_failures(10).unwrap().is_empty());

    // Now clear the simulated source read corruption and add a second file.
    // Run 2 safely retries the previously-failed item (now verified clean) AND cuts the new file.
    *dev.corrupt_source_verify.lock().unwrap() = false;
    dev.files.lock().unwrap().insert(
        "DCIM/Camera/IMG_20261227_120001.jpg".to_string(),
        b"clean-cut-bytes".to_vec(),
    );
    let r_ok = SyncEngine::new(store, cfg)
        .run(dev.clone(), None, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(r_ok.files_deleted, 2);
    assert!(
        dev.deleted
            .lock()
            .unwrap()
            .contains("DCIM/Camera/IMG_20261227_120000.jpg")
    );
    assert!(
        dev.deleted
            .lock()
            .unwrap()
            .contains("DCIM/Camera/IMG_20261227_120001.jpg")
    );
    assert!(dev.files.lock().unwrap().is_empty());
}

#[tokio::test]
async fn ptp_mode_restricts_scope_and_copy_mode_is_strictly_read_only() {
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("dest");
    let store = StateStore::open(&tmp.path().join("state.db")).unwrap();

    let mut files = HashMap::new();
    files.insert(
        "DCIM/Camera/IMG_20261227_090000.jpg".to_string(),
        b"ptp-photo".to_vec(),
    );
    files.insert(
        "Documents/contract.pdf".to_string(),
        b"not-for-ptp".to_vec(),
    );
    files.insert(
        "WhatsApp/Media/WhatsApp Documents/report.docx".to_string(),
        b"not-for-ptp-2".to_vec(),
    );

    let dev = Arc::new(MockDevice {
        desc: DeviceDescriptor {
            id: DeviceId("wpd:PTP001".to_string()),
            serial_or_hw_id: "PTP001".to_string(),
            display_name: "PTP Phone".to_string(),
            manufacturer: None,
            model: None,
            transport: TransportKind::WpdPtp,
            mode: UsbMode::PhotoTransferPtp,
            auth_state: AuthState::Ready,
            device_kind: None,
            status_message: None,
        },
        files: Mutex::new(files),
        deleted: Mutex::new(HashSet::new()),
        scan_calls: Mutex::new(0),
        verify_calls: Mutex::new(0),
        fail_after_bytes: Mutex::new(None),
        corrupt_source_verify: Mutex::new(false),
        resume: ResumeCapability::PerFileRestart,
    });

    let mut cfg = EngineConfig::new(dest.clone());
    cfg.staging_dir = tmp.path().join("staging");
    cfg.transfer_mode = TransferMode::Copy;

    let report = SyncEngine::new(store, cfg)
        .run(dev.clone(), None, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(report.files_copied, 1);
    assert_eq!(report.plan.summary.skipped_out_of_scope, 2);
    assert_eq!(*dev.verify_calls.lock().unwrap(), 0);
    assert!(dev.deleted.lock().unwrap().is_empty());
    assert!(
        dest.join("Media/2026/12 - December/Photos/IMG_20261227_090000.jpg")
            .exists()
    );
    assert!(!dest.join("Documents/contract.pdf").exists());
}

#[tokio::test]
async fn limit_flag_truncates_plan_before_disk_check_and_plan_ready() {
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("dest");
    let store = StateStore::open(&tmp.path().join("state.db")).unwrap();

    let mut files = HashMap::new();
    files.insert(
        "DCIM/Camera/IMG_20261227_090001.jpg".to_string(),
        vec![1u8; 1000],
    );
    files.insert(
        "DCIM/Camera/IMG_20261227_090002.jpg".to_string(),
        vec![2u8; 1000],
    );
    files.insert(
        "DCIM/Camera/IMG_20261227_090003.jpg".to_string(),
        vec![3u8; 1000],
    );
    files.insert(
        "DCIM/Camera/VID_20261227_090004.mp4".to_string(),
        vec![9u8; 50_000],
    ); // skipped by max-size
    let dev = make_mock(files);

    // 1. Without --limit (even with max_file_size = 5000), 3000 bytes + 2 GiB buffer > 2 GiB + 1500 -> MUST abort!
    let mut cfg = EngineConfig::new(dest.clone());
    cfg.staging_dir = tmp.path().join("staging");
    cfg.planner.max_file_size_bytes = Some(5_000);
    cfg.free_space_override = Some(cfg.disk_buffer_bytes + 1500);
    let err = SyncEngine::new(store.clone(), cfg.clone())
        .run(dev.clone(), None, CancellationToken::new())
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        usb_sync_core::SyncError::InsufficientDiskSpace {
            required_bytes: 3000,
            ..
        }
    ));
    assert!(!dest.exists());

    // 2. With `--limit 1` + `--max-size`, plan is truncated BEFORE disk check AND BEFORE PlanReady:
    //    both PlanReady summary and report.plan show exactly 1 file / 1000 bytes, and the 50KB video is skipped.
    cfg.max_files = Some(1);
    let (ev_tx, mut ev_rx) = mpsc::channel(64);
    let report = SyncEngine::new(store, cfg)
        .run(dev, Some(ev_tx), CancellationToken::new())
        .await
        .unwrap();

    let mut plan_ready_summary = None;
    while let Ok(ev) = ev_rx.try_recv() {
        if let usb_sync_core::SyncEvent::PlanReady { summary } = ev {
            plan_ready_summary = Some(summary);
        }
    }
    let pr = plan_ready_summary.expect("expected PlanReady event");
    assert_eq!(pr.to_copy, 1);
    assert_eq!(pr.to_copy_bytes, 1000);
    assert_eq!(pr.skipped_excluded, 1);

    assert_eq!(report.files_copied, 1);
    assert!(report.limit_reached);
    assert_eq!(report.status, "paused");
    assert_eq!(report.required_bytes, 1000);
    assert_eq!(
        report
            .plan
            .items
            .iter()
            .filter(|i| i.action == usb_sync_sorter::PlannedAction::Copy)
            .count(),
        1
    );
}

#[tokio::test]
async fn selected_source_identities_transfers_only_chosen_files() {
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("dest");
    let store = StateStore::open(&tmp.path().join("state.db")).unwrap();

    let mut files = HashMap::new();
    files.insert(
        "DCIM/Camera/IMG_20261227_080001.jpg".to_string(),
        b"pick-me".to_vec(),
    );
    files.insert(
        "DCIM/Camera/IMG_20261227_080002.jpg".to_string(),
        b"leave-me".to_vec(),
    );
    let dev = make_mock(files);

    let mut selected = HashSet::new();
    selected.insert("primary|DCIM/Camera/IMG_20261227_080001.jpg|7|1766800000".to_string());

    let mut cfg = EngineConfig::new(dest.clone());
    cfg.staging_dir = tmp.path().join("staging");
    cfg.selected_source_identities = Some(selected);

    let report = SyncEngine::new(store, cfg)
        .run(dev, None, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(report.plan.summary.to_copy, 1);
    assert_eq!(report.files_copied, 1);
    assert!(
        dest.join("Media/2026/12 - December/Photos/IMG_20261227_080001.jpg")
            .exists()
    );
    assert!(
        !dest
            .join("Media/2026/12 - December/Photos/IMG_20261227_080002.jpg")
            .exists()
    );
}

#[tokio::test]
async fn run_with_entries_bypasses_scan_and_reports_exact_counts() {
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("dest");
    let store = StateStore::open(&tmp.path().join("state.db")).unwrap();

    let mut files = HashMap::new();
    files.insert(
        "DCIM/Camera/IMG_20261227_081001.jpg".to_string(),
        b"cached-one".to_vec(),
    );
    files.insert(
        "DCIM/Camera/IMG_20261227_081002.jpg".to_string(),
        b"other-file".to_vec(),
    );
    let dev = make_mock(files);

    let cached_entry = RemoteEntry {
        storage_id: "primary".to_string(),
        logical_rel_path: "DCIM/Camera/IMG_20261227_081001.jpg".to_string(),
        backend_handle: "/sdcard/DCIM/Camera/IMG_20261227_081001.jpg".to_string(),
        file_name: "IMG_20261227_081001.jpg".to_string(),
        size_bytes: 10,
        modified_at_epoch: Some(1_766_800_000),
        mime_hint: None,
    };

    let mut cfg = EngineConfig::new(dest.clone());
    cfg.staging_dir = tmp.path().join("staging");

    let (ev_tx, mut ev_rx) = mpsc::channel(32);
    let report = SyncEngine::new(store, cfg)
        .run_with_entries(
            dev.clone(),
            vec![cached_entry],
            Some(ev_tx),
            CancellationToken::new(),
        )
        .await
        .unwrap();

    assert_eq!(
        *dev.scan_calls.lock().unwrap(),
        0,
        "run_with_entries must never call scan_files"
    );
    assert_eq!(report.plan.summary.to_copy, 1);
    assert_eq!(report.files_copied, 1);
    assert!(
        dest.join("Media/2026/12 - December/Photos/IMG_20261227_081001.jpg")
            .exists()
    );
    assert!(
        !dest
            .join("Media/2026/12 - December/Photos/IMG_20261227_081002.jpg")
            .exists()
    );

    let mut saw_scan_progress = false;
    let mut plan_ready_total = None;
    while let Ok(ev) = ev_rx.try_recv() {
        match ev {
            usb_sync_core::SyncEvent::ScanProgress { .. } => saw_scan_progress = true,
            usb_sync_core::SyncEvent::PlanReady { summary } => {
                plan_ready_total = Some(summary.to_copy)
            }
            _ => {}
        }
    }
    assert!(
        !saw_scan_progress,
        "cached transfer must not emit ScanProgress"
    );
    assert_eq!(plan_ready_total, Some(1));
}

// Keep unused import guard clean
#[allow(dead_code)]
fn _assert_provider_is_object_safe(_: Arc<dyn TransportProvider>) {}
