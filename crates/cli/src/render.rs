use indicatif::{MultiProgress, ProgressBar, ProgressDrawTarget, ProgressStyle};
use std::time::Instant;
use usb_sync_core::transport::DeviceDescriptor;
use usb_sync_core::{SyncEvent, SyncReport};

pub fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1000.0;
    const MB: f64 = KB * 1000.0;
    const GB: f64 = MB * 1000.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.2} MB", b / MB)
    } else if b >= KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

pub fn format_speed_mb_s(bytes: u64, elapsed_secs: f64) -> String {
    if elapsed_secs <= 0.001 {
        return "0.0 MB/s".to_string();
    }
    let mb_s = (bytes as f64 / 1_000_000.0) / elapsed_secs;
    format!("{mb_s:.1} MB/s")
}

pub fn print_devices_table(devices: &[DeviceDescriptor]) {
    if devices.is_empty() {
        println!("No Android devices detected.");
        println!(
            "Tip: Enable USB Debugging (ADB) or unlock your phone and pick File/Photo Transfer."
        );
        return;
    }
    println!(
        "{:<26} {:<18} {:<10} {:<22} {}",
        "DEVICE ID", "NAME", "TRANSPORT", "USB MODE", "STATE"
    );
    println!("{}", "-".repeat(92));
    for d in devices {
        println!(
            "{:<26} {:<18} {:<10} {:<22} {:?}",
            truncate(&d.id.0, 25),
            truncate(&d.display_name, 17),
            d.transport.display_label(),
            d.mode.display_label(),
            d.auth_state
        );
    }
}

pub fn print_sync_report(report: &SyncReport) {
    let s = &report.plan.summary;
    println!();
    if report.dry_run {
        println!(
            "=== DRY-RUN: NO FILES WRITTEN OR DELETED ({}) ===",
            report.status
        );
    } else {
        println!("=== Sync Summary ({}) ===", report.status);
    }
    println!("Session:     {}", report.session_id);
    println!(
        "Device:      {} ({})",
        report.device_name,
        report.usb_mode.display_label()
    );
    println!("Discovered:  {}", s.total_discovered);
    println!(
        "Planned:     {} to copy ({}), {} already synced, {} out of scope, {} excluded",
        s.to_copy,
        format_bytes(s.to_copy_bytes),
        s.skipped_already_synced,
        s.skipped_out_of_scope,
        s.skipped_excluded
    );
    if !report.dry_run {
        println!(
            "Completed:   {} copied ({}), {} deduplicated, {} deleted, {} failed",
            report.files_copied,
            format_bytes(report.bytes_transferred),
            report.files_deduped,
            report.files_deleted,
            report.files_failed
        );
    }
    if let Some(avail) = report.available_bytes {
        let needed = report.required_bytes.saturating_add(report.buffer_bytes);
        if report.required_bytes > 0 && avail < needed {
            println!(
                "DISK WARNING: need {} ({} pending + {} buffer), only {} free!",
                format_bytes(needed),
                format_bytes(report.required_bytes),
                format_bytes(report.buffer_bytes),
                format_bytes(avail)
            );
        } else {
            println!(
                "Disk space:  {} free ({} pending + {} safety buffer)",
                format_bytes(avail),
                format_bytes(report.required_bytes),
                format_bytes(report.buffer_bytes)
            );
        }
    }
    if report.limit_reached {
        println!(
            "Limit:       stopped cleanly after reaching --limit (remaining items stay resumable)"
        );
    }
    if s.unsorted_count > 0 {
        println!(
            "Unsorted:    {} items have no valid preview date",
            s.unsorted_count
        );
    }
    if s.collision_count > 0 {
        println!(
            "Collisions:  {} items renamed with _N suffix to prevent overwrites",
            s.collision_count
        );
    }

    if report.dry_run {
        println!();
        print!("{}", report.plan.render_before_after_tree());
    }

    if !report.errors.is_empty() {
        println!("\nErrors:");
        for err in report.errors.iter().take(10) {
            println!("  - {err}");
        }
        if report.errors.len() > 10 {
            println!("  ... ({} more)", report.errors.len() - 10);
        }
    }
}

