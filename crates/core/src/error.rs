use thiserror::Error;

#[derive(Debug, Error)]
pub enum TransportError {
    #[error("device '{0}' not found")]
    DeviceNotFound(String),

    #[error("device '{0}' is unauthorized or locked")]
    Unauthorized(String),

    #[error("device disconnected mid-operation: {0}")]
    Disconnected(String),

    #[error("operation unsupported by backend: {0}")]
    Unsupported(String),

    #[error("invalid delete token: {0}")]
    InvalidDeleteToken(String),

    #[error("remote file not found: {0}")]
    RemoteNotFound(String),

    #[error("permission denied on device: {0}")]
    PermissionDenied(String),

    #[error("protocol error ({backend}): {message}")]
    Protocol {
        backend: &'static str,
        message: String,
    },

    #[error("cancelled")]
    Cancelled,

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("data integrity error: {0}")]
    Integrity(String),
}

#[derive(Debug, Error)]
pub enum SyncError {
    #[error(transparent)]
    Transport(#[from] TransportError),

    #[error(transparent)]
    Store(#[from] StoreError),

    #[error(transparent)]
    Sort(#[from] usb_sync_sorter::SortError),

    #[error("I/O error at '{path}': {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },

    #[error(
        "hash mismatch for '{logical_path}': pc={pc_hex}, source={source_hex} (source preserved)"
    )]
    HashMismatch {
        logical_path: String,
        pc_hex: String,
        source_hex: String,
    },

    #[error(
        "insufficient disk space on '{dest}': pending transfer needs {required_bytes} bytes + {buffer_bytes} bytes safety buffer, but only {available_bytes} bytes are available"
    )]
    InsufficientDiskSpace {
        dest: String,
        required_bytes: u64,
        buffer_bytes: u64,
        available_bytes: u64,
    },

    #[error("no authorized device available")]
    NoAuthorizedDevice,

    #[error("cancelled")]
    Cancelled,
}
