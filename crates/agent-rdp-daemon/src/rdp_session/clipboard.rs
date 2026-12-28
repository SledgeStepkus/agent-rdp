//! Clipboard backend for CLIPRDR integration.
//!
//! This module provides a custom clipboard backend that stores clipboard data
//! and communicates with the frame processor via channels.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use ironrdp_cliprdr::backend::{CliprdrBackend, ClipboardMessage, ClipboardMessageProxy};
use ironrdp_cliprdr::pdu::{
    ClipboardFormatName, ClipboardGeneralCapabilityFlags, FileContentsRequest, FileContentsResponse,
    FormatDataRequest, FormatDataResponse, LockDataId, OwnedFormatDataResponse,
};
use ironrdp_cliprdr::{Cliprdr, Client};
use ironrdp_svc::impl_as_any;
use parking_lot::Mutex;
use tokio::sync::{mpsc, watch};
use tracing::{debug, info, warn};

// Re-export types needed by rdp_session
pub use ironrdp_cliprdr::pdu::{ClipboardFormat, ClipboardFormatId};
pub use ironrdp_cliprdr::CliprdrClient;

/// Standard clipboard format ID for Unicode text (CF_UNICODETEXT = 13).
pub fn cf_unicodetext() -> ClipboardFormatId {
    ClipboardFormatId::new(13)
}

/// Standard clipboard format ID for a device-independent bitmap (CF_DIB = 8). Windows makes
/// CF_BITMAP and CF_DIBV5 out of it for the programs that ask for those.
pub fn cf_dib() -> ClipboardFormatId {
    ClipboardFormatId::new(8)
}

/// The ID this client gives the registered format "PNG" in its format list - registered formats
/// live in 0xC000-0xFFFF, the server maps the name to the ID it has for "PNG" itself.
pub fn cf_png() -> ClipboardFormatId {
    ClipboardFormatId::new(0xC0A0)
}

/// What this client offers on its side of the clipboard: a text, a picture, or both - the
/// program on the target that pastes takes the format it understands.
#[derive(Debug, Default, Clone)]
pub struct LocalClipboard {
    pub text: Option<String>,
    /// CF_DIB: BITMAPINFOHEADER followed by the pixels.
    pub dib: Option<Vec<u8>>,
    /// The same picture as PNG file bytes.
    pub png: Option<Vec<u8>>,
}

impl LocalClipboard {
    /// The format list announced to the server for this content.
    pub fn formats(&self) -> Vec<ClipboardFormat> {
        let mut formats = Vec::new();
        if self.text.is_some() {
            formats.push(ClipboardFormat::new(cf_unicodetext()));
        }
        if self.dib.is_some() {
            formats.push(ClipboardFormat::new(cf_dib()));
        }
        if self.png.is_some() {
            formats.push(ClipboardFormat::new(cf_png()).with_name(ClipboardFormatName::new("PNG")));
        }
        formats
    }

    /// The bytes of one format the server asks for; None when this content has no such format.
    pub fn data(&self, format: ClipboardFormatId) -> Option<Vec<u8>> {
        if format == cf_unicodetext() {
            // UTF-16LE with a null terminator.
            self.text.as_ref().map(|text| {
                text.encode_utf16()
                    .chain(std::iter::once(0))
                    .flat_map(|c| c.to_le_bytes())
                    .collect()
            })
        } else if format == cf_dib() {
            self.dib.clone()
        } else if format == cf_png() {
            self.png.clone()
        } else {
            None
        }
    }
}

/// Messages from backend to frame processor.
#[derive(Debug)]
pub enum BackendMessage {
    /// Backend wants to initiate copy (announce formats).
    InitiateCopy(Vec<ClipboardFormat>),
    /// Backend has format data ready to send.
    FormatData(OwnedFormatDataResponse),
    /// Backend wants to request data from remote.
    InitiatePaste(ClipboardFormatId),
}

/// Proxy that sends messages to the frame processor.
#[derive(Debug, Clone)]
pub struct ChannelProxy {
    tx: mpsc::UnboundedSender<BackendMessage>,
}

impl ChannelProxy {
    pub fn new(tx: mpsc::UnboundedSender<BackendMessage>) -> Self {
        Self { tx }
    }
}

