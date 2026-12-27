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
    offsets: Mutex<Vec<u64>>,
    cancel_on_verify: Mutex<bool>,
    short_write: Mutex<bool>,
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

        self.offsets.lock().unwrap().push(resume_offset);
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
        if *self.short_write.lock().unwrap() {
            file.set_len(1)?;
        }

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
        if *self.cancel_on_verify.lock().unwrap() {
            _cancel.cancel();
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
        offsets: Mutex::new(Vec::new()),
        cancel_on_verify: Mutex::new(false),
        short_write: Mutex::new(false),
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
    assert!(
        store
            .delete_audit_failures_for_device(Some("unrelated-device"), 10)
            .unwrap()
            .is_empty()
    );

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
        offsets: Mutex::new(Vec::new()),
        cancel_on_verify: Mutex::new(false),
        short_write: Mutex::new(false),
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

fn setup_case(dir: &Path) -> (StateStore, EngineConfig, Arc<MockDevice>) {
    let mut cfg = EngineConfig::new(dir.join("A"));
    cfg.staging_dir = dir.join("staging");
    cfg.free_space_override = Some(u64::MAX);
    let dev = make_mock(HashMap::from([(
        "DCIM/Camera/IMG_20261227_100000.jpg".into(),
        b"photo".to_vec(),
    )]));
    (StateStore::open_in_memory().unwrap(), cfg, dev)
}

async fn run_case(
    store: &StateStore,
    cfg: &EngineConfig,
    dev: &Arc<MockDevice>,
) -> usb_sync_core::engine::SyncReport {
    SyncEngine::new(store.clone(), cfg.clone())
        .run(dev.clone(), None, CancellationToken::new())
        .await
        .unwrap()
}

fn backup_path(store: &StateStore, cfg: &EngineConfig) -> std::path::PathBuf {
    let blobs = store
        .list_blobs_for_dest(&cfg.dest_root.display().to_string())
        .unwrap();
    assert_eq!(blobs.len(), 1);
    cfg.dest_root.join(&blobs[0].canonical_rel_path)
}

#[tokio::test]
async fn libraries_are_independent() {
    let tmp = tempfile::tempdir().unwrap();
    let (store, mut cfg, dev) = setup_case(tmp.path());
    for name in ["A", "B"] {
        cfg.dest_root = tmp.path().join(name);
        assert_eq!(run_case(&store, &cfg, &dev).await.files_copied, 1);
        assert_eq!(std::fs::read(backup_path(&store, &cfg)).unwrap(), b"photo");
        assert_eq!(
            run_case(&store, &cfg, &dev)
                .await
                .plan
                .summary
                .skipped_already_synced,
            1
        );
    }
}

#[tokio::test]
async fn missing_copy_is_restored() {
    let tmp = tempfile::tempdir().unwrap();
    let (store, cfg, dev) = setup_case(tmp.path());
    run_case(&store, &cfg, &dev).await;
    let path = backup_path(&store, &cfg);
    std::fs::remove_file(&path).unwrap();
    assert_eq!(run_case(&store, &cfg, &dev).await.files_copied, 1);
    assert_eq!(std::fs::read(path).unwrap(), b"photo");
}

#[tokio::test]
async fn same_size_replacement_is_preserved_and_backup_repaired() {
    let tmp = tempfile::tempdir().unwrap();
    let (store, cfg, dev) = setup_case(tmp.path());
    run_case(&store, &cfg, &dev).await;
    let path = backup_path(&store, &cfg);
    std::fs::write(&path, b"other").unwrap();
    std::fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1700000000))
        .unwrap();
    assert_eq!(run_case(&store, &cfg, &dev).await.files_copied, 1);
    assert_eq!(std::fs::read(path).unwrap(), b"other");
    assert_eq!(std::fs::read(backup_path(&store, &cfg)).unwrap(), b"photo");
}

#[tokio::test]
async fn stale_hash_hit_never_discards_a_new_source() {
    let tmp = tempfile::tempdir().unwrap();
    let (store, cfg, dev) = setup_case(tmp.path());
    run_case(&store, &cfg, &dev).await;
    std::fs::remove_file(backup_path(&store, &cfg)).unwrap();
    *dev.files.lock().unwrap() = HashMap::from([("DCIM/Camera/new.jpg".into(), b"photo".to_vec())]);
    assert_eq!(run_case(&store, &cfg, &dev).await.files_copied, 1);
    assert_eq!(std::fs::read(backup_path(&store, &cfg)).unwrap(), b"photo");
}

