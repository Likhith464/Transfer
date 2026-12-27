use crate::error::SortError;
use crate::types::Blake3Digest;
use std::fs::File;
use std::io::{BufReader, Read};
use std::path::Path;

const READ_BUF_BYTES: usize = 1024 * 1024; // 1 MiB sequential read buffer

/// Computes the BLAKE3 digest of an arbitrary `Read` stream using a 1 MiB buffer.
pub fn hash_reader_blake3<R: Read>(reader: &mut R) -> std::io::Result<(Blake3Digest, u64)> {
    let mut hasher = blake3::Hasher::new();
    let mut buf = vec![0u8; READ_BUF_BYTES];
    let mut total = 0u64;
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total += n as u64;
    }
    Ok((Blake3Digest(*hasher.finalize().as_bytes()), total))
}

/// Computes the BLAKE3 digest of a local file sequentially.
pub fn hash_file_blake3(path: &Path) -> Result<(Blake3Digest, u64), SortError> {
    let file = File::open(path).map_err(|source| SortError::Io {
        path: path.display().to_string(),
        source,
    })?;
    let mut reader = BufReader::with_capacity(READ_BUF_BYTES, file);
    hash_reader_blake3(&mut reader).map_err(|source| SortError::Io {
        path: path.display().to_string(),
        source,
    })
}

/// Computes the BLAKE3 digest of a large local file using `rayon` multi-threading
/// over 4 MiB chunks (zero extra mmap dependencies, handles arbitrary file sizes).
pub fn hash_file_blake3_rayon(path: &Path) -> Result<(Blake3Digest, u64), SortError> {
    let file = File::open(path).map_err(|source| SortError::Io {
        path: path.display().to_string(),
        source,
    })?;
    let mut reader = BufReader::with_capacity(4 * READ_BUF_BYTES, file);
    let mut buf = vec![0u8; 4 * READ_BUF_BYTES];
    let mut hasher = blake3::Hasher::new();
    let mut total = 0u64;
    loop {
        let n = reader.read(&mut buf).map_err(|source| SortError::Io {
            path: path.display().to_string(),
            source,
        })?;
        if n == 0 {
            break;
        }
        hasher.update_rayon(&buf[..n]);
        total += n as u64;
    }
    Ok((Blake3Digest(*hasher.finalize().as_bytes()), total))
}
