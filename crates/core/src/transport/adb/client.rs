use crate::error::TransportError;
use std::net::SocketAddr;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

pub const DEFAULT_ADB_ADDR: &str = "127.0.0.1:5037";

pub async fn connect(addr: SocketAddr) -> Result<TcpStream, TransportError> {
    TcpStream::connect(addr)
        .await
        .map_err(|e| TransportError::Protocol {
            backend: "adb",
            message: format!("failed to connect to ADB server at {addr}: {e}"),
        })
}

/// Sends a 4-hex-byte length-prefixed ADB server request (e.g. `host:devices-l`).
pub async fn send_request(stream: &mut TcpStream, req: &str) -> Result<(), TransportError> {
    let header = format!("{:04x}{}", req.len(), req);
    stream.write_all(header.as_bytes()).await?;
    stream.flush().await?;
    Ok(())
}

/// Reads `OKAY` or `FAIL` (+ length-prefixed error message) from the ADB server.
pub async fn read_status(stream: &mut TcpStream) -> Result<(), TransportError> {
    let mut status = [0u8; 4];
    stream.read_exact(&mut status).await.map_err(|e| {
        if e.kind() == std::io::ErrorKind::UnexpectedEof {
            TransportError::Disconnected("ADB server closed connection".to_string())
        } else {
            TransportError::Io(e)
        }
    })?;
    match &status {
        b"OKAY" => Ok(()),
        b"FAIL" => {
            let msg = read_len_prefixed_string(stream).await?;
            Err(TransportError::Protocol {
                backend: "adb",
                message: msg,
            })
        }
        other => Err(TransportError::Protocol {
            backend: "adb",
            message: format!(
                "unexpected ADB status: {:?}",
                String::from_utf8_lossy(other)
            ),
        }),
    }
}

pub async fn read_len_prefixed_string(stream: &mut TcpStream) -> Result<String, TransportError> {
    let mut len_buf = [0u8; 4];
    stream.read_exact(&mut len_buf).await?;
    let len_str = std::str::from_utf8(&len_buf).map_err(|e| TransportError::Protocol {
        backend: "adb",
        message: format!("invalid hex length header: {e}"),
    })?;
    let len = usize::from_str_radix(len_str, 16).map_err(|e| TransportError::Protocol {
        backend: "adb",
        message: format!("invalid hex length '{len_str}': {e}"),
    })?;
    let mut payload = vec![0u8; len];
    stream.read_exact(&mut payload).await?;
    Ok(String::from_utf8_lossy(&payload).into_owned())
}

/// Switches a fresh ADB TCP connection onto the specified device transport (`host:transport:<serial>`).
pub async fn open_device_transport(
    addr: SocketAddr,
    serial: &str,
) -> Result<TcpStream, TransportError> {
    let mut stream = connect(addr).await?;
    send_request(&mut stream, &format!("host:transport:{serial}")).await?;
    read_status(&mut stream).await?;
    Ok(stream)
}

/// Opens a `shell:<cmd>` or `exec:<cmd>` stream on the specified device.
pub async fn open_device_service(
    addr: SocketAddr,
    serial: &str,
    service: &str,
) -> Result<TcpStream, TransportError> {
    let mut stream = open_device_transport(addr, serial).await?;
    send_request(&mut stream, service).await?;
    read_status(&mut stream).await?;
    Ok(stream)
}

/// Runs a short shell command over the ADB socket and collects UTF-8 output.
pub async fn exec_shell_text(
    addr: SocketAddr,
    serial: &str,
    cmd: &str,
) -> Result<String, TransportError> {
    let mut stream = open_device_service(addr, serial, &format!("exec:{cmd}")).await?;
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).await?;
    Ok(String::from_utf8_lossy(&buf).into_owned())
}
