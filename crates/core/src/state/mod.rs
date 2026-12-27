pub mod recovery;
pub mod schema;

use crate::config::TransferMode;
use crate::engine::staging::{join_rel_path, to_fs_path};

fn modified_ns(metadata: &std::fs::Metadata) -> Option<i64> {
    metadata
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_nanos()
        .try_into()
        .ok()
}

fn local_copy_matches(
    root: &str,
    rel: &str,
    expected: &[u8],
    size: u64,
    stamp: Option<i64>,
) -> bool {
    let path = to_fs_path(&join_rel_path(Path::new(root), rel));
    let Ok(meta) = std::fs::symlink_metadata(&path) else {
        return false;
    };
    if !meta.is_file() || meta.len() != size {
        return false;
    }
    // Incremental scans use the saved write time. Deduplication passes None
    // and re-hashes the existing bytes before discarding a staged copy.
    if stamp.is_some() && stamp == modified_ns(&meta) {
        return true;
    }
    usb_sync_sorter::hash_file_blake3(&path)
        .is_ok_and(|(hash, len)| len == size && hash.0.as_slice() == expected)
}
use crate::error::StoreError;
use crate::transport::{DeviceDescriptor, RemoteEntry};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::{Arc, Mutex};
use usb_sync_sorter::{
    Blake3Digest, DateSource, DedupeLookup, MediaCategory, ResolvedDate, SortError,
};

fn now_epoch() -> i64 {
    jiff::Timestamp::now().as_second()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionRecord {
    pub session_id: String,
    pub device_id: String,
    pub transport_kind: String,
    pub usb_mode: String,
    pub transfer_mode: String,
    pub dry_run: bool,
    pub dest_root: String,
    pub status: String,
    pub files_discovered: i64,
    pub files_copied: i64,
    pub files_deduped: i64,
    pub files_deleted: i64,
    pub files_failed: i64,
    pub bytes_transferred: i64,
    pub started_at: i64,
    pub ended_at: Option<i64>,
    pub last_heartbeat: i64,
    pub error_summary: Option<String>,
}

#[derive(Debug, Clone)]
pub struct PendingTransfer {
    pub id: i64,
    pub session_id: String,
    pub device_id: String,
    pub source_identity: String,
    pub logical_rel_path: String,
    pub backend_handle: String,
    pub state: String,
    pub staging_path: Option<String>,
    pub bytes_transferred: u64,
    pub size_bytes: u64,
    pub final_rel_path: Option<String>,
    pub pc_blake3: Option<[u8; 32]>,
    pub attempt_count: i64,
}

#[derive(Debug, Clone)]
pub struct BlobRecord {
    pub blake3_hash: [u8; 32],
    pub size_bytes: u64,
    pub canonical_rel_path: String,
    pub dest_root: String,
}

#[derive(Debug, Clone)]
pub struct AuditEntry<'a> {
    pub transfer_id: i64,
    pub session_id: &'a str,
    pub device_id: &'a str,
    pub source_identity: &'a str,
    pub logical_rel_path: &'a str,
    pub dest_abs_path: &'a str,
    pub size_bytes: u64,
    pub pc_blake3: [u8; 32],
    pub source_verify_blake3: [u8; 32],
    pub outcome: &'a str,
    pub detail: Option<&'a str>,
}

/// Thread-safe handle to the SQLite WAL state database.
#[derive(Clone)]
pub struct StateStore {
    conn: Arc<Mutex<Connection>>,
}

