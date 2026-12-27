use crate::error::StoreError;
use rusqlite::Connection;

pub const SCHEMA_VERSION: i64 = 3;

const MIGRATION_V1: &str = r#"
CREATE TABLE IF NOT EXISTS schema_migrations (
    version     INTEGER PRIMARY KEY,
    applied_at  INTEGER NOT NULL,
    description TEXT    NOT NULL
);

CREATE TABLE IF NOT EXISTS devices (
    device_id           TEXT    PRIMARY KEY,
    hardware_serial     TEXT,
    display_name        TEXT    NOT NULL,
    manufacturer        TEXT,
    model               TEXT,
    preferred_transport TEXT    NOT NULL,
    last_mode           TEXT    NOT NULL,
    first_seen_at       INTEGER NOT NULL,
    last_seen_at        INTEGER NOT NULL,
    last_sync_at        INTEGER,
    total_synced_files  INTEGER NOT NULL DEFAULT 0,
    total_synced_bytes  INTEGER NOT NULL DEFAULT 0
);

CREATE INDEX IF NOT EXISTS idx_devices_serial ON devices(hardware_serial)
    WHERE hardware_serial IS NOT NULL;

CREATE TABLE IF NOT EXISTS sync_sessions (
    session_id        TEXT    PRIMARY KEY,
    device_id         TEXT    NOT NULL REFERENCES devices(device_id) ON DELETE CASCADE,
    transport_kind    TEXT    NOT NULL,
    usb_mode          TEXT    NOT NULL,
    transfer_mode     TEXT    NOT NULL CHECK (transfer_mode IN ('copy', 'cut')),
    dry_run           INTEGER NOT NULL CHECK (dry_run IN (0, 1)),
    dest_root         TEXT    NOT NULL,
    status            TEXT    NOT NULL CHECK (status IN (
                          'running', 'paused', 'interrupted', 'completed', 'completed_with_errors', 'failed'
                      )),
    files_discovered  INTEGER NOT NULL DEFAULT 0,
    files_copied      INTEGER NOT NULL DEFAULT 0,
    files_deduped     INTEGER NOT NULL DEFAULT 0,
    files_deleted     INTEGER NOT NULL DEFAULT 0,
    files_failed      INTEGER NOT NULL DEFAULT 0,
    bytes_transferred INTEGER NOT NULL DEFAULT 0,
    started_at        INTEGER NOT NULL,
    ended_at          INTEGER,
    last_heartbeat    INTEGER NOT NULL,
    error_summary     TEXT
);

CREATE INDEX IF NOT EXISTS idx_sessions_device_status
    ON sync_sessions(device_id, status, started_at DESC);

CREATE TABLE IF NOT EXISTS content_blobs (
    blake3_hash        BLOB    PRIMARY KEY CHECK (length(blake3_hash) = 32),
    size_bytes         INTEGER NOT NULL CHECK (size_bytes >= 0),
    canonical_rel_path TEXT    NOT NULL,
    dest_root          TEXT    NOT NULL,
    category           TEXT    NOT NULL,
    date_source        TEXT    NOT NULL,
    captured_at_iso    TEXT,
    first_device_id    TEXT    NOT NULL REFERENCES devices(device_id),
    first_seen_at      INTEGER NOT NULL,
    last_verified_at   INTEGER
);

CREATE INDEX IF NOT EXISTS idx_blobs_dest_path
    ON content_blobs(dest_root, canonical_rel_path);

CREATE TABLE IF NOT EXISTS file_transfers (
    id                   INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id           TEXT    NOT NULL REFERENCES sync_sessions(session_id) ON DELETE CASCADE,
    device_id            TEXT    NOT NULL REFERENCES devices(device_id) ON DELETE CASCADE,
    storage_id           TEXT    NOT NULL,
    source_identity      TEXT    NOT NULL,
    logical_rel_path     TEXT    NOT NULL,
    backend_handle       TEXT    NOT NULL,
    file_name            TEXT    NOT NULL,
    size_bytes           INTEGER NOT NULL CHECK (size_bytes >= 0),
    modified_at_epoch    INTEGER,
    mime_hint            TEXT,
    state                TEXT    NOT NULL CHECK (state IN (
                             'discovered',
                             'planned',
                             'transferring',
                             'hashing',
                             'committed',
                             'deduplicated',
                             'verifying_source',
                             'delete_pending',
                             'deleted',
                             'skipped',
                             'failed'
                         )),
    staging_path         TEXT,
    bytes_transferred    INTEGER NOT NULL DEFAULT 0 CHECK (bytes_transferred >= 0),
    category             TEXT,
    app_name             TEXT,
    date_source          TEXT,
    planned_rel_path     TEXT,
    final_rel_path       TEXT,
    collision_renamed    INTEGER NOT NULL DEFAULT 0 CHECK (collision_renamed IN (0, 1)),
    pc_blake3            BLOB CHECK (pc_blake3 IS NULL OR length(pc_blake3) = 32),
    source_verify_blake3 BLOB CHECK (source_verify_blake3 IS NULL OR length(source_verify_blake3) = 32),
    attempt_count        INTEGER NOT NULL DEFAULT 0,
    last_error           TEXT,
    created_at           INTEGER NOT NULL,
    updated_at           INTEGER NOT NULL,
    completed_at         INTEGER,
    deleted_at           INTEGER,
    FOREIGN KEY (pc_blake3) REFERENCES content_blobs(blake3_hash),
    UNIQUE (session_id, source_identity)
);

