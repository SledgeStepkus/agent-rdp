//! IPC client for communicating with the daemon.

use std::io;
use std::path::Path;
use std::time::Duration;

use agent_rdp_protocol::{Request, Response, IPC_TOKEN_ENV, IPC_TOKEN_FIELD};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::time::timeout;

/// Default connect timeout in seconds.
const CONNECT_TIMEOUT_SECS: u64 = 15;

/// One request as the line the daemon reads, with the IPC token when there is one. The daemon
/// this CLI starts inherits `AGENT_RDP_IPC_TOKEN`, so both ends agree without further setup.
fn request_line(request: &Request, token: Option<&str>) -> anyhow::Result<String> {
    let mut value = serde_json::to_value(request)?;
    if let (Some(token), Some(fields)) = (token.filter(|t| !t.is_empty()), value.as_object_mut()) {
        fields.insert(IPC_TOKEN_FIELD.to_string(), serde_json::Value::String(token.to_string()));
    }
    Ok(serde_json::to_string(&value)? + "\n")
}

/// IPC client for daemon communication.
pub struct IpcClient {
    #[cfg(unix)]
    stream: tokio::net::UnixStream,
    #[cfg(windows)]
    stream: tokio::net::TcpStream,
}

impl IpcClient {
    /// Connect to the daemon for the given session with a timeout.
    #[cfg(unix)]
    pub async fn connect(socket_path: &Path) -> io::Result<Self> {
        let connect_future = tokio::net::UnixStream::connect(socket_path);
        let stream = timeout(Duration::from_secs(CONNECT_TIMEOUT_SECS), connect_future)
            .await
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("Connection to daemon timed out after {}s", CONNECT_TIMEOUT_SECS),
                )
            })??;
        Ok(Self { stream })
    }

    #[cfg(windows)]
    pub async fn connect(socket_path: &Path) -> io::Result<Self> {
        // On Windows, derive port from session name
        let session = socket_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("default");

        let port = agent_rdp_daemon::get_session_port(session);
        let addr = format!("127.0.0.1:{}", port);
        let connect_future = tokio::net::TcpStream::connect(&addr);
        let stream = timeout(Duration::from_secs(CONNECT_TIMEOUT_SECS), connect_future)
            .await
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("Connection to daemon timed out after {}s", CONNECT_TIMEOUT_SECS),
                )
            })??;
        Ok(Self { stream })
    }

    /// Send a request and receive a response.
    pub async fn send(&mut self, request: &Request, timeout_ms: u64) -> anyhow::Result<Response> {
        let json = request_line(request, std::env::var(IPC_TOKEN_ENV).ok().as_deref())?;

        // Write request and flush to ensure it's sent immediately
        self.stream.write_all(json.as_bytes()).await?;
        self.stream.flush().await?;

        // Read response with timeout
        let response = timeout(
            Duration::from_millis(timeout_ms),
            self.read_response(),
        )
        .await
        .map_err(|_| anyhow::anyhow!("Request timed out"))??;

        Ok(response)
    }

    /// Read a response from the stream.
    async fn read_response(&mut self) -> anyhow::Result<Response> {
        let mut reader = BufReader::new(&mut self.stream);
        let mut line = String::new();
        reader.read_line(&mut line).await?;

        let response: Response = serde_json::from_str(line.trim())?;
        Ok(response)
    }
}

/// Try to connect to an existing daemon, with optional retries.
pub async fn try_connect(socket_path: &Path, retries: u32, delay_ms: u64) -> io::Result<IpcClient> {
    let mut last_error = io::Error::new(io::ErrorKind::Other, "No connection attempts made");

    for _ in 0..retries {
        match IpcClient::connect(socket_path).await {
            Ok(client) => return Ok(client),
            Err(e) => {
                last_error = e;
                tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            }
        }
    }

    Err(last_error)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_line_carries_the_token_only_when_there_is_one() {
        let plain = request_line(&Request::Ping, None).unwrap();
        assert_eq!(plain, "{\"type\":\"ping\"}\n");
        assert_eq!(request_line(&Request::Ping, Some("")).unwrap(), plain);

        let line = request_line(&Request::SessionInfo, Some("s3cret")).unwrap();
        assert!(line.ends_with('\n') && !line.trim_end().contains('\n'));
        let value: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
        assert_eq!(value["type"], "session_info");
        assert_eq!(value["token"], "s3cret");
        // the daemon still reads it as the same request
        assert!(matches!(serde_json::from_str::<Request>(line.trim()).unwrap(), Request::SessionInfo));
    }
}
