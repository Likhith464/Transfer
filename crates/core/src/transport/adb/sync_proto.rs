use crate::error::TransportError;
use crate::transport::adb::client;
use crate::transport::{ProgressSink, TransferProgress};
use std::net::SocketAddr;
use std::path::Path;
use tokio::fs::OpenOptions;
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufWriter};
use tokio::net::TcpStream;
use tokio_util::sync::CancellationToken;

const STREAM_CHUNK_BYTES: usize = 1024 * 1024; // Fixed 1 MiB streaming buffer

const S_IFMT: u32 = 0o170000;
const S_IFDIR: u32 = 0o040000;
const S_IFREG: u32 = 0o100000;

#[derive(Debug, Clone)]
pub struct SyncEntry {
    pub name: String,
    pub mode: u32,
    pub size: u64,
    pub mtime: i64,
}

impl SyncEntry {
    pub fn is_dir(&self) -> bool {
        (self.mode & S_IFMT) == S_IFDIR
    }

    pub fn is_file(&self) -> bool {
        (self.mode & S_IFMT) == S_IFREG
    }
}

pub async fn open_sync_stream(addr: SocketAddr, serial: &str) -> Result<TcpStream, TransportError> {
    client::open_device_service(addr, serial, "sync:").await
}

pub async fn sync_quit(stream: &mut TcpStream) {
    let _ = stream.write_all(b"QUIT\x00\x00\x00\x00").await;
    let _ = stream.flush().await;
}

/// Sends `LIS2` (64-bit size/mtime, Android 8+) over an open ADB `sync:` stream,
/// automatically falling back to `LIST` (32-bit) if the server rejects `LIS2`.
pub async fn sync_list(
    stream: &mut TcpStream,
    remote_dir: &str,
) -> Result<Vec<SyncEntry>, TransportError> {
    match sync_list_v2(stream, remote_dir).await {
        Ok(entries) => Ok(entries),
        Err(TransportError::Unsupported(_)) => sync_list_v1(stream, remote_dir).await,
        Err(other) => Err(other),
    }
}

async fn sync_list_v2(
    stream: &mut TcpStream,
    remote_dir: &str,
) -> Result<Vec<SyncEntry>, TransportError> {
    let path_bytes = remote_dir.as_bytes();
    let len = u32::try_from(path_bytes.len()).map_err(|_| TransportError::Protocol {
        backend: "adb-sync",
        message: "directory path exceeds u32 length".to_string(),
    })?;
    stream.write_all(b"LIS2").await?;
    stream.write_all(&len.to_le_bytes()).await?;
    stream.write_all(path_bytes).await?;
    stream.flush().await?;

    let mut out = Vec::new();
    let mut id = [0u8; 4];
    loop {
        stream.read_exact(&mut id).await?;
        match &id {
            b"DNT2" => {
                // error(4), dev(8), ino(8), mode(4), nlink(4), uid(4), gid(4), size(8), atime(8), mtime(8), ctime(8), name_len(4) = 72 bytes
                let mut meta = [0u8; 72];
                stream.read_exact(&mut meta).await?;
                let err_code = u32::from_le_bytes([meta[0], meta[1], meta[2], meta[3]]);
                let mode = u32::from_le_bytes([meta[20], meta[21], meta[22], meta[23]]);
                let size = u64::from_le_bytes([
                    meta[36], meta[37], meta[38], meta[39], meta[40], meta[41], meta[42], meta[43],
                ]);
                let mtime = i64::from_le_bytes([
                    meta[52], meta[53], meta[54], meta[55], meta[56], meta[57], meta[58], meta[59],
                ]);
                let name_len =
                    u32::from_le_bytes([meta[68], meta[69], meta[70], meta[71]]) as usize;
                let mut name_buf = vec![0u8; name_len];
                stream.read_exact(&mut name_buf).await?;
                let name = String::from_utf8_lossy(&name_buf).into_owned();
                if err_code == 0 && name != "." && name != ".." {
                    out.push(SyncEntry {
                        name,
                        mode,
                        size,
                        mtime,
                    });
                }
            }
            b"DONE" => {
                let mut _skip = [0u8; 72];
                stream.read_exact(&mut _skip).await?;
                break;
            }
            b"FAIL" => {
                let msg = read_fail_message(stream).await?;
                if out.is_empty() && msg.to_ascii_lowercase().contains("unknown") {
                    return Err(TransportError::Unsupported(
                        "LIS2 not supported".to_string(),
                    ));
                }
                return Err(TransportError::Protocol {
                    backend: "adb-sync",
                    message: format!("LIS2 '{remote_dir}': {msg}"),
                });
            }
            _ => {
                return Err(TransportError::Unsupported(
                    "unexpected LIS2 response; fallback to LIST".to_string(),
                ));
            }
        }
    }
    Ok(out)
}

