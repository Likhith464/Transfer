//! Background USB device authorization daemon and native Windows Toast notifier.

pub mod daemon;
pub mod debounce;
pub mod inspector;
pub mod notify;

pub use daemon::{WatcherConfig, WatcherDaemon};
pub use debounce::{NotifyDecision, TransitionTracker};
pub use inspector::{inspect_device_preview, DevicePreview};
pub use notify::{NotificationPayload, Notifier};
