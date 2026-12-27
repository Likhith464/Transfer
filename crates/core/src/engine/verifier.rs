use crate::engine::staging::to_fs_path;
use crate::error::SyncError;
use crate::state::{AuditEntry, StateStore};
use crate::transport::{DeleteToken, DeviceTransport, ProgressSink, RemoteEntry};
use std::path::Path;
use tokio_util::sync::CancellationToken;
use usb_sync_sorter::{Blake3Digest, hash_file_blake3};

pub struct CutVerificationContext<'a> {
    pub transfer_id: i64,
    pub session_id: &'a str,
    pub device_id: &'a str,
    pub source_identity: &'a str,
    pub entry: &'a RemoteEntry,
    pub dest_abs: &'a Path,
    pub expected_pc_blake3: Blake3Digest,
}

/// Strictly enforces `--mode cut` safety invariants before minting a `DeleteToken`:
/// 1. Re-reads and hashes the committed destination file on PC disk.
/// 2. Independently streams and hashes the original file on the phone (zero disk write).
/// 3. Aborts and records `hash_mismatch_aborted` if digests differ.
/// 4. Commits `delete_pending` durably in SQLite **before** returning the `DeleteToken`.
pub async fn verify_and_mint_delete_token(
    store: &StateStore,
    transport: &dyn DeviceTransport,
    ctx: CutVerificationContext<'_>,
    progress: ProgressSink,
    cancel: CancellationToken,
) -> Result<DeleteToken, SyncError> {
    // 1. Confirm PC destination file exists and still hashes to expected_pc_blake3.
    let dest_fs = to_fs_path(ctx.dest_abs);
    let dest_disp = ctx.dest_abs.display().to_string();
    let (disk_digest, disk_len) = tokio::task::spawn_blocking(move || hash_file_blake3(&dest_fs))
        .await
        .map_err(|e| SyncError::Io {
            path: dest_disp.clone(),
            source: std::io::Error::other(e),
        })??;

    if disk_digest != ctx.expected_pc_blake3 || disk_len != ctx.entry.size_bytes {
        let detail = format!(
            "PC destination verification failed before delete (disk={}, expected={}, disk_len={}, source_len={})",
            disk_digest.to_hex(),
            ctx.expected_pc_blake3.to_hex(),
            disk_len,
            ctx.entry.size_bytes
        );
        store.record_delete_audit_failure(AuditEntry {
            transfer_id: ctx.transfer_id,
            session_id: ctx.session_id,
            device_id: ctx.device_id,
            source_identity: ctx.source_identity,
            logical_rel_path: &ctx.entry.logical_rel_path,
            dest_abs_path: &dest_disp,
            size_bytes: ctx.entry.size_bytes,
            pc_blake3: ctx.expected_pc_blake3.0,
            source_verify_blake3: disk_digest.0,
            outcome: "hash_mismatch_aborted",
            detail: Some(&detail),
        })?;
        return Err(SyncError::HashMismatch {
            logical_path: ctx.entry.logical_rel_path.clone(),
            pc_hex: disk_digest.to_hex(),
            source_hex: ctx.expected_pc_blake3.to_hex(),
        });
    }

    if cancel.is_cancelled() {
        return Err(SyncError::Cancelled);
    }
    // 2. Mark state as verifying_source and independently stream-hash the phone file.
    store.mark_verifying_source(ctx.transfer_id)?;
    let source_raw = transport
        .compute_source_blake3(ctx.entry, progress, cancel.clone())
        .await?;
    if cancel.is_cancelled() {
        return Err(SyncError::Cancelled);
    }
    let source_digest = Blake3Digest(source_raw);

    // 3. Enforce exact digest equality.
    if source_digest != disk_digest {
        let detail = format!(
            "source verification hash mismatch; original file preserved on device (pc={}, source={})",
            disk_digest.to_hex(),
            source_digest.to_hex()
        );
        store.record_delete_audit_failure(AuditEntry {
            transfer_id: ctx.transfer_id,
            session_id: ctx.session_id,
            device_id: ctx.device_id,
            source_identity: ctx.source_identity,
            logical_rel_path: &ctx.entry.logical_rel_path,
            dest_abs_path: &dest_disp,
            size_bytes: ctx.entry.size_bytes,
            pc_blake3: disk_digest.0,
            source_verify_blake3: source_digest.0,
            outcome: "hash_mismatch_aborted",
            detail: Some(&detail),
        })?;
        return Err(SyncError::HashMismatch {
            logical_path: ctx.entry.logical_rel_path.clone(),
            pc_hex: disk_digest.to_hex(),
            source_hex: source_digest.to_hex(),
        });
    }

    // 4. Durably commit `delete_pending` before minting DeleteToken.
    store.mark_delete_pending(ctx.transfer_id, disk_digest.0, source_digest.0)?;

    Ok(DeleteToken::new_verified(
        ctx.transfer_id,
        ctx.source_identity.to_string(),
        disk_digest.0,
    ))
}
