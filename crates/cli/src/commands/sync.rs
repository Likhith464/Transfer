use crate::args::{ModeArg, TransportChoice};
use crate::commands::build_transport_manager;
use crate::render::{ProgressRenderer, print_sync_report};
use anyhow::{Result, bail};
use std::io::{self, Write};
use std::path::PathBuf;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use usb_sync_core::transport::AuthState;
use usb_sync_core::{
    EngineConfig, StateStore, SyncEngine, SyncError, TransferMode, default_dest_root,
    is_inside_onedrive,
};

#[allow(clippy::too_many_arguments)]
pub async fn run(
    dest: Option<PathBuf>,
    device_filter: Option<String>,
    transport_choice: TransportChoice,
    mode_arg: ModeArg,
    dry_run: bool,
    assume_yes: bool,
    no_resume: bool,
    separate_screen_recordings: bool,
    exclude_whatsapp_sent: bool,
    limit: Option<usize>,
    max_size_mb: Option<u64>,
    state_db: PathBuf,
    adb_path: Option<PathBuf>,
    json: bool,
    cancel: CancellationToken,
) -> Result<()> {
    let dest_root = dest.unwrap_or_else(default_dest_root);
    let transfer_mode = match mode_arg {
        ModeArg::Copy => TransferMode::Copy,
        ModeArg::Cut => TransferMode::Cut,
    };

    if is_inside_onedrive(&state_db) {
        eprintln!(
            "WARNING: state DB '{}' appears to be inside OneDrive; WAL files may be corrupted by cloud sync.",
            state_db.display()
        );
    }
    if is_inside_onedrive(&dest_root) && !json {
        eprintln!(
            "NOTE: destination '{}' is inside OneDrive; large media syncs may trigger cloud uploads.",
            dest_root.display()
        );
    }

    let manager = build_transport_manager(transport_choice, adb_path);
    let devices = manager.discover_all().await;
    let ready: Vec<_> = devices
        .into_iter()
        .filter(|d| d.auth_state == AuthState::Ready)
        .collect();

    let selected = if let Some(filter) = device_filter.as_deref() {
        ready
            .into_iter()
            .find(|d| d.id.0 == filter || d.serial_or_hw_id == filter || d.display_name == filter)
            .ok_or_else(|| anyhow::anyhow!("authorized device matching '{filter}' not found"))?
    } else if ready.len() == 1 {
        ready.into_iter().next().unwrap()
    } else if ready.is_empty() {
        bail!(
            "No authorized Android device found. Run `usb-sync devices` to inspect connection state."
        );
    } else {
        bail!(
            "Multiple authorized devices found ({}). Pass --device <ID>.",
            ready
                .iter()
                .map(|d| d.id.0.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        );
    };

    let transport = manager.open_device(&selected).await?;
    let store = StateStore::open(&state_db)?;

    let mut cfg = EngineConfig::new(dest_root);
    cfg.state_db_path = state_db;
    cfg.transfer_mode = transfer_mode;
    cfg.dry_run = dry_run;
    cfg.resume_existing = !no_resume;
    cfg.planner.separate_screen_recordings = separate_screen_recordings;
    cfg.planner.include_whatsapp_sent = !exclude_whatsapp_sent;
    cfg.planner.max_file_size_bytes = max_size_mb.map(|mb| mb.saturating_mul(1_000_000));
    cfg.max_files = limit;

    // Interactive safety gate before destructive `--mode cut` runs.
    if transfer_mode == TransferMode::Cut && !dry_run && !assume_yes {
        if json {
            bail!("--mode cut with --json requires --yes after reviewing --dry-run output.");
        }
        let mut preview_cfg = cfg.clone();
        preview_cfg.dry_run = true;
        let preview = SyncEngine::new(store.clone(), preview_cfg)
            .run(transport.clone(), None, cancel.clone())
            .await?;
        print_sync_report(&preview);
        // A second scan must never expand an interactively approved Cut.
        cfg.selected_source_identities = Some(
            preview
                .plan
                .items
                .iter()
                .filter(|item| item.action == usb_sync_sorter::PlannedAction::Copy)
                .map(|item| item.source_identity.clone())
                .collect(),
        );
        if preview.plan.summary.to_copy == 0 {
            return Ok(());
        }
        print!(
            "\nProceed with CUT (originals on '{}' will be deleted ONLY after BLAKE3 match)? [y/N]: ",
            selected.display_name
        );
        io::stdout().flush()?;
        let mut answer = String::new();
        io::stdin().read_line(&mut answer)?;
        if !matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
            println!("Aborted. No files were copied or deleted.");
            return Ok(());
        }
    }

    let (ev_tx, mut ev_rx) = mpsc::channel(128);
    let show_progress = !json;
    let progress_task = tokio::spawn(async move {
        let mut renderer = show_progress.then(ProgressRenderer::new);
        while let Some(ev) = ev_rx.recv().await {
            if let Some(ref mut r) = renderer {
                r.handle(ev);
            }
        }
    });

    let engine = SyncEngine::new(store, cfg);
    let report = match engine.run(transport.clone(), Some(ev_tx), cancel).await {
        Ok(r) => r,
        Err(SyncError::InsufficientDiskSpace {
            dest,
            required_bytes,
            buffer_bytes,
            available_bytes,
        }) => {
            let _ = progress_task.await;
            let _ = transport.close().await;
            let needed = required_bytes.saturating_add(buffer_bytes);
            eprintln!(
                "\nWARNING: Insufficient disk space on '{}'.\n  Pending transfer: {}\n  Safety buffer:    {}\n  Total required:   {}\n  Available free:   {}\nAborting safely — zero files were transferred or deleted.",
                dest,
                crate::render::format_bytes(required_bytes),
                crate::render::format_bytes(buffer_bytes),
                crate::render::format_bytes(needed),
                crate::render::format_bytes(available_bytes),
            );
            bail!("insufficient disk space on destination drive");
        }
        Err(err) => {
            let _ = progress_task.await;
            let _ = transport.close().await;
            return Err(err.into());
        }
    };
    let _ = progress_task.await;
    let _ = transport.close().await;

    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print_sync_report(&report);
    }

    if report.files_failed > 0 || !matches!(report.status.as_str(), "completed" | "paused") {
        bail!(
            "Sync {} ({} failed files)",
            report.status,
            report.files_failed
        );
    }
    Ok(())
}
