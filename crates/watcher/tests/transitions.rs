use async_trait::async_trait;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use usb_sync_core::transport::{
    AuthState, DeleteToken, DeviceDescriptor, DeviceEvent, DeviceId, DeviceTransport, ProgressSink,
    PullResult, ResumeCapability, ScanScope, ScanStats, StorageRoot, TransportCapabilities,
    TransportKind, TransportProvider,
};
use usb_sync_core::{StateStore, TransportError};
use usb_sync_sorter::{RemoteEntry, UsbMode, build_source_identity};
use usb_sync_watcher::{
    NotificationPayload, Notifier, NotifyDecision, TransitionTracker, WatcherConfig, WatcherDaemon,
};

fn event(
    id: &str,
    serial: &str,
    transport: TransportKind,
    mode: UsbMode,
    auth: AuthState,
    ts: i64,
) -> DeviceEvent {
    DeviceEvent {
        device: DeviceDescriptor {
            id: DeviceId(id.to_string()),
            serial_or_hw_id: serial.to_string(),
            display_name: "Pixel Test".to_string(),
            manufacturer: None,
            model: None,
            transport,
            mode,
            auth_state: auth,
            device_kind: None,
            status_message: None,
        },
        previous_auth: None,
        timestamp_epoch: ts,
    }
}

struct FakeTransport {
    desc: DeviceDescriptor,
    accessible: bool,
    entries: Vec<RemoteEntry>,
    pull_calls: Arc<Mutex<usize>>,
}