impl StateStore {
    pub fn open(path: &Path) -> Result<Self, StoreError> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let conn = Connection::open(path)?;
        schema::configure_connection(&conn)?;
        schema::apply_migrations(&conn)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    pub fn open_in_memory() -> Result<Self, StoreError> {
        let conn = Connection::open_in_memory()?;
        schema::configure_connection(&conn)?;
        schema::apply_migrations(&conn)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    pub(crate) fn with_conn<T>(
        &self,
        f: impl FnOnce(&Connection) -> Result<T, StoreError>,
    ) -> Result<T, StoreError> {
        let guard = self.conn.lock().expect("SQLite mutex poisoned");
        f(&guard)
    }

    pub fn desktop_destination(&self) -> Result<Option<String>, StoreError> {
        self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    "SELECT value FROM desktop_preferences WHERE key='destination'",
                    [],
                    |r| r.get(0),
                )
                .optional()?)
        })
    }

    pub fn save_desktop_destination(&self, dest: &str) -> Result<(), StoreError> {
        self.with_conn(|conn| {
            let path = dest.trim();
            if path.is_empty() {
                conn.execute(
                    "DELETE FROM desktop_preferences WHERE key='destination'",
                    [],
                )?;
            } else {
                conn.execute(
                    "INSERT INTO desktop_preferences(key,value) VALUES('destination',?1)
                    ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                    [path],
                )?;
            }
            Ok(())
        })
    }

    pub fn upsert_device(&self, dev: &DeviceDescriptor) -> Result<(), StoreError> {
        let now = now_epoch();
        let serial = if dev.serial_or_hw_id.trim().is_empty() {
            None
        } else {
            Some(dev.serial_or_hw_id.as_str())
        };
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO devices (
                    device_id, hardware_serial, display_name, manufacturer, model,
                    preferred_transport, last_mode, first_seen_at, last_seen_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?8)
                 ON CONFLICT(device_id) DO UPDATE SET
                    hardware_serial     = COALESCE(excluded.hardware_serial, devices.hardware_serial),
                    display_name        = excluded.display_name,
                    manufacturer        = COALESCE(excluded.manufacturer, devices.manufacturer),
                    model               = COALESCE(excluded.model, devices.model),
                    preferred_transport = excluded.preferred_transport,
                    last_mode           = excluded.last_mode,
                    last_seen_at        = excluded.last_seen_at",
                params![
                    dev.id.0,
                    serial,
                    dev.display_name,
                    dev.manufacturer,
                    dev.model,
                    dev.transport.as_db_str(),
                    dev.mode.as_db_str(),
                    now,
                ],
            )?;
            Ok(())
        })
    }

    pub fn create_session(
        &self,
        session_id: &str,
        dev: &DeviceDescriptor,
        transfer_mode: TransferMode,
        dry_run: bool,
        dest_root: &str,
    ) -> Result<(), StoreError> {
        let now = now_epoch();
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO sync_sessions (
                    session_id, device_id, transport_kind, usb_mode, transfer_mode,
                    dry_run, dest_root, status, started_at, last_heartbeat
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'running', ?8, ?8)",
                params![
                    session_id,
                    dev.id.0,
                    dev.transport.as_db_str(),
                    dev.mode.as_db_str(),
                    transfer_mode.as_db_str(),
                    if dry_run { 1i64 } else { 0i64 },
                    dest_root,
                    now,
                ],
            )?;
            Ok(())
        })
    }

    pub fn update_session_progress(
        &self,
        session_id: &str,
        files_discovered: i64,
        files_copied: i64,
        files_deduped: i64,
        files_deleted: i64,
        files_failed: i64,
        bytes_transferred: i64,
    ) -> Result<(), StoreError> {
        let now = now_epoch();
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE sync_sessions
                 SET files_discovered = ?2,
                     files_copied = ?3,
                     files_deduped = ?4,
                     files_deleted = ?5,
                     files_failed = ?6,
                     bytes_transferred = ?7,
                     last_heartbeat = ?8
                 WHERE session_id = ?1",
                params![
                    session_id,
                    files_discovered,
                    files_copied,
                    files_deduped,
                    files_deleted,
                    files_failed,
                    bytes_transferred,
                    now,
                ],
            )?;
            Ok(())
        })
    }

    pub fn finalize_session(
        &self,
        session_id: &str,
        device_id: &str,
        status: &str,
        files_copied: i64,
        bytes_transferred: i64,
        error_summary: Option<&str>,
    ) -> Result<(), StoreError> {
        let now = now_epoch();
        self.with_conn(|conn| {
            let tx = conn.unchecked_transaction()?;
            tx.execute(
                "UPDATE sync_sessions
                 SET status = ?2, ended_at = ?3, last_heartbeat = ?3, error_summary = ?4
                 WHERE session_id = ?1",
                params![session_id, status, now, error_summary],
            )?;
            if files_copied > 0 || bytes_transferred > 0 {
                tx.execute(
                    "UPDATE devices
                     SET last_sync_at = ?2,
                         total_synced_files = total_synced_files + ?3,
                         total_synced_bytes = total_synced_bytes + ?4
                     WHERE device_id = ?1",
                    params![device_id, now, files_copied, bytes_transferred],
                )?;
            }
            tx.commit()?;
            Ok(())
        })
    }

    pub fn upsert_discovered_transfer(
        &self,
        session_id: &str,
        device_id: &str,
        entry: &RemoteEntry,
        source_identity: &str,
        state: &str,
    ) -> Result<i64, StoreError> {
        let now = now_epoch();
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO file_transfers (
                    session_id, device_id, storage_id, source_identity, logical_rel_path,
                    backend_handle, file_name, size_bytes, modified_at_epoch, mime_hint,
                    state, created_at, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?12)
                 ON CONFLICT(session_id, source_identity) DO UPDATE SET
                    backend_handle = excluded.backend_handle,
                    updated_at = excluded.updated_at",
                params![
                    session_id,
                    device_id,
                    entry.storage_id,
                    source_identity,
                    entry.logical_rel_path,
                    entry.backend_handle,
                    entry.file_name,
                    entry.size_bytes as i64,
                    entry.modified_at_epoch,
                    entry.mime_hint,
                    state,
                    now,
                ],
            )?;
            let id: i64 = conn.query_row(
                "SELECT id FROM file_transfers WHERE session_id = ?1 AND source_identity = ?2",
                params![session_id, source_identity],
                |r| r.get(0),
            )?;
            Ok(id)
        })
    }

    pub fn mark_transferring(
        &self,
        transfer_id: i64,
        staging_path: &str,
        bytes_transferred: u64,
    ) -> Result<(), StoreError> {
        let now = now_epoch();
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE file_transfers
                 SET state = 'transferring',
                     staging_path = ?2,
                     bytes_transferred = ?3,
                     attempt_count = attempt_count + 1,
                     updated_at = ?4
                 WHERE id = ?1",
                params![transfer_id, staging_path, bytes_transferred as i64, now],
            )?;
            Ok(())
        })
    }

    pub fn checkpoint_bytes(
        &self,
        transfer_id: i64,
        bytes_transferred: u64,
    ) -> Result<(), StoreError> {
        let now = now_epoch();
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE file_transfers SET bytes_transferred = ?2, updated_at = ?3 WHERE id = ?1",
                params![transfer_id, bytes_transferred as i64, now],
            )?;
            Ok(())
        })
    }

    pub fn mark_hashing(&self, transfer_id: i64, total_bytes: u64) -> Result<(), StoreError> {
        let now = now_epoch();
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE file_transfers
                 SET state = 'hashing', bytes_transferred = ?2, updated_at = ?3
                 WHERE id = ?1",
                params![transfer_id, total_bytes as i64, now],
            )?;
            Ok(())
        })
    }

    /// Atomically registers a new BLAKE3 content blob and commits the transfer as `committed`.
    #[allow(clippy::too_many_arguments)]
    pub fn commit_new_blob(
        &self,
        transfer_id: i64,
        device_id: &str,
        dest_root: &str,
        digest: Blake3Digest,
        size_bytes: u64,
        dest_rel_path: &str,
        category: MediaCategory,
        app_name: Option<&str>,
        date: Option<&ResolvedDate>,
        collision_renamed: bool,
    ) -> Result<(), StoreError> {
        let now = now_epoch();
        let date_source = date
            .map(|d| d.source.as_db_str())
            .unwrap_or(DateSource::Unsorted.as_db_str());
        let captured_iso = date.map(|d| d.iso.as_str());
        let stamp = std::fs::metadata(to_fs_path(&join_rel_path(
            Path::new(dest_root),
            dest_rel_path,
        )))
        .ok()
        .and_then(|m| modified_ns(&m));
        self.with_conn(|conn| {
            let tx = conn.unchecked_transaction()?;
            tx.execute(
                "INSERT OR IGNORE INTO content_blobs (
                    blake3_hash, size_bytes, canonical_rel_path, dest_root,
                    category, date_source, captured_at_iso, first_device_id, first_seen_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    digest.0.as_slice(),
                    size_bytes as i64,
                    dest_rel_path,
                    dest_root,
                    category.as_db_str(),
                    date_source,
                    captured_iso,
                    device_id,
                    now,
                ],
            )?;
            tx.execute(
                "INSERT INTO blob_locations (blake3_hash,dest_root,canonical_rel_path,modified_ns)
                 VALUES (?1,?2,?3,?4)
                 ON CONFLICT(dest_root,blake3_hash) DO UPDATE SET
                    canonical_rel_path=excluded.canonical_rel_path,
                    modified_ns=excluded.modified_ns,last_verified_at=NULL",
                params![digest.0.as_slice(), dest_root, dest_rel_path, stamp],
            )?;
            tx.execute(
                "UPDATE file_transfers
                 SET state = 'committed',
                     category = ?2,
                     app_name = ?3,
                     date_source = ?4,
                     final_rel_path = ?5,
                     collision_renamed = ?6,
                     pc_blake3 = ?7,
                     staging_path = NULL,
                     last_error = NULL,
                     updated_at = ?8,
                     completed_at = ?8
                 WHERE id = ?1",
                params![
                    transfer_id,
                    category.as_db_str(),
                    app_name,
                    date_source,
                    dest_rel_path,
                    if collision_renamed { 1i64 } else { 0i64 },
                    digest.0.as_slice(),
                    now,
                ],
            )?;
            tx.commit()?;
            Ok(())
        })
    }

    pub fn commit_deduplicated(
        &self,
        transfer_id: i64,
        digest: Blake3Digest,
        canonical_rel_path: &str,
        category: MediaCategory,
        app_name: Option<&str>,
        date: Option<&ResolvedDate>,
    ) -> Result<(), StoreError> {
        let now = now_epoch();
        let date_source = date
            .map(|d| d.source.as_db_str())
            .unwrap_or(DateSource::Unsorted.as_db_str());
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE file_transfers
                 SET state = 'deduplicated',
                     category = ?2,
                     app_name = ?3,
                     date_source = ?4,
                     final_rel_path = ?5,
                     pc_blake3 = ?6,
                     staging_path = NULL,
                     last_error = NULL,
                     updated_at = ?7,
                     completed_at = ?7
                 WHERE id = ?1",
                params![
                    transfer_id,
                    category.as_db_str(),
                    app_name,
                    date_source,
                    canonical_rel_path,
                    digest.0.as_slice(),
                    now,
                ],
            )?;
            Ok(())
        })
    }

    pub fn mark_verifying_source(&self, transfer_id: i64) -> Result<(), StoreError> {
        let now = now_epoch();
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE file_transfers SET state = 'verifying_source', updated_at = ?2 WHERE id = ?1",
                params![transfer_id, now],
            )?;
            Ok(())
        })
    }

    pub fn mark_delete_pending(
        &self,
        transfer_id: i64,
        pc_blake3: [u8; 32],
        source_verify_blake3: [u8; 32],
    ) -> Result<(), StoreError> {
        if pc_blake3 != source_verify_blake3 {
            return Err(StoreError::Integrity(
                "refusing delete_pending transition when hashes differ".to_string(),
            ));
        }
        let now = now_epoch();
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE file_transfers
                 SET state = 'delete_pending',
                     source_verify_blake3 = ?2,
                     updated_at = ?3
                 WHERE id = ?1",
                params![transfer_id, source_verify_blake3.as_slice(), now],
            )?;
            Ok(())
        })
    }

    pub fn mark_deleted_with_audit(&self, audit: AuditEntry<'_>) -> Result<(), StoreError> {
        let now = now_epoch();
        self.with_conn(|conn| {
            let tx = conn.unchecked_transaction()?;
            tx.execute(
                "INSERT INTO delete_audit_log (
                    transfer_id, session_id, device_id, source_identity, logical_rel_path,
                    dest_abs_path, size_bytes, pc_blake3, source_verify_blake3,
                    verified_at, deleted_at, outcome, detail
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?10, 'deleted', ?11)",
                params![
                    audit.transfer_id,
                    audit.session_id,
                    audit.device_id,
                    audit.source_identity,
                    audit.logical_rel_path,
                    audit.dest_abs_path,
                    audit.size_bytes as i64,
                    audit.pc_blake3.as_slice(),
                    audit.source_verify_blake3.as_slice(),
                    now,
                    audit.detail,
                ],
            )?;
            tx.execute(
                "UPDATE file_transfers
                 SET state = 'deleted',
                     source_verify_blake3 = ?2,
                     deleted_at = ?3,
                     updated_at = ?3,
                     last_error = NULL
                 WHERE id = ?1",
                params![
                    audit.transfer_id,
                    audit.source_verify_blake3.as_slice(),
                    now
                ],
            )?;
            tx.commit()?;
            Ok(())
        })
    }

    pub fn record_delete_audit_failure(&self, audit: AuditEntry<'_>) -> Result<(), StoreError> {
        let now = now_epoch();
        self.with_conn(|conn| {
            let tx = conn.unchecked_transaction()?;
            tx.execute(
                "INSERT INTO delete_audit_log (
                    transfer_id, session_id, device_id, source_identity, logical_rel_path,
                    dest_abs_path, size_bytes, pc_blake3, source_verify_blake3,
                    verified_at, deleted_at, outcome, detail
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, NULL, ?11, ?12)",
                params![
                    audit.transfer_id,
                    audit.session_id,
                    audit.device_id,
                    audit.source_identity,
                    audit.logical_rel_path,
                    audit.dest_abs_path,
                    audit.size_bytes as i64,
                    audit.pc_blake3.as_slice(),
                    audit.source_verify_blake3.as_slice(),
                    now,
                    audit.outcome,
                    audit.detail,
                ],
            )?;
            tx.execute(
                "UPDATE file_transfers
                 SET state = 'failed',
                     source_verify_blake3 = ?2,
                     last_error = ?3,
                     updated_at = ?4
                 WHERE id = ?1",
                params![
                    audit.transfer_id,
                    audit.source_verify_blake3.as_slice(),
                    audit.detail,
                    now,
                ],
            )?;
            tx.commit()?;
            Ok(())
        })
    }

    pub fn mark_failed(&self, transfer_id: i64, error: &str) -> Result<(), StoreError> {
        let now = now_epoch();
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE file_transfers SET state = 'failed', last_error = ?2, updated_at = ?3 WHERE id = ?1",
                params![transfer_id, error, now],
            )?;
            Ok(())
        })
    }

    pub fn find_incomplete_for_device(
        &self,
        dest_root: &str,
        device_id: &str,
        source_identity: &str,
    ) -> Result<Option<PendingTransfer>, StoreError> {
        self.with_conn(|conn| {
            conn.query_row(
                "SELECT id, session_id, device_id, source_identity, logical_rel_path,
                        backend_handle, state, staging_path, bytes_transferred, size_bytes,
                        final_rel_path, pc_blake3, attempt_count
                 FROM file_transfers
                 WHERE device_id = ?1 AND source_identity = ?2
                   AND session_id IN (SELECT session_id FROM sync_sessions WHERE dest_root=?3 AND status != 'running')
                   AND state IN ('discovered', 'planned', 'transferring', 'hashing', 'verifying_source', 'delete_pending')
                 ORDER BY updated_at DESC, id DESC
                 LIMIT 1",
                params![device_id, source_identity, dest_root],
                row_to_pending,
            )
            .optional()
            .map_err(StoreError::from)
        })
    }

    pub fn list_incomplete_transfers(
        &self,
        device_id: Option<&str>,
    ) -> Result<Vec<PendingTransfer>, StoreError> {
        self.with_conn(|conn| {
            let mut out = Vec::new();
            let mut stmt = if device_id.is_some() {
                conn.prepare(
                    "SELECT id, session_id, device_id, source_identity, logical_rel_path,
                            backend_handle, state, staging_path, bytes_transferred, size_bytes,
                            final_rel_path, pc_blake3, attempt_count
                     FROM file_transfers
                     WHERE device_id = ?1
                       AND state IN ('discovered', 'planned', 'transferring', 'hashing', 'verifying_source', 'delete_pending', 'failed')
                     ORDER BY updated_at DESC",
                )?
            } else {
                conn.prepare(
                    "SELECT id, session_id, device_id, source_identity, logical_rel_path,
                            backend_handle, state, staging_path, bytes_transferred, size_bytes,
                            final_rel_path, pc_blake3, attempt_count
                     FROM file_transfers
                     WHERE state IN ('discovered', 'planned', 'transferring', 'hashing', 'verifying_source', 'delete_pending', 'failed')
                     ORDER BY updated_at DESC",
                )?
            };

            let rows = if let Some(dev) = device_id {
                stmt.query_map(params![dev], row_to_pending)?
            } else {
                stmt.query_map([], row_to_pending)?
            };
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
    }

    pub fn list_sessions(
        &self,
        device_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<SessionRecord>, StoreError> {
        self.with_conn(|conn| {
            let sql_filtered = "SELECT session_id, device_id, transport_kind, usb_mode, transfer_mode, dry_run,
                                       dest_root, status, files_discovered, files_copied, files_deduped,
                                       files_deleted, files_failed, bytes_transferred, started_at, ended_at,
                                       last_heartbeat, error_summary
                                FROM sync_sessions
                                WHERE device_id = ?1
                                ORDER BY started_at DESC
                                LIMIT ?2";
            let sql_all = "SELECT session_id, device_id, transport_kind, usb_mode, transfer_mode, dry_run,
                                  dest_root, status, files_discovered, files_copied, files_deduped,
                                  files_deleted, files_failed, bytes_transferred, started_at, ended_at,
                                  last_heartbeat, error_summary
                           FROM sync_sessions
                           ORDER BY started_at DESC
                           LIMIT ?1";
            let mut out = Vec::new();
            if let Some(dev) = device_id {
                let mut stmt = conn.prepare(sql_filtered)?;
                for row in stmt.query_map(params![dev, limit as i64], row_to_session)? {
                    out.push(row?);
                }
            } else {
                let mut stmt = conn.prepare(sql_all)?;
                for row in stmt.query_map(params![limit as i64], row_to_session)? {
                    out.push(row?);
                }
            }
            Ok(out)
        })
    }

    pub fn list_blobs_for_dest(&self, dest_root: &str) -> Result<Vec<BlobRecord>, StoreError> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT blake3_hash, size_bytes, blob_locations.canonical_rel_path, blob_locations.dest_root
                 FROM blob_locations JOIN content_blobs USING(blake3_hash)
                 WHERE blob_locations.dest_root = ?1
                 ORDER BY blob_locations.canonical_rel_path ASC",
            )?;
            let mut out = Vec::new();
            let rows = stmt.query_map(params![dest_root], |r| {
                let raw: Vec<u8> = r.get(0)?;
                let mut arr = [0u8; 32];
                if raw.len() == 32 {
                    arr.copy_from_slice(&raw);
                }
                Ok(BlobRecord {
                    blake3_hash: arr,
                    size_bytes: r.get::<_, i64>(1)? as u64,
                    canonical_rel_path: r.get(2)?,
                    dest_root: r.get(3)?,
                })
            })?;
            for r in rows {
                out.push(r?);
            }
            Ok(out)
        })
    }

    pub fn mark_blob_verified(
        &self,
        dest_root: &str,
        digest: Blake3Digest,
    ) -> Result<(), StoreError> {
        let now = now_epoch();
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE blob_locations SET last_verified_at = ?2 WHERE blake3_hash = ?1 AND dest_root=?3",
                params![digest.0.as_slice(), now,dest_root],
            )?;
            Ok(())
        })
    }

    pub fn should_notify_watcher(
        &self,
        device_id: &str,
        usb_mode: &str,
        cooldown_secs: i64,
    ) -> Result<bool, StoreError> {
        let now = now_epoch();
        self.with_conn(|conn| {
            let row: Option<(i64, Option<String>)> = conn
                .query_row(
                    "SELECT last_notified_at, last_usb_mode FROM watcher_notifications WHERE device_id = ?1",
                    params![device_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            match row {
                None => Ok(true),
                Some((last_ts, last_mode)) => {
                    if last_mode.as_deref() != Some(usb_mode) {
                        return Ok(true);
                    }
                    Ok(now.saturating_sub(last_ts) >= cooldown_secs)
                }
            }
        })
    }

    pub fn record_watcher_notification(
        &self,
        device_id: &str,
        auth_state: &str,
        usb_mode: &str,
        new_count: u64,
    ) -> Result<(), StoreError> {
        let now = now_epoch();
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO watcher_notifications (
                    device_id, last_auth_state, last_usb_mode, last_notified_at, last_new_count
                 ) VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(device_id) DO UPDATE SET
                    last_auth_state  = excluded.last_auth_state,
                    last_usb_mode    = excluded.last_usb_mode,
                    last_notified_at = excluded.last_notified_at,
                    last_new_count   = excluded.last_new_count",
                params![device_id, auth_state, usb_mode, now, new_count as i64],
            )?;
            Ok(())
        })
    }

    pub fn device_scoped_lookup(&self, device_id: &str, dest_root: &str) -> ScopedDedupeLookup {
        ScopedDedupeLookup {
            store: self.clone(),
            device_id: device_id.to_string(),
            dest_root: dest_root.to_string(),
        }
    }

    pub fn is_source_synced_for_device(
        &self,
        device_id: &str,
        source_identity: &str,
    ) -> Result<bool, StoreError> {
        self.with_conn(|conn| {
            let exists: Option<i64> = conn
                .query_row(
                    "SELECT 1 FROM file_transfers
                     WHERE device_id = ?1 AND source_identity = ?2
                       AND state IN ('committed', 'deduplicated', 'deleted')
                     LIMIT 1",
                    params![device_id, source_identity],
                    |r| r.get(0),
                )
                .optional()?;
            Ok(exists.is_some())
        })
    }

    pub fn find_delete_audit_failures(
        &self,
        limit: usize,
    ) -> Result<Vec<(i64, String, String, String)>, StoreError> {
        self.delete_audit_failures_for_device(None, limit)
    }

    pub fn delete_audit_failures_for_device(
        &self,
        device: Option<&str>,
        limit: usize,
    ) -> Result<Vec<(i64, String, String, String)>, StoreError> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, logical_rel_path, outcome, COALESCE(detail, '')
                 FROM delete_audit_log
                 WHERE outcome != 'deleted' AND (?2 IS NULL OR device_id=?2)
                 ORDER BY id DESC
                 LIMIT ?1",
            )?;
            let mut out = Vec::new();
            for row in stmt.query_map(params![limit as i64, device], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })? {
                out.push(row?);
            }
            Ok(out)
        })
    }
}

