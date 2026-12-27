use crate::error::TransportError;
use std::path::{Path, PathBuf};
use tokio::process::Command;

/// Resolves `adb.exe` via: explicit flag -> `USB_SYNC_ADB_PATH` -> `PATH` -> Android SDK default.
pub fn locate_adb_binary(explicit: Option<&Path>) -> Option<PathBuf> {
    if let Some(p) = explicit {
        if p.exists() {
            return Some(p.to_path_buf());
        }
    }
    if let Ok(env_p) = std::env::var("USB_SYNC_ADB_PATH") {
        let p = PathBuf::from(env_p);
        if p.exists() {
            return Some(p);
        }
    }

    let bin_name = if cfg!(windows) { "adb.exe" } else { "adb" };
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join(bin_name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    #[cfg(windows)]
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        let sdk_adb = PathBuf::from(local)
            .join("Android")
            .join("Sdk")
            .join("platform-tools")
            .join("adb.exe");
        if sdk_adb.is_file() {
            return Some(sdk_adb);
        }
    }

    None
}

/// Ensures the local ADB daemon is listening on `127.0.0.1:5037` without flashing a console window.
pub async fn ensure_server_running(adb_bin: &Path) -> Result<(), TransportError> {
    let mut cmd = Command::new(adb_bin);
    cmd.arg("start-server")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    let status = cmd.status().await.map_err(|e| TransportError::Protocol {
        backend: "adb",
        message: format!(
            "failed to execute '{} start-server': {e}",
            adb_bin.display()
        ),
    })?;
    if !status.success() {
        return Err(TransportError::Protocol {
            backend: "adb",
            message: format!("adb start-server exited with status {status}"),
        });
    }
    Ok(())
}

/// Fallback whole-file pull using `adb.exe pull` for OEM daemons that reject raw `sync:` `RECV`.
pub async fn adb_pull_file(
    adb_bin: &Path,
    serial: &str,
    remote_path: &str,
    dest_part_path: &Path,
) -> Result<u64, TransportError> {
    let mut cmd = Command::new(adb_bin);
    cmd.args(["-s", serial, "pull", remote_path])
        .arg(dest_part_path);
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    let output = cmd.output().await.map_err(|e| TransportError::Protocol {
        backend: "adb-cli",
        message: format!("failed to execute adb pull: {e}"),
    })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(TransportError::Protocol {
            backend: "adb-cli",
            message: format!("adb pull '{remote_path}' failed: {stderr}"),
        });
    }
    let meta = tokio::fs::metadata(dest_part_path).await?;
    Ok(meta.len())
}

/// Safely single-quotes a POSIX shell argument for Android `mksh` / `sh`.
pub fn shell_quote(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 2);
    out.push('\'');
    for ch in raw.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}
