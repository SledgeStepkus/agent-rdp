//! RDP session wrapper using IronRDP.

use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use parking_lot::RwLock;
use thiserror::Error;
use tokio::sync::mpsc;
use tracing::{debug, error, info, warn};

use agent_rdp_protocol::DriveMapping;
use ironrdp_connector::{ClientConnector, ConnectorResult, Credentials, ServerName};
use ironrdp_pdu::gcc::KeyboardType;
use ironrdp_pdu::input::fast_path::FastPathInputEvent;
use ironrdp_pdu::rdp::capability_sets::MajorPlatformType;
use ironrdp_pdu::rdp::client_info::PerformanceFlags;
use ironrdp_session::image::DecodedImage;
use ironrdp_session::{ActiveStage, ActiveStageBuilder, ActiveStageOutput};
use ironrdp_dvc::DrdynvcClient;
use ironrdp_rdpdr::Rdpdr;

use crate::audio::{AudioCapture, AudioPlayback, SharedAudioHub};
use crate::frames::{DirtyMap, FrameSource, LinkCounters};
use crate::automation::{AutomationDvc, SharedDvcState};
use crate::pointer::{self, Pointer};
use crate::rdpdr::MultiDriveBackend;
use ironrdp_rdpsnd::client::{NoopRdpsndBackend, Rdpsnd};
use ironrdp_tokio::{FramedWrite, TokioFramed};
use tokio::net::TcpStream;

pub mod clipboard;

#[derive(Error, Debug)]
pub enum RdpError {
    #[error("Connection failed: {0}")]
    ConnectionFailed(String),

    #[error("Authentication failed")]
    AuthenticationFailed,

    #[error("TLS error: {0}")]
    TlsError(String),

    #[error("Protocol error: {0}")]
    ProtocolError(String),

    #[error("Not connected")]
    NotConnected,

    #[error("Session closed")]
    SessionClosed,

    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),

    #[error("Invalid input: {0}")]
    InvalidInput(String),
}

/// Configuration for an RDP connection.
pub struct RdpConfig {
    pub host: String,
    pub port: u16,
    pub username: String,
    pub password: String,
    pub domain: Option<String>,
    pub width: u16,
    pub height: u16,
    /// Drives to map at connect time.
    pub drives: Vec<DriveMapping>,
    /// Shared DVC state for automation (enables DVC channel if provided).
    pub automation_dvc_state: Option<SharedDvcState>,
    /// Audio redirection (remote sound out, microphone in) through this hub, if provided.
    pub audio: Option<SharedAudioHub>,
    /// How the server may compress what it sends.
    pub link: LinkOptions,
    /// The keyboard layout announced to the server (Windows input locale id).
    pub keyboard_layout: u32,
}

/// The keyboard layout announced when the client names none: US English.
pub const DEFAULT_KEYBOARD_LAYOUT: u32 = 0x409;

/// How the server may compress the picture on its way here. All off is the plain connection:
/// bitmap updates in RDP 6.0 planar compression at 32 bits, nothing else.
#[derive(Debug, Clone, Copy, Default)]
pub struct LinkOptions {
    /// RDP 6.1 bulk compression of the server's data.
    pub bulk_compression: bool,
    /// Lossy bitmap compression (colour subsampling, dynamic colour fidelity).
    pub lossy: bool,
    /// Announce the RemoteFX codec.
    pub remotefx: bool,
    /// The graphics pipeline ([MS-RDPEGFX]): the server sends frames in RemoteFX Progressive,
    /// ClearCodec and planar instead of bitmap updates - what Microsoft's own client uses.
    pub graphics_pipeline: bool,
}

/// The graphics pipeline needs no callbacks: the session composites its output into the picture.
struct GfxEvents;

impl ironrdp_egfx::client::GraphicsPipelineHandler for GfxEvents {}

use crate::automation::DvcCommandReceiver;

/// DRDYNVC messages a dynamic channel sends on its own (the microphone's capture packets).
type DvcUplinkMessage = (u32, Vec<ironrdp_svc::SvcMessage>);

/// AUDIO_INPUT listener: a new microphone channel per server request, fed by the audio hub.
struct AudioInputListener {
    hub: SharedAudioHub,
    uplink: mpsc::UnboundedSender<DvcUplinkMessage>,
}

impl ironrdp_dvc::DvcChannelListener for AudioInputListener {
    fn channel_name(&self) -> &str {
        ironrdp_rdpeai::CHANNEL_NAME
    }

    fn create(&mut self, _channel_id: ironrdp_dvc::DynamicChannelId) -> Option<Box<dyn ironrdp_dvc::DvcClientProcessor>> {
        let uplink = self.uplink.clone();
        Some(Box::new(ironrdp_rdpeai::client::RdpeaiClient::new(
            Box::new(AudioCapture::new(Arc::clone(&self.hub))),
            Box::new(move |channel_id, messages| {
                uplink
                    .send((channel_id, messages))
                    .map_err(|_| ironrdp_pdu::pdu_other_err!("AUDIO_INPUT uplink closed"))
            }),
        )))
    }
}

/// Commands sent to the background frame processor.
enum SessionCommand {
    SendInput(Vec<FastPathInputEvent>),
    /// Set what the clipboard offers (text, picture) and announce it to remote.
    ClipboardSet {
        content: clipboard::LocalClipboard,
        response_tx: tokio::sync::oneshot::Sender<Result<(), String>>,
    },
    /// Get clipboard text from remote.
    ClipboardGet {
        response_tx: tokio::sync::oneshot::Sender<Result<Option<String>, String>>,
    },
    Shutdown,
}

