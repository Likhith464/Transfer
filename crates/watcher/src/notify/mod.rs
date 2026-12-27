#[cfg(windows)]
pub mod windows;

use std::path::PathBuf;
use usb_sync_sorter::UsbMode;

#[derive(Debug, Clone)]
pub struct NotificationPayload {
    pub device_id: String,
    pub device_name: String,
    pub usb_mode: UsbMode,
    pub new_items: u64,
    pub scan_truncated: bool,
    pub dest_root: PathBuf,
    pub state_db_path: PathBuf,
    pub adb_path: Option<PathBuf>,
    pub cli_exe_path: PathBuf,
}

pub trait Notifier: Send + Sync {
    fn show_device_ready(&self, payload: &NotificationPayload) -> Result<(), String>;
}

/// Fallback logger notifier for non-Windows hosts or headless tests.
pub struct LogNotifier;

impl Notifier for LogNotifier {
    fn show_device_ready(&self, payload: &NotificationPayload) -> Result<(), String> {
        let count_label = if payload.scan_truncated {
            format!("{}+", payload.new_items)
        } else {
            payload.new_items.to_string()
        };
        tracing::info!(
            device = %payload.device_name,
            mode = %payload.usb_mode.display_label(),
            new_items = %count_label,
            "Device ready to sync"
        );
        Ok(())
    }
}

pub fn default_notifier() -> Box<dyn Notifier> {
    #[cfg(windows)]
    {
        Box::new(windows::WindowsToastNotifier::default())
    }
    #[cfg(not(windows))]
    {
        Box::new(LogNotifier)
    }
}
