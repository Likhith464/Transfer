pub mod disk;
pub mod events;
pub mod staging;
pub mod verifier;

pub use events::SyncEvent;

use crate::config::{EngineConfig, TransferMode};
use crate::engine::staging::{
    atomic_commit_staged_file, cleanup_empty_dir, join_rel_path, remove_if_exists,
    staging_part_path, to_fs_path,
};
use crate::engine::verifier::{CutVerificationContext, verify_and_mint_delete_token};
use crate::error::{SyncError, TransportError};
use crate::state::{AuditEntry, StateStore, recovery};
use crate::transport::{
    DeviceTransport, ProgressSink, RemoteEntry, ResumeCapability, ScanScope, TransferProgress,
};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use usb_sync_sorter::{
    Blake3Digest, PlannedAction, SortPlan, build_dry_run_plan, hash_file_blake3,
    resolve_final_destination,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncReport {
    pub session_id: String,
    pub device_id: String,
    pub device_name: String,
    pub usb_mode: usb_sync_sorter::UsbMode,
    pub transfer_mode: TransferMode,
    pub dry_run: bool,
    pub status: String,
    pub plan: SortPlan,
    pub files_copied: u64,
    pub files_deduped: u64,
    pub files_deleted: u64,
    pub files_failed: u64,
    pub bytes_transferred: u64,
    pub limit_reached: bool,
    pub required_bytes: u64,
    pub buffer_bytes: u64,
    pub available_bytes: Option<u64>,
    pub errors: Vec<String>,
}

pub struct SyncEngine {
    store: StateStore,
    config: EngineConfig,
}

impl SyncEngine {
    pub fn new(store: StateStore, config: EngineConfig) -> Self {
        Self { store, config }
    }

    pub async fn run(
        &self,
        transport: Arc<dyn DeviceTransport>,
        event_tx: Option<mpsc::Sender<SyncEvent>>,
        cancel: CancellationToken,
    ) -> Result<SyncReport, SyncError> {
        self.run_inner(transport, event_tx, cancel, None).await
    }

    /// Runs the transfer/sorter pipeline against pre-discovered entries from cache,
    /// bypassing `transport.scan_files` completely (no full device re-scan or `ScanProgress`).
    pub async fn run_with_entries(
        &self,
        transport: Arc<dyn DeviceTransport>,
        entries: Vec<RemoteEntry>,
        event_tx: Option<mpsc::Sender<SyncEvent>>,
        cancel: CancellationToken,
    ) -> Result<SyncReport, SyncError> {
        self.run_inner(transport, event_tx, cancel, Some(entries))
            .await
    }

    async fn run_inner(
        &self,
        transport: Arc<dyn DeviceTransport>,
        event_tx: Option<mpsc::Sender<SyncEvent>>,
        cancel: CancellationToken,
        pre_discovered: Option<Vec<RemoteEntry>>,
    ) -> Result<SyncReport, SyncError> {
        if pre_discovered.is_none() && !self.config.dry_run {
            let _ = recovery::mark_stale_running_sessions(&self.store);
        }

        let desc = transport.descriptor().clone();
        let mode = transport.detect_mode().await?;
        let caps = transport.capabilities();
        let session_id = uuid::Uuid::new_v4().to_string();
        let dest_root_str = self.config.dest_root.display().to_string();

        self.store.upsert_device(&desc)?;
        self.store.create_session(
            &session_id,
            &desc,
            self.config.transfer_mode,
            self.config.dry_run,
            &dest_root_str,
        )?;

        emit(
            &event_tx,
            SyncEvent::SessionStarted {
                session_id: session_id.clone(),
                device_id: desc.id.0.clone(),
                device_name: desc.display_name.clone(),
                usb_mode: mode,
                dry_run: self.config.dry_run,
            },
        );

        // 1. Use pre-discovered cached entries directly when supplied (e.g. selected transfers);
        //    otherwise scan device progressively (zero buffering bloat inside transport).
        let discovered = if let Some(cached_entries) = pre_discovered {
            cached_entries
        } else {
            let (scan_tx, mut scan_rx) = mpsc::channel::<RemoteEntry>(256);
            let scope = ScanScope {
                mode,
                storage_ids: Vec::new(),
                include_whatsapp_sent: self.config.planner.include_whatsapp_sent,
                exclude_globs: self.config.extra_excludes.clone(),
            };

            let t_scan = Arc::clone(&transport);
            let c_scan = cancel.clone();
            let scan_task =
                tokio::spawn(async move { t_scan.scan_files(scope, scan_tx, c_scan).await });

            let mut scanned = Vec::new();
            let mut total_scan_bytes = 0u64;
            while let Some(entry) = scan_rx.recv().await {
                total_scan_bytes += entry.size_bytes;
                scanned.push(entry);
                if scanned.len() % 50 == 0 {
                    emit(
                        &event_tx,
                        SyncEvent::ScanProgress {
                            files_discovered: scanned.len() as u64,
                            total_bytes: total_scan_bytes,
                        },
                    );
                }
            }
            let scan_res = scan_task.await.map_err(|e| TransportError::Protocol {
                backend: "scan_task",
                message: e.to_string(),
            })?;
            if let Err(err) = scan_res {
                let status = if matches!(err, TransportError::Cancelled) {
                    "interrupted"
                } else {
                    "failed"
                };
                let _ = self.store.finalize_session(
                    &session_id,
                    &desc.id.0,
                    status,
                    0,
                    0,
                    Some(&err.to_string()),
                );
                return Err(err.into());
            }

            emit(
                &event_tx,
                SyncEvent::ScanProgress {
                    files_discovered: scanned.len() as u64,
                    total_bytes: total_scan_bytes,
                },
            );
            scanned
        };

        // 2. Build preview plan against SQLite dedup/incremental index.
        let lookup = self.store.device_scoped_lookup(&desc.id.0, &dest_root_str);
        let mut plan = build_dry_run_plan(&discovered, mode, &self.config.planner, &lookup)?;

        // Optional selective transfer filter (`transfer_selected_files`).
        if let Some(ref selected) = self.config.selected_source_identities {
            plan.items.retain(|item| {
                item.action == PlannedAction::Copy && selected.contains(&item.source_identity)
            });
            recompute_plan_summary(&mut plan);
        }

        // Truncate planned Copy items to `--limit <N>` BEFORE the pre-flight disk-space check
        // and BEFORE emitting `PlanReady` so counts, bytes, dry-run tree, and progress bar all match.
        let mut limit_reached = false;
        if let Some(limit) = self.config.max_files {
            let mut copy_seen = 0usize;
            let mut truncated_any = false;
            plan.items.retain(|item| {
                if item.action == PlannedAction::Copy {
                    if copy_seen < limit {
                        copy_seen += 1;
                        true
                    } else {
                        truncated_any = true;
                        false
                    }
                } else {
                    true
                }
            });
            if truncated_any {
                limit_reached = true;
                recompute_plan_summary(&mut plan);
            }
        }

        emit(
            &event_tx,
            SyncEvent::PlanReady {
                summary: plan.summary.clone(),
            },
        );

        let required_bytes: u64 = plan.summary.to_copy_bytes;
        let buffer_bytes = self.config.disk_buffer_bytes;
        let available_bytes = self
            .config
            .free_space_override
            .or_else(|| disk::available_disk_space(&self.config.dest_root).ok());

        // Strictly zero writes or deletions in --dry-run mode.
        if self.config.dry_run {
            self.store
                .finalize_session(&session_id, &desc.id.0, "completed", 0, 0, None)?;
            emit(
                &event_tx,
                SyncEvent::SessionFinished {
                    session_id: session_id.clone(),
                    status: "completed".to_string(),
                },
            );
            return Ok(SyncReport {
                session_id,
                device_id: desc.id.0,
                device_name: desc.display_name,
                usb_mode: mode,
                transfer_mode: self.config.transfer_mode,
                dry_run: true,
                status: "completed".to_string(),
                plan,
                files_copied: 0,
                files_deduped: 0,
                files_deleted: 0,
                files_failed: 0,
                bytes_transferred: 0,
                limit_reached,
                required_bytes,
                buffer_bytes,
                available_bytes,
                errors: Vec::new(),
            });
        }

        // Pre-flight disk space check before starting ANY transfer.
        if required_bytes > 0 {
            if let Some(avail) = available_bytes {
                let needed = required_bytes.saturating_add(buffer_bytes);
                if avail < needed {
                    let err = SyncError::InsufficientDiskSpace {
                        dest: dest_root_str.clone(),
                        required_bytes,
                        buffer_bytes,
                        available_bytes: avail,
                    };
                    let _ = self.store.finalize_session(
                        &session_id,
                        &desc.id.0,
                        "failed",
                        0,
                        0,
                        Some(&err.to_string()),
                    );
                    emit(
                        &event_tx,
                        SyncEvent::SessionFinished {
                            session_id: session_id.clone(),
                            status: "failed".to_string(),
                        },
                    );
                    return Err(err);
                }
            }
        }

        // 3. Execute Copy / Resumable / Verified-Cut pipeline.
        let mut files_copied = 0u64;
        let mut files_deduped = 0u64;
        let mut files_deleted = 0u64;
        let mut files_failed = 0u64;
        let mut bytes_transferred = 0u64;
        let mut errors = Vec::new();
        let mut interrupted = cancel.is_cancelled();

        let session_staging_dir = self.config.staging_dir.join(&session_id);

        for item in &plan.items {
            if cancel.is_cancelled() {
                interrupted = true;
                break;
            }
            if item.action != PlannedAction::Copy {
                continue;
            }

            let entry = &item.entry;
            let source_identity = &item.source_identity;

            // Check if a prior interrupted session left a resumable transfer for this file.
            let prior = if self.config.resume_existing {
                self.store.find_incomplete_for_device(
                    &dest_root_str,
                    &desc.id.0,
                    source_identity,
                )?
            } else {
                None
            };

            let transfer_id = if let Some(ref p) = prior {
                p.id
            } else {
                self.store.upsert_discovered_transfer(
                    &session_id,
                    &desc.id.0,
                    entry,
                    source_identity,
                    "planned",
                )?
            };

            let prior_part_path = prior
                .as_ref()
                .and_then(|p| p.staging_path.as_deref())
                .map(PathBuf::from);
            let part_path = prior_part_path.clone().unwrap_or_else(|| {
                staging_part_path(&self.config.staging_dir, &session_id, transfer_id)
            });

            let outcome = self
                .process_single_file(
                    &*transport,
                    caps.resume,
                    mode,
                    &session_id,
                    &desc.id.0,
                    &dest_root_str,
                    transfer_id,
                    entry,
                    source_identity,
                    prior.as_ref(),
                    &part_path,
                    &event_tx,
                    cancel.clone(),
                )
                .await;

            match outcome {
                Ok(SingleOutcome::Copied { bytes, deleted }) => {
                    files_copied += 1;
                    bytes_transferred += bytes;
                    if deleted {
                        files_deleted += 1;
                    }
                }
                Ok(SingleOutcome::Deduplicated { deleted }) => {
                    files_deduped += 1;
                    if deleted {
                        files_deleted += 1;
                    }
                }
                Err(SyncError::Cancelled)
                | Err(SyncError::Transport(TransportError::Cancelled)) => {
                    interrupted = true;
                    break;
                }
                Err(err) => {
                    let msg = err.to_string();
                    tracing::warn!(file = %entry.logical_rel_path, error = %msg, "transfer failed");
                    // A lost cable is resumable. Keep the state and checkpoint intact.
                    let disconnected =
                        matches!(err, SyncError::Transport(TransportError::Disconnected(_)));
                    if !disconnected {
                        self.store.mark_failed(transfer_id, &msg)?;
                    }
                    emit(
                        &event_tx,
                        SyncEvent::FileFailed {
                            logical_rel_path: entry.logical_rel_path.clone(),
                            error: msg.clone(),
                        },
                    );
                    files_failed += 1;
                    errors.push(format!("{}: {msg}", entry.logical_rel_path));
                    if disconnected {
                        interrupted = true;
                    }
                }
            }

            self.store.update_session_progress(
                &session_id,
                discovered.len() as i64,
                files_copied as i64,
                files_deduped as i64,
                files_deleted as i64,
                files_failed as i64,
                bytes_transferred as i64,
            )?;
            if interrupted {
                break;
            }
        }

        cleanup_empty_dir(&session_staging_dir);

        let status = if interrupted {
            "interrupted"
        } else if files_failed > 0 {
            "completed_with_errors"
        } else if limit_reached {
            "paused"
        } else {
            "completed"
        };
        let err_summary = if errors.is_empty() {
            None
        } else {
            Some(errors.join("; "))
        };
        self.store.update_session_progress(
            &session_id,
            discovered.len() as i64,
            files_copied as i64,
            files_deduped as i64,
            files_deleted as i64,
            files_failed as i64,
            bytes_transferred as i64,
        )?;
        self.store.finalize_session(
            &session_id,
            &desc.id.0,
            status,
            files_copied as i64,
            bytes_transferred as i64,
            err_summary.as_deref(),
        )?;
        emit(
            &event_tx,
            SyncEvent::SessionFinished {
                session_id: session_id.clone(),
                status: status.to_string(),
            },
        );

        Ok(SyncReport {
            session_id,
            device_id: desc.id.0,
            device_name: desc.display_name,
            usb_mode: mode,
            transfer_mode: self.config.transfer_mode,
            dry_run: false,
            status: status.to_string(),
            plan,
            files_copied,
            files_deduped,
            files_deleted,
            files_failed,
            bytes_transferred,
            limit_reached,
            required_bytes,
            buffer_bytes,
            available_bytes,
            errors,
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn process_single_file(
        &self,
        transport: &dyn DeviceTransport,
        resume_cap: ResumeCapability,
        mode: usb_sync_sorter::UsbMode,
        session_id: &str,
        device_id: &str,
        dest_root_str: &str,
        transfer_id: i64,
        entry: &RemoteEntry,
        source_identity: &str,
        prior: Option<&crate::state::PendingTransfer>,
        part_path: &Path,
        event_tx: &Option<mpsc::Sender<SyncEvent>>,
        cancel: CancellationToken,
    ) -> Result<SingleOutcome, SyncError> {
        let mut already_committed_dest: Option<(String, Blake3Digest, bool)> = None;

        // Recover `verifying_source` / `delete_pending` directly without re-pulling.
        if let Some(p) = prior {
            if self.config.transfer_mode == TransferMode::Cut
                && matches!(p.state.as_str(), "verifying_source" | "delete_pending")
            {
                if let (Some(rel), Some(raw_hash)) = (p.final_rel_path.clone(), p.pc_blake3) {
                    already_committed_dest = Some((rel, Blake3Digest(raw_hash), false));
                }
            }
        }

        let (dest_rel_path, pc_digest, was_dedup) = if let Some(existing) = already_committed_dest {
            existing
        } else {
            // Check whether a completed `.part` file is already sitting on disk (crash during `hashing`).
            let existing_part_len = std::fs::metadata(to_fs_path(part_path))
                .map(|m| m.len())
                .unwrap_or(0);

            let skip_pull = existing_part_len == entry.size_bytes
                && prior.map(|p| p.state == "hashing").unwrap_or(false);

            let mut streamed_blake3: Option<[u8; 32]> = None;
            if !skip_pull {
                let resume_offset = if self.config.resume_existing
                    && resume_cap == ResumeCapability::ExactByteOffset
                    && existing_part_len > 0
                    && existing_part_len < entry.size_bytes
                {
                    existing_part_len
                } else {
                    0
                };

                if let Some(parent) = part_path.parent() {
                    std::fs::create_dir_all(to_fs_path(parent)).map_err(|source| {
                        SyncError::Io {
                            path: parent.display().to_string(),
                            source,
                        }
                    })?;
                }

                self.store.mark_transferring(
                    transfer_id,
                    &part_path.display().to_string(),
                    resume_offset,
                )?;
                emit(
                    event_tx,
                    SyncEvent::FileStarted {
                        logical_rel_path: entry.logical_rel_path.clone(),
                        size_bytes: entry.size_bytes,
                        resumed_from: resume_offset,
                    },
                );

                let store_cp = self.store.clone();
                let ev_cp = event_tx.clone();
                let path_cp = entry.logical_rel_path.clone();
                let last_cp = Arc::new(AtomicU64::new(resume_offset));
                let last_ui = Arc::new(AtomicU64::new(resume_offset));
                let progress: ProgressSink = Arc::new(move |prog: TransferProgress| {
                    // Emit UI progress on the very first chunk and then every 256 KiB (or completion).
                    let prev_ui = last_ui.load(Ordering::Relaxed);
                    if prev_ui == resume_offset
                        || prog.bytes_done.saturating_sub(prev_ui) >= 256 * 1024
                        || prog.bytes_done >= prog.total_bytes
                    {
                        last_ui.store(prog.bytes_done, Ordering::Relaxed);
                        emit(
                            &ev_cp,
                            SyncEvent::FileProgress {
                                logical_rel_path: path_cp.clone(),
                                bytes_done: prog.bytes_done,
                                total_bytes: prog.total_bytes,
                            },
                        );
                    }
                    // Checkpoint SQLite every 4 MiB or upon completion to keep DB overhead tiny.
                    let prev_cp = last_cp.load(Ordering::Relaxed);
                    if prog.bytes_done.saturating_sub(prev_cp) >= 4 * 1024 * 1024
                        || prog.bytes_done >= prog.total_bytes
                    {
                        last_cp.store(prog.bytes_done, Ordering::Relaxed);
                        let _ = store_cp.checkpoint_bytes(transfer_id, prog.bytes_done);
                    }
                });

                let pull_res = match transport
                    .pull_file(entry, part_path, resume_offset, progress, cancel.clone())
                    .await
                {
                    Ok(r) => r,
                    Err(err) => {
                        // Persist exact on-disk `.part` byte count even for < 4 MiB disconnects.
                        let partial_len = std::fs::metadata(to_fs_path(part_path))
                            .map(|m| m.len())
                            .unwrap_or(resume_offset);
                        let _ = self.store.checkpoint_bytes(transfer_id, partial_len);
                        return Err(err.into());
                    }
                };

                let staged =
                    std::fs::metadata(to_fs_path(part_path)).map_err(|source| SyncError::Io {
                        path: part_path.display().to_string(),
                        source,
                    })?;
                if !staged.is_file()
                    || staged.len() != entry.size_bytes
                    || pull_res.final_offset != entry.size_bytes
                {
                    return Err(SyncError::Io {
                        path: part_path.display().to_string(),
                        source: std::io::Error::new(
                            std::io::ErrorKind::UnexpectedEof,
                            format!(
                                "incomplete transfer: reported {} bytes, staged {} bytes, expected {}",
                                pull_res.final_offset,
                                staged.len(),
                                entry.size_bytes
                            ),
                        ),
                    });
                }
                streamed_blake3 = pull_res.stream_blake3;
            }

            if cancel.is_cancelled() {
                return Err(SyncError::Cancelled);
            }

            // Transition to `hashing`: reuse the incremental BLAKE3 computed during the stream
            // when available (zero extra disk read on 10+ GB videos), otherwise hash `.part`.
            self.store.mark_hashing(transfer_id, entry.size_bytes)?;
            let digest = if let Some(raw_hash) = streamed_blake3 {
                Blake3Digest(raw_hash)
            } else {
                let part_owned = to_fs_path(part_path);
                let (d, _) = tokio::task::spawn_blocking(move || hash_file_blake3(&part_owned))
                    .await
                    .map_err(|e| SyncError::Io {
                        path: part_path.display().to_string(),
                        source: std::io::Error::other(e),
                    })??;
                d
            };

            // Resolve embedded EXIF/QuickTime date, BLAKE3 dedup, and collision-safe target path.
            let lookup = self.store.device_scoped_lookup(device_id, dest_root_str);
            let final_res = resolve_final_destination(
                entry,
                &to_fs_path(part_path),
                &digest,
                mode,
                &self.config.planner,
                &lookup,
            )?;

            if let Some(canonical_rel) = final_res.duplicate_of {
                self.store.commit_deduplicated(
                    transfer_id,
                    digest,
                    &canonical_rel,
                    final_res.category,
                    final_res.app_name.as_deref(),
                    final_res.date.as_ref(),
                )?;
                remove_if_exists(part_path);
                emit(
                    event_tx,
                    SyncEvent::FileDeduplicated {
                        logical_rel_path: entry.logical_rel_path.clone(),
                        canonical_rel_path: canonical_rel.clone(),
                        blake3: digest,
                    },
                );
                (canonical_rel, digest, true)
            } else {
                let dest_abs = join_rel_path(&self.config.dest_root, &final_res.dest_rel_path);
                let part_c = part_path.to_path_buf();
                let dest_c = dest_abs.clone();
                tokio::task::spawn_blocking(move || atomic_commit_staged_file(&part_c, &dest_c))
                    .await
                    .map_err(|e| SyncError::Io {
                        path: dest_abs.display().to_string(),
                        source: std::io::Error::other(e),
                    })??;

                self.store.commit_new_blob(
                    transfer_id,
                    device_id,
                    dest_root_str,
                    digest,
                    entry.size_bytes,
                    &final_res.dest_rel_path,
                    final_res.category,
                    final_res.app_name.as_deref(),
                    final_res.date.as_ref(),
                    final_res.collision_renamed,
                )?;
                emit(
                    event_tx,
                    SyncEvent::FileCommitted {
                        logical_rel_path: entry.logical_rel_path.clone(),
                        dest_rel_path: final_res.dest_rel_path.clone(),
                        blake3: digest,
                        size_bytes: entry.size_bytes,
                        collision_renamed: final_res.collision_renamed,
                    },
                );
                (final_res.dest_rel_path, digest, false)
            }
        };

        // 4. Cut/Move mode: strictly verify destination disk + independent source stream before deleting.
        // Never attempt deletion on iOS PTP devices (iOS blocks or breaks PTP deletion).
        let mut deleted = false;
        if self.config.transfer_mode == TransferMode::Cut {
            let is_iphone = transport.descriptor().device_kind.as_deref() == Some("iphone_ptp");
            if is_iphone {
                tracing::warn!(
                    file = %entry.logical_rel_path,
                    "Cut mode is not supported on iPhone PTP; keeping original safely on device"
                );
            } else if !transport.capabilities().supports_delete {
                tracing::warn!(
                    file = %entry.logical_rel_path,
                    "backend does not support delete; file kept safely on device"
                );
            } else {
                emit(
                    event_tx,
                    SyncEvent::FileVerifyingSource {
                        logical_rel_path: entry.logical_rel_path.clone(),
                    },
                );
                let dest_abs = join_rel_path(&self.config.dest_root, &dest_rel_path);
                let noop_progress: ProgressSink = Arc::new(|_| {});
                let token = verify_and_mint_delete_token(
                    &self.store,
                    transport,
                    CutVerificationContext {
                        transfer_id,
                        session_id,
                        device_id,
                        source_identity,
                        entry,
                        dest_abs: &dest_abs,
                        expected_pc_blake3: pc_digest,
                    },
                    noop_progress,
                    cancel.clone(),
                )
                .await?;

                if cancel.is_cancelled() {
                    return Err(SyncError::Cancelled);
                }
                match transport.delete_file(entry, token).await {
                    Ok(()) => {
                        self.store.mark_deleted_with_audit(AuditEntry {
                            transfer_id,
                            session_id,
                            device_id,
                            source_identity,
                            logical_rel_path: &entry.logical_rel_path,
                            dest_abs_path: &dest_abs.display().to_string(),
                            size_bytes: entry.size_bytes,
                            pc_blake3: pc_digest.0,
                            source_verify_blake3: pc_digest.0,
                            outcome: "deleted",
                            detail: None,
                        })?;
                        emit(
                            event_tx,
                            SyncEvent::FileDeleted {
                                logical_rel_path: entry.logical_rel_path.clone(),
                            },
                        );
                        deleted = true;
                    }
                    Err(del_err) => {
                        let detail = del_err.to_string();
                        self.store.record_delete_audit_failure(AuditEntry {
                            transfer_id,
                            session_id,
                            device_id,
                            source_identity,
                            logical_rel_path: &entry.logical_rel_path,
                            dest_abs_path: &dest_abs.display().to_string(),
                            size_bytes: entry.size_bytes,
                            pc_blake3: pc_digest.0,
                            source_verify_blake3: pc_digest.0,
                            outcome: "delete_failed",
                            detail: Some(&detail),
                        })?;
                        return Err(del_err.into());
                    }
                }
            }
        }

        if was_dedup {
            Ok(SingleOutcome::Deduplicated { deleted })
        } else {
            Ok(SingleOutcome::Copied {
                bytes: entry.size_bytes,
                deleted,
            })
        }
    }
}

enum SingleOutcome {
    Copied { bytes: u64, deleted: bool },
    Deduplicated { deleted: bool },
}

fn recompute_plan_summary(plan: &mut SortPlan) {
    plan.summary.to_copy = 0;
    plan.summary.to_copy_bytes = 0;
    plan.summary.unsorted_count = 0;
    plan.summary.collision_count = 0;
    for item in &plan.items {
        if item.action == PlannedAction::Copy {
            plan.summary.to_copy += 1;
            plan.summary.to_copy_bytes += item.entry.size_bytes;
            if item.date.is_none()
                && !matches!(
                    item.category,
                    Some(
                        usb_sync_sorter::MediaCategory::Document
                            | usb_sync_sorter::MediaCategory::Audio
                    )
                )
            {
                plan.summary.unsorted_count += 1;
            }
            if item.collision_renamed {
                plan.summary.collision_count += 1;
            }
        }
    }
}

fn emit(tx: &Option<mpsc::Sender<SyncEvent>>, event: SyncEvent) {
    if let Some(sender) = tx {
        let _ = sender.try_send(event);
    }
}