#[tokio::test]
async fn disconnect_resumes_exact_bytes_only_in_original_library() {
    let tmp = tempfile::tempdir().unwrap();
    let (store, mut cfg, dev) = setup_case(tmp.path());
    *dev.fail_after_bytes.lock().unwrap() = Some(2);
    assert_eq!(run_case(&store, &cfg, &dev).await.status, "interrupted");
    cfg.dest_root = tmp.path().join("B");
    run_case(&store, &cfg, &dev).await;
    cfg.dest_root = tmp.path().join("A");
    run_case(&store, &cfg, &dev).await;
    assert_eq!(*dev.offsets.lock().unwrap(), vec![0, 0, 2]);
    assert!(store.list_incomplete_transfers(None).unwrap().is_empty());
}

#[tokio::test]
async fn cancel_at_verification_boundary_keeps_phone_file() {
    let tmp = tempfile::tempdir().unwrap();
    let (store, mut cfg, dev) = setup_case(tmp.path());
    cfg.transfer_mode = TransferMode::Cut;
    *dev.cancel_on_verify.lock().unwrap() = true;
    let report = run_case(&store, &cfg, &dev).await;
    assert!(dev.deleted.lock().unwrap().is_empty());
    assert_eq!(report.status, "interrupted");
}

#[tokio::test]
async fn short_staging_write_cannot_count_as_success() {
    let tmp = tempfile::tempdir().unwrap();
    let (store, cfg, dev) = setup_case(tmp.path());
    *dev.short_write.lock().unwrap() = true;
    let report = run_case(&store, &cfg, &dev).await;
    assert_eq!(report.files_failed, 1);
    assert_eq!(report.files_copied, 0);
}

#[tokio::test]
async fn limit_does_not_mask_failure() {
    let tmp = tempfile::tempdir().unwrap();
    let (store, mut cfg, dev) = setup_case(tmp.path());
    dev.files
        .lock()
        .unwrap()
        .insert("DCIM/Camera/next.jpg".into(), b"second".to_vec());
    cfg.max_files = Some(1);
    cfg.transfer_mode = TransferMode::Cut;
    *dev.corrupt_source_verify.lock().unwrap() = true;
    assert_eq!(
        run_case(&store, &cfg, &dev).await.status,
        "completed_with_errors"
    );
}

#[test]
fn final_publish_never_replaces_late_arrival() {
    let tmp = tempfile::tempdir().unwrap();
    let part = tmp.path().join("new.part");
    let dest = tmp.path().join("target.jpg");
    std::fs::write(&part, b"new").unwrap();
    std::fs::write(&dest, b"existing").unwrap();
    let result = usb_sync_core::engine::staging::atomic_commit_staged_file(&part, &dest);
    assert_eq!(std::fs::read(&dest).unwrap(), b"existing");
    assert!(result.is_err());
    assert_eq!(std::fs::read(&part).unwrap(), b"new");
}

#[tokio::test]
async fn copy_after_cancelled_cut_rechecks_disk_and_never_deletes() {
    let tmp = tempfile::tempdir().unwrap();
    let (store, mut cfg, dev) = setup_case(tmp.path());
    cfg.transfer_mode = TransferMode::Cut;
    *dev.cancel_on_verify.lock().unwrap() = true;
    assert_eq!(run_case(&store, &cfg, &dev).await.status, "interrupted");
    std::fs::remove_file(backup_path(&store, &cfg)).unwrap();
    cfg.transfer_mode = TransferMode::Copy;
    assert_eq!(run_case(&store, &cfg, &dev).await.files_copied, 1);
    assert_eq!(std::fs::read(backup_path(&store, &cfg)).unwrap(), b"photo");
    assert!(dev.deleted.lock().unwrap().is_empty());
    assert!(store.list_incomplete_transfers(None).unwrap().is_empty());
}

#[tokio::test]
async fn cut_after_preview_excludes_new_arrivals() {
    let tmp = tempfile::tempdir().unwrap();
    let (store, mut cfg, dev) = setup_case(tmp.path());
    cfg.transfer_mode = TransferMode::Cut;
    cfg.dry_run = true;
    let preview = run_case(&store, &cfg, &dev).await;
    cfg.selected_source_identities = Some(
        preview
            .plan
            .items
            .into_iter()
            .map(|i| i.source_identity)
            .collect(),
    );
    cfg.dry_run = false;
    let extra = "DCIM/Camera/extra.jpg";
    dev.files
        .lock()
        .unwrap()
        .insert(extra.into(), b"extra".to_vec());
    let report = run_case(&store, &cfg, &dev).await;
    assert_eq!(report.files_deleted, 1);
    assert!(!dev.deleted.lock().unwrap().contains(extra));
}