async fn sync_list_v1(
    stream: &mut TcpStream,
    remote_dir: &str,
) -> Result<Vec<SyncEntry>, TransportError> {
    let path_bytes = remote_dir.as_bytes();
    let len = u32::try_from(path_bytes.len()).map_err(|_| TransportError::Protocol {
        backend: "adb-sync",
        message: "directory path exceeds u32 length".to_string(),
    })?;
    stream.write_all(b"LIST").await?;
    stream.write_all(&len.to_le_bytes()).await?;
    stream.write_all(path_bytes).await?;
    stream.flush().await?;

    let mut out = Vec::new();
    let mut id = [0u8; 4];
    loop {
        stream.read_exact(&mut id).await?;
        match &id {
            b"DENT" => {
                let mut meta = [0u8; 16];
                stream.read_exact(&mut meta).await?;
                let mode = u32::from_le_bytes([meta[0], meta[1], meta[2], meta[3]]);
                let size = u32::from_le_bytes([meta[4], meta[5], meta[6], meta[7]]) as u64;
                let mtime = u32::from_le_bytes([meta[8], meta[9], meta[10], meta[11]]) as i64;
                let name_len =
                    u32::from_le_bytes([meta[12], meta[13], meta[14], meta[15]]) as usize;
                let mut name_buf = vec![0u8; name_len];
                stream.read_exact(&mut name_buf).await?;
                let name = String::from_utf8_lossy(&name_buf).into_owned();
                if name != "." && name != ".." {
                    out.push(SyncEntry {
                        name,
                        mode,
                        size,
                        mtime,
                    });
                }
            }
            b"DONE" => {
                let mut _skip = [0u8; 16];
                stream.read_exact(&mut _skip).await?;
                break;
            }
            b"FAIL" => {
                let msg = read_fail_message(stream).await?;
                return Err(TransportError::Protocol {
                    backend: "adb-sync",
                    message: format!("LIST '{remote_dir}': {msg}"),
                });
            }
            other => {
                return Err(TransportError::Protocol {
                    backend: "adb-sync",
                    message: format!(
                        "unexpected LIST response tag: {:?}",
                        String::from_utf8_lossy(other)
                    ),
                });
            }
        }
    }
    Ok(out)
}

/// Sends `STA2` (64-bit size/mtime) to inspect a remote path, falling back to `STAT` (32-bit).
pub async fn sync_stat(
    stream: &mut TcpStream,
    remote_path: &str,
) -> Result<Option<SyncEntry>, TransportError> {
    match sync_stat_v2(stream, remote_path).await {
        Ok(entry) => Ok(entry),
        Err(TransportError::Unsupported(_)) => sync_stat_v1(stream, remote_path).await,
        Err(other) => Err(other),
    }
}

async fn sync_stat_v2(
    stream: &mut TcpStream,
    remote_path: &str,
) -> Result<Option<SyncEntry>, TransportError> {
    let path_bytes = remote_path.as_bytes();
    let len = u32::try_from(path_bytes.len()).map_err(|_| TransportError::Protocol {
        backend: "adb-sync",
        message: "file path exceeds u32 length".to_string(),
    })?;
    stream.write_all(b"STA2").await?;
    stream.write_all(&len.to_le_bytes()).await?;
    stream.write_all(path_bytes).await?;
    stream.flush().await?;

    let mut hdr = [0u8; 72];
    stream.read_exact(&mut hdr[..4]).await?;
    if &hdr[0..4] != b"STA2" {
        if &hdr[0..4] == b"FAIL" {
            let _ = read_fail_message(stream).await;
        }
        return Err(TransportError::Unsupported(
            "STA2 not supported".to_string(),
        ));
    }
    stream.read_exact(&mut hdr[4..]).await?;
    let err_code = u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]);
    if err_code != 0 {
        return Ok(None);
    }
    let mode = u32::from_le_bytes([hdr[24], hdr[25], hdr[26], hdr[27]]);
    let size = u64::from_le_bytes([
        hdr[40], hdr[41], hdr[42], hdr[43], hdr[44], hdr[45], hdr[46], hdr[47],
    ]);
    let mtime = i64::from_le_bytes([
        hdr[56], hdr[57], hdr[58], hdr[59], hdr[60], hdr[61], hdr[62], hdr[63],
    ]);
    if mode == 0 {
        return Ok(None);
    }
    let name = remote_path
        .rsplit('/')
        .next()
        .unwrap_or(remote_path)
        .to_string();
    Ok(Some(SyncEntry {
        name,
        mode,
        size,
        mtime,
    }))
}

