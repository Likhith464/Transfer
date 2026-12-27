use anyhow::Result;
use std::path::PathBuf;
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use usb_sync_core::config::default_app_data_dir;
use usb_sync_core::{default_dest_root, StateStore};
use usb_sync_watcher::{WatcherConfig, WatcherDaemon};

#[allow(clippy::too_many_arguments)]
pub async fn run(
    dest: Option<PathBuf>,
    background: bool,
    log_file: Option<PathBuf>,
    register_toast: bool,
    cooldown_secs: i64,
    preview_timeout_secs: u64,
    exclude_whatsapp_sent: bool,
    state_db: PathBuf,
    adb_path: Option<PathBuf>,
    cancel: CancellationToken,
) -> Result<()> {
    if register_toast {
        #[cfg(windows)]
        {
            usb_sync_watcher::notify::windows::WindowsToastNotifier::register_aumid(
                usb_sync_watcher::notify::windows::DEFAULT_AUMID,
                "USB Sync Engine",
            )
            .map_err(|e| anyhow::anyhow!(e))?;
            println!(
                "Registered Windows Toast AUMID '{}'.",
                usb_sync_watcher::notify::windows::DEFAULT_AUMID
            );
            return Ok(());
        }
        #[cfg(not(windows))]
        {
            println!("Toast AUMID registration is Windows-only.");
            return Ok(());
        }
    }

    let dest_root = dest.unwrap_or_else(default_dest_root);
    let cli_exe_path = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("usb-sync"));

    if background {
        let log_path = log_file.unwrap_or_else(|| default_app_data_dir().join("watcher.log"));
        if let Some(parent) = log_path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let mut cmd = std::process::Command::new(&cli_exe_path);
        cmd.arg("watch")
            .arg("--dest")
            .arg(&dest_root)
            .arg("--state-db")
            .arg(&state_db)
            .arg("--log-file")
            .arg(&log_path)
            .arg("--cooldown-secs")
            .arg(cooldown_secs.to_string())
            .arg("--preview-timeout-secs")
            .arg(preview_timeout_secs.to_string())
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        if exclude_whatsapp_sent {
            cmd.arg("--exclude-whatsapp-sent");
        }
        if let Some(ref adb) = adb_path {
            cmd.arg("--adb-path").arg(adb);
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const DETACHED_PROCESS: u32 = 0x0000_0008;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(DETACHED_PROCESS | CREATE_NO_WINDOW);
        }
        let child = cmd.spawn()?;
        println!(
            "Started usb-sync watcher silently in background (PID: {}, log: {}).",
            child.id(),
            log_path.display()
        );
        return Ok(());
    }

    let store = StateStore::open(&state_db)?;
    let cfg = WatcherConfig {
        dest_root,
        state_db_path: state_db,
        cli_exe_path,
        adb_path,
        include_whatsapp_sent: !exclude_whatsapp_sent,
        cooldown_secs,
        preview_timeout: Duration::from_secs(preview_timeout_secs),
        pause_flag: None,
    };

    let daemon = WatcherDaemon::new(store, cfg);
    daemon.run(cancel).await.map_err(|e| anyhow::anyhow!(e))
}
