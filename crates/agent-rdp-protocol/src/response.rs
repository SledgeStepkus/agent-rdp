//! Response types for daemon to CLI communication.

use crate::automation::{
    AccessibilitySnapshot, AutomationStatus, ClickResult, ElementValue, RunResult, WindowInfo,
};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use ts_rs::TS;

/// A response from the daemon to the CLI.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export, export_to = "../../../packages/agent-rdp/src/generated/")]
pub struct Response {
    /// Whether the operation succeeded.
    pub success: bool,

    /// Response data on success.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub data: Option<ResponseData>,

    /// Error details on failure.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub error: Option<ErrorInfo>,
}

impl Response {
    /// Create a successful response with data.
    pub fn success(data: ResponseData) -> Self {
        Self {
            success: true,
            data: Some(data),
            error: None,
        }
    }

    /// Create a simple success response with no data.
    pub fn ok() -> Self {
        Self {
            success: true,
            data: Some(ResponseData::Ok),
            error: None,
        }
    }

    /// Create an error response.
    pub fn error(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            success: false,
            data: None,
            error: Some(ErrorInfo {
                code,
                message: message.into(),
            }),
        }
    }
}

/// Response data variants.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export, export_to = "../../../packages/agent-rdp/src/generated/")]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ResponseData {
    /// Simple acknowledgment.
    Ok,

    /// Connection established.
    Connected {
        /// Server hostname.
        host: String,
        /// Desktop width.
        width: u16,
        /// Desktop height.
        height: u16,
    },

    /// Screenshot data.
    Screenshot {
        /// Image width.
        width: u32,
        /// Image height.
        height: u32,
        /// Image format.
        format: String,
        /// Base64-encoded image data.
        base64: String,
    },

    /// Clipboard text content.
    Clipboard {
        /// Text content.
        text: String,
    },

    /// The session's clipboard as a `watch` found it.
    ClipboardChange {
        /// Counts what programs in the session copied; the next `watch` takes it as `since`.
        #[ts(type = "number")]
        seq: u64,
        /// The copied text; absent when nothing was copied, or something without a text.
        #[serde(skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        text: Option<String>,
    },

    /// The shape of the session's mouse pointer (`Request::Pointer`).
    Pointer {
        /// The number of this shape; the next request takes it as `since`.
        #[ts(type = "number")]
        seq: u64,
        /// What it is; a `bitmap` has its picture in `png`.
        shape: PointerShape,
        /// The pixel of the picture that points.
        hotspot_x: u16,
        hotspot_y: u16,
        /// The picture with its transparency, base64; absent when the client has it already.
        #[serde(skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        png: Option<String>,
    },

    /// The changed parts of the picture (`Request::Frame`). `bytes` bytes of JPEG follow the
    /// response line: the rectangles' pictures in order.
    Frame {
        /// The RDP connection the generation counts for.
        #[ts(type = "number")]
        epoch: u64,
        /// The state of the picture these rectangles bring the client to.
        #[ts(type = "number")]
        generation: u64,
        /// Desktop width.
        width: u16,
        /// Desktop height.
        height: u16,
        /// Image format of the rectangles ("jpeg").
        format: String,
        /// The changed rectangles; empty when nothing changed.
        rects: Vec<FrameRect>,
        /// Length of all pictures together.
        bytes: u32,
        /// Milliseconds the daemon took to copy and encode them (the wait for a change not counted).
        ms: u32,
    },

    /// Session information.
    SessionInfo(SessionInfo),

    /// List of mapped drives.
    DriveList {
        /// Mapped drives.
        drives: Vec<MappedDrive>,
    },

    /// List of active sessions.
    SessionList {
        /// Active sessions.
        sessions: Vec<SessionSummary>,
    },

    /// Pong response for ping.
    Pong,

    /// Accessibility tree snapshot.
    Snapshot(AccessibilitySnapshot),

    /// Element value/properties.
    Element(ElementValue),

    /// Window list.
    WindowList {
        /// List of windows.
        windows: Vec<WindowInfo>,
    },

    /// Automation agent status.
    AutomationStatus(AutomationStatus),

    /// Command run result.
    RunResult(RunResult),

    /// Click action result.
    ClickResult(ClickResult),

    /// OCR locate result.
    LocateResult(LocateResult),
}