#[async_trait]
impl DeviceTransport for FakeTransport {
    fn descriptor(&self) -> &DeviceDescriptor {
        &self.desc
    }
    fn capabilities(&self) -> TransportCapabilities {
        TransportCapabilities {
            resume: ResumeCapability::PerFileRestart,
            supports_delete: false,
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
        if !self.accessible {
            return Ok(Vec::new());
        }
        Ok(vec![StorageRoot {
            storage_id: "primary".into(),
            label: "Internal".into(),
            root_handle: "/sdcard".into(),
            total_bytes: None,
            free_bytes: None,
        }])
    }
    async fn scan_files(
        &self,
        _scope: ScanScope,
        tx: mpsc::Sender<RemoteEntry>,
        _cancel: CancellationToken,
    ) -> Result<ScanStats, TransportError> {
        let mut stats = ScanStats::default();
        for e in &self.entries {
            stats.files_discovered += 1;
            stats.total_bytes += e.size_bytes;
            let _ = tx.send(e.clone()).await;
        }
        Ok(stats)
    }
    async fn pull_file(
        &self,
        _entry: &RemoteEntry,
        _dest_part_path: &Path,
        _resume_offset: u64,
        _progress: ProgressSink,
        _cancel: CancellationToken,
    ) -> Result<PullResult, TransportError> {
        *self.pull_calls.lock().unwrap() += 1;
        unreachable!("watcher must never transfer files")
    }
    async fn compute_source_blake3(
        &self,
        _entry: &RemoteEntry,
        _progress: ProgressSink,
        _cancel: CancellationToken,
    ) -> Result<[u8; 32], TransportError> {
        unreachable!("watcher must never hash remote files")
    }
    async fn delete_file(
        &self,
        _entry: &RemoteEntry,
        _token: DeleteToken,
    ) -> Result<(), TransportError> {
        unreachable!("watcher must never delete files")
    }
    async fn close(&self) -> Result<(), TransportError> {
        Ok(())
    }
}

struct FakeProvider {
    kind: TransportKind,
    events: Vec<DeviceEvent>,
    transports: Mutex<Vec<Arc<FakeTransport>>>,
}

#[async_trait]
impl TransportProvider for FakeProvider {
    fn kind(&self) -> TransportKind {
        self.kind
    }
    async fn list_devices(&self) -> Result<Vec<DeviceDescriptor>, TransportError> {
        Ok(Vec::new())
    }
    async fn watch_events(
        &self,
        tx: mpsc::Sender<DeviceEvent>,
        cancel: CancellationToken,
    ) -> Result<(), TransportError> {
        for ev in &self.events {
            let _ = tx.send(ev.clone()).await;
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        cancel.cancelled().await;
        Ok(())
    }
    async fn open(
        &self,
        _device_id: &DeviceId,
    ) -> Result<Arc<dyn DeviceTransport>, TransportError> {
        let mut list = self.transports.lock().unwrap();
        let t = if list.len() > 1 {
            list.remove(0)
        } else {
            list[0].clone()
        };
        Ok(t)
    }
}

struct CaptureNotifier {
    items: Arc<Mutex<Vec<NotificationPayload>>>,
}

impl Notifier for CaptureNotifier {
    fn show_device_ready(&self, payload: &NotificationPayload) -> Result<(), String> {
        self.items.lock().unwrap().push(payload.clone());
        Ok(())
    }
}

#[test]
fn notifies_once_on_unauthorized_to_ready_and_debounces_flaps() {
    let mut tracker = TransitionTracker::new(30);
    assert_eq!(
        tracker.observe(&event(
            "adb:S1",
            "S1",
            TransportKind::Adb,
            UsbMode::Adb,
            AuthState::Unauthorized,
            100
        )),
        NotifyDecision::Ignore
    );
    assert!(matches!(
        tracker.observe(&event(
            "adb:S1",
            "S1",
            TransportKind::Adb,
            UsbMode::Adb,
            AuthState::Ready,
            105
        )),
        NotifyDecision::Notify { .. }
    ));
    assert_eq!(
        tracker.observe(&event(
            "adb:S1",
            "S1",
            TransportKind::Adb,
            UsbMode::Adb,
            AuthState::Unauthorized,
            110
        )),
        NotifyDecision::Ignore
    );
    assert_eq!(
        tracker.observe(&event(
            "adb:S1",
            "S1",
            TransportKind::Adb,
            UsbMode::Adb,
            AuthState::Ready,
            112
        )),
        NotifyDecision::Ignore
    );
    assert_eq!(
        tracker.observe(&event(
            "adb:S1",
            "S1",
            TransportKind::Adb,
            UsbMode::Adb,
            AuthState::Unauthorized,
            140
        )),
        NotifyDecision::Ignore
    );
    assert!(matches!(
        tracker.observe(&event(
            "adb:S1",
            "S1",
            TransportKind::Adb,
            UsbMode::Adb,
            AuthState::Ready,
            145
        )),
        NotifyDecision::Notify { .. }
    ));
}

#[test]
fn adb_shadows_duplicate_wpd_for_same_serial() {
    let mut tracker = TransitionTracker::new(30);
    assert!(matches!(
        tracker.observe(&event(
            "adb:ABC",
            "ABC",
            TransportKind::Adb,
            UsbMode::Adb,
            AuthState::Ready,
            10
        )),
        NotifyDecision::Notify { .. }
    ));
    assert_eq!(
        tracker.observe(&event(
            "wpd:XYZ",
            "ABC",
            TransportKind::WpdMtp,
            UsbMode::FileTransferMtp,
            AuthState::Ready,
            11
        )),
        NotifyDecision::Ignore
    );
}

#[tokio::test]
async fn daemon_counts_new_items_against_sqlite_without_transferring() {
    let tmp = tempfile::tempdir().unwrap();
    let db_path = tmp.path().join("state.db");
    let store = StateStore::open(&db_path).unwrap();

    let dest = tmp.path().join("library");
    let dest_str = dest.display().to_string();
    let copy = dest.join("Media/2023/11 - November/Photos/old.jpg");
    std::fs::create_dir_all(copy.parent().unwrap()).unwrap();
    std::fs::write(&copy, [1u8; 100]).unwrap();
    let (digest, _) = usb_sync_sorter::hash_file_blake3(&copy).unwrap();
    let synced_entry = RemoteEntry {
        storage_id: "primary".into(),
        logical_rel_path: "DCIM/Camera/old.jpg".into(),
        backend_handle: "/sdcard/DCIM/Camera/old.jpg".into(),
        file_name: "old.jpg".into(),
        size_bytes: 100,
        modified_at_epoch: Some(1_700_000_000),
        mime_hint: None,
    };
    let new_1 = RemoteEntry {
        storage_id: "primary".into(),
        logical_rel_path: "DCIM/Camera/new1.jpg".into(),
        backend_handle: "/sdcard/DCIM/Camera/new1.jpg".into(),
        file_name: "new1.jpg".into(),
        size_bytes: 200,
        modified_at_epoch: Some(1_700_000_100),
        mime_hint: None,
    };
    let new_2 = RemoteEntry {
        storage_id: "primary".into(),
        logical_rel_path: "Documents/notes.pdf".into(),
        backend_handle: "/sdcard/Documents/notes.pdf".into(),
        file_name: "notes.pdf".into(),
        size_bytes: 300,
        modified_at_epoch: Some(1_700_000_200),
        mime_hint: None,
    };

    let dev_desc = DeviceDescriptor {
        id: DeviceId("adb:WATCH1".into()),
        serial_or_hw_id: "WATCH1".into(),
        display_name: "Galaxy Watch Test".into(),
        manufacturer: None,
        model: None,
        transport: TransportKind::Adb,
        mode: UsbMode::Adb,
        auth_state: AuthState::Ready,
        device_kind: None,
        status_message: None,
    };
    store.upsert_device(&dev_desc).unwrap();
    store
        .create_session(
            "s0",
            &dev_desc,
            usb_sync_core::TransferMode::Copy,
            false,
            &dest_str,
        )
        .unwrap();
    let tid = store
        .upsert_discovered_transfer(
            "s0",
            &dev_desc.id.0,
            &synced_entry,
            &build_source_identity(&synced_entry),
            "planned",
        )
        .unwrap();
    store
        .commit_new_blob(
            tid,
            &dev_desc.id.0,
            &dest_str,
            digest,
            100,
            "Media/2023/11 - November/Photos/old.jpg",
            usb_sync_sorter::MediaCategory::Photo,
            None,
            None,
            false,
        )
        .unwrap();

    let pulls = Arc::new(Mutex::new(0usize));
    let fake_adb = Arc::new(FakeProvider {
        kind: TransportKind::Adb,
        events: vec![
            event(
                "adb:WATCH1",
                "WATCH1",
                TransportKind::Adb,
                UsbMode::Adb,
                AuthState::Unauthorized,
                100,
            ),
            event(
                "adb:WATCH1",
                "WATCH1",
                TransportKind::Adb,
                UsbMode::Adb,
                AuthState::Ready,
                105,
            ),
        ],
        transports: Mutex::new(vec![Arc::new(FakeTransport {
            desc: dev_desc.clone(),
            accessible: true,
            entries: vec![synced_entry, new_1, new_2],
            pull_calls: pulls.clone(),
        })]),
    });

    let captured = Arc::new(Mutex::new(Vec::new()));
    let daemon = WatcherDaemon::with_notifier(
        store,
        WatcherConfig {
            dest_root: dest,
            state_db_path: db_path.clone(),
            cli_exe_path: PathBuf::from("usb-sync.exe"),
            adb_path: None,
            include_whatsapp_sent: true,
            cooldown_secs: 30,
            preview_timeout: Duration::from_secs(5),
            pause_flag: None,
        },
        Box::new(CaptureNotifier {
            items: captured.clone(),
        }),
    );

    let cancel = CancellationToken::new();
    let cancel_t = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(200)).await;
        cancel_t.cancel();
    });
    daemon
        .run_with_providers(fake_adb, None, cancel)
        .await
        .unwrap();

    assert_eq!(*pulls.lock().unwrap(), 0);
    let items = captured.lock().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].device_name, "Pixel Test");
    assert_eq!(items[0].usb_mode, UsbMode::Adb);
    assert_eq!(items[0].new_items, 2);
    assert_eq!(items[0].state_db_path, db_path);
}