/// Shared session state accessible from the main thread.
struct SharedState {
    image: DecodedImage,
    host: String,
    width: u16,
    height: u16,
    /// Drives that were mapped at connect time.
    drives: Vec<DriveMapping>,
    /// Clipboard state for CLIPRDR.
    clipboard: Arc<parking_lot::Mutex<clipboard::ClipboardState>>,
    /// Which parts of the picture changed when (the `frame` request).
    dirty: DirtyMap,
}

impl crate::frames::Picture for SharedState {
    fn image(&self) -> (u16, u16, &[u8]) {
        (self.image.width(), self.image.height(), self.image.data())
    }

    fn dirty(&self) -> &DirtyMap {
        &self.dirty
    }
}

/// An active RDP session with background frame processing.
pub struct RdpSession {
    /// Shared state (image, connection info)
    shared: Arc<RwLock<SharedState>>,
    /// Channel to send commands to the background task
    command_tx: mpsc::Sender<SessionCommand>,
    /// Whether audio is redirected to the audio hub.
    audio: bool,
    /// What the connection asked of the server's compression.
    link: LinkOptions,
    /// The keyboard layout the connection announced.
    keyboard_layout: u32,
    /// Counters of the connection.
    counters: Arc<LinkCounters>,
    /// Tells waiting `frame` requests that the picture changed.
    changed_rx: tokio::sync::watch::Receiver<u64>,
    /// The shape of the mouse pointer.
    pointer_rx: tokio::sync::watch::Receiver<Pointer>,
    /// Handle to the background task
    _task_handle: tokio::task::JoinHandle<()>,
}

/// Callback type for connection drop notification.
pub type DisconnectNotify = mpsc::Sender<()>;

