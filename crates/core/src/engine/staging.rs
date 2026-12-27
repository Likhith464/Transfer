use crate::error::SyncError;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

const CROSS_VOL_CHUNK_BYTES: usize = 1024 * 1024; // 1 MiB chunked copy across volumes

/// Builds a Windows extended-length path (`\\?\...`) when approaching `MAX_PATH`,
/// leaving shorter paths clean for logs and cross-platform behavior.
pub fn to_fs_path(path: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        let s = path.to_string_lossy();
        if path.is_absolute() && !s.starts_with(r"\\?\") && s.len() >= 240 {
            if let Some(rest) = s.strip_prefix(r"\\") {
                return PathBuf::from(format!(r"\\?\UNC\{rest}"));
            }
            return PathBuf::from(format!(r"\\?\{s}"));
        }
    }
    path.to_path_buf()
}

pub fn join_rel_path(root: &Path, rel_slash_path: &str) -> PathBuf {
    let mut out = root.to_path_buf();
    for seg in rel_slash_path.split('/') {
        if !seg.is_empty() && seg != "." && seg != ".." {
            out.push(seg);
        }
    }
    out
}

pub fn staging_part_path(staging_root: &Path, session_id: &str, transfer_id: i64) -> PathBuf {
    staging_root
        .join(session_id)
        .join(format!("{transfer_id}.part"))
}

pub fn ensure_parent_dir(path: &Path) -> Result<(), SyncError> {
    let fs_path = to_fs_path(path);
    if let Some(parent) = fs_path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|source| SyncError::Io {
                path: parent.display().to_string(),
                source,
            })?;
        }
    }
    Ok(())
}

/// Calls `sync_all()` on a completed `.part` file before renaming it into the destination tree.
pub fn fsync_file(path: &Path) -> Result<(), SyncError> {
    let fs_path = to_fs_path(path);
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&fs_path)
        .map_err(|source| SyncError::Io {
            path: path.display().to_string(),
            source,
        })?;
    file.sync_all().map_err(|source| SyncError::Io {
        path: path.display().to_string(),
        source,
    })
}

/// Publish without replacing a file created after collision planning.
#[cfg(windows)]
fn publish(src: &Path, dst: &Path) -> std::io::Result<()> {
    use widestring::U16CString;
    use windows::{
        Win32::Storage::FileSystem::{MOVEFILE_WRITE_THROUGH, MoveFileExW},
        core::PCWSTR,
    };
    let wide = |p: &Path| {
        U16CString::from_os_str(p.as_os_str())
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid path"))
    };
    let from = wide(src)?;
    let to = wide(dst)?;
    // SAFETY: both NUL-terminated buffers outlive this synchronous call.
    // REPLACE_EXISTING and COPY_ALLOWED are deliberately absent.
    unsafe {
        MoveFileExW(
            PCWSTR(from.as_ptr()),
            PCWSTR(to.as_ptr()),
            MOVEFILE_WRITE_THROUGH,
        )
    }
    .map_err(|err| std::io::Error::from_raw_os_error(err.code().0 & 0xffff))
}

#[cfg(not(windows))]
fn publish(src: &Path, dst: &Path) -> std::io::Result<()> {
    fs::hard_link(src, dst)?;
    let _ = fs::remove_file(src);
    Ok(())
}

/// Atomically moves a fsynced `.part` file to `dest_abs`.
/// Falls back to copy-to-sibling + fsync + rename + remove if staging and destination
/// sit on different volumes (e.g. `%LOCALAPPDATA%` on `C:` and library on `D:`).
pub fn atomic_commit_staged_file(part_path: &Path, dest_abs: &Path) -> Result<(), SyncError> {
    ensure_parent_dir(dest_abs)?;
    fsync_file(part_path)?;

    let src = to_fs_path(part_path);
    let dst = to_fs_path(dest_abs);

    match publish(&src, &dst) {
        Ok(()) => return Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::CrossesDevices => {}
        Err(source) => {
            return Err(SyncError::Io {
                path: dest_abs.display().to_string(),
                source,
            });
        }
    }

    // Keep the temporary name short even when the destination already uses 255 characters.
    let tmp_name = format!(".transfer-{}.tmp", uuid::Uuid::new_v4());
    let sibling_tmp = dest_abs.with_file_name(tmp_name);
    let sibling_fs = to_fs_path(&sibling_tmp);

    let mut reader = File::open(&src).map_err(|source| SyncError::Io {
        path: part_path.display().to_string(),
        source,
    })?;
    let mut writer = File::create_new(&sibling_fs).map_err(|source| SyncError::Io {
        path: sibling_tmp.display().to_string(),
        source,
    })?;

    let copy_res = (|| -> std::io::Result<()> {
        let mut buf = vec![0u8; CROSS_VOL_CHUNK_BYTES];
        loop {
            let n = reader.read(&mut buf)?;
            if n == 0 {
                break;
            }
            writer.write_all(&buf[..n])?;
        }
        writer.sync_all()
    })()
    .map_err(|source| SyncError::Io {
        path: sibling_tmp.display().to_string(),
        source,
    });
    drop(writer);
    drop(reader);

    if let Err(err) = copy_res {
        let _ = fs::remove_file(&sibling_fs);
        return Err(err);
    }

    publish(&sibling_fs, &dst).map_err(|source| {
        let _ = fs::remove_file(&sibling_fs);
        SyncError::Io {
            path: dest_abs.display().to_string(),
            source,
        }
    })?;
    let _ = fs::remove_file(&src);
    Ok(())
}

pub fn remove_if_exists(path: &Path) {
    let _ = fs::remove_file(to_fs_path(path));
}

pub fn cleanup_empty_dir(dir: &Path) {
    let _ = fs::remove_dir(to_fs_path(dir));
}