/// Device- and destination-root-scoped view implementing `sorter::DedupeLookup`.
pub struct ScopedDedupeLookup {
    store: StateStore,
    device_id: String,
    dest_root: String,
}

impl DedupeLookup for ScopedDedupeLookup {
    fn is_source_synced(&self, source_identity: &str) -> Result<bool, SortError> {
        let record = self
            .store
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT l.canonical_rel_path,f.pc_blake3,f.size_bytes,l.modified_ns
                 FROM file_transfers f JOIN sync_sessions s USING(session_id)
                 JOIN blob_locations l ON l.dest_root=s.dest_root AND l.blake3_hash=f.pc_blake3
                 WHERE f.device_id=?1 AND f.source_identity=?2 AND s.dest_root=?3
                 AND f.state IN ('committed','deduplicated','deleted')
                 ORDER BY f.id DESC LIMIT 1",
                    params![&self.device_id, source_identity, &self.dest_root],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, Vec<u8>>(1)?,
                            r.get::<_, i64>(2)? as u64,
                            r.get::<_, Option<i64>>(3)?,
                        ))
                    },
                )
                .optional()
                .map_err(StoreError::from)
            })
            .map_err(|e| SortError::Index(e.to_string()))?;
        Ok(record.is_some_and(|(rel, hash, size, stamp)| {
            local_copy_matches(&self.dest_root, &rel, &hash, size, stamp)
        }))
    }

    fn find_by_hash(&self, digest: &Blake3Digest) -> Result<Option<String>, SortError> {
        let record = self
            .store
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT l.canonical_rel_path,b.size_bytes FROM blob_locations l
                 JOIN content_blobs b USING(blake3_hash)
                 WHERE l.blake3_hash=?1 AND l.dest_root=?2",
                    params![digest.0.as_slice(), &self.dest_root],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as u64)),
                )
                .optional()
                .map_err(StoreError::from)
            })
            .map_err(|e| SortError::Index(e.to_string()))?;
        Ok(record.and_then(|(rel, size)| {
            local_copy_matches(&self.dest_root, &rel, &digest.0, size, None).then_some(rel)
        }))
    }

    fn path_occupied_by_other(
        &self,
        rel_path: &str,
        _candidate_hash: Option<&Blake3Digest>,
    ) -> Result<bool, SortError> {
        let path = to_fs_path(&join_rel_path(Path::new(&self.dest_root), rel_path));
        match std::fs::symlink_metadata(&path) {
            Ok(_) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(SortError::Index(format!("{}: {e}", path.display()))),
        }
    }
}