impl ClipboardMessageProxy for ChannelProxy {
    fn send_clipboard_message(&self, message: ClipboardMessage) {
        let backend_msg = match message {
            ClipboardMessage::SendInitiateCopy(formats) => BackendMessage::InitiateCopy(formats),
            ClipboardMessage::SendFormatData(data) => BackendMessage::FormatData(data),
            ClipboardMessage::SendInitiatePaste(format_id) => BackendMessage::InitiatePaste(format_id),
            // File copy over the clipboard is not offered.
            ClipboardMessage::SendFileContentsRequest(_)
            | ClipboardMessage::SendFileContentsResponse(_)
            | ClipboardMessage::SendInitiateFileCopy(_) => return,
            ClipboardMessage::Error(e) => {
                warn!("Clipboard backend error: {}", e);
                return;
            }
        };
        let _ = self.tx.send(backend_msg);
    }
}

/// The last number given to a content of the remote clipboard. It counts across connections: a
/// client that watches never mistakes the clipboard of a new connection for the one it knows.
static LAST_SEQ: AtomicU64 = AtomicU64::new(0);

fn next_seq() -> u64 {
    LAST_SEQ.fetch_add(1, Ordering::Relaxed) + 1
}

/// Shared state for clipboard data.
#[derive(Debug)]
pub struct ClipboardState {
    /// What we offer the remote side (set by the clipboard set command).
    pub local: LocalClipboard,
    /// Text received from remote.
    pub remote_text: Option<String>,
    /// Formats available on remote clipboard.
    pub remote_formats: Vec<ClipboardFormat>,
    /// Pending text get request response channel.
    pub pending_get: Option<tokio::sync::oneshot::Sender<Result<Option<String>, String>>>,
    /// Notify when remote clipboard changes (for WebSocket integration).
    pub clipboard_changed_tx: Option<mpsc::UnboundedSender<()>>,
    /// The number of the content the remote clipboard has now (the `watch` request).
    pub seq: watch::Sender<u64>,
}

impl ClipboardState {
    /// Does the remote clipboard hold a text?
    pub fn remote_has_text(&self) -> bool {
        self.remote_formats.iter().any(|f| f.id() == cf_unicodetext())
    }
}

impl Default for ClipboardState {
    fn default() -> Self {
        Self {
            local: LocalClipboard::default(),
            remote_text: None,
            remote_formats: Vec::new(),
            pending_get: None,
            clipboard_changed_tx: None,
            seq: watch::Sender::new(next_seq()),
        }
    }
}

/// Custom clipboard backend that stores data in memory.
#[derive(Debug)]
pub struct AgentClipboardBackend {
    state: Arc<Mutex<ClipboardState>>,
    proxy: ChannelProxy,
}

impl_as_any!(AgentClipboardBackend);

impl AgentClipboardBackend {
    pub fn new(state: Arc<Mutex<ClipboardState>>, proxy: ChannelProxy) -> Self {
        Self { state, proxy }
    }
}

impl CliprdrBackend for AgentClipboardBackend {
    fn temporary_directory(&self) -> &str {
        ".cliprdr"
    }

    fn client_capabilities(&self) -> ClipboardGeneralCapabilityFlags {
        ClipboardGeneralCapabilityFlags::USE_LONG_FORMAT_NAMES
    }

    fn on_ready(&mut self) {
        info!("CLIPRDR clipboard ready");
    }

    fn on_request_format_list(&mut self) {
        debug!("Backend: on_request_format_list");
        // During initialization, send our available formats (if any).
        // An empty format list completes the initialization when there is nothing to offer.
        let formats = self.state.lock().local.formats();
        self.proxy.send_clipboard_message(ClipboardMessage::SendInitiateCopy(formats));
    }

    fn on_process_negotiated_capabilities(&mut self, _capabilities: ClipboardGeneralCapabilityFlags) {
        debug!("Backend: negotiated capabilities");
    }