impl RdpSession {
    /// Establish a new RDP connection.
    ///
    /// If `disconnect_notify` is provided, it will be signaled when the connection drops.
    pub async fn connect(
        config: RdpConfig,
        disconnect_notify: Option<DisconnectNotify>,
    ) -> Result<Self, RdpError> {
        info!("Connecting to {}:{}", config.host, config.port);

        // Build connector config
        let connector_config = ironrdp_connector::Config {
            credentials: Credentials::UsernamePassword {
                username: config.username.clone(),
                password: config.password.clone().into(),
            },
            domain: config.domain.clone(),
            enable_tls: true,
            enable_credssp: true,
            enable_standard_rdp_security: false,
            keyboard_type: KeyboardType::IBM_ENHANCED,
            keyboard_subtype: 0,
            keyboard_functional_keys_count: 12,
            keyboard_layout: config.keyboard_layout,
            connection_type: ironrdp_pdu::gcc::ConnectionType::Lan,
            ime_file_name: String::new(),
            dig_product_id: String::new(),
            desktop_size: ironrdp_connector::DesktopSize {
                width: config.width,
                height: config.height,
            },
            monitor_layout: None,
            desktop_physical_size: None,
            desktop_orientation: None,
            device_scale_factor: None,
            monitor_extended_layout: None,
            relative_mouse_input: false,
            alternate_shell: String::new(),
            work_dir: String::new(),
            remote_application_mode: false,
            rail_support_level: ironrdp_pdu::rdp::capability_sets::RailSupportLevel::empty(),
            compression_type: config
                .link
                .bulk_compression
                .then_some(ironrdp_pdu::rdp::client_info::CompressionType::Rdp61),
            multitransport_flags: None,
            support_dyn_vc_gfx_protocol: config.link.graphics_pipeline,
            bitmap: (config.link.lossy || config.link.remotefx).then(|| ironrdp_connector::BitmapConfig {
                lossy_compression: config.link.lossy,
                color_depth: 32,
                codecs: if config.link.remotefx {
                    ironrdp_pdu::rdp::capability_sets::client_codecs_capabilities(&[]).unwrap_or_default()
                } else {
                    Default::default()
                },
            }),
            client_build: 0,
            client_name: "agent-rdp".to_string(),
            client_dir: String::new(),
            #[cfg(windows)]
            platform: MajorPlatformType::WINDOWS,
            #[cfg(target_os = "macos")]
            platform: MajorPlatformType::MACINTOSH,
            #[cfg(all(not(windows), not(target_os = "macos")))]
            platform: MajorPlatformType::UNIX,
            // The pointer's shape is handed out (the `pointer` request), never drawn into the picture.
            pointer_software_rendering: false,
            // IronRDP's default also sets DISABLE_FULLWINDOWDRAG: Windows then drags only an
            // outline and the window jumps when the button is let go. A client that presses,
            // moves and releases (button_down/button_up with a position) wants the window to
            // follow the pointer, so the window's contents go with the drag.
            performance_flags: PerformanceFlags::DISABLE_MENUANIMATIONS | PerformanceFlags::ENABLE_FONT_SMOOTHING,
            enable_server_pointer: true,
            request_data: None,
            autologon: true,
            enable_audio_playback: config.audio.is_some(),
            enable_audio_capture: config.audio.is_some(),
            desktop_scale_factor: 0,
            hardware_id: None,
            license_cache: None,
            timezone_info: Default::default(),
        };

        // Establish TCP connection
        let addr = format!("{}:{}", config.host, config.port);
        let tcp_stream = TcpStream::connect(&addr).await?;
        let client_addr: SocketAddr = tcp_stream.local_addr()?;
        debug!("TCP connection established from {:?}", client_addr);

        // Create framed transport for initial connection
        let mut framed: TokioFramed<TcpStream> = TokioFramed::new(tcp_stream);

        // Create connector
        let mut connector = ClientConnector::new(connector_config, client_addr);

        // Create clipboard state (shared between backend and session)
        let clipboard_state = Arc::new(parking_lot::Mutex::new(clipboard::ClipboardState::default()));

        // RDPSND (audio) channel - required for RDPDR on Windows 2012+ and good to have.
        // With audio redirection its wave blocks go to the attached audio clients.
        let audio_enabled = config.audio.is_some();
        let rdpsnd = match &config.audio {
            Some(hub) => Rdpsnd::new(Box::new(AudioPlayback::new(Arc::clone(hub)))),
            None => Rdpsnd::new(Box::new(NoopRdpsndBackend)),
        };
        connector.attach_static_channel(rdpsnd);
        // Messages dynamic channels send on their own (the microphone), written by the frame processor.
        let (dvc_uplink_tx, dvc_uplink_rx) = mpsc::unbounded_channel::<DvcUplinkMessage>();

        // Set up CLIPRDR (clipboard) with our custom backend
        let (cliprdr, clipboard_backend_rx) = clipboard::create_cliprdr(Arc::clone(&clipboard_state));
        connector.attach_static_channel(cliprdr);
        info!("Clipboard redirection enabled");

        // Set up RDPDR (drive redirection) if drives are configured
        if !config.drives.is_empty() {
            // Create multi-drive backend with all drive paths
            let mut backend = MultiDriveBackend::new();

            // Configure drives - device IDs start at 1
            let drive_list: Vec<(u32, String)> = config
                .drives
                .iter()
                .enumerate()
                .map(|(idx, d)| {
                    let device_id = (idx + 1) as u32;
                    // Register path for this device ID
                    backend.add_drive(device_id, std::path::PathBuf::from(&d.path));
                    (device_id, d.name.clone())
                })
                .collect();

            let rdpdr = Rdpdr::new(Box::new(backend), "agent-rdp".to_string());
            let rdpdr = rdpdr.with_drives(Some(drive_list.clone()));
            connector.attach_static_channel(rdpdr);

            for (device_id, name) in &drive_list {
                let path = &config.drives[(*device_id - 1) as usize].path;
                info!(
                    "Drive redirection enabled: {} -> \\\\TSCLIENT\\{} (device_id={})",
                    path, name, device_id
                );
            }
        } else if config.audio.is_some() {
            // Windows starts RDPSND only for a client that also has the device redirection channel
            // (FreeRDP loads RDPDR with sound for the same reason) - announce one without drives.
            let rdpdr = Rdpdr::new(Box::new(MultiDriveBackend::new()), "agent-rdp".to_string());
            connector.attach_static_channel(rdpdr);
        }

        // Set up DRDYNVC (dynamic virtual channels) for automation and the microphone, if enabled
        let mut drdynvc: Option<DrdynvcClient> = None;
        let dvc_command_rx: Option<DvcCommandReceiver> = if let Some(dvc_state) = config.automation_dvc_state {
            // Create command channel for sending DVC data
            let (command_tx, command_rx) = tokio::sync::mpsc::unbounded_channel();

            // Store the sender in the shared state
            {
                let mut state = dvc_state.lock();
                state.command_tx = Some(command_tx);
            }

            let automation_dvc = AutomationDvc::new(dvc_state);
            drdynvc = Some(DrdynvcClient::new().with_dynamic_channel(automation_dvc));
            info!("Dynamic Virtual Channel enabled for automation");
            Some(command_rx)
        } else {
            None
        };
        if let Some(hub) = &config.audio {
            let listener = AudioInputListener { hub: Arc::clone(hub), uplink: dvc_uplink_tx };
            drdynvc = Some(drdynvc.unwrap_or_default().with_listener(listener));
            info!("Audio redirection enabled (sound out, microphone in)");
        }
        if config.link.graphics_pipeline {
            // No H.264 decoder: the server then keeps to RemoteFX Progressive, ClearCodec and planar.
            let gfx = ironrdp_egfx::client::GraphicsPipelineClient::new(Box::new(GfxEvents), None);
            drdynvc = Some(drdynvc.unwrap_or_default().with_dynamic_channel(gfx));
            info!("Graphics pipeline (EGFX) announced");
        }
        if let Some(drdynvc) = drdynvc {
            connector.attach_static_channel(drdynvc);
        }

        // Begin connection (pre-TLS)
        let should_upgrade = ironrdp_tokio::connect_begin(&mut framed, &mut connector)
            .await
            .map_err(|e| RdpError::ConnectionFailed(e.to_string()))?;

        // Perform TLS upgrade
        let initial_stream: TcpStream = framed.into_inner_no_leftover();
        let (tls_stream, server_cert) = Self::tls_upgrade(initial_stream, &config.host)
            .await
            .map_err(|e| RdpError::TlsError(e.to_string()))?;
        debug!("TLS connection established");

        // Mark upgrade as done
        let upgraded = ironrdp_tokio::mark_as_upgraded(should_upgrade, &mut connector);

        // Create framed transport for upgraded connection
        let mut upgraded_framed: TokioFramed<tokio_rustls::client::TlsStream<TcpStream>> =
            TokioFramed::new(tls_stream);

        // Extract server public key from certificate
        let server_public_key = Self::extract_public_key(&server_cert)?;

        // Create network client for CredSSP
        let mut network_client = NoopNetworkClient;

        // Convert host to ServerName
        let server_name: ServerName = config.host.clone().into();

        // Finalize connection (post-TLS)
        let outcome = ironrdp_tokio::connect_finalize(
            upgraded,
            connector,
            &mut upgraded_framed,
            &mut network_client,
            server_name,
            server_public_key,
            None, // No Kerberos
        )
        .await
        .map_err(|e| RdpError::ConnectionFailed(e.to_string()))?;
        let connection_result = match outcome {
            ironrdp_connector::ConnectionOutcome::Connected(result) => result,
            ironrdp_connector::ConnectionOutcome::Redirected(_) => {
                return Err(RdpError::ConnectionFailed("the server redirected the connection (not supported)".into()));
            }
        };

        info!("RDP connection established to {}", config.host);

        // Create decoded image for storing desktop state
        let image = DecodedImage::new(
            ironrdp_graphics::image_processing::PixelFormat::RgbA32,
            connection_result.desktop_size.width,
            connection_result.desktop_size.height,
        );

        // Create active stage for ongoing communication
        let active_stage = ActiveStageBuilder {
            static_channels: connection_result.static_channels,
            user_channel_id: connection_result.user_channel_id,
            io_channel_id: connection_result.io_channel_id,
            message_channel_id: connection_result.message_channel_id,
            share_id: connection_result.share_id,
            compression_type: connection_result.compression_type,
            enable_server_pointer: connection_result.enable_server_pointer,
            pointer_software_rendering: connection_result.pointer_software_rendering,
        }
        .build();

        // Create shared state
        let dirty = DirtyMap::new(connection_result.desktop_size.width, connection_result.desktop_size.height);
        let (changed_tx, changed_rx) = tokio::sync::watch::channel(dirty.generation());
        let counters = Arc::new(LinkCounters::default());
        let shared = Arc::new(RwLock::new(SharedState {
            image,
            host: config.host.clone(),
            width: config.width,
            height: config.height,
            drives: config.drives.clone(),
            clipboard: clipboard_state,
            dirty,
        }));

        let (pointer_tx, pointer_rx) = pointer::channel();

        // Create command channel
        let (command_tx, command_rx) = mpsc::channel(32);

        // Spawn background frame processor
        let shared_clone = Arc::clone(&shared);
        let counters_clone = Arc::clone(&counters);
        let task_handle = tokio::spawn(async move {
            run_frame_processor(
                upgraded_framed,
                active_stage,
                shared_clone,
                counters_clone,
                changed_tx,
                pointer_tx,
                command_rx,
                disconnect_notify,
                clipboard_backend_rx,
                dvc_command_rx,
                dvc_uplink_rx,
            )
            .await;
        });

        Ok(Self {
            shared,
            command_tx,
            audio: audio_enabled,
            link: config.link,
            keyboard_layout: config.keyboard_layout,
            counters,
            changed_rx,
            pointer_rx,
            _task_handle: task_handle,
        })
    }

