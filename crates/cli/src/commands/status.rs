use crate::render::format_bytes;
use anyhow::Result;
use serde::Serialize;
use std::path::Path;
use usb_sync_core::{SessionRecord, StateStore};

#[derive(Serialize)]
struct StatusReport {
    sessions: Vec<SessionRecord>,
    incomplete_files: usize,
    incomplete_bytes: u64,
    delete_audit_failures: Vec<(i64, String, String, String)>,
}

pub fn run(state_db: &Path, device: Option<&str>, limit: usize, json: bool) -> Result<()> {
    let store = StateStore::open(state_db)?;
    let sessions = store.list_sessions(device, limit)?;
    let pending = store.list_incomplete_transfers(device)?;
    let audit_failures = store.delete_audit_failures_for_device(device, 10)?;
    let incomplete_bytes: u64 = pending.iter().map(|p| p.bytes_transferred).sum();

    if json {
        let report = StatusReport {
            sessions,
            incomplete_files: pending.len(),
            incomplete_bytes,
            delete_audit_failures: audit_failures,
        };
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }

    println!("State DB: {}", state_db.display());
    if sessions.is_empty() {
        println!("No sync sessions recorded yet.");
    } else {
        println!(
            "\n{:<10} {:<22} {:<6} {:<22} {:>7} {:>7} {:>7}",
            "SESSION", "DEVICE", "MODE", "STATUS", "COPY", "DEDUP", "DEL"
        );
        println!("{}", "-".repeat(88));
        for s in &sessions {
            println!(
                "{:<10} {:<22} {:<6} {:<22} {:>7} {:>7} {:>7}",
                &s.session_id[..8.min(s.session_id.len())],
                s.device_id,
                if s.dry_run {
                    "dry"
                } else {
                    s.transfer_mode.as_str()
                },
                s.status,
                s.files_copied,
                s.files_deduped,
                s.files_deleted
            );
        }
    }

    if !pending.is_empty() {
        println!(
            "\nResumable / Incomplete transfers: {} files ({} staged)",
            pending.len(),
            format_bytes(incomplete_bytes)
        );
        for p in pending.iter().take(10) {
            println!(
                "  [{}] {} ({}/{})",
                p.state,
                p.logical_rel_path,
                format_bytes(p.bytes_transferred),
                format_bytes(p.size_bytes)
            );
        }
    }

    if !audit_failures.is_empty() {
        println!("\nCut Verification / Delete Audit Warnings:");
        for (id, path, outcome, detail) in &audit_failures {
            println!("  #{id} [{outcome}] {path} — {detail}");
        }
    }

    Ok(())
}