/// Dual-bar live terminal progress renderer showing:
/// - Overall batch progress (file count, transferred bytes, rolling MB/s)
/// - Current file progress (byte bar, transfer speed MB/s, ETA, current file path)
pub struct ProgressRenderer {
    multi: MultiProgress,
    overall_bar: ProgressBar,
    file_bar: ProgressBar,
    total_files: u64,
    total_bytes: u64,
    done_files: u64,
    committed_bytes: u64,
    current_file_bytes: u64,
    current_file_name: String,
    started_at: Instant,
}

impl ProgressRenderer {
    pub fn new() -> Self {
        Self::with_target(ProgressDrawTarget::stderr())
    }

    #[cfg(test)]
    pub fn new_hidden() -> Self {
        Self::with_target(ProgressDrawTarget::hidden())
    }

    fn with_target(target: ProgressDrawTarget) -> Self {
        let multi = MultiProgress::with_draw_target(target);
        let overall_bar = multi.add(ProgressBar::new_spinner());
        overall_bar.set_style(
            ProgressStyle::with_template("{spinner:.cyan} [{elapsed_precise}] {msg}")
                .expect("valid spinner template"),
        );
        overall_bar.set_message("Scanning device...");

        let file_bar = multi.add(ProgressBar::new(0));
        file_bar.set_style(
            ProgressStyle::with_template(
                "  [{bar:26.green/black}] {decimal_bytes}/{decimal_total_bytes} ({decimal_bytes_per_sec}, ETA {eta}) {msg}",
            )
            .expect("valid file bar template")
            .progress_chars("=> "),
        );
        file_bar.set_message("waiting...");

        Self {
            multi,
            overall_bar,
            file_bar,
            total_files: 0,
            total_bytes: 0,
            done_files: 0,
            committed_bytes: 0,
            current_file_bytes: 0,
            current_file_name: String::new(),
            started_at: Instant::now(),
        }
    }

    pub fn handle(&mut self, event: SyncEvent) {
        match event {
            SyncEvent::ScanProgress {
                files_discovered,
                total_bytes,
            } => {
                self.overall_bar.set_message(format!(
                    "Scanning: {files_discovered} files ({})",
                    format_bytes(total_bytes)
                ));
                self.overall_bar.tick();
            }
            SyncEvent::PlanReady { summary } => {
                self.total_files = summary.to_copy;
                self.total_bytes = summary.to_copy_bytes;
                self.started_at = Instant::now();
                if summary.to_copy > 0 {
                    self.overall_bar.set_length(summary.to_copy);
                    self.overall_bar.set_style(
                        ProgressStyle::with_template(
                            "[{elapsed_precise}] [{bar:26.cyan/blue}] {pos}/{len} {msg}",
                        )
                        .expect("valid overall bar template")
                        .progress_chars("=> "),
                    );
                }
                self.update_overall_msg();
            }
            SyncEvent::FileStarted {
                logical_rel_path,
                size_bytes,
                resumed_from,
            } => {
                self.current_file_name = logical_rel_path;
                self.current_file_bytes = resumed_from;
                self.file_bar.reset();
                self.file_bar.set_length(size_bytes);
                self.file_bar.set_position(resumed_from);
                let label = if resumed_from > 0 {
                    format!(
                        "{} (resumed {})",
                        truncate(&self.current_file_name, 38),
                        format_bytes(resumed_from)
                    )
                } else {
                    truncate(&self.current_file_name, 50)
                };
                self.file_bar.set_message(label);
                self.update_overall_msg();
            }
            SyncEvent::FileProgress {
                logical_rel_path,
                bytes_done,
                total_bytes,
            } => {
                if self.current_file_name != logical_rel_path {
                    self.current_file_name = logical_rel_path;
                }
                self.current_file_bytes = bytes_done;
                self.file_bar.set_length(total_bytes);
                self.file_bar.set_position(bytes_done);
                self.file_bar
                    .set_message(truncate(&self.current_file_name, 50));
                self.update_overall_msg();
            }
            SyncEvent::FileVerifyingSource { logical_rel_path } => {
                self.file_bar.set_message(format!(
                    "verifying BLAKE3: {}",
                    truncate(&logical_rel_path, 36)
                ));
            }
            SyncEvent::FileCommitted { size_bytes, .. } => {
                self.done_files += 1;
                self.committed_bytes += size_bytes;
                self.current_file_bytes = 0;
                if self.total_files > 0 {
                    self.overall_bar.set_position(self.done_files);
                }
                self.update_overall_msg();
            }
            SyncEvent::FileDeduplicated { .. } => {
                self.done_files += 1;
                self.current_file_bytes = 0;
                if self.total_files > 0 {
                    self.overall_bar.set_position(self.done_files);
                }
                self.update_overall_msg();
            }
            SyncEvent::FileDeleted { logical_rel_path } => {
                self.file_bar.set_message(format!(
                    "deleted verified: {}",
                    truncate(&logical_rel_path, 34)
                ));
            }
            SyncEvent::FileFailed {
                logical_rel_path,
                error,
            } => {
                self.done_files += 1;
                self.current_file_bytes = 0;
                if self.total_files > 0 {
                    self.overall_bar.set_position(self.done_files);
                }
                let _ = self
                    .multi
                    .println(format!("  [FAILED] {logical_rel_path}: {error}"));
                self.update_overall_msg();
            }
            SyncEvent::SessionFinished { .. } => {
                self.file_bar.finish_and_clear();
                self.overall_bar.finish_and_clear();
            }
            _ => {}
        }
    }

