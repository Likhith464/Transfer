use crate::debounce::{NotifyDecision, TransitionTracker};
use crate::inspector::inspect_device_preview;
use crate::notify::{NotificationPayload, Notifier, default_notifier};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use usb_sync_core::StateStore;
use usb_sync_core::transport::adb::AdbProvider;
#[cfg(windows)]
use usb_sync_core::transport::wpd::WpdProvider;
use usb_sync_core::transport::{DeviceEvent, TransportKind, TransportProvider};

#[derive(Debug, Clone)]
pub struct WatcherConfig {
    pub dest_root: PathBuf,
    pub state_db_path: PathBuf,
    pub cli_exe_path: PathBuf,
    pub adb_path: Option<PathBuf>,
    pub include_whatsapp_sent: bool,
    pub cooldown_secs: i64,
    pub preview_timeout: Duration,
    /// Optional flag set by the desktop UI while a file transfer is active so the
    /// watcher pauses WPD/MTP polling and preview scans until the transfer finishes.
    pub pause_flag: Option<Arc<AtomicBool>>,
}

pub struct WatcherDaemon {
    follow_desktop: bool,
    store: StateStore,
    config: WatcherConfig,
    notifier: Box<dyn Notifier>,
}

impl WatcherDaemon {
    pub fn new(store: StateStore, config: WatcherConfig) -> Self {
        Self {
            follow_desktop: false,
            store,
            config,
            notifier: default_notifier(),
        }
    }

    pub fn with_notifier(
        store: StateStore,
        config: WatcherConfig,
        notifier: Box<dyn Notifier>,
    ) -> Self {
        Self {
            follow_desktop: false,
            store,
            config,
            notifier,
        }
    }

    pub fn follow_desktop_destination(mut self) -> Self {
        self.follow_desktop = true;
        self
    }

    pub async fn run(&self, cancel: CancellationToken) -> Result<(), String> {
        let adb_provider: Arc<dyn TransportProvider> =
            Arc::new(AdbProvider::new(self.config.adb_path.clone()));

        #[cfg(windows)]
        let wpd_provider: Option<Arc<dyn TransportProvider>> = Some(match self.config.pause_flag {
            Some(ref flag) => Arc::new(WpdProvider::with_pause_flag(Arc::clone(flag))),
            None => Arc::new(WpdProvider::new()),
        });
        #[cfg(not(windows))]
        let wpd_provider: Option<Arc<dyn TransportProvider>> = None;

        self.run_with_providers(adb_provider, wpd_provider, cancel)
            .await
    }

    /// Runs the watcher loop against injected transport providers (used directly by tests).
    pub async fn run_with_providers(
        &self,
        adb_provider: Arc<dyn TransportProvider>,
        wpd_provider: Option<Arc<dyn TransportProvider>>,
        cancel: CancellationToken,
    ) -> Result<(), String> {
        let (ev_tx, mut ev_rx) = mpsc::channel::<DeviceEvent>(64);

        let adb_watch = Arc::clone(&adb_provider);
        let adb_tx = ev_tx.clone();
        let adb_cancel = cancel.clone();
        let adb_task = tokio::spawn(async move {
            let _ = adb_watch.watch_events(adb_tx, adb_cancel).await;
        });

        let wpd_task = wpd_provider.as_ref().map(|prov| {
            let p = Arc::clone(prov);
            let tx = ev_tx.clone();
            let c = cancel.clone();
            tokio::spawn(async move {
                let _ = p.watch_events(tx, c).await;
            })
        });
        drop(ev_tx);

        let mut tracker = TransitionTracker::new(self.config.cooldown_secs);
        tracing::info!("usb-sync watcher running; waiting for Android USB authorization events...");

        loop {
            let ev = tokio::select! {
                _ = cancel.cancelled() => break,
                next = ev_rx.recv() => match next {
                    Some(e) => e,
                    None => break,
                }
            };

            tracing::debug!(
                device = %ev.device.display_name,
                transport = %ev.device.transport.display_label(),
                auth = ?ev.device.auth_state,
                mode = %ev.device.mode.display_label(),
                "observed device event"
            );

            // Completely pause watcher processing and event emissions during active transfers.
            if self
                .config
                .pause_flag
                .as_ref()
                .map(|f| f.load(Ordering::Acquire))
                .unwrap_or(false)
            {
                tracing::debug!(device = %ev.device.display_name, "transfer in progress; suppressing watcher event");
                tracker.mark_unnotified(&ev.device.id.0);
                continue;
            }

            let NotifyDecision::Notify { device } = tracker.observe(&ev) else {
                continue;
            };

            let mode_str = device.mode.as_db_str();
            let db_ok = self
                .store
                .should_notify_watcher(&device.id.0, mode_str, self.config.cooldown_secs)
                .unwrap_or(true);
            if !db_ok {
                continue;
            }

            let provider = match device.transport {
                TransportKind::Adb => Some(Arc::clone(&adb_provider)),
                _ => wpd_provider.clone(),
            };
            let Some(prov) = provider else {
                continue;
            };

            if self
                .config
                .pause_flag
                .as_ref()
                .map(|f| f.load(Ordering::Acquire))
                .unwrap_or(false)
            {
                tracing::debug!(device = %device.display_name, "transfer in progress; deferring watcher scan");
                tracker.mark_unnotified(&device.id.0);
                continue;
            }

            let transport = match prov.open(&device.id).await {
                Ok(t) => t,
                Err(err) => {
                    tracing::debug!(device = %device.id, error = %err, "device not yet openable");
                    tracker.mark_unnotified(&device.id.0);
                    continue;
                }
            };

            let dest_root = if self.follow_desktop {
                self.store
                    .desktop_destination()
                    .ok()
                    .flatten()
                    .map(PathBuf::from)
            } else {
                None
            }
            .unwrap_or_else(|| self.config.dest_root.clone());
            let preview = inspect_device_preview(
                transport,
                &self.store,
                &dest_root,
                self.config.include_whatsapp_sent,
                self.config.preview_timeout,
                cancel.clone(),
            )
            .await;

            if cancel.is_cancelled() {
                break;
            }

            // Suppress toast if phone is still locked and exposes zero storage volumes;
            // reset tracker so the next ready event retries once unlocked.
            if !preview.storage_accessible {
                tracing::debug!(device = %device.display_name, "storage not yet accessible (phone may be locked)");
                tracker.mark_unnotified(&device.id.0);
                continue;
            }

            let payload = NotificationPayload {
                device_id: device.id.0.clone(),
                device_name: device.display_name.clone(),
                usb_mode: preview.usb_mode,
                new_items: preview.new_items,
                scan_truncated: preview.scan_truncated,
                dest_root,
                state_db_path: self.config.state_db_path.clone(),
                adb_path: self.config.adb_path.clone(),
                cli_exe_path: self.config.cli_exe_path.clone(),
            };

            if self
                .config
                .pause_flag
                .as_ref()
                .map(|f| f.load(Ordering::Acquire))
                .unwrap_or(false)
            {
                tracing::debug!(device = %device.display_name, "transfer started during preview; suppressing notification");
                tracker.mark_unnotified(&device.id.0);
                continue;
            }

            if let Err(err) = self.notifier.show_device_ready(&payload) {
                tracing::warn!(error = %err, "failed to deliver notification");
            } else {
                let _ = self.store.record_watcher_notification(
                    &device.id.0,
                    "ready",
                    preview.usb_mode.as_db_str(),
                    preview.new_items,
                );
            }
        }

        let _ = adb_task.await;
        if let Some(wt) = wpd_task {
            let _ = wt.await;
        }
        Ok(())
    }
}
