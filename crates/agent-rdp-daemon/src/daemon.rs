//! Main daemon event loop.

use std::sync::Arc;
use std::time::{Duration, Instant};

use agent_rdp_protocol::{Request, Response, ResponseData, SessionInfo, ConnectionState, ErrorCode};
use tokio::sync::{broadcast, Mutex};
use tracing::{error, info, warn};

use crate::automation::{new_shared_state, SharedAutomationState};
use crate::handlers;
use crate::ipc_auth::IpcToken;
use crate::ipc_server::IpcServer;
use crate::rdp_session::RdpSession;
use crate::ws_server::WsServerHandle;

/// Shared WebSocket server state that can be started/stopped dynamically.
pub type SharedWsHandle = Arc<Mutex<Option<WsServerHandle>>>;

/// Clipboard change notification receiver (from RDP clipboard backend to daemon).
pub type ClipboardChangedRx = Arc<Mutex<Option<tokio::sync::mpsc::UnboundedReceiver<()>>>>;

/// The main daemon that manages an RDP session.
pub struct Daemon {
    /// Session name.
    session_name: String,

    /// The RDP session (if connected).
    rdp_session: Arc<Mutex<Option<RdpSession>>>,

    /// Automation state for UI automation.
    automation_state: SharedAutomationState,

    /// IPC server for CLI communication.
    ipc_server: IpcServer,

    /// Time when daemon started.
    start_time: Instant,

    /// Shutdown signal sender.
    shutdown_tx: broadcast::Sender<()>,

    /// Channel to receive connection drop notifications from RDP session.
    disconnect_rx: tokio::sync::mpsc::Receiver<()>,

    /// Sender for connection drop notifications (passed to RDP sessions).
    disconnect_tx: tokio::sync::mpsc::Sender<()>,

    /// WebSocket server handle for streaming (shared so connect handler can start it).
    ws_handle: SharedWsHandle,

    /// WebSocket streaming frame rate (used for frame broadcasting).
    stream_fps: u32,

    /// Clipboard change notification receiver (set up when RDP connects with WS streaming).
    clipboard_changed_rx: ClipboardChangedRx,

    /// The secret every request line must carry (`AGENT_RDP_IPC_TOKEN`); None accepts all.
    ipc_token: Option<IpcToken>,
}

impl Daemon {
    /// Create a new daemon for the given session.
    pub async fn new(session_name: String) -> anyhow::Result<Self> {
        // Taken before anything else runs, and removed from the environment.
        let ipc_token = IpcToken::take_from_env();
        let socket_path = crate::get_socket_path(&session_name);

        // Clean up stale socket if it exists
        if socket_path.exists() {
            std::fs::remove_file(&socket_path)?;
        }

        let ipc_server = IpcServer::bind(&socket_path).await?;
        let (shutdown_tx, _) = broadcast::channel(1);
        let (disconnect_tx, disconnect_rx) = tokio::sync::mpsc::channel(1);

        // Default frame rate (can be overridden by ConnectRequest)
        let stream_fps = crate::ws_server::get_stream_fps();

        let rdp_session = Arc::new(Mutex::new(None));

        // Initialize automation state
        let session_dir = crate::get_session_dir(&session_name);
        let automation_state = new_shared_state(session_dir);

        // WebSocket server is started dynamically when connect is called with stream_port > 0
        let ws_handle = Arc::new(Mutex::new(None));

        // Clipboard channels (receivers set up when RDP connects with WS streaming)
        let clipboard_changed_rx = Arc::new(Mutex::new(None));

        info!("Daemon started for session '{}' at {:?}", session_name, socket_path);
        if ipc_token.is_some() {
            info!("IPC requests must carry the token from {}", agent_rdp_protocol::IPC_TOKEN_ENV);
        }

        Ok(Self {
            session_name,
            rdp_session,
            automation_state,
            ipc_server,
            start_time: Instant::now(),
            shutdown_tx,
            disconnect_rx,
            disconnect_tx,
            ws_handle,
            stream_fps,
            clipboard_changed_rx,
            ipc_token,
        })
    }

