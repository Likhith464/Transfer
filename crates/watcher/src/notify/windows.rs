use crate::notify::{NotificationPayload, Notifier};
use std::os::windows::process::CommandExt;
use std::process::Command;
use tauri_winrt_notification::{Duration as ToastDuration, Toast};
use winreg::RegKey;
use winreg::enums::HKEY_CURRENT_USER;

pub const DEFAULT_AUMID: &str = "dev.local.usb-sync";
/// Opens a visible console window when spawning `usb-sync sync` from a silent detached watcher.
const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;

pub struct WindowsToastNotifier {
    aumid: String,
}

impl Default for WindowsToastNotifier {
    fn default() -> Self {
        Self {
            aumid: DEFAULT_AUMID.to_string(),
        }
    }
}

impl WindowsToastNotifier {
    pub fn with_aumid(aumid: impl Into<String>) -> Self {
        Self {
            aumid: aumid.into(),
        }
    }

    /// Registers an unpackaged HKCU AppUserModelID so Windows 10/11 displays custom app
    /// name and routes Toast action button activations reliably.
    pub fn register_aumid(aumid: &str, display_name: &str) -> Result<(), String> {
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        let path = format!(r"Software\Classes\AppUserModelId\{aumid}");
        let (key, _) = hkcu
            .create_subkey(&path)
            .map_err(|e| format!("failed to register AUMID '{aumid}': {e}"))?;
        key.set_value("DisplayName", &display_name)
            .map_err(|e| format!("failed to set DisplayName: {e}"))?;
        let _ = key.set_value("ShowInSettings", &1u32);
        Ok(())
    }
}

impl Notifier for WindowsToastNotifier {
    fn show_device_ready(&self, payload: &NotificationPayload) -> Result<(), String> {
        let _ = Self::register_aumid(&self.aumid, "USB Sync Engine");

        let count_str = if payload.scan_truncated {
            format!("{}+ new items ready", payload.new_items)
        } else if payload.new_items == 0 {
            "Up to date (0 new items)".to_string()
        } else if payload.new_items == 1 {
            "1 new item ready".to_string()
        } else {
            format!("{} new items ready", payload.new_items)
        };

        let title = format!("{} connected", payload.device_name);
        let body = format!("Mode: {} • {count_str}", payload.usb_mode.display_label());

        let cli_for_sync = payload.cli_exe_path.clone();
        let dev_for_sync = payload.device_id.clone();
        let dest_for_sync = payload.dest_root.clone();
        let db_for_sync = payload.state_db_path.clone();
        let adb_for_sync = payload.adb_path.clone();

        let show_res = Toast::new(&self.aumid)
            .title(&title)
            .text1(&body)
            .duration(ToastDuration::Long)
            .add_button("Sync Now", "action_sync")
            .add_button("Dry Run", "action_preview")
            .on_activated(move |arg| {
                let mut cmd = Command::new(&cli_for_sync);
                cmd.creation_flags(CREATE_NEW_CONSOLE);
                match arg.as_deref() {
                    Some("action_sync") => {
                        cmd.args(["sync", "--device", &dev_for_sync, "--dest"])
                            .arg(&dest_for_sync)
                            .arg("--state-db")
                            .arg(&db_for_sync);
                        if let Some(ref adb) = adb_for_sync {
                            cmd.arg("--adb-path").arg(adb);
                        }
                        let _ = cmd.spawn();
                    }
                    Some("action_preview") => {
                        cmd.args(["sync", "--device", &dev_for_sync, "--dry-run", "--dest"])
                            .arg(&dest_for_sync)
                            .arg("--state-db")
                            .arg(&db_for_sync);
                        if let Some(ref adb) = adb_for_sync {
                            cmd.arg("--adb-path").arg(adb);
                        }
                        let _ = cmd.spawn();
                    }
                    _ => {}
                }
                Ok(())
            })
            .show();

        if let Err(err) = show_res {
            tracing::warn!(error = %err, "custom AUMID toast failed; falling back to PowerShell AUMID");
            Toast::new(Toast::POWERSHELL_APP_ID)
                .title(&title)
                .text1(&body)
                .text2(&format!(
                    "Run: usb-sync sync --device {}",
                    payload.device_id
                ))
                .duration(ToastDuration::Long)
                .show()
                .map_err(|e| format!("failed to display Windows Toast: {e}"))?;
        }

        Ok(())
    }
}