async fn sync_stat_v1(
    stream: &mut TcpStream,
    remote_path: &str,
) -> Result<Option<SyncEntry>, TransportError> {
    let path_bytes = remote_path.as_bytes();
    let len = u32::try_from(path_bytes.len()).map_err(|_| TransportError::Protocol {
        backend: "adb-sync",
        message: "file path exceeds u32 length".to_string(),
    })?;
    stream.write_all(b"STAT").await?;
    stream.write_all(&len.to_le_bytes()).await?;
    stream.write_all(path_bytes).await?;
    stream.flush().await?;

    let mut hdr = [0u8; 16];
    stream.read_exact(&mut hdr).await?;
    if &hdr[0..4] != b"STAT" {
        return Err(TransportError::Protocol {
            backend: "adb-sync",
            message: format!(
                "unexpected STAT tag: {:?}",
                String::from_utf8_lossy(&hdr[0..4])
            ),
        });
    }
    let mode = u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]);
    let size = u32::from_le_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]) as u64;
    let mtime = u32::from_le_bytes([hdr[12], hdr[13], hdr[14], hdr[15]]) as i64;
    if mode == 0 {
        return Ok(None);
    }
    let name = remote_path
        .rsplit('/')
        .next()
        .unwrap_or(remote_path)
        .to_string();
    Ok(Some(SyncEntry {
        name,
        mode,
        size,
        mtime,
    }))
}

/// Streams a remote file using ADB `sync:` `RECV` straight into `dest_part_path` (from byte 0)
/// using a fixed 1 MiB chunk buffer + `BufWriter`, hashing incrementally with BLAKE3 so RAM
/// stays constant even for 10+ GB videos.
pub async fn sync_recv_to_file(
    stream: &mut TcpStream,
    remote_path: &str,
    dest_part_path: &Path,
    expected_size: u64,
    progress: &ProgressSink,
    cancel: &CancellationToken,
) -> Result<(u64, [u8; 32]), TransportError> {
    let file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(dest_part_path)
        .await?;
    let mut writer = BufWriter::with_capacity(STREAM_CHUNK_BYTES, file);
    let mut hasher = blake3::Hasher::new();

    let path_bytes = remote_path.as_bytes();
    let len = u32::try_from(path_bytes.len()).map_err(|_| TransportError::Protocol {
        backend: "adb-sync",
        message: "path exceeds u32 length".to_string(),
    })?;
    stream.write_all(b"RECV").await?;
    stream.write_all(&len.to_le_bytes()).await?;
    stream.write_all(path_bytes).await?;
    stream.flush().await?;

    let mut tag = [0u8; 4];
    let mut len_buf = [0u8; 4];
    let mut buf = vec![0u8; STREAM_CHUNK_BYTES];
    let mut received = 0u64;

    loop {
        if cancel.is_cancelled() {
            return Err(TransportError::Cancelled);
        }
        stream.read_exact(&mut tag).await.map_err(|e| {
            if e.kind() == std::io::ErrorKind::UnexpectedEof {
                TransportError::Disconnected(format!(
                    "disconnected while pulling '{remote_path}' at byte {received}/{expected_size}"
                ))
            } else {
                TransportError::Io(e)
            }
        })?;
        match &tag {
            b"DATA" => {
                stream.read_exact(&mut len_buf).await?;
                let mut remaining = u32::from_le_bytes(len_buf) as u64;
                while remaining > 0 {
                    if cancel.is_cancelled() {
                        return Err(TransportError::Cancelled);
                    }
                    let want = remaining.min(buf.len() as u64) as usize;
                    stream.read_exact(&mut buf[..want]).await?;
                    hasher.update(&buf[..want]);
                    writer.write_all(&buf[..want]).await?;
                    remaining -= want as u64;
                    received += want as u64;
                    progress(TransferProgress {
                        bytes_done: received,
                        total_bytes: expected_size,
                        resumed_from: 0,
                    });
                }
            }
            b"DONE" => {
                let mut _skip = [0u8; 4];
                stream.read_exact(&mut _skip).await?;
                break;
            }
            b"FAIL" => {
                let msg = read_fail_message(stream).await?;
                return Err(TransportError::Protocol {
                    backend: "adb-sync",
                    message: format!("RECV '{remote_path}': {msg}"),
                });
            }
            other => {
                return Err(TransportError::Protocol {
                    backend: "adb-sync",
                    message: format!("unexpected RECV tag: {:?}", String::from_utf8_lossy(other)),
                });
            }
        }
    }

    writer.flush().await?;
    Ok((received, *hasher.finalize().as_bytes()))
}