    /// Perform TLS upgrade on the stream.
    async fn tls_upgrade(
        stream: TcpStream,
        server_name: &str,
    ) -> Result<(tokio_rustls::client::TlsStream<TcpStream>, Vec<u8>), std::io::Error> {
        use tokio_rustls::TlsConnector;

        let tls_config = Self::create_tls_config();
        let connector = TlsConnector::from(Arc::new(tls_config));

        // Try to parse as IP address first, then as DNS name
        let server_name = if let Ok(ip) = server_name.parse::<std::net::IpAddr>() {
            rustls::pki_types::ServerName::IpAddress(ip.into())
        } else {
            rustls::pki_types::ServerName::try_from(server_name.to_string())
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?
        };

        let tls_stream = connector.connect(server_name, stream).await?;

        // Get peer certificate
        let (_, server_conn) = tls_stream.get_ref();
        let certs = server_conn
            .peer_certificates()
            .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::Other, "No peer certificate"))?;

        let cert_der = certs
            .first()
            .ok_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::Other, "Empty certificate chain")
            })?
            .to_vec();

        Ok((tls_stream, cert_der))
    }

    /// Create TLS configuration that accepts self-signed certificates.
    fn create_tls_config() -> rustls::ClientConfig {
        // Install ring as the default crypto provider
        let _ = rustls::crypto::ring::default_provider().install_default();

        let mut root_store = rustls::RootCertStore::empty();
        root_store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());

        // RDP servers often use self-signed certificates
        rustls::ClientConfig::builder()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(NoVerifier))
            .with_no_client_auth()
    }

    /// Extract public key from DER-encoded certificate.
    fn extract_public_key(cert_der: &[u8]) -> Result<Vec<u8>, RdpError> {
        use x509_cert::der::Decode;

        let cert = x509_cert::Certificate::from_der(cert_der)
            .map_err(|e| RdpError::TlsError(format!("Failed to parse certificate: {}", e)))?;

        Ok(cert
            .tbs_certificate
            .subject_public_key_info
            .subject_public_key
            .as_bytes()
            .ok_or_else(|| RdpError::TlsError("No public key in certificate".into()))?
            .to_vec())
    }

    /// Get the connected host.
    pub fn host(&self) -> String {
        self.shared.read().host.clone()
    }

    /// Whether the session redirects audio (connected with `audio: true`).
    pub fn audio_enabled(&self) -> bool {
        self.audio
    }

    /// What the connection asked of the server's compression.
    pub fn link_options(&self) -> LinkOptions {
        self.link
    }

    /// The keyboard layout the connection announced.
    pub fn keyboard_layout(&self) -> u32 {
        self.keyboard_layout
    }

    /// Counters of the connection: bytes and PDUs received, graphics updates applied.
    pub fn counters(&self) -> &LinkCounters {
        &self.counters
    }

    /// The picture's current generation (see the `frame` request).
    pub fn generation(&self) -> u64 {
        *self.changed_rx.borrow()
    }

    /// The picture and its changes for a `frame` request - usable without holding the session.
    pub fn frame_source(&self) -> FrameSource<impl crate::frames::Picture> {
        FrameSource::new(Arc::clone(&self.shared), self.changed_rx.clone())
    }

    /// The shape of the mouse pointer, for a `pointer` request - usable without holding the session.
    pub fn pointer(&self) -> tokio::sync::watch::Receiver<Pointer> {
        self.pointer_rx.clone()
    }

    /// Get the desktop width.
    pub fn width(&self) -> u16 {
        self.shared.read().width
    }

    /// Get the desktop height.
    pub fn height(&self) -> u16 {
        self.shared.read().height
    }

    /// Get the drives that were mapped at connect time.
    pub fn get_drives(&self) -> Vec<DriveMapping> {
        self.shared.read().drives.clone()
    }

    /// Get a copy of the current desktop image data.
    pub fn get_image_data(&self) -> (u16, u16, Vec<u8>) {
        let state = self.shared.read();
        let width = state.image.width();
        let height = state.image.height();
        let data = state.image.data().to_vec();
        (width, height, data)
    }

    /// Send input events to the remote desktop.
    pub async fn send_input(&self, events: Vec<FastPathInputEvent>) -> Result<(), RdpError> {
        debug!("Sending {} input events to frame processor", events.len());
        self.command_tx
            .send(SessionCommand::SendInput(events))
            .await
            .map_err(|_| RdpError::SessionClosed)
    }

    /// Send a key combination (e.g., "super+r", "ctrl+c").
    pub async fn send_key_press(&self, keys: &str) -> Result<(), RdpError> {
        use std::time::Duration;

        let key_infos = parse_key_combination(keys)
            .map_err(|e| RdpError::InvalidInput(e))?;

        // Press all keys down
        for info in &key_infos {
            let event = create_key_event(info.scancode, info.extended, false);
            self.send_input(vec![event]).await?;
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        // Small delay before releasing
        tokio::time::sleep(Duration::from_millis(50)).await;

        // Release all keys in reverse order
        for info in key_infos.iter().rev() {
            let event = create_key_event(info.scancode, info.extended, true);
            self.send_input(vec![event]).await?;
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        Ok(())
    }

    /// Send text input as Unicode characters.
    pub async fn send_text(&self, text: &str) -> Result<(), RdpError> {
        use ironrdp_pdu::input::fast_path::KeyboardFlags;
        use std::time::Duration;

        for ch in text.chars() {
            let code = ch as u16;
            let events = vec![
                FastPathInputEvent::UnicodeKeyboardEvent(KeyboardFlags::empty(), code),
                FastPathInputEvent::UnicodeKeyboardEvent(KeyboardFlags::RELEASE, code),
            ];
            self.send_input(events).await?;
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        Ok(())
    }

    /// Set the clipboard content (will be available when remote pastes).
    pub async fn clipboard_set(&self, content: clipboard::LocalClipboard) -> Result<(), RdpError> {
        let (response_tx, response_rx) = tokio::sync::oneshot::channel();
        self.command_tx
            .send(SessionCommand::ClipboardSet { content, response_tx })
            .await
            .map_err(|_| RdpError::SessionClosed)?;

        response_rx
            .await
            .map_err(|_| RdpError::SessionClosed)?
            .map_err(|e| RdpError::ProtocolError(e))
    }

    /// Get clipboard text from remote.
    pub async fn clipboard_get(&self) -> Result<Option<String>, RdpError> {
        self.clipboard_watcher().text().await
    }

    /// A handle that waits for what programs in the session copy, without holding the session.
    pub fn clipboard_watcher(&self) -> ClipboardWatcher {
        let clipboard = Arc::clone(&self.shared.read().clipboard);
        let seq_rx = clipboard.lock().seq.subscribe();
        ClipboardWatcher { command_tx: self.command_tx.clone(), clipboard, seq_rx }
    }

    /// Disconnect from the RDP server.
    pub async fn disconnect(self) -> Result<(), RdpError> {
        info!("Disconnecting from RDP session");
        let _ = self.command_tx.send(SessionCommand::Shutdown).await;
        Ok(())
    }

    /// Set up clipboard change notification channel (for WebSocket integration).
    /// When the remote clipboard changes, a message will be sent through this channel.
    pub fn set_clipboard_changed_notify(&self, tx: mpsc::UnboundedSender<()>) {
        let state = self.shared.read();
        let mut clipboard = state.clipboard.lock();
        clipboard.clipboard_changed_tx = Some(tx);
    }
}

/// Waits for a copy in the session (the clipboard `watch` request).
pub struct ClipboardWatcher {
    command_tx: mpsc::Sender<SessionCommand>,
    clipboard: Arc<parking_lot::Mutex<clipboard::ClipboardState>>,
    seq_rx: tokio::sync::watch::Receiver<u64>,
}

impl ClipboardWatcher {
    /// Waits until the remote clipboard's number is another one than `since`, at most `wait` -
    /// and returns the number it has then.
    pub async fn wait(&mut self, since: u64, wait: Duration) -> u64 {
        let changed = self.seq_rx.wait_for(|seq| *seq != since);
        let _ = tokio::time::timeout(wait, changed).await;
        self.seq()
    }

    /// The number of the content the remote clipboard has now.
    pub fn seq(&self) -> u64 {
        *self.seq_rx.borrow()
    }

    /// Does the remote clipboard hold a text?
    pub fn has_text(&self) -> bool {
        self.clipboard.lock().remote_has_text()
    }

    /// The text of the remote clipboard; None when it holds none.
    pub async fn text(&self) -> Result<Option<String>, RdpError> {
        let (response_tx, response_rx) = tokio::sync::oneshot::channel();
        self.command_tx
            .send(SessionCommand::ClipboardGet { response_tx })
            .await
            .map_err(|_| RdpError::SessionClosed)?;

        response_rx
            .await
            .map_err(|_| RdpError::SessionClosed)?
            .map_err(RdpError::ProtocolError)
    }
}

/// Background task that continuously processes RDP frames.
async fn run_frame_processor(
    mut framed: TokioFramed<tokio_rustls::client::TlsStream<TcpStream>>,
    mut active_stage: ActiveStage,
    shared: Arc<RwLock<SharedState>>,
    counters: Arc<LinkCounters>,
    changed_tx: tokio::sync::watch::Sender<u64>,
    pointer_tx: tokio::sync::watch::Sender<Pointer>,
    mut command_rx: mpsc::Receiver<SessionCommand>,
    disconnect_notify: Option<DisconnectNotify>,
    mut clipboard_backend_rx: mpsc::UnboundedReceiver<clipboard::BackendMessage>,
    mut dvc_command_rx: Option<DvcCommandReceiver>,
    mut dvc_uplink_rx: mpsc::UnboundedReceiver<DvcUplinkMessage>,
) {
    // Without audio no channel holds the uplink sender; a closed uplink then waits forever.
    let mut uplink_open = true;
    info!("Frame processor started");
    let mut graceful_shutdown = false;

    loop {
        tokio::select! {
            // Handle incoming commands
            cmd = command_rx.recv() => {
                match cmd {
                    Some(SessionCommand::SendInput(events)) => {
                        debug!("Frame processor received {} input events", events.len());
                        // Process input and collect response frames
                        let frames_to_send: Vec<Vec<u8>> = {
                            let mut state = shared.write();
                            let state = &mut *state;
                            match active_stage.process_fastpath_input(&mut state.image, &events) {
                                Ok(outputs) => {
                                    debug!("Input processing generated {} outputs", outputs.len());
                                    let mut frames = Vec::new();
                                    let mut regions = Vec::new();
                                    for output in outputs {
                                        match output {
                                            ActiveStageOutput::ResponseFrame(frame) => frames.push(frame),
                                            ActiveStageOutput::GraphicsUpdate(region) => regions.push(region),
                                            _ => {}
                                        }
                                    }
                                    if let Some(generation) = state.dirty.mark(&regions) {
                                        let _ = changed_tx.send(generation);
                                    }
                                    frames
                                }
                                Err(e) => {
                                    error!("Failed to process input: {}", e);
                                    Vec::new()
                                }
                            }
                        };
                        // Send frames after releasing lock
                        debug!("Sending {} input response frames", frames_to_send.len());
                        for frame in &frames_to_send {
                            debug!("Sending input frame of {} bytes", frame.len());
                            if let Err(e) = framed.write_all(frame).await {
                                error!("Failed to send input frame: {}", e);
                            }
                        }
                    }
                    Some(SessionCommand::ClipboardSet { content, response_tx }) => {
                        debug!(
                            "Clipboard set: text {:?} chars, dib {:?} bytes, png {:?} bytes",
                            content.text.as_ref().map(|t| t.len()),
                            content.dib.as_ref().map(|d| d.len()),
                            content.png.as_ref().map(|p| p.len())
                        );
                        let formats = content.formats();
                        // Store the content in clipboard state
                        {
                            let state = shared.read();
                            let mut clipboard = state.clipboard.lock();
                            clipboard.local = content;
                        }
                        // Trigger initiate_copy to announce we have data
                        if let Some(cliprdr) = active_stage.get_svc_processor_mut::<clipboard::CliprdrClient>() {
                            match cliprdr.initiate_copy(&formats) {
                                Ok(messages) => {
                                    if let Ok(pdu_bytes) = active_stage.process_svc_processor_messages(messages) {
                                        let _ = framed.write_all(&pdu_bytes).await;
                                    }
                                    let _ = response_tx.send(Ok(()));
                                }
                                Err(e) => {
                                    let _ = response_tx.send(Err(format!("initiate_copy failed: {}", e)));
                                }
                            }
                        } else {
                            let _ = response_tx.send(Err("Clipboard not available".to_string()));
                        }
                    }
                    Some(SessionCommand::ClipboardGet { response_tx }) => {
                        debug!("Clipboard get requested");
                        // Check if we already have remote text cached
                        let cached = {
                            let state = shared.read();
                            let clipboard = state.clipboard.lock();
                            clipboard.remote_text.clone()
                        };
                        if let Some(text) = cached {
                            let _ = response_tx.send(Ok(Some(text)));
                        } else {
                            // Need to request from remote - store the response channel
                            {
                                let state = shared.read();
                                let mut clipboard = state.clipboard.lock();
                                clipboard.pending_get = Some(response_tx);
                            }
                            // Initiate paste to request data
                            if let Some(cliprdr) = active_stage.get_svc_processor_mut::<clipboard::CliprdrClient>() {
                                match cliprdr.initiate_paste(clipboard::cf_unicodetext()) {
                                    Ok(messages) => {
                                        if let Ok(pdu_bytes) = active_stage.process_svc_processor_messages(messages) {
                                            let _ = framed.write_all(&pdu_bytes).await;
                                        }
                                    }
                                    Err(e) => {
                                        error!("initiate_paste failed: {}", e);
                                        // Return pending response with error
                                        let state = shared.read();
                                        let mut clipboard = state.clipboard.lock();
                                        if let Some(tx) = clipboard.pending_get.take() {
                                            let _ = tx.send(Err(format!("initiate_paste failed: {}", e)));
                                        }
                                    }
                                }
                            }
                        }
                    }
                    Some(SessionCommand::Shutdown) => {
                        info!("Shutdown command received");
                        graceful_shutdown = true;
                        // Collect shutdown frames
                        let frames_to_send: Vec<Vec<u8>> = {
                            if let Ok(outputs) = active_stage.graceful_shutdown() {
                                outputs.into_iter()
                                    .filter_map(|o| {
                                        if let ActiveStageOutput::ResponseFrame(frame) = o {
                                            Some(frame)
                                        } else {
                                            None
                                        }
                                    })
                                    .collect()
                            } else {
                                Vec::new()
                            }
                        };
                        // Send frames
                        for frame in frames_to_send {
                            let _ = framed.write_all(&frame).await;
                        }
                        break;
                    }
                    None => {
                        // Channel closed, exit
                        break;
                    }
                }
            }

            // Process incoming RDP frames
            result = framed.read_pdu() => {
                match result {
                    Ok((action, payload)) => {
                        counters.received(payload.len());
                        // Process frame and collect responses
                        let (frames_to_send, should_terminate) = {
                            let mut state = shared.write();
                            let state = &mut *state;
                            match active_stage.process(&mut state.image, action, &payload, framed.last_read_at()) {
                                Ok(outputs) => {
                                    let mut frames = Vec::new();
                                    let mut regions = Vec::new();
                                    let mut terminate = false;
                                    // a shape from the server's cache comes as "hidden", then the shape: the last one counts
                                    let mut shape = None;
                                    for output in outputs {
                                        if let Some(s) = pointer::Shape::of(&output) {
                                            shape = Some(s);
                                            continue;
                                        }
                                        match output {
                                            ActiveStageOutput::ResponseFrame(frame) => {
                                                frames.push(frame);
                                            }
                                            ActiveStageOutput::GraphicsUpdate(region) => {
                                                regions.push(region);
                                            }
                                            ActiveStageOutput::Terminate(reason) => {
                                                warn!("Session terminated: {:?}", reason);
                                                terminate = true;
                                            }
                                            _ => {}
                                        }
                                    }
                                    if let Some(shape) = shape {
                                        pointer::set(&pointer_tx, shape);
                                    }
                                    // The graphics pipeline may have given the picture another size.
                                    state.dirty.fit(state.image.width(), state.image.height());
                                    counters.updated(regions.len());
                                    if let Some(generation) = state.dirty.mark(&regions) {
                                        let _ = changed_tx.send(generation);
                                    }
                                    (frames, terminate)
                                }
                                Err(e) => {
                                    error!("Failed to process frame: {}", e);
                                    (Vec::new(), false)
                                }
                            }
                        };
                        // Send frames after releasing lock
                        for frame in frames_to_send {
                            if let Err(e) = framed.write_all(&frame).await {
                                error!("Failed to send response frame: {}", e);
                            }
                        }
                        if should_terminate {
                            // Server-initiated termination - notify daemon
                            if let Some(notify) = disconnect_notify {
                                let _ = notify.send(()).await;
                            }
                            return;
                        }
                    }
                    Err(e) => {
                        error!("Failed to read PDU: {}", e);
                        break;
                    }
                }
            }

            // Handle clipboard backend messages
            msg = clipboard_backend_rx.recv() => {
                if let Some(msg) = msg {
                    match msg {
                        clipboard::BackendMessage::InitiateCopy(formats) => {
                            debug!("Backend: InitiateCopy with {} formats", formats.len());
                            if let Some(cliprdr) = active_stage.get_svc_processor_mut::<clipboard::CliprdrClient>() {
                                if let Ok(messages) = cliprdr.initiate_copy(&formats) {
                                    if let Ok(pdu_bytes) = active_stage.process_svc_processor_messages(messages) {
                                        let _ = framed.write_all(&pdu_bytes).await;
                                    }
                                }
                            }
                        }
                        clipboard::BackendMessage::FormatData(response) => {
                            debug!("Backend: FormatData");
                            if let Some(cliprdr) = active_stage.get_svc_processor_mut::<clipboard::CliprdrClient>() {
                                if let Ok(messages) = cliprdr.submit_format_data(response) {
                                    if let Ok(pdu_bytes) = active_stage.process_svc_processor_messages(messages) {
                                        let _ = framed.write_all(&pdu_bytes).await;
                                    }
                                }
                            }
                        }
                        clipboard::BackendMessage::InitiatePaste(format_id) => {
                            debug!("Backend: InitiatePaste for {:?}", format_id);
                            if let Some(cliprdr) = active_stage.get_svc_processor_mut::<clipboard::CliprdrClient>() {
                                if let Ok(messages) = cliprdr.initiate_paste(format_id) {
                                    if let Ok(pdu_bytes) = active_stage.process_svc_processor_messages(messages) {
                                        let _ = framed.write_all(&pdu_bytes).await;
                                    }
                                }
                            }
                        }
                    }
                }
            }

            // DRDYNVC messages a dynamic channel sends on its own (microphone capture packets)
            uplink = async {
                if uplink_open { dvc_uplink_rx.recv().await } else { std::future::pending().await }
            } => {
                match uplink {
                    Some((channel_id, messages)) => {
                        match active_stage.encode_dvc_messages(messages) {
                            Ok(frame) => {
                                if let Err(e) = framed.write_all(&frame).await {
                                    error!("Failed to send DVC data on channel {}: {}", channel_id, e);
                                }
                            }
                            Err(e) => error!("Failed to encode DVC data on channel {}: {}", channel_id, e),
                        }
                    }
                    None => uplink_open = false,
                }
            }

            // Handle DVC commands (for automation)
            dvc_cmd = async {
                match dvc_command_rx.as_mut() {
                    Some(rx) => rx.recv().await,
                    None => std::future::pending().await,
                }
            } => {
                if let Some(cmd) = dvc_cmd {
                    debug!("Sending {} bytes on DVC channel {}", cmd.data.len(), cmd.channel_id);
                    use ironrdp_dvc::pdu::DataPdu;
                    use ironrdp_svc::SvcMessage;

                    let data_pdu = ironrdp_dvc::pdu::DrdynvcDataPdu::Data(
                        DataPdu::new(cmd.channel_id, cmd.data)
                    );
                    let svc_msg = SvcMessage::from(data_pdu);

                    match active_stage.encode_dvc_messages(vec![svc_msg]) {
                        Ok(frame) => {
                            if let Err(e) = framed.write_all(&frame).await {
                                error!("Failed to send DVC data: {}", e);
                            }
                        }
                        Err(e) => {
                            error!("Failed to encode DVC data: {:?}", e);
                        }
                    }
                }
            }
        }
    }

    info!("Frame processor stopped (graceful={})", graceful_shutdown);

    // Notify daemon of connection drop (unless this was a graceful shutdown)
    if !graceful_shutdown {
        if let Some(notify) = disconnect_notify {
            info!("Notifying daemon of connection drop");
            let _ = notify.send(()).await;
        }
    }
}

/// Custom certificate verifier that accepts all certificates.
/// This is necessary because RDP servers typically use self-signed certificates.
#[derive(Debug)]
struct NoVerifier;

impl rustls::client::danger::ServerCertVerifier for NoVerifier {
    fn verify_server_cert(
        &self,
        _end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp_response: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &rustls::pki_types::CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &rustls::pki_types::CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        vec![
            rustls::SignatureScheme::RSA_PKCS1_SHA256,
            rustls::SignatureScheme::RSA_PKCS1_SHA384,
            rustls::SignatureScheme::RSA_PKCS1_SHA512,
            rustls::SignatureScheme::RSA_PSS_SHA256,
            rustls::SignatureScheme::RSA_PSS_SHA384,
            rustls::SignatureScheme::RSA_PSS_SHA512,
            rustls::SignatureScheme::ECDSA_NISTP256_SHA256,
            rustls::SignatureScheme::ECDSA_NISTP384_SHA384,
            rustls::SignatureScheme::ECDSA_NISTP521_SHA512,
            rustls::SignatureScheme::ED25519,
        ]
    }
}

/// No-op network client for CredSSP.
/// This works for basic NTLM authentication but doesn't support Kerberos.
struct NoopNetworkClient;

impl ironrdp_tokio::NetworkClient for NoopNetworkClient {
    fn send(
        &mut self,
        _network_request: &ironrdp_connector::sspi::generator::NetworkRequest,
    ) -> impl Future<Output = ConnectorResult<Vec<u8>>> {
        async move {
            // Return empty response - NTLM auth doesn't need network calls
            Ok(Vec::new())
        }
    }
}

// ============ Key Input Helpers ============

/// Key information including scancode and extended flag.
struct KeyInfo {
    scancode: u8,
    extended: bool,
}

/// Parse a key combination like "ctrl+c" into key info for sending.
fn parse_key_combination(keys: &str) -> Result<Vec<KeyInfo>, String> {
    let parts: Vec<String> = keys.split('+').map(|s| s.trim().to_lowercase()).collect();

    let mut key_infos = Vec::new();

    for key in &parts {
        let (scancode, extended) = key_to_scancode(key)
            .ok_or_else(|| format!("Unknown key: {}", key))?;
        key_infos.push(KeyInfo { scancode, extended });
    }

    Ok(key_infos)
}

/// Convert a key name to a scancode and extended flag.
fn key_to_scancode(key: &str) -> Option<(u8, bool)> {
    use std::collections::HashMap;

    let key_lower = key.to_lowercase();
    let key_map: HashMap<&str, (u8, bool)> = [
        // Modifier keys
        ("ctrl", (0x1D, false)),
        ("control", (0x1D, false)),
        ("alt", (0x38, false)),
        ("shift", (0x2A, false)),
        ("win", (0x5B, true)),
        ("windows", (0x5B, true)),
        ("super", (0x5B, true)),

        // Function keys
        ("esc", (0x01, false)),
        ("escape", (0x01, false)),
        ("tab", (0x0F, false)),
        ("enter", (0x1C, false)),
        ("return", (0x1C, false)),
        ("backspace", (0x0E, false)),
        ("space", (0x39, false)),

        // Arrow keys
        ("up", (0x48, true)),
        ("down", (0x50, true)),
        ("left", (0x4B, true)),
        ("right", (0x4D, true)),

        // Letter keys
        ("a", (0x1E, false)),
        ("b", (0x30, false)),
        ("c", (0x2E, false)),
        ("d", (0x20, false)),
        ("e", (0x12, false)),
        ("f", (0x21, false)),
        ("g", (0x22, false)),
        ("h", (0x23, false)),
        ("i", (0x17, false)),
        ("j", (0x24, false)),
        ("k", (0x25, false)),
        ("l", (0x26, false)),
        ("m", (0x32, false)),
        ("n", (0x31, false)),
        ("o", (0x18, false)),
        ("p", (0x19, false)),
        ("q", (0x10, false)),
        ("r", (0x13, false)),
        ("s", (0x1F, false)),
        ("t", (0x14, false)),
        ("u", (0x16, false)),
        ("v", (0x2F, false)),
        ("w", (0x11, false)),
        ("x", (0x2D, false)),
        ("y", (0x15, false)),
        ("z", (0x2C, false)),
    ]
    .into_iter()
    .collect();

    key_map.get(key_lower.as_str()).copied()
}

/// Create a keyboard event with proper flags.
fn create_key_event(scancode: u8, extended: bool, release: bool) -> FastPathInputEvent {
    use ironrdp_pdu::input::fast_path::KeyboardFlags;

    let mut flags = KeyboardFlags::empty();
    if release {
        flags |= KeyboardFlags::RELEASE;
    }
    if extended {
        flags |= KeyboardFlags::EXTENDED;
    }
    FastPathInputEvent::KeyboardEvent(flags, scancode)
}