    /// Run the daemon event loop.
    pub async fn run(&mut self) -> anyhow::Result<()> {
        let mut shutdown_rx = self.shutdown_tx.subscribe();

        // Frame broadcast interval for WebSocket streaming
        let frame_interval = Duration::from_millis(1000 / self.stream_fps.max(1) as u64);
        let mut frame_timer = tokio::time::interval(frame_interval);
        frame_timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            tokio::select! {
                // Accept new CLI connections
                result = self.ipc_server.accept() => {
                    match result {
                        Ok(stream) => {
                            let session = Arc::clone(&self.rdp_session);
                            let automation_state = Arc::clone(&self.automation_state);
                            let ws_handle = Arc::clone(&self.ws_handle);
                            let session_name = self.session_name.clone();
                            let start_time = self.start_time;
                            let shutdown_tx = self.shutdown_tx.clone();
                            let disconnect_tx = self.disconnect_tx.clone();
                            let clipboard_changed_rx = Arc::clone(&self.clipboard_changed_rx);
                            let ipc_token = self.ipc_token.clone();

                            tokio::spawn(async move {
                                if let Err(e) = handle_client(stream, session, automation_state, ws_handle, session_name, start_time, shutdown_tx, disconnect_tx, clipboard_changed_rx, ipc_token).await {
                                    error!("Client handler error: {}", e);
                                }
                            });
                        }
                        Err(e) => {
                            error!("Failed to accept connection: {}", e);
                        }
                    }
                }

                // Handle connection drop from RDP session
                _ = self.disconnect_rx.recv() => {
                    info!("RDP connection dropped, shutting down daemon");
                    break;
                }

                // Handle shutdown signal from client
                _ = shutdown_rx.recv() => {
                    info!("Received shutdown request from client");
                    break;
                }

                // Handle Ctrl+C
                _ = tokio::signal::ctrl_c() => {
                    info!("Received Ctrl+C, cleaning up...");
                    break;
                }

                // Broadcast frames to WebSocket clients
                _ = frame_timer.tick() => {
                    let ws_handle = self.ws_handle.lock().await;
                    if let Some(ref handle) = *ws_handle {
                        if handle.has_clients() {
                            drop(ws_handle); // Release WS lock before acquiring RDP lock
                            let session = self.rdp_session.lock().await;
                            if let Some(ref rdp) = *session {
                                let (width, height, data) = rdp.get_image_data();
                                drop(session); // Release lock before broadcasting
                                let ws_handle = self.ws_handle.lock().await;
                                if let Some(ref handle) = *ws_handle {
                                    handle.broadcast_frame(width, height, &data);
                                }
                            }
                        }
                    }
                }

                // Handle clipboard changed notifications from RDP backend
                result = async {
                    let mut rx_guard = self.clipboard_changed_rx.lock().await;
                    if let Some(ref mut rx) = *rx_guard {
                        rx.recv().await
                    } else {
                        std::future::pending().await
                    }
                } => {
                    if result.is_some() {
                        // Remote clipboard changed - notify WebSocket clients
                        let ws_handle = self.ws_handle.lock().await;
                        if let Some(ref handle) = *ws_handle {
                            handle.broadcast_clipboard_changed();
                        }
                    }
                }
            }
        }

        // Graceful shutdown
        self.shutdown().await
    }

    /// Gracefully shut down the daemon.
    async fn shutdown(&mut self) -> anyhow::Result<()> {
        info!("Shutting down daemon...");

        // Disconnect RDP session if connected
        let mut session = self.rdp_session.lock().await;
        if let Some(rdp) = session.take() {
            if let Err(e) = rdp.disconnect().await {
                warn!("Error during RDP disconnect: {}", e);
            }
        }

        // Clean up socket and PID files
        let socket_path = crate::get_socket_path(&self.session_name);
        let pid_path = crate::get_pid_path(&self.session_name);

        let _ = std::fs::remove_file(&socket_path);
        let _ = std::fs::remove_file(&pid_path);

        info!("Daemon shutdown complete");
        Ok(())
    }
}