/// Streams a remote file using ADB `sync:` `RECV` directly into an in-memory BLAKE3 hasher.
pub async fn sync_recv_blake3(
    stream: &mut TcpStream,
    remote_path: &str,
    expected_size: u64,
    progress: &ProgressSink,
    cancel: &CancellationToken,
) -> Result<[u8; 32], TransportError> {
    let mut hasher = blake3::Hasher::new();
    let mut tag = [0u8; 4];
    let mut len_buf = [0u8; 4];
    let path_bytes = remote_path.as_bytes();
    let len = u32::try_from(path_bytes.len()).map_err(|_| TransportError::Protocol {
        backend: "adb-sync",
        message: "path exceeds u32 length".to_string(),
    })?;
    stream.write_all(b"RECV").await?;
    stream.write_all(&len.to_le_bytes()).await?;
    stream.write_all(path_bytes).await?;
    stream.flush().await?;

    let mut received = 0u64;
    let mut buf = vec![0u8; STREAM_CHUNK_BYTES];
    loop {
        if cancel.is_cancelled() {
            return Err(TransportError::Cancelled);
        }
        stream.read_exact(&mut tag).await.map_err(|e| {
            if e.kind() == std::io::ErrorKind::UnexpectedEof {
                TransportError::Disconnected(format!(
                    "disconnected while hashing '{remote_path}' at byte {received}/{expected_size}"
                ))
            } else {
                TransportError::Io(e)
            }
        })?;
        match &tag {
            b"DATA" => {
                stream.read_exact(&mut len_buf).await?;
                let mut remaining = u32::from_le_bytes(len_buf) as u64;
                while remaining > 0 {
                    if cancel.is_cancelled() {
                        return Err(TransportError::Cancelled);
                    }
                    let want = remaining.min(buf.len() as u64) as usize;
                    stream.read_exact(&mut buf[..want]).await?;
                    hasher.update(&buf[..want]);
                    remaining -= want as u64;
                    received += want as u64;
                    progress(TransferProgress {
                        bytes_done: received,
                        total_bytes: expected_size,
                        resumed_from: 0,
                    });
                }
            }
            b"DONE" => {
                let mut _skip = [0u8; 4];
                stream.read_exact(&mut _skip).await?;
                break;
            }
            b"FAIL" => {
                let msg = read_fail_message(stream).await?;
                return Err(TransportError::Protocol {
                    backend: "adb-sync",
                    message: format!("RECV '{remote_path}': {msg}"),
                });
            }
            other => {
                return Err(TransportError::Protocol {
                    backend: "adb-sync",
                    message: format!("unexpected RECV tag: {:?}", String::from_utf8_lossy(other)),
                });
            }
        }
    }
    Ok(*hasher.finalize().as_bytes())
}