    fn update_overall_msg(&self) {
        let done_bytes = (self.committed_bytes + self.current_file_bytes).min(self.total_bytes);
        let speed = format_speed_mb_s(done_bytes, self.started_at.elapsed().as_secs_f64());
        self.overall_bar.set_message(format!(
            "{} / {} ({speed})",
            format_bytes(done_bytes),
            format_bytes(self.total_bytes)
        ));
    }
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use usb_sync_sorter::{Blake3Digest, PlanSummary, UsbMode};

    #[test]
    fn formats_bytes_and_mb_per_second() {
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(2_500_000), "2.50 MB");
        assert_eq!(format_speed_mb_s(50_000_000, 2.0), "25.0 MB/s");
        assert_eq!(format_speed_mb_s(10_000, 0.0), "0.0 MB/s");
    }

    #[test]
    fn progress_renderer_handles_full_sync_lifecycle() {
        let mut r = ProgressRenderer::new_hidden();
        r.handle(SyncEvent::SessionStarted {
            session_id: "s1".into(),
            device_id: "adb:1".into(),
            device_name: "Pixel".into(),
            usb_mode: UsbMode::Adb,
            dry_run: false,
        });
        r.handle(SyncEvent::ScanProgress {
            files_discovered: 2,
            total_bytes: 1_000_000,
        });
        r.handle(SyncEvent::PlanReady {
            summary: PlanSummary {
                total_discovered: 2,
                to_copy: 2,
                to_copy_bytes: 1_000_000,
                ..PlanSummary::default()
            },
        });
        r.handle(SyncEvent::FileStarted {
            logical_rel_path: "DCIM/Camera/a.jpg".into(),
            size_bytes: 600_000,
            resumed_from: 100_000,
        });
        r.handle(SyncEvent::FileProgress {
            logical_rel_path: "DCIM/Camera/a.jpg".into(),
            bytes_done: 600_000,
            total_bytes: 600_000,
        });
        r.handle(SyncEvent::FileCommitted {
            logical_rel_path: "DCIM/Camera/a.jpg".into(),
            dest_rel_path: "Media/2026/12 - December/Photos/a.jpg".into(),
            blake3: Blake3Digest([0u8; 32]),
            size_bytes: 600_000,
            collision_renamed: false,
        });
        r.handle(SyncEvent::FileVerifyingSource {
            logical_rel_path: "DCIM/Camera/a.jpg".into(),
        });
        r.handle(SyncEvent::FileDeleted {
            logical_rel_path: "DCIM/Camera/a.jpg".into(),
        });
        r.handle(SyncEvent::FileDeduplicated {
            logical_rel_path: "DCIM/Camera/a_dup.jpg".into(),
            canonical_rel_path: "Media/2026/12 - December/Photos/a.jpg".into(),
            blake3: Blake3Digest([0u8; 32]),
        });
        r.handle(SyncEvent::SessionFinished {
            session_id: "s1".into(),
            status: "completed".into(),
        });
        assert_eq!(r.done_files, 2);
        assert_eq!(r.committed_bytes, 600_000);
    }
}