/// Handle a single client connection.
#[allow(clippy::too_many_arguments)]
async fn handle_client(
    stream: crate::ipc_server::IpcStream,
    rdp_session: Arc<Mutex<Option<RdpSession>>>,
    automation_state: SharedAutomationState,
    ws_handle: SharedWsHandle,
    session_name: String,
    start_time: Instant,
    shutdown_tx: broadcast::Sender<()>,
    disconnect_tx: tokio::sync::mpsc::Sender<()>,
    clipboard_changed_rx: ClipboardChangedRx,
    ipc_token: Option<IpcToken>,
) -> anyhow::Result<()> {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let (reader, mut writer) = tokio::io::split(stream);
    let mut reader = BufReader::new(reader);
    let mut line = String::new();

    loop {
        line.clear();
        let n = reader.read_line(&mut line).await?;

        if n == 0 {
            // Client disconnected
            break;
        }

        // A daemon with a token answers nothing else - not even whether the line was a valid request.
        if let Some(ref token) = ipc_token {
            if !token.admits(line.trim()) {
                warn!("Refused an IPC request without the right token; closing the connection");
                let resp = Response::error(ErrorCode::Unauthorized, "missing or wrong IPC token");
                let json = serde_json::to_string(&resp)? + "\n";
                writer.write_all(json.as_bytes()).await?;
                writer.flush().await?;
                let _ = writer.shutdown().await;
                return Ok(());
            }
        }

        let request: Request = match serde_json::from_str(line.trim()) {
            Ok(req) => req,
            Err(e) => {
                let resp = Response::error(ErrorCode::InvalidRequest, format!("Invalid request: {}", e));
                let json = serde_json::to_string(&resp)? + "\n";
                writer.write_all(json.as_bytes()).await?;
                writer.flush().await?;
                continue;
            }
        };

        // An audio stream takes over the connection: one response line, then binary frames.
        if matches!(request, Request::AudioAttach) {
            let audio = rdp_session.lock().await.as_ref().map(|rdp| rdp.audio_enabled());
            let response = match audio {
                Some(true) => Response::ok(),
                Some(false) => Response::error(ErrorCode::InvalidRequest, "the session was connected without audio (connect with audio: true)".to_string()),
                None => Response::error(ErrorCode::NotConnected, "not connected".to_string()),
            };
            let attach = response.success;
            let json = serde_json::to_string(&response)? + "\n";
            writer.write_all(json.as_bytes()).await?;
            writer.flush().await?;
            if attach {
                info!("Audio client attached");
                let result = crate::audio::serve(crate::audio::hub(), reader, writer).await;
                info!("Audio client detached");
                return result;
            }
            continue;
        }

        // A frame is a response line and the pictures it announces, as they are.
        if let Request::Frame(params) = request {
            let (response, bytes) = handlers::frame::handle(&rdp_session, params).await;
            let json = serde_json::to_string(&response)? + "\n";
            writer.write_all(json.as_bytes()).await?;
            writer.write_all(&bytes).await?;
            writer.flush().await?;
            continue;
        }

        let is_shutdown = matches!(request, Request::Shutdown);

        let response = process_request(
            request,
            &rdp_session,
            &automation_state,
            &ws_handle,
            &session_name,
            start_time,
            &disconnect_tx,
            &clipboard_changed_rx,
        ).await;

        let json = serde_json::to_string(&response)? + "\n";
        writer.write_all(json.as_bytes()).await?;
        writer.flush().await?;

        // Trigger daemon shutdown if this was a shutdown request
        if is_shutdown {
            info!("Shutdown request received, signaling daemon to exit");
            let _ = shutdown_tx.send(());
            break;
        }
    }

    Ok(())
}

