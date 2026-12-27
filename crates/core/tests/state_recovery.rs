use usb_sync_core::state::recovery::mark_stale_running_sessions;
use usb_sync_core::transport::{AuthState, DeviceDescriptor, DeviceId, TransportKind};
use usb_sync_core::{StateStore, TransferMode};
use usb_sync_sorter::{RemoteEntry, UsbMode};

fn sample_device() -> DeviceDescriptor {
    DeviceDescriptor {
        id: DeviceId("adb:DEV1".to_string()),
        serial_or_hw_id: "DEV1".to_string(),
        display_name: "Test Phone".to_string(),
        manufacturer: None,
        model: None,
        transport: TransportKind::Adb,
        mode: UsbMode::Adb,
        auth_state: AuthState::Ready,
        device_kind: None,
        status_message: None,
    }
}

#[test]
fn recovers_stale_running_session_and_rejects_mismatched_delete_audit() {
    let store = StateStore::open_in_memory().unwrap();
    let dev = sample_device();
    store.upsert_device(&dev).unwrap();
    store
        .create_session("sess-1", &dev, TransferMode::Cut, false, "C:\\Dest")
        .unwrap();

    let marked = mark_stale_running_sessions(&store).unwrap();
    assert_eq!(marked, 1);
    let sessions = store.list_sessions(Some(&dev.id.0), 5).unwrap();
    assert_eq!(sessions[0].status, "interrupted");

    let entry = RemoteEntry {
        storage_id: "primary".to_string(),
        logical_rel_path: "DCIM/a.jpg".to_string(),
        backend_handle: "/sdcard/DCIM/a.jpg".to_string(),
        file_name: "a.jpg".to_string(),
        size_bytes: 10,
        modified_at_epoch: Some(1_700_000_000),
        mime_hint: None,
    };
    let tid = store
        .upsert_discovered_transfer(
            "sess-1",
            &dev.id.0,
            &entry,
            "primary|DCIM/a.jpg|10|1700000000",
            "planned",
        )
        .unwrap();

    // Schema-level CHECK constraint must reject marking deleted if hashes differ.
    let err = store.mark_deleted_with_audit(usb_sync_core::state::AuditEntry {
        transfer_id: tid,
        session_id: "sess-1",
        device_id: &dev.id.0,
        source_identity: "primary|DCIM/a.jpg|10|1700000000",
        logical_rel_path: "DCIM/a.jpg",
        dest_abs_path: "C:\\Dest\\Media\\a.jpg",
        size_bytes: 10,
        pc_blake3: [1u8; 32],
        source_verify_blake3: [2u8; 32],
        outcome: "deleted",
        detail: None,
    });
    assert!(err.is_err());

    // Application guard in mark_delete_pending must also reject mismatched hashes.
    assert!(
        store
            .mark_delete_pending(tid, [1u8; 32], [2u8; 32])
            .is_err()
    );
}

#[test]
fn migration_preserves_v1_library_across_reopens() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("v1.db");
    let dev = sample_device();
    let store = StateStore::open(&path).unwrap();
    store.upsert_device(&dev).unwrap();
    drop(store);
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch("DROP TABLE desktop_preferences; DROP TABLE blob_locations; DELETE FROM schema_migrations WHERE version>=2;
            INSERT INTO content_blobs VALUES(zeroblob(32),5,'photos/a.jpg','library','photo','unsorted',NULL,'adb:DEV1',42,43);").unwrap();
    }
    for _ in 0..2 {
        let store = StateStore::open(&path).unwrap();
        let blobs = store.list_blobs_for_dest("library").unwrap();
        assert_eq!(blobs.len(), 1);
        assert_eq!(blobs[0].canonical_rel_path, "photos/a.jpg");
        assert_eq!(blobs[0].size_bytes, 5);
    }
    let conn = rusqlite::Connection::open(&path).unwrap();
    assert_eq!(
        conn.query_row("SELECT last_verified_at FROM blob_locations", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        43
    );
    assert_eq!(
        conn.query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |r| r
            .get::<_, i64>(
            0
        ))
        .unwrap(),
        0
    );
}

#[test]
fn destination_survives_restarts_and_reset() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("preferences.db");
    let open = || StateStore::open(&db).unwrap();
    assert_eq!(open().desktop_destination().unwrap(), None);
    {
        let conn = rusqlite::Connection::open(&db).unwrap();
        assert_eq!(
            conn.query_row(
                "SELECT COUNT(*) FROM schema_migrations WHERE version IN (1,2,3)",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            3
        );
        // Simulate an existing v1.0.1 installation with schema v2.
        conn.execute_batch(
            "DROP TABLE desktop_preferences; DELETE FROM schema_migrations WHERE version=3;",
        )
        .unwrap();
    }
    open().save_desktop_destination("D:/First").unwrap();
    open()
        .save_desktop_destination("  E:/My pictures  ")
        .unwrap();
    assert_eq!(
        open().desktop_destination().unwrap().as_deref(),
        Some("E:/My pictures")
    );
    open().save_desktop_destination("").unwrap();
    assert_eq!(open().desktop_destination().unwrap(), None);
}
