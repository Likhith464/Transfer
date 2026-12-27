use std::collections::HashMap;
use usb_sync_core::transport::{AuthState, DeviceDescriptor, DeviceEvent, TransportKind};
use usb_sync_sorter::UsbMode;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotifyDecision {
    Ignore,
    Notify { device: DeviceDescriptor },
}

#[derive(Debug, Clone)]
struct TrackedState {
    auth: AuthState,
    mode: UsbMode,
    transport: TransportKind,
    last_notified_at: Option<i64>,
}

/// Tracks authorization state transitions across ADB and WPD so popups fire:
/// - ONLY when a device transitions into `AuthState::Ready` (or changes USB mode while Ready),
/// - NEVER repeatedly during rapid USB flaps inside `cooldown_secs`,
/// - Preferring ADB over duplicate WPD rows for the same physical serial.
pub struct TransitionTracker {
    cooldown_secs: i64,
    by_device: HashMap<String, TrackedState>,
    active_adb_serials: HashMap<String, i64>,
}

impl TransitionTracker {
    pub fn new(cooldown_secs: i64) -> Self {
        Self {
            cooldown_secs,
            by_device: HashMap::new(),
            active_adb_serials: HashMap::new(),
        }
    }

    /// Clears the notified timestamp when a Ready event could not be opened or had
    /// inaccessible storage (e.g. locked phone in WPD), so the next ready event retries cleanly.
    pub fn mark_unnotified(&mut self, device_id: &str) {
        if let Some(state) = self.by_device.get_mut(device_id) {
            state.auth = AuthState::Unauthorized;
            state.last_notified_at = None;
        }
    }

    pub fn observe(&mut self, ev: &DeviceEvent) -> NotifyDecision {
        let dev = &ev.device;
        let serial_norm = dev.serial_or_hw_id.trim().to_ascii_lowercase();

        // Losing authorization must release the serial for a usable MTP connection.
        // Retain disconnected state so a cable flap preserves last_notified_at.
        if dev.auth_state != AuthState::Ready && dev.transport == TransportKind::Adb {
            self.active_adb_serials.remove(&serial_norm);
        }
        self.by_device.retain(|_, state| {
            state.auth != AuthState::Disconnected
                || state
                    .last_notified_at
                    .is_some_and(|ts| ev.timestamp_epoch.saturating_sub(ts) < self.cooldown_secs)
        });

        // Ignore unauthorized / authorizing / offline until user grants permission on phone.
        if dev.auth_state != AuthState::Ready {
            self.by_device.insert(
                dev.id.0.clone(),
                TrackedState {
                    auth: dev.auth_state,
                    mode: dev.mode,
                    transport: dev.transport,
                    last_notified_at: self
                        .by_device
                        .get(&dev.id.0)
                        .and_then(|s| s.last_notified_at),
                },
            );
            return NotifyDecision::Ignore;
        }

        // Suppress duplicate WPD notification if ADB is already Ready for the same phone serial.
        if dev.transport != TransportKind::Adb && !serial_norm.is_empty() {
            if self.active_adb_serials.contains_key(&serial_norm) {
                return NotifyDecision::Ignore;
            }
        }
        if dev.transport == TransportKind::Adb && !serial_norm.is_empty() {
            self.active_adb_serials
                .insert(serial_norm.clone(), ev.timestamp_epoch);
        }

        let prev = self.by_device.get(&dev.id.0).cloned();
        let state_changed = match &prev {
            None => true,
            Some(p) => {
                p.auth != AuthState::Ready || p.mode != dev.mode || p.transport != dev.transport
            }
        };
        let cooldown_elapsed = match prev.as_ref().and_then(|p| p.last_notified_at) {
            None => true,
            Some(ts) => ev.timestamp_epoch.saturating_sub(ts) >= self.cooldown_secs,
        };

        let should_notify = state_changed && cooldown_elapsed;
        self.by_device.insert(
            dev.id.0.clone(),
            TrackedState {
                auth: dev.auth_state,
                mode: dev.mode,
                transport: dev.transport,
                last_notified_at: if should_notify {
                    Some(ev.timestamp_epoch)
                } else {
                    prev.and_then(|p| p.last_notified_at)
                },
            },
        );

        if should_notify {
            NotifyDecision::Notify {
                device: dev.clone(),
            }
        } else {
            NotifyDecision::Ignore
        }
    }
}
