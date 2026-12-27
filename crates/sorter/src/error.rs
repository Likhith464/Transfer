use thiserror::Error;

#[derive(Debug, Error)]
pub enum SortError {
    #[error("I/O error while reading '{path}': {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },

    #[error("deduplication index error: {0}")]
    Index(String),

    #[error("invalid BLAKE3 hex digest: {0}")]
    InvalidDigestHex(String),
}