#[tokio::test]
async fn wpd_retries_after_locked_empty_storage_then_notifies_ptp_media_count() {
    let tmp = tempfile::tempdir().unwrap();
    let db_path = tmp.path().join("state.db");
    let store = StateStore::open(&db_path).unwrap();

    let wpd_desc = DeviceDescriptor {
        id: DeviceId("wpd:LOCKED1".into()),
        serial_or_hw_id: "LOCKED1".into(),
        display_name: "Locked Phone".into(),
        manufacturer: None,
        model: None,
        transport: TransportKind::WpdPtp,
        mode: UsbMode::PhotoTransferPtp,
        auth_state: AuthState::Ready,
        device_kind: None,
        status_message: None,
    };
    let pulls = Arc::new(Mutex::new(0usize));
    let locked = Arc::new(FakeTransport {
        desc: wpd_desc.clone(),
        accessible: false,
        entries: Vec::new(),
        pull_calls: pulls.clone(),
    });
    let unlocked = Arc::new(FakeTransport {
        desc: wpd_desc,
        accessible: true,
        entries: vec![
            RemoteEntry {
                storage_id: "s1".into(),
                logical_rel_path: "DCIM/Camera/pic.jpg".into(),
                backend_handle: "o1".into(),
                file_name: "pic.jpg".into(),
                size_bytes: 50,
                modified_at_epoch: Some(1_700_000_000),
                mime_hint: None,
            },
            RemoteEntry {
                storage_id: "s1".into(),
                logical_rel_path: "Documents/ignore_in_ptp.pdf".into(),
                backend_handle: "o2".into(),
                file_name: "ignore_in_ptp.pdf".into(),
                size_bytes: 50,
                modified_at_epoch: Some(1_700_000_000),
                mime_hint: None,
            },
        ],
        pull_calls: pulls.clone(),
    });

    let empty_adb = Arc::new(FakeProvider {
        kind: TransportKind::Adb,
        events: Vec::new(),
        transports: Mutex::new(vec![locked.clone()]),
    });
    let fake_wpd = Arc::new(FakeProvider {
        kind: TransportKind::WpdPtp,
        events: vec![
            event(
                "wpd:LOCKED1",
                "LOCKED1",
                TransportKind::WpdPtp,
                UsbMode::PhotoTransferPtp,
                AuthState::Ready,
                100,
            ),
            event(
                "wpd:LOCKED1",
                "LOCKED1",
                TransportKind::WpdPtp,
                UsbMode::PhotoTransferPtp,
                AuthState::Ready,
                102,
            ),
        ],
        transports: Mutex::new(vec![locked, unlocked]),
    });

    let captured = Arc::new(Mutex::new(Vec::new()));
    let daemon = WatcherDaemon::with_notifier(
        store,
        WatcherConfig {
            dest_root: PathBuf::from("C:\\Dest"),
            state_db_path: db_path,
            cli_exe_path: PathBuf::from("usb-sync.exe"),
            adb_path: None,
            include_whatsapp_sent: true,
            cooldown_secs: 30,
            preview_timeout: Duration::from_secs(5),
            pause_flag: None,
        },
        Box::new(CaptureNotifier {
            items: captured.clone(),
        }),
    );

    let cancel = CancellationToken::new();
    let cancel_t = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(250)).await;
        cancel_t.cancel();
    });
    daemon
        .run_with_providers(empty_adb, Some(fake_wpd), cancel)
        .await
        .unwrap();

    assert_eq!(*pulls.lock().unwrap(), 0);
    let items = captured.lock().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].usb_mode, UsbMode::PhotoTransferPtp);
    // Only the photo counts in PTP mode; the PDF is out of scope.
    assert_eq!(items[0].new_items, 1);
}

