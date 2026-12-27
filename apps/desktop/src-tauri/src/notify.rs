use serde::Serialize;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tauri::{AppHandle, Emitter, Manager};
use usb_sync_watcher::{NotificationPayload, Notifier};

#[derive(Debug, Clone, Serialize)]
pub struct DeviceReadyEvent {
    pub device_id: String,
    pub device_name: String,
    pub usb_mode: String,
    pub usb_mode_label: String,
    pub new_items: u64,
    pub scan_truncated: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct ToastActivatedEvent {
    pub device_id: String,
    pub action: String,
}

pub fn show_and_focus_main_window(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
    }
}

/// Bridges `usb-sync-watcher` notifications to both the Tauri frontend (`usb-device-ready`)
/// and a native Windows Toast whose click/action shows and focuses the desktop window.
pub struct TauriNotifier {
    app: AppHandle,
    pause_flag: Option<Arc<AtomicBool>>,
}

impl TauriNotifier {
    #[allow(dead_code)]
    pub fn new(app: AppHandle) -> Self {
        Self {
            app,
            pause_flag: None,
        }
    }

    pub fn with_pause_flag(app: AppHandle, pause_flag: Arc<AtomicBool>) -> Self {
        Self {
            app,
            pause_flag: Some(pause_flag),
        }
    }
}

impl Notifier for TauriNotifier {
    fn show_device_ready(&self, payload: &NotificationPayload) -> Result<(), String> {
        if self
            .pause_flag
            .as_ref()
            .map(|f| f.load(Ordering::Acquire))
            .unwrap_or(false)
        {
            tracing::debug!(device = %payload.device_name, "suppressing usb-device-ready event during active transfer");
            return Ok(());
        }

        let _ = self.app.emit(
            "usb-device-ready",
            DeviceReadyEvent {
                device_id: payload.device_id.clone(),
                device_name: payload.device_name.clone(),
                usb_mode: payload.usb_mode.as_db_str().to_string(),
                usb_mode_label: payload.usb_mode.display_label().to_string(),
                new_items: payload.new_items,
                scan_truncated: payload.scan_truncated,
            },
        );

        #[cfg(windows)]
        {
            use tauri_winrt_notification::{Duration as ToastDuration, Toast};
            let _ = usb_sync_watcher::notify::windows::WindowsToastNotifier::register_aumid(
                usb_sync_watcher::notify::windows::DEFAULT_AUMID,
                "Transfer (USB Sync)",
            );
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
            let app_cb = self.app.clone();
            let dev_id = payload.device_id.clone();

            let res = Toast::new(usb_sync_watcher::notify::windows::DEFAULT_AUMID)
                .title(&title)
                .text1(&body)
                .duration(ToastDuration::Long)
                .add_button("Open & Preview", "action_preview")
                .add_button("Open Transfer", "action_open")
                .on_activated(move |arg| {
                    show_and_focus_main_window(&app_cb);
                    let _ = app_cb.emit(
                        "usb-toast-activated",
                        ToastActivatedEvent {
                            device_id: dev_id.clone(),
                            action: arg.unwrap_or_else(|| "body".to_string()),
                        },
                    );
                    Ok(())
                })
                .show();

            if let Err(err) = res {
                tracing::warn!(error = %err, "custom AUMID toast failed; falling back to PowerShell AUMID");
                let app_fb = self.app.clone();
                let dev_fb = payload.device_id.clone();
                let _ = Toast::new(Toast::POWERSHELL_APP_ID)
                    .title(&title)
                    .text1(&body)
                    .duration(ToastDuration::Long)
                    .on_activated(move |_| {
                        show_and_focus_main_window(&app_fb);
                        let _ = app_fb.emit(
                            "usb-toast-activated",
                            ToastActivatedEvent {
                                device_id: dev_fb.clone(),
                                action: "body".to_string(),
                            },
                        );
                        Ok(())
                    })
                    .show();
            }
        }

        Ok(())
    }
}