/// Process a single request and return a response.
async fn process_request(
    request: Request,
    rdp_session: &Arc<Mutex<Option<RdpSession>>>,
    automation_state: &SharedAutomationState,
    ws_handle: &SharedWsHandle,
    session_name: &str,
    start_time: Instant,
    disconnect_tx: &tokio::sync::mpsc::Sender<()>,
    clipboard_changed_rx: &ClipboardChangedRx,
) -> Response {
    match request {
        Request::Ping => Response::success(ResponseData::Pong),

        Request::SessionInfo => {
            let session = rdp_session.lock().await;
            let (state, host, width, height, link, keyboard_layout) = if let Some(ref rdp) = *session {
                let options = rdp.link_options();
                let counters = rdp.counters();
                (
                    ConnectionState::Connected,
                    Some(rdp.host().to_string()),
                    Some(rdp.width()),
                    Some(rdp.height()),
                    Some(agent_rdp_protocol::LinkStats {
                        rx_bytes: counters.rx_bytes(),
                        rx_pdus: counters.rx_pdus(),
                        updates: counters.updates(),
                        generation: rdp.generation(),
                        bulk_compression: options.bulk_compression,
                        lossy: options.lossy,
                        remotefx: options.remotefx,
                        graphics_pipeline: options.graphics_pipeline,
                    }),
                    Some(rdp.keyboard_layout()),
                )
            } else {
                (ConnectionState::Disconnected, None, None, None, None, None)
            };

            Response::success(ResponseData::SessionInfo(SessionInfo {
                name: session_name.to_string(),
                state,
                host,
                width,
                height,
                pid: std::process::id(),
                uptime_secs: start_time.elapsed().as_secs(),
                features: Some(agent_rdp_protocol::FEATURES.iter().map(|f| f.to_string()).collect()),
                link,
                keyboard_layout,
            }))
        }

        // Handled in handle_client, which hands the connection to the audio stream.
        Request::AudioAttach => Response::error(ErrorCode::InvalidRequest, "audio_attach is not available here".to_string()),

        // Handled in handle_client, which sends the pictures after the response line.
        Request::Frame(_) => Response::error(ErrorCode::InvalidRequest, "frame is not available here".to_string()),

        Request::Shutdown => {
            // Will trigger shutdown after response is sent
            Response::ok()
        }

        Request::Connect(params) => {
            handlers::connect::handle(rdp_session, automation_state, ws_handle, params, disconnect_tx.clone(), clipboard_changed_rx).await
        }

        Request::Disconnect => {
            handlers::connect::handle_disconnect(rdp_session, automation_state, ws_handle).await
        }

        Request::Screenshot(params) => {
            handlers::screenshot::handle(rdp_session, params).await
        }

        Request::Mouse(action) => {
            handlers::mouse::handle(rdp_session, action).await
        }

        Request::Keyboard(action) => {
            handlers::keyboard::handle(rdp_session, action).await
        }

        Request::Scroll(params) => {
            handlers::scroll::handle(rdp_session, params).await
        }

        Request::Pointer(params) => {
            handlers::pointer::handle(rdp_session, params).await
        }

        Request::Clipboard(action) => {
            handlers::clipboard::handle(rdp_session, action).await
        }

        Request::Drive(action) => {
            handlers::drive::handle(rdp_session, action).await
        }

        Request::Automate(action) => {
            handlers::automate::handle(rdp_session, automation_state, action).await
        }

        Request::Locate(params) => {
            handlers::locate::handle(rdp_session, params).await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ipc_server::IpcStream;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    /// Both ends of one IPC connection: (daemon side, client side).
    async fn stream_pair() -> (IpcStream, IpcStream) {
        #[cfg(windows)]
        {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let (client, accepted) = tokio::join!(tokio::net::TcpStream::connect(addr), listener.accept());
            (accepted.unwrap().0, client.unwrap())
        }
        #[cfg(unix)]
        {
            tokio::net::UnixStream::pair().unwrap()
        }
    }

    /// Sends the lines one by one to a fresh client handler and collects the answers. Stops when
    /// the daemon closes the connection; the bool says whether it did before every line was answered.
    async fn exchange(token: Option<&str>, lines: &[&str]) -> (Vec<Response>, bool) {
        let (daemon_side, client) = stream_pair().await;
        let dir = std::env::temp_dir().join(format!("agent-rdp-ipc-test-{}", std::process::id()));
        let (shutdown_tx, _) = broadcast::channel(1);
        let (disconnect_tx, _disconnect_rx) = tokio::sync::mpsc::channel(1);
        let handler = tokio::spawn(handle_client(
            daemon_side,
            Arc::new(Mutex::new(None)),
            new_shared_state(dir),
            Arc::new(Mutex::new(None)),
            "ipc-test".to_string(),
            Instant::now(),
            shutdown_tx,
            disconnect_tx,
            Arc::new(Mutex::new(None)),
            token.map(IpcToken::new),
        ));

        let (reader, mut writer) = tokio::io::split(client);
        let mut reader = BufReader::new(reader);
        let mut answers = Vec::new();
        let mut closed_early = false;
        for line in lines {
            // A write after the daemon closed may fail - that is a closed connection, too.
            if writer.write_all(format!("{}\n", line).as_bytes()).await.is_err() {
                closed_early = true;
                break;
            }
            let mut answer = String::new();
            let n = tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut answer))
                .await
                .expect("the daemon answers within 5 s")
                .unwrap_or(0);
            if n == 0 {
                closed_early = true;
                break;
            }
            answers.push(serde_json::from_str(answer.trim()).expect("one JSON response per line"));
        }
        if !closed_early {
            // After the last answer the connection must still be open for the next request,
            // unless the last answer was a refusal.
            let refused = answers.last().map(|r: &Response| !r.success && r.error.as_ref().map(|e| e.code) == Some(ErrorCode::Unauthorized));
            if refused == Some(true) {
                let mut rest = String::new();
                let n = tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut rest)).await.expect("closed within 5 s").unwrap_or(0);
                assert_eq!(n, 0, "the daemon closes the connection after a refusal");
            }
        }
        drop(writer);
        let _ = tokio::time::timeout(Duration::from_secs(5), handler).await;
        (answers, closed_early)
    }

    fn is_pong(r: &Response) -> bool {
        r.success && matches!(r.data, Some(ResponseData::Pong))
    }

    fn is_unauthorized(r: &Response) -> bool {
        !r.success && r.error.as_ref().map(|e| e.code) == Some(ErrorCode::Unauthorized)
    }

    #[tokio::test]
    async fn without_a_token_every_request_is_answered() {
        let (answers, closed) = exchange(None, &[r#"{"type":"ping"}"#, r#"{"type":"ping","token":"anything"}"#]).await;
        assert!(!closed);
        assert_eq!(answers.len(), 2);
        assert!(answers.iter().all(is_pong));
    }

    #[tokio::test]
    async fn the_right_token_is_answered_on_every_line() {
        let (answers, closed) = exchange(Some("s3cret"), &[
            r#"{"type":"ping","token":"s3cret"}"#,
            r#"{"type":"session_info","token":"s3cret"}"#,
            r#"{"type":"screenshot","format":"png","token":"s3cret"}"#,
        ]).await;
        assert!(!closed);
        assert!(is_pong(&answers[0]));
        assert!(matches!(answers[1].data, Some(ResponseData::SessionInfo(_))));
        // reaches the handler: not connected, not refused
        assert_eq!(answers[2].error.as_ref().map(|e| e.code), Some(ErrorCode::NotConnected));
    }

    #[tokio::test]
    async fn a_line_without_the_token_is_refused_and_the_connection_closed() {
        let (answers, closed) = exchange(Some("s3cret"), &[r#"{"type":"ping"}"#, r#"{"type":"ping","token":"s3cret"}"#]).await;
        assert_eq!(answers.len(), 1, "nothing after the refusal: {:?}", answers);
        assert!(is_unauthorized(&answers[0]));
        assert!(closed);
    }

    #[tokio::test]
    async fn a_wrong_token_is_refused() {
        let (answers, _) = exchange(Some("s3cret"), &[r#"{"type":"session_info","token":"s3creT"}"#]).await;
        assert_eq!(answers.len(), 1);
        assert!(is_unauthorized(&answers[0]));
    }

    #[tokio::test]
    async fn every_line_needs_it_not_only_the_first() {
        let (answers, closed) = exchange(Some("s3cret"), &[
            r#"{"type":"ping","token":"s3cret"}"#,
            r#"{"type":"shutdown"}"#,
            r#"{"type":"ping","token":"s3cret"}"#,
        ]).await;
        assert!(is_pong(&answers[0]));
        assert!(is_unauthorized(&answers[1]));
        assert_eq!(answers.len(), 2);
        assert!(closed);
    }

    #[tokio::test]
    async fn invalid_lines_and_the_audio_stream_are_refused_too() {
        let (answers, _) = exchange(Some("s3cret"), &["not json"]).await;
        assert!(is_unauthorized(&answers[0]), "no parser error that would tell what the daemon expects");
        let (answers, _) = exchange(Some("s3cret"), &[r#"{"type":"audio_attach"}"#]).await;
        assert!(is_unauthorized(&answers[0]));
        let (answers, _) = exchange(Some("s3cret"), &[r#"{"type":"audio_attach","token":"s3cret"}"#]).await;
        assert_eq!(answers[0].error.as_ref().map(|e| e.code), Some(ErrorCode::NotConnected), "with the token it reaches the audio check");
    }
}
