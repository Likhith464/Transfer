pub mod devices;
pub mod status;
pub mod sync;
pub mod verify;
pub mod watch;

use crate::args::TransportChoice;
use std::path::PathBuf;
use std::sync::Arc;
use usb_sync_core::transport::adb::AdbProvider;
#[cfg(windows)]
use usb_sync_core::transport::wpd::WpdProvider;
use usb_sync_core::transport::{TransportManager, TransportProvider};

pub fn build_transport_manager(
    choice: TransportChoice,
    adb_path: Option<PathBuf>,
) -> TransportManager {
    let mut providers: Vec<Arc<dyn TransportProvider>> = Vec::new();
    if matches!(choice, TransportChoice::Auto | TransportChoice::Adb) {
        providers.push(Arc::new(AdbProvider::new(adb_path)));
    }
    #[cfg(windows)]
    if matches!(choice, TransportChoice::Auto | TransportChoice::Wpd) {
        providers.push(Arc::new(WpdProvider::new()));
    }
    TransportManager::new(providers)
}