/// Session information.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export, export_to = "../../../packages/agent-rdp/src/generated/")]
pub struct SessionInfo {
    /// Session name.
    pub name: String,

    /// Connection state.
    pub state: ConnectionState,

    /// Connected server host (if connected).
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub host: Option<String>,

    /// Desktop width (if connected).
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub width: Option<u16>,

    /// Desktop height (if connected).
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub height: Option<u16>,

    /// Daemon process ID.
    pub pid: u32,

    /// Time since daemon started (seconds).
    #[ts(type = "number")]
    pub uptime_secs: u64,

    /// What this build can do beyond the original protocol, so a client can tell it from an
    /// older one (an older build leaves the field out): "button_position" - `button_down` and
    /// `button_up` take a position.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub features: Option<Vec<String>>,

    /// Counters of the RDP connection (if connected).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub link: Option<LinkStats>,

    /// The keyboard layout the connection announced (if connected).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub keyboard_layout: Option<u32>,
}

/// One changed rectangle of a `Frame` response.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export, export_to = "../../../packages/agent-rdp/src/generated/")]
pub struct FrameRect {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
    /// Length of this rectangle's picture.
    pub bytes: u32,
}

/// Counters of the RDP connection since it was made.
#[derive(Debug, Clone, Default, Serialize, Deserialize, TS)]
#[ts(export, export_to = "../../../packages/agent-rdp/src/generated/")]
pub struct LinkStats {
    /// Bytes received from the server (RDP PDUs, after TLS).
    #[ts(type = "number")]
    pub rx_bytes: u64,
    /// PDUs received from the server.
    #[ts(type = "number")]
    pub rx_pdus: u64,
    /// Graphics updates applied to the picture.
    #[ts(type = "number")]
    pub updates: u64,
    /// The picture's current generation (see `FrameRequest`).
    #[ts(type = "number")]
    pub generation: u64,
    /// The connection asked for bulk compression.
    pub bulk_compression: bool,
    /// The connection allowed lossy bitmap compression.
    pub lossy: bool,
    /// The connection announced the RemoteFX codec.
    pub remotefx: bool,
    /// The connection announced the graphics pipeline.
    pub graphics_pipeline: bool,
}

/// The features this build announces in `SessionInfo`: "button_position" - `button_down` and
/// `button_up` take a position; "frames" - the `frame` request and a `screenshot` as JPEG;
/// "link_compression" - `connect` takes `bulk_compression`, `lossy`, `remotefx` and `graphics_pipeline`;
/// "keyboard_layout" - `connect` takes `keyboard_layout`, `session_info` tells it;
/// "type_delay" - `type` takes `delay_ms` and types characters outside the BMP (two UTF-16 units);
/// "clipboard_image" - clipboard `set` takes `dib` and `png`, a picture the target can paste;
/// "clipboard_watch" - clipboard `watch` waits for a copy in the session and answers with its text;
/// "pointer" - `pointer` tells the shape of the mouse pointer and waits for the next one.
pub const FEATURES: &[&str] = &["button_position", "frames", "link_compression", "keyboard_layout", "type_delay", "clipboard_image", "clipboard_watch", "pointer"];

/// What the session's mouse pointer is.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, TS)]
#[ts(export, export_to = "../../../packages/agent-rdp/src/generated/")]
#[serde(rename_all = "lowercase")]
pub enum PointerShape {
    /// The client's own arrow.
    Default,
    /// No pointer at all.
    Hidden,
    /// A shape of its own.
    Bitmap,
}

/// Connection state.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, TS)]
#[ts(export, export_to = "../../../packages/agent-rdp/src/generated/")]
#[serde(rename_all = "snake_case")]
pub enum ConnectionState {
    /// Not connected to any RDP server.
    Disconnected,
    /// Currently connecting.
    Connecting,
    /// Connected and active.
    Connected,
    /// Connection failed.
    Failed,
}

/// Summary of a session for listing.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export, export_to = "../../../packages/agent-rdp/src/generated/")]
pub struct SessionSummary {
    /// Session name.
    pub name: String,
    /// Connection state.
    pub state: ConnectionState,
    /// Connected host (if any).
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub host: Option<String>,
}

