//! UI-agnostic core engine: unified `DeviceTransport` trait, ADB & Windows WPD
//! transports, SQLite WAL state store, resumable transfer manager, and
//! cryptographically verified Cut/Move safety (`DeleteToken`).

pub mod config;
pub mod engine;
pub mod error;
pub mod state;
pub mod transport;

pub use config::{
    EngineConfig, TransferMode, default_dest_root, default_staging_dir, default_state_db_path,
    is_inside_onedrive,
};
pub use engine::{SyncEngine, SyncEvent, SyncReport};
pub use error::{StoreError, SyncError, TransportError};
pub use state::{PendingTransfer, SessionRecord, StateStore};
pub use transport::{
    DeviceDescriptor, DeviceEvent, DeviceId, DeviceTransport, ProgressSink, PullResult,
    ResumeCapability, ScanScope, ScanStats, StorageRoot, TransportCapabilities, TransportKind,
    TransportManager, TransportProvider, correlate_devices, validate_delete_token,
};