CREATE INDEX IF NOT EXISTS idx_transfers_incremental_done
    ON file_transfers(device_id, source_identity)
    WHERE state IN ('committed', 'deduplicated', 'deleted');

CREATE INDEX IF NOT EXISTS idx_transfers_incomplete
    ON file_transfers(device_id, state, updated_at)
    WHERE state IN ('discovered', 'planned', 'transferring', 'hashing', 'verifying_source', 'delete_pending');

CREATE INDEX IF NOT EXISTS idx_transfers_hash
    ON file_transfers(pc_blake3)
    WHERE pc_blake3 IS NOT NULL;

CREATE TABLE IF NOT EXISTS delete_audit_log (
    id                   INTEGER PRIMARY KEY AUTOINCREMENT,
    transfer_id          INTEGER NOT NULL REFERENCES file_transfers(id),
    session_id           TEXT    NOT NULL REFERENCES sync_sessions(session_id),
    device_id            TEXT    NOT NULL REFERENCES devices(device_id),
    source_identity      TEXT    NOT NULL,
    logical_rel_path     TEXT    NOT NULL,
    dest_abs_path        TEXT    NOT NULL,
    size_bytes           INTEGER NOT NULL,
    pc_blake3            BLOB    NOT NULL CHECK (length(pc_blake3) = 32),
    source_verify_blake3 BLOB    NOT NULL CHECK (length(source_verify_blake3) = 32),
    verified_at          INTEGER NOT NULL,
    deleted_at           INTEGER,
    outcome              TEXT    NOT NULL CHECK (outcome IN ('deleted', 'delete_failed', 'hash_mismatch_aborted')),
    detail               TEXT,
    CHECK (outcome != 'deleted' OR pc_blake3 = source_verify_blake3)
);

CREATE TABLE IF NOT EXISTS watcher_notifications (
    device_id        TEXT    PRIMARY KEY,
    last_auth_state  TEXT    NOT NULL,
    last_usb_mode    TEXT,
    last_notified_at INTEGER NOT NULL,
    last_new_count   INTEGER NOT NULL
);
"#;

pub fn configure_connection(conn: &Connection) -> Result<(), StoreError> {
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = FULL;
         PRAGMA foreign_keys = ON;
         PRAGMA busy_timeout = 5000;
         PRAGMA temp_store = MEMORY;",
    )?;
    Ok(())
}

pub fn apply_migrations(conn: &Connection) -> Result<(), StoreError> {
    let tx = conn.unchecked_transaction()?;
    tx.execute_batch(MIGRATION_V1)?;
    let now = jiff::Timestamp::now().as_second();
    tx.execute(
        "INSERT OR IGNORE INTO schema_migrations (version, applied_at, description)
         VALUES (?1, ?2, ?3)",
        rusqlite::params![1, now, "initial Phase 1 schema"],
    )?;
    // Keep the digest table and its transfer foreign key intact. A digest may
    // have one independently verified local copy in each destination.
    if !tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM schema_migrations WHERE version = 2)",
        [],
        |r| r.get::<_, bool>(0),
    )? {
        tx.execute_batch(
            "
            CREATE TABLE blob_locations (
                blake3_hash BLOB NOT NULL REFERENCES content_blobs(blake3_hash),
                dest_root TEXT NOT NULL,
                canonical_rel_path TEXT NOT NULL,
                modified_ns INTEGER,
                last_verified_at INTEGER,
                PRIMARY KEY (dest_root, blake3_hash)
            );
            INSERT INTO blob_locations(blake3_hash,dest_root,canonical_rel_path,last_verified_at)
                SELECT blake3_hash,dest_root,canonical_rel_path,last_verified_at FROM content_blobs;
            INSERT OR IGNORE INTO blob_locations(blake3_hash,dest_root,canonical_rel_path)
                SELECT f.pc_blake3,s.dest_root,f.final_rel_path
                FROM file_transfers f JOIN sync_sessions s USING(session_id)
                WHERE f.pc_blake3 IS NOT NULL AND f.final_rel_path IS NOT NULL
                AND f.state IN ('committed','deduplicated','deleted')
                ORDER BY f.id DESC;",
        )?;
        tx.execute(
            "INSERT INTO schema_migrations VALUES (?1, ?2, 'per-library file locations')",
            rusqlite::params![2, now],
        )?;
    }
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS desktop_preferences (
        key TEXT PRIMARY KEY, value TEXT NOT NULL
    );",
    )?;
    tx.execute(
        "INSERT OR IGNORE INTO schema_migrations VALUES (?1, ?2, 'desktop preferences')",
        rusqlite::params![SCHEMA_VERSION, now],
    )?;
    tx.commit()?;
    Ok(())
}