#[tokio::test]
async fn pause_flag_suppresses_watcher_events_during_transfer() {
    let tmp = tempfile::tempdir().unwrap();
    let db_path = tmp.path().join("state.db");
    let store = StateStore::open(&db_path).unwrap();
    let pause_flag = Arc::new(std::sync::atomic::AtomicBool::new(true));

    let desc = DeviceDescriptor {
        id: DeviceId("wpd:BUSY1".into()),
        serial_or_hw_id: "BUSY1".into(),
        display_name: "Busy Phone".into(),
        manufacturer: None,
        model: None,
        transport: TransportKind::WpdMtp,
        mode: UsbMode::FileTransferMtp,
        auth_state: AuthState::Ready,
        device_kind: None,
        status_message: None,
    };
    let pulls = Arc::new(Mutex::new(0usize));
    let fake_wpd = Arc::new(FakeProvider {
        kind: TransportKind::WpdMtp,
        events: vec![event(
            "wpd:BUSY1",
            "BUSY1",
            TransportKind::WpdMtp,
            UsbMode::FileTransferMtp,
            AuthState::Ready,
            100,
        )],
        transports: Mutex::new(vec![Arc::new(FakeTransport {
            desc,
            accessible: true,
            entries: vec![RemoteEntry {
                storage_id: "s1".into(),
                logical_rel_path: "DCIM/Camera/big.mp4".into(),
                backend_handle: "o1".into(),
                file_name: "big.mp4".into(),
                size_bytes: 5_000_000_000,
                modified_at_epoch: Some(1_700_000_000),
                mime_hint: None,
            }],
            pull_calls: pulls.clone(),
        })]),
    });
    let empty_adb = Arc::new(FakeProvider {
        kind: TransportKind::Adb,
        events: Vec::new(),
        transports: Mutex::new(Vec::new()),
    });

    let captured = Arc::new(Mutex::new(Vec::new()));
    let daemon = WatcherDaemon::with_notifier(
        store,
        WatcherConfig {
            dest_root: PathBuf::from("C:\\Dest"),
            state_db_path: db_path,
            cli_exe_path: PathBuf::from("usb-sync.exe"),
            adb_path: None,
            include_whatsapp_sent: true,
            cooldown_secs: 30,
            preview_timeout: Duration::from_secs(5),
            pause_flag: Some(pause_flag),
        },
        Box::new(CaptureNotifier {
            items: captured.clone(),
        }),
    );

    let cancel = CancellationToken::new();
    let cancel_t = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(200)).await;
        cancel_t.cancel();
    });
    daemon
        .run_with_providers(empty_adb, Some(fake_wpd), cancel)
        .await
        .unwrap();

    assert_eq!(*pulls.lock().unwrap(), 0);
    assert!(
        captured.lock().unwrap().is_empty(),
        "watcher must emit zero notifications while pause_flag is true"
    );
}