/// Mapped drive information.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export, export_to = "../../../packages/agent-rdp/src/generated/")]
pub struct MappedDrive {
    /// Drive name.
    pub name: String,
    /// Local path.
    pub path: String,
}

/// OCR locate result.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export, export_to = "../../../packages/agent-rdp/src/generated/")]
pub struct LocateResult {
    /// Matching text regions found.
    pub matches: Vec<OcrMatch>,
    /// Total words detected on screen.
    pub total_words: u32,
}

/// A text region found by OCR.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export, export_to = "../../../packages/agent-rdp/src/generated/")]
pub struct OcrMatch {
    /// Recognized text.
    pub text: String,
    /// Left edge X coordinate.
    pub x: i32,
    /// Top edge Y coordinate.
    pub y: i32,
    /// Width of bounding box.
    pub width: i32,
    /// Height of bounding box.
    pub height: i32,
    /// Center X coordinate (for clicking).
    pub center_x: i32,
    /// Center Y coordinate (for clicking).
    pub center_y: i32,
}

/// Error information.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export, export_to = "../../../packages/agent-rdp/src/generated/")]
pub struct ErrorInfo {
    /// Error code.
    pub code: ErrorCode,
    /// Human-readable error message.
    pub message: String,
}

/// Error codes for structured error handling.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Error, TS)]
#[ts(export, export_to = "../../../packages/agent-rdp/src/generated/")]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    /// Not connected to an RDP server.
    #[error("not connected")]
    NotConnected,

    /// Already connected to an RDP server.
    #[error("already connected")]
    AlreadyConnected,

    /// Failed to establish RDP connection.
    #[error("connection failed")]
    ConnectionFailed,

    /// Authentication failed.
    #[error("authentication failed")]
    AuthenticationFailed,

    /// Connection timed out.
    #[error("timeout")]
    Timeout,

    /// Invalid request parameters.
    #[error("invalid request")]
    InvalidRequest,

    /// Requested feature is not supported.
    #[error("not supported")]
    NotSupported,

    /// Internal daemon error.
    #[error("internal error")]
    InternalError,

    /// Session not found.
    #[error("session not found")]
    SessionNotFound,

    /// IPC communication error.
    #[error("ipc error")]
    IpcError,

    /// Daemon not running.
    #[error("daemon not running")]
    DaemonNotRunning,

    /// Clipboard operation failed.
    #[error("clipboard error")]
    ClipboardError,

    /// Drive mapping error.
    #[error("drive error")]
    DriveError,

    /// Automation agent not running.
    #[error("automation not enabled")]
    AutomationNotEnabled,

    /// Automation agent error.
    #[error("automation error")]
    AutomationError,

    /// Element not found.
    #[error("element not found")]
    ElementNotFound,

    /// Stale element reference.
    #[error("stale reference")]
    StaleRef,

    /// Automation command failed.
    #[error("command failed")]
    CommandFailed,

    /// The request did not carry the daemon's IPC token (see `IPC_TOKEN_ENV`). The daemon
    /// closes the connection after this answer.
    #[error("unauthorized")]
    Unauthorized,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_success_response() {
        let resp = Response::success(ResponseData::Connected {
            host: "192.168.1.100".to_string(),
            width: 1920,
            height: 1080,
        });

        let json = serde_json::to_string(&resp).unwrap();
        assert!(json.contains("\"success\":true"));
        assert!(json.contains("\"type\":\"connected\""));
    }

    #[test]
    fn test_error_response() {
        let resp = Response::error(ErrorCode::ConnectionFailed, "Connection refused");

        let json = serde_json::to_string(&resp).unwrap();
        assert!(json.contains("\"success\":false"));
        assert!(json.contains("\"code\":\"connection_failed\""));
    }

    #[test]
    fn test_screenshot_response() {
        let resp = Response::success(ResponseData::Screenshot {
            width: 1920,
            height: 1080,
            format: "png".to_string(),
            base64: "iVBORw0KGgo...".to_string(),
        });

        let json = serde_json::to_string(&resp).unwrap();
        assert!(json.contains("\"type\":\"screenshot\""));
    }
}
