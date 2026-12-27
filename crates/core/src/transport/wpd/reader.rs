use crate::error::TransportError;
use crate::transport::{ProgressSink, PullResult, TransferProgress};
use std::fs::OpenOptions;
use std::io::{BufWriter, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use widestring::U16CString;
use windows::Win32::Devices::PortableDevices::{
    IPortableDevice, IPortableDeviceResources, WPD_RESOURCE_DEFAULT, WPD_RESOURCE_THUMBNAIL,
};
use windows::Win32::System::Com::IStream;
use windows::Win32::System::Com::STGM_READ;
use windows::Win32::UI::Shell::PropertiesSystem::PROPERTYKEY;
use windows::core::PCWSTR;

const STREAM_CHUNK_BYTES: usize = 1024 * 1024; // Fixed 1 MiB chunk buffer for streaming I/O
const HRESULT_ERROR_BUSY: u32 = 0x8007_00AA; // ERROR_BUSY: "The requested resource is in use"
const GET_STREAM_RETRY_BACKOFF_MS: [u64; 3] = [250, 500, 1000];

/// Calls `GetStream` with bounded retry/backoff (`250ms`, `500ms`, `1000ms`) when
/// Windows WPD/MTP returns `HRESULT 0x800700AA` (`ERROR_BUSY`).
fn get_stream_with_retry<F>(mut open_fn: F) -> Result<IStream, TransportError>
where
    F: FnMut() -> Result<Option<IStream>, windows::core::Error>,
{
    let mut attempt = 0usize;
    loop {
        match open_fn() {
            Ok(Some(stream)) => return Ok(stream),
            Ok(None) => {
                return Err(TransportError::Protocol {
                    backend: "wpd",
                    message: "GetStream returned null IStream".to_string(),
                });
            }
            Err(err) => {
                let code = err.code().0 as u32;
                if code == HRESULT_ERROR_BUSY && attempt < GET_STREAM_RETRY_BACKOFF_MS.len() {
                    let delay_ms = GET_STREAM_RETRY_BACKOFF_MS[attempt];
                    tracing::debug!(
                        attempt = attempt + 1,
                        delay_ms,
                        hresult = format_args!("0x{code:08X}"),
                        "WPD GetStream returned ERROR_BUSY; retrying"
                    );
                    std::thread::sleep(Duration::from_millis(delay_ms));
                    attempt += 1;
                    continue;
                }
                return Err(TransportError::Protocol {
                    backend: "wpd",
                    message: format!("GetStream failed (HRESULT 0x{code:08X}): {}", err.message()),
                });
            }
        }
    }
}

unsafe fn open_wpd_stream(
    resources: &IPortableDeviceResources,
    wide_id: &U16CString,
    resource_key: &PROPERTYKEY,
    optimal_buf: &mut u32,
) -> Result<IStream, TransportError> {
    get_stream_with_retry(|| {
        let mut stream_opt = None;
        unsafe {
            resources.GetStream(
                PCWSTR(wide_id.as_ptr()),
                resource_key,
                STGM_READ.0,
                optimal_buf,
                &mut stream_opt,
            )?;
        }
        Ok(stream_opt)
    })
}

/// Attempts to read the device-generated MTP/PTP thumbnail (`WPD_RESOURCE_THUMBNAIL`).
/// Returns `Ok(None)` cleanly if the phone does not supply a thumbnail for this object.
/// Explicitly drops the WPD `IStream` immediately after reading so MTP stays free.
pub fn pull_object_thumbnail(
    device: &IPortableDevice,
    object_id: &str,
    dest_path: &Path,
    abort_flag: Option<&AtomicBool>,
) -> Result<Option<u64>, TransportError> {
    if abort_flag
        .map(|f| f.load(Ordering::Acquire))
        .unwrap_or(false)
    {
        return Err(TransportError::Cancelled);
    }
    unsafe {
        let content = device.Content().map_err(com_err)?;
        let resources = content.Transfer().map_err(com_err)?;
        let wide_id = U16CString::from_str(object_id).map_err(|e| TransportError::Protocol {
            backend: "wpd",
            message: format!("invalid object id: {e}"),
        })?;
        let mut optimal_buf: u32 = 64 * 1024;
        let stream = match open_wpd_stream(
            &resources,
            &wide_id,
            &WPD_RESOURCE_THUMBNAIL,
            &mut optimal_buf,
        ) {
            Ok(s) => s,
            Err(_) => return Ok(None),
        };

        let mut file = match OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(dest_path)
        {
            Ok(f) => f,
            Err(e) => {
                drop(stream);
                return Err(e.into());
            }
        };
        let buf_len = (optimal_buf as usize).clamp(16 * 1024, 512 * 1024);
        let mut buf = vec![0u8; buf_len];
        let mut total = 0u64;
        let mut read_failed = false;
        let mut aborted = false;
        loop {
            if abort_flag
                .map(|f| f.load(Ordering::Acquire))
                .unwrap_or(false)
            {
                aborted = true;
                break;
            }
            let mut bytes_read: u32 = 0;
            let hr = stream.Read(
                buf.as_mut_ptr() as *mut _,
                buf.len() as u32,
                Some(&mut bytes_read),
            );
            if hr.is_err() {
                read_failed = true;
                break;
            }
            if bytes_read == 0 {
                break;
            }
            if let Err(e) = file.write_all(&buf[..bytes_read as usize]) {
                drop(stream);
                drop(file);
                let _ = std::fs::remove_file(dest_path);
                return Err(e.into());
            }
            total += bytes_read as u64;
        }
        // Release MTP thumbnail stream immediately before flushing or returning.
        drop(stream);
        if aborted {
            drop(file);
            let _ = std::fs::remove_file(dest_path);
            return Err(TransportError::Cancelled);
        }
        if read_failed {
            drop(file);
            let _ = std::fs::remove_file(dest_path);
            return Ok(None);
        }
        file.flush()?;
        if total == 0 {
            drop(file);
            let _ = std::fs::remove_file(dest_path);
            return Ok(None);
        }
        Ok(Some(total))
    }
}

pub fn pull_object_to_file(
    device: &IPortableDevice,
    object_id: &str,
    expected_size: u64,
    dest_part_path: &Path,
    progress: &ProgressSink,
    cancel: &CancellationToken,
) -> Result<PullResult, TransportError> {
    let file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(dest_part_path)?;
    let mut writer = BufWriter::with_capacity(STREAM_CHUNK_BYTES, file);
    let mut hasher = blake3::Hasher::new();

    let total = stream_object(
        device,
        object_id,
        expected_size,
        progress,
        cancel,
        |chunk| {
            hasher.update(chunk);
            writer.write_all(chunk)
        },
    )?;
    writer.flush()?;

    Ok(PullResult {
        bytes_written: total,
        final_offset: total,
        stream_blake3: Some(*hasher.finalize().as_bytes()),
    })
}

pub fn hash_object_blake3(
    device: &IPortableDevice,
    object_id: &str,
    expected_size: u64,
    progress: &ProgressSink,
    cancel: &CancellationToken,
) -> Result<[u8; 32], TransportError> {
    let mut hasher = blake3::Hasher::new();
    stream_object(
        device,
        object_id,
        expected_size,
        progress,
        cancel,
        |chunk| {
            hasher.update(chunk);
            Ok(())
        },
    )?;
    Ok(*hasher.finalize().as_bytes())
}

fn stream_object(
    device: &IPortableDevice,
    object_id: &str,
    expected_size: u64,
    progress: &ProgressSink,
    cancel: &CancellationToken,
    mut on_chunk: impl FnMut(&[u8]) -> std::io::Result<()>,
) -> Result<u64, TransportError> {
    unsafe {
        let content = device.Content().map_err(com_err)?;
        let resources = content.Transfer().map_err(com_err)?;
        let wide_id = U16CString::from_str(object_id).map_err(|e| TransportError::Protocol {
            backend: "wpd",
            message: format!("invalid object id: {e}"),
        })?;
        let mut optimal_buf: u32 = STREAM_CHUNK_BYTES as u32;
        let stream = open_wpd_stream(
            &resources,
            &wide_id,
            &WPD_RESOURCE_DEFAULT,
            &mut optimal_buf,
        )
        .map_err(|err| TransportError::Protocol {
            backend: "wpd",
            message: format!("object '{object_id}': {err}"),
        })?;

        // Always use a fixed 1 MiB chunk buffer so RAM stays flat even on 10+ GB videos.
        let mut buf = vec![0u8; STREAM_CHUNK_BYTES];
        let mut total = 0u64;
        let mut loop_err: Option<TransportError> = None;

        loop {
            if cancel.is_cancelled() {
                loop_err = Some(TransportError::Cancelled);
                break;
            }
            let mut bytes_read: u32 = 0;
            let hr = stream.Read(
                buf.as_mut_ptr() as *mut _,
                buf.len() as u32,
                Some(&mut bytes_read),
            );
            if hr.is_err() {
                let win_err = windows::core::Error::from(hr);
                let code = win_err.code().0 as u32;
                loop_err = Some(TransportError::Disconnected(format!(
                    "WPD stream read error on '{object_id}' at byte {total}/{expected_size} (HRESULT 0x{code:08X}): {}",
                    win_err.message()
                )));
                break;
            }
            if bytes_read == 0 {
                break;
            }
            if let Err(io_err) = on_chunk(&buf[..bytes_read as usize]) {
                loop_err = Some(io_err.into());
                break;
            }
            total += bytes_read as u64;
            progress(TransferProgress {
                bytes_done: total,
                total_bytes: expected_size,
                resumed_from: 0,
            });
        }
        // Release the WPD `IStream` explicitly as soon as reading ends (success or error).
        drop(stream);
        if let Some(err) = loop_err {
            return Err(err);
        }
        Ok(total)
    }
}

fn com_err(e: windows::core::Error) -> TransportError {
    let code = e.code().0 as u32;
    TransportError::Protocol {
        backend: "wpd",
        message: format!("HRESULT 0x{code:08X}: {}", e.message()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn get_stream_retries_on_error_busy_then_fails_after_three_retries() {
        let busy = windows::core::Error::from(windows::core::HRESULT(0x8007_00AAu32 as i32));
        let mut attempts = 0usize;
        let err = get_stream_with_retry(|| {
            attempts += 1;
            Err(busy.clone())
        })
        .unwrap_err();
        assert_eq!(attempts, 4, "1 initial + 3 retries expected on 0x800700AA");
        assert!(err.to_string().contains("0x800700AA"));

        let mut non_busy_attempts = 0usize;
        let other = windows::core::Error::from(windows::core::HRESULT(0x8007_0005u32 as i32));
        let err2 = get_stream_with_retry(|| {
            non_busy_attempts += 1;
            Err(other.clone())
        })
        .unwrap_err();
        assert_eq!(
            non_busy_attempts, 1,
            "non-busy HRESULT must fail immediately"
        );
        assert!(err2.to_string().contains("0x80070005"));
    }
}