fn row_to_pending(r: &rusqlite::Row<'_>) -> rusqlite::Result<PendingTransfer> {
    let raw_hash: Option<Vec<u8>> = r.get(11)?;
    let pc_blake3 = raw_hash.and_then(|v| {
        if v.len() == 32 {
            let mut arr = [0u8; 32];
            arr.copy_from_slice(&v);
            Some(arr)
        } else {
            None
        }
    });
    Ok(PendingTransfer {
        id: r.get(0)?,
        session_id: r.get(1)?,
        device_id: r.get(2)?,
        source_identity: r.get(3)?,
        logical_rel_path: r.get(4)?,
        backend_handle: r.get(5)?,
        state: r.get(6)?,
        staging_path: r.get(7)?,
        bytes_transferred: r.get::<_, i64>(8)? as u64,
        size_bytes: r.get::<_, i64>(9)? as u64,
        final_rel_path: r.get(10)?,
        pc_blake3,
        attempt_count: r.get(12)?,
    })
}

fn row_to_session(r: &rusqlite::Row<'_>) -> rusqlite::Result<SessionRecord> {
    Ok(SessionRecord {
        session_id: r.get(0)?,
        device_id: r.get(1)?,
        transport_kind: r.get(2)?,
        usb_mode: r.get(3)?,
        transfer_mode: r.get(4)?,
        dry_run: r.get::<_, i64>(5)? != 0,
        dest_root: r.get(6)?,
        status: r.get(7)?,
        files_discovered: r.get(8)?,
        files_copied: r.get(9)?,
        files_deduped: r.get(10)?,
        files_deleted: r.get(11)?,
        files_failed: r.get(12)?,
        bytes_transferred: r.get(13)?,
        started_at: r.get(14)?,
        ended_at: r.get(15)?,
        last_heartbeat: r.get(16)?,
        error_summary: r.get(17)?,
    })
}