async fn read_fail_message(stream: &mut TcpStream) -> Result<String, TransportError> {
    let mut len_buf = [0u8; 4];
    stream.read_exact(&mut len_buf).await?;
    let len = u32::from_le_bytes(len_buf) as usize;
    let mut msg = vec![0u8; len];
    stream.read_exact(&mut msg).await?;
    Ok(String::from_utf8_lossy(&msg).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn loopback_sync_proto_lis2_sta2_and_recv_blake3() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let payload = b"adb-sync-stream-test-bytes-0123456789".to_vec();
        let expected_hash = *blake3::hash(&payload).as_bytes();
        let payload_srv = payload.clone();

        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut cmd = [0u8; 4];
            let mut len_b = [0u8; 4];

            // 1. LIS2 -> reply DNT2 + DONE
            sock.read_exact(&mut cmd).await.unwrap();
            assert_eq!(&cmd, b"LIS2");
            sock.read_exact(&mut len_b).await.unwrap();
            let mut p = vec![0u8; u32::from_le_bytes(len_b) as usize];
            sock.read_exact(&mut p).await.unwrap();
            let name = b"big_4k.mp4";
            let mut meta = [0u8; 72];
            meta[20..24].copy_from_slice(&S_IFREG.to_le_bytes());
            meta[36..44].copy_from_slice(&(5_000_000_000u64).to_le_bytes()); // > 4 GiB!
            meta[52..60].copy_from_slice(&(1_766_800_000i64).to_le_bytes());
            meta[68..72].copy_from_slice(&(name.len() as u32).to_le_bytes());
            sock.write_all(b"DNT2").await.unwrap();
            sock.write_all(&meta).await.unwrap();
            sock.write_all(name).await.unwrap();
            sock.write_all(b"DONE").await.unwrap();
            sock.write_all(&[0u8; 72]).await.unwrap();

            // 2. STA2 -> reply STA2 (> 4 GiB size preserved)
            sock.read_exact(&mut cmd).await.unwrap();
            assert_eq!(&cmd, b"STA2");
            sock.read_exact(&mut len_b).await.unwrap();
            let mut p2 = vec![0u8; u32::from_le_bytes(len_b) as usize];
            sock.read_exact(&mut p2).await.unwrap();
            let mut st = [0u8; 72];
            st[0..4].copy_from_slice(b"STA2");
            st[24..28].copy_from_slice(&S_IFREG.to_le_bytes());
            st[40..48].copy_from_slice(&(5_000_000_000u64).to_le_bytes());
            st[56..64].copy_from_slice(&(1_766_800_000i64).to_le_bytes());
            sock.write_all(&st).await.unwrap();

            // 3. RECV -> reply DATA + DONE
            sock.read_exact(&mut cmd).await.unwrap();
            assert_eq!(&cmd, b"RECV");
            sock.read_exact(&mut len_b).await.unwrap();
            let mut p3 = vec![0u8; u32::from_le_bytes(len_b) as usize];
            sock.read_exact(&mut p3).await.unwrap();
            sock.write_all(b"DATA").await.unwrap();
            sock.write_all(&(payload_srv.len() as u32).to_le_bytes())
                .await
                .unwrap();
            sock.write_all(&payload_srv).await.unwrap();
            sock.write_all(b"DONE").await.unwrap();
            sock.write_all(&0u32.to_le_bytes()).await.unwrap();
        });

        let mut client = TcpStream::connect(addr).await.unwrap();
        let entries = sync_list(&mut client, "/sdcard/DCIM").await.unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].size, 5_000_000_000u64);

        let st = sync_stat(&mut client, "/sdcard/DCIM/big_4k.mp4")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(st.size, 5_000_000_000u64);

        let noop: ProgressSink = Arc::new(|_| {});
        let digest = sync_recv_blake3(
            &mut client,
            "/sdcard/DCIM/big_4k.mp4",
            payload.len() as u64,
            &noop,
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(digest, expected_hash);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn sync_recv_to_file_streams_multi_chunk_and_matches_blake3() {
        let tmp = tempfile::tempdir().unwrap();
        let out_path = tmp.path().join("streamed.part");
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        // 2.5 MiB payload split into a >1 MiB single DATA packet plus a trailing packet
        // to verify the fixed 1 MiB chunk loop handles oversized frames without resizing.
        let chunk_a = vec![0xAAu8; 1_500_000];
        let chunk_b = vec![0x55u8; 1_000_000];
        let mut expected = blake3::Hasher::new();
        expected.update(&chunk_a);
        expected.update(&chunk_b);
        let expected_hash = *expected.finalize().as_bytes();
        let total_len = (chunk_a.len() + chunk_b.len()) as u64;

        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut cmd = [0u8; 4];
            let mut len_b = [0u8; 4];
            sock.read_exact(&mut cmd).await.unwrap();
            assert_eq!(&cmd, b"RECV");
            sock.read_exact(&mut len_b).await.unwrap();
            let mut path_buf = vec![0u8; u32::from_le_bytes(len_b) as usize];
            sock.read_exact(&mut path_buf).await.unwrap();

            for c in [&chunk_a, &chunk_b] {
                sock.write_all(b"DATA").await.unwrap();
                sock.write_all(&(c.len() as u32).to_le_bytes())
                    .await
                    .unwrap();
                sock.write_all(c).await.unwrap();
            }
            sock.write_all(b"DONE").await.unwrap();
            sock.write_all(&0u32.to_le_bytes()).await.unwrap();
        });

        let mut client = TcpStream::connect(addr).await.unwrap();
        let noop: ProgressSink = Arc::new(|_| {});
        let (written, digest) = sync_recv_to_file(
            &mut client,
            "/sdcard/Movies/large.mp4",
            &out_path,
            total_len,
            &noop,
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(written, total_len);
        assert_eq!(digest, expected_hash);
        assert_eq!(std::fs::metadata(&out_path).unwrap().len(), total_len);
        server.await.unwrap();
    }
}