    fn on_remote_copy(&mut self, available_formats: &[ClipboardFormat]) {
        debug!("Backend: remote copied, formats: {:?}", available_formats);
        let mut state = self.state.lock();
        state.remote_formats = available_formats.to_vec();
        // Clear old remote data since new data is available.
        state.remote_text = None;
        state.seq.send_replace(next_seq());

        // Notify WebSocket clients that clipboard changed (if channel is set up).
        if let Some(ref tx) = state.clipboard_changed_tx {
            let _ = tx.send(());
        }
    }

    fn on_format_data_request(&mut self, request: FormatDataRequest) {
        debug!("Backend: format data request for {:?}", request.format);
        let data = self.state.lock().local.data(request.format);
        let response = match data {
            Some(bytes) => OwnedFormatDataResponse::new_data(bytes),
            None => OwnedFormatDataResponse::new_error(),
        };

        self.proxy.send_clipboard_message(ClipboardMessage::SendFormatData(response));
    }

    fn on_format_data_response(&mut self, response: FormatDataResponse<'_>) {
        debug!("Backend: format data response, is_error={}", response.is_error());

        let mut state = self.state.lock();

        if response.is_error() {
            // Server returned error - clipboard is empty or doesn't have text format.
            // This is normal, not an error condition.
            if let Some(tx) = state.pending_get.take() {
                let _ = tx.send(Ok(None));
            }
            return;
        }

        // Decode UTF-16LE to String.
        let data = response.data();
        if data.len() >= 2 {
            let utf16: Vec<u16> = data
                .chunks_exact(2)
                .map(|chunk| u16::from_le_bytes([chunk[0], chunk[1]]))
                .collect();
            // Remove null terminator if present.
            let text: String = String::from_utf16_lossy(&utf16)
                .trim_end_matches('\0')
                .to_string();

            debug!("Received clipboard text: {} chars", text.len());
            state.remote_text = Some(text.clone());

            if let Some(tx) = state.pending_get.take() {
                let _ = tx.send(Ok(Some(text)));
            }
        } else if let Some(tx) = state.pending_get.take() {
            let _ = tx.send(Ok(None));
        }
    }

    fn on_file_contents_request(&mut self, _request: FileContentsRequest) {
        debug!("Backend: file contents request (not supported)");
    }

    fn on_file_contents_response(&mut self, _response: FileContentsResponse<'_>) {
        debug!("Backend: file contents response (not supported)");
    }

    fn on_lock(&mut self, _data_id: LockDataId) {
        debug!("Backend: lock");
    }

    fn on_unlock(&mut self, _data_id: LockDataId) {
        debug!("Backend: unlock");
    }
}

/// Create the cliprdr client with our custom backend.
/// Returns the cliprdr client and a receiver for backend messages.
pub fn create_cliprdr(
    state: Arc<Mutex<ClipboardState>>,
) -> (CliprdrClient, mpsc::UnboundedReceiver<BackendMessage>) {
    let (proxy_tx, proxy_rx) = mpsc::unbounded_channel();
    let proxy = ChannelProxy::new(proxy_tx);
    let backend = Box::new(AgentClipboardBackend::new(state, proxy));
    let cliprdr = Cliprdr::<Client>::new(backend);
    (cliprdr, proxy_rx)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn backend() -> (Arc<Mutex<ClipboardState>>, AgentClipboardBackend) {
        let state = Arc::new(Mutex::new(ClipboardState::default()));
        let (tx, _rx) = mpsc::unbounded_channel();
        (Arc::clone(&state), AgentClipboardBackend::new(state, ChannelProxy::new(tx)))
    }

    #[test]
    fn every_remote_copy_gets_a_new_number() {
        let (state, mut backend) = backend();
        let start = *state.lock().seq.borrow();
        let text = [ClipboardFormat::new(cf_unicodetext())];
        backend.on_remote_copy(&text);
        let first = *state.lock().seq.borrow();
        backend.on_remote_copy(&text);
        let second = *state.lock().seq.borrow();
        assert!(start < first && first < second);
        assert!(state.lock().remote_has_text());
    }

    #[test]
    fn a_picture_alone_has_no_text() {
        let (state, mut backend) = backend();
        backend.on_remote_copy(&[ClipboardFormat::new(cf_dib())]);
        assert!(!state.lock().remote_has_text());
    }
}