#[test]
fn rapid_disconnect_does_not_reset_cooldown() {
    let mut tracker = TransitionTracker::new(30);
    let adb = |auth, time| event("adb:S", "S", TransportKind::Adb, UsbMode::Adb, auth, time);
    assert!(matches!(
        tracker.observe(&adb(AuthState::Ready, 1)),
        NotifyDecision::Notify { .. }
    ));
    tracker.observe(&adb(AuthState::Disconnected, 2));
    assert_eq!(
        tracker.observe(&adb(AuthState::Ready, 3)),
        NotifyDecision::Ignore
    );
    tracker.observe(&adb(AuthState::Disconnected, 40));
    assert!(matches!(
        tracker.observe(&adb(AuthState::Ready, 41)),
        NotifyDecision::Notify { .. }
    ));
}
#[test]
fn revoked_adb_no_longer_masks_ready_wpd() {
    let mut tracker = TransitionTracker::new(30);
    let adb = |auth, time| event("adb:S", "S", TransportKind::Adb, UsbMode::Adb, auth, time);
    tracker.observe(&adb(AuthState::Ready, 1));
    tracker.observe(&adb(AuthState::Unauthorized, 2));
    let mtp = event(
        "wpd:S",
        "S",
        TransportKind::WpdMtp,
        UsbMode::FileTransferMtp,
        AuthState::Ready,
        3,
    );
    assert!(matches!(
        tracker.observe(&mtp),
        NotifyDecision::Notify { .. }
    ));
}
