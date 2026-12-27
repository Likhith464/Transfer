use std::path::{Path, PathBuf};

/// Safety buffer kept free on the destination drive (2 GiB).
pub const DEFAULT_DISK_BUFFER_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// Finds the nearest existing ancestor directory for `path` (handles not-yet-created `--dest`).
pub fn nearest_existing_dir(path: &Path) -> Option<PathBuf> {
    let mut cur = path.to_path_buf();
    loop {
        if cur.exists() {
            return Some(cur);
        }
        if !cur.pop() {
            return None;
        }
    }
}

/// Returns available free bytes for the caller on the filesystem containing `path`.
#[cfg(windows)]
pub fn available_disk_space(path: &Path) -> std::io::Result<u64> {
    use widestring::U16CString;
    use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    use windows::core::PCWSTR;

    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    let probe = nearest_existing_dir(&abs).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!(
                "no existing ancestor directory found for '{}'",
                path.display()
            ),
        )
    })?;
    let wide = U16CString::from_os_str(probe.as_os_str()).map_err(|e| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("invalid path: {e}"),
        )
    })?;
    let mut free_available: u64 = 0;
    unsafe {
        GetDiskFreeSpaceExW(PCWSTR(wide.as_ptr()), Some(&mut free_available), None, None)
            .map_err(|e| std::io::Error::other(format!("GetDiskFreeSpaceExW failed: {e}")))?;
    }
    Ok(free_available)
}

#[cfg(not(windows))]
pub fn available_disk_space(_path: &Path) -> std::io::Result<u64> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "disk space probe not implemented for this platform",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn reports_positive_free_space_even_for_nonexistent_child_dest() {
        let tmp = tempfile::tempdir().unwrap();
        let nested = tmp.path().join("does").join("not").join("exist");
        let free = available_disk_space(&nested).unwrap();
        assert!(free > 0);
    }
}
