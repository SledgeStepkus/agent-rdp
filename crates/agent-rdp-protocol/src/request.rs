//! Request types for CLI to daemon communication.

use crate::automation::AutomateRequest;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

/// A request from the CLI to the daemon.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export, export_to = "../../../packages/agent-rdp/src/generated/")]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Request {
    /// Connect to an RDP server.
    Connect(ConnectRequest),

    /// Disconnect from the RDP server.
    Disconnect,

    /// Take a screenshot.
    Screenshot(ScreenshotRequest),

    /// Mouse operation.
    Mouse(MouseRequest),

    /// Keyboard operation.
    Keyboard(KeyboardRequest),

    /// Scroll operation.
    Scroll(ScrollRequest),

    /// Clipboard operation.
    Clipboard(ClipboardRequest),

    /// Drive mapping operation.
    Drive(DriveRequest),

    /// UI Automation operation.
    Automate(AutomateRequest),

    /// OCR-based text location.
    Locate(LocateRequest),

    /// Get session info.
    SessionInfo,

    /// Turn this IPC connection into an audio stream (see the daemon's audio module): after
    /// the response line it carries binary frames both ways - the remote sound out, microphone
    /// samples in. Needs a session connected with `audio: true`.
    AudioAttach,

    /// The changed parts of the picture as JPEG (see `FrameRequest`): one response line, then
    /// the JPEG bytes it announces.
    Frame(FrameRequest),

    /// The shape of the session's mouse pointer (see `PointerRequest`).
    Pointer(PointerRequest),

    /// Ping the daemon (for health checks).
    Ping,

    /// Shutdown the daemon gracefully.
    Shutdown,
}

/// A drive to map at connect time.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export, export_to = "../../../packages/agent-rdp/src/generated/")]
pub struct DriveMapping {
    /// Local path to map.
    pub path: String,
    /// Name for the mapped drive (shown in Windows).
    pub name: String,
}

/// RDP connection parameters.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export, export_to = "../../../packages/agent-rdp/src/generated/")]
pub struct ConnectRequest {
    /// Server hostname or IP address.
    pub host: String,

    /// Server port (default: 3389).
    pub port: u16,

    /// Username for authentication.
    pub username: String,

    /// Password for authentication.
    pub password: String,

    /// Optional domain.
    #[serde(default)]
    #[ts(optional)]
    pub domain: Option<String>,

    /// Desktop width in pixels.
    pub width: u16,

    /// Desktop height in pixels.
    pub height: u16,

    /// Drives to map at connect time.
    #[serde(default)]
    pub drives: Vec<DriveMapping>,

    /// Enable Windows UI Automation.
    #[serde(default)]
    pub enable_win_automation: bool,

    /// WebSocket streaming port (0 = disabled).
    #[serde(default)]
    pub stream_port: u16,

    /// Streaming frame rate (default: 10).
    #[serde(default = "default_stream_fps")]
    pub stream_fps: u32,

    /// Streaming JPEG quality 0-100 (default: 80).
    #[serde(default = "default_stream_quality")]
    pub stream_quality: u8,

    /// Serve the embedded HTML viewer on the streaming port (default: false).
    /// When false, only WebSocket connections are accepted.
    #[serde(default)]
    pub serve_viewer: bool,

    /// Redirect audio: the remote sound is streamed to clients that send `audio_attach`
    /// (nothing plays locally), and the remote side gets a microphone fed by those clients.
    #[serde(default)]
    pub audio: bool,

    /// Ask the server for RDP bulk compression (RDP 6.1) of everything it sends: the same
    /// picture in a fraction of the bytes, for a little decoding time. Worth it on any link
    /// that is not a local network.
    #[serde(default)]
    pub bulk_compression: bool,

    /// Allow the server lossy bitmap compression (colour subsampling, dynamic colour fidelity).
    #[serde(default)]
    pub lossy: bool,

    /// Announce the RemoteFX codec; a server that has it enabled sends the picture with it.
    #[serde(default)]
    pub remotefx: bool,

    /// Announce the graphics pipeline ([MS-RDPEGFX]): the server sends frames in RemoteFX
    /// Progressive, ClearCodec and planar instead of bitmap updates - far fewer bytes for a
    /// screen that changes as a whole.
    #[serde(default)]
    pub graphics_pipeline: bool,

    /// The keyboard layout announced to the server (a Windows input locale id, e.g. 0x407 for
    /// German, 0x409 for US English - the default). Keys travel as scancodes, so the session's
    /// layout decides which character a key makes: the layout of the keyboard the keys come from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub keyboard_layout: Option<u32>,
}

fn default_stream_fps() -> u32 {
    10
}

fn default_stream_quality() -> u8 {
    80
}

impl Default for ConnectRequest {
    fn default() -> Self {
        Self {
            host: String::new(),
            port: 3389,
            username: String::new(),
            password: String::new(),
            domain: None,
            width: 1280,
            height: 800,
            drives: Vec::new(),
            enable_win_automation: false,
            stream_port: 0,
            stream_fps: default_stream_fps(),
            stream_quality: default_stream_quality(),
            serve_viewer: false,
            audio: false,
            bulk_compression: false,
            lossy: false,
            remotefx: false,
            graphics_pipeline: false,
            keyboard_layout: None,
        }
    }
}

/// Screenshot request parameters.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export, export_to = "../../../packages/agent-rdp/src/generated/")]
pub struct ScreenshotRequest {
    /// Image format.
    #[serde(default)]
    pub format: ImageFormat,

    /// JPEG quality 1-100 (default: 80); PNG ignores it.
    #[serde(default = "default_stream_quality")]
    pub quality: u8,
}

/// What changed in the picture since the client last asked.
///
/// The daemon numbers the states of the picture (`generation`); a client says which one it has
/// drawn and gets the tiles that changed since, merged into rectangles, each a JPEG of its own.
/// The response line (`ResponseData::Frame`) is followed by the JPEGs, one after the other -
/// `bytes` of them in all, each rectangle's share in its `bytes`.
///
/// With `wait_ms` the daemon answers as soon as something changed, or after that time with no
/// rectangle at all: a client that asks again after every answer gets each change the moment
/// it arrives and never an unchanged picture.
///
/// Generations count per RDP connection (`epoch`); a client whose epoch is not the daemon's
/// gets the whole picture.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export, export_to = "../../../packages/agent-rdp/src/generated/")]
pub struct FrameRequest {
    /// The generation the client has (0: nothing - the whole picture).
    #[serde(default)]
    #[ts(type = "number")]
    pub since: u64,

    /// The epoch that generation belongs to.
    #[serde(default)]
    #[ts(type = "number")]
    pub epoch: u64,

    /// Wait up to this long for a change (0: answer at once; at most 30 s).
    #[serde(default)]
    pub wait_ms: u32,

    /// JPEG quality 1-100 (default: 80).
    #[serde(default = "default_stream_quality")]
    pub quality: u8,

    /// When anything changed, send the whole picture as one rectangle rather than the changed
    /// parts - a screenshot that is not encoded again while the screen stands still.
    #[serde(default)]
    pub full: bool,
}

/// The shape of the session's mouse pointer: a resize arrow at a window's edge, the text beam.
///
/// The pointer is not in the picture. A client that shows the picture puts the shape under its
/// own mouse. The request answers as soon as the shape is another one than `since` names, or
/// after `wait_ms` with the one it names - then without its picture.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export, export_to = "../../../packages/agent-rdp/src/generated/")]
pub struct PointerRequest {
    /// The `seq` of the last answer (0: none yet - the current shape at once).
    #[serde(default)]
    #[ts(type = "number")]
    pub since: u64,

    /// Wait up to this long for another shape (0: answer at once; at most 30 s).
    #[serde(default)]
    pub wait_ms: u32,
}

/// Supported image formats.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq, TS)]
#[ts(export, export_to = "../../../packages/agent-rdp/src/generated/")]
#[serde(rename_all = "lowercase")]
pub enum ImageFormat {
    #[default]
    Png,
    Jpeg,
}

/// Mouse operation request.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export, export_to = "../../../packages/agent-rdp/src/generated/")]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum MouseRequest {
    /// Move the mouse cursor.
    Move { x: u16, y: u16 },

    /// Left click.
    Click { x: u16, y: u16 },

    /// Right click.
    RightClick { x: u16, y: u16 },

    /// Double click.
    DoubleClick { x: u16, y: u16 },

    /// Middle click.
    MiddleClick { x: u16, y: u16 },

    /// Drag from one position to another.
    Drag {
        from_x: u16,
        from_y: u16,
        to_x: u16,
        to_y: u16,
    },

    /// Press and hold a mouse button. With `x`/`y` the pointer moves there first and the button
    /// goes down at that position - the start of a drag the caller moves on with `move`.
    /// Without them the event goes to (0, 0), as before.
    ButtonDown {
        button: MouseButton,
        #[serde(default)]
        #[ts(optional)]
        x: Option<u16>,
        #[serde(default)]
        #[ts(optional)]
        y: Option<u16>,
    },

    /// Release a mouse button - at `x`/`y` when given (see `ButtonDown`).
    ButtonUp {
        button: MouseButton,
        #[serde(default)]
        #[ts(optional)]
        x: Option<u16>,
        #[serde(default)]
        #[ts(optional)]
        y: Option<u16>,
    },
}

/// Mouse button identifiers.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, TS)]
#[ts(export, export_to = "../../../packages/agent-rdp/src/generated/")]
#[serde(rename_all = "snake_case")]
pub enum MouseButton {
    Left,
    Right,
    Middle,
}

/// Keyboard operation request.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export, export_to = "../../../packages/agent-rdp/src/generated/")]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum KeyboardRequest {
    /// Type a text string (Unicode).
    Type {
        text: String,
        /// The pause after each character in milliseconds (default 100). A client that types
        /// what a person types, key by key, asks for 0: the characters come at the person's pace.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        delay_ms: Option<u64>,
    },

    /// Press a key combination (e.g., "ctrl+c", "alt+tab", or single key like "enter").
    Press { keys: String },

    /// Press and hold a key.
    KeyDown { key: String },

    /// Release a held key.
    KeyUp { key: String },
}

/// Scroll operation request.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export, export_to = "../../../packages/agent-rdp/src/generated/")]
pub struct ScrollRequest {
    /// Scroll direction.
    pub direction: ScrollDirection,

    /// Amount to scroll (in notches, default: 3).
    #[serde(default = "default_scroll_amount")]
    pub amount: u32,

    /// Optional position to scroll at.
    #[serde(default)]
    #[ts(optional)]
    pub x: Option<u16>,

    #[serde(default)]
    #[ts(optional)]
    pub y: Option<u16>,
}

fn default_scroll_amount() -> u32 {
    3
}

/// Scroll direction.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, TS)]
#[ts(export, export_to = "../../../packages/agent-rdp/src/generated/")]
#[serde(rename_all = "lowercase")]
pub enum ScrollDirection {
    Up,
    Down,
    Left,
    Right,
}

/// Clipboard operation request.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export, export_to = "../../../packages/agent-rdp/src/generated/")]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum ClipboardRequest {
    /// Get clipboard text content.
    Get,

    /// Set clipboard text content. A build that announces "clipboard_image" also takes a picture,
    /// beside the text or alone (an empty text then offers no text): `dib` is a device-independent
    /// bitmap (CF_DIB - BITMAPINFOHEADER and the pixels), `png` the same picture as PNG for the
    /// registered format "PNG"; both base64.
    Set {
        text: String,
        #[serde(default)]
        #[ts(optional)]
        dib: Option<String>,
        #[serde(default)]
        #[ts(optional)]
        png: Option<String>,
    },

    /// Wait until a program in the session copies something, and get its text ("clipboard_watch").
    /// `since` is the `seq` of the last answer: the request answers as soon as the session's
    /// clipboard has another one, or with the same `seq` after `wait_ms`. Without `since` it
    /// answers at once with the current `seq` and no text - the point to watch from.
    Watch {
        #[serde(default)]
        #[ts(optional, type = "number")]
        since: Option<u64>,
        #[serde(default)]
        wait_ms: u32,
    },
}

/// Drive mapping operation request.
/// Note: Drives are configured at connect time with --drive flag.
/// Dynamic mapping/unmapping is not supported by the RDP protocol.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export, export_to = "../../../packages/agent-rdp/src/generated/")]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum DriveRequest {
    /// List mapped drives.
    List,
}

/// OCR-based text location request.
/// Uses screenshot + OCR to find text on screen and return coordinates.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export, export_to = "../../../packages/agent-rdp/src/generated/")]
pub struct LocateRequest {
    /// Text to search for (ignored if `all` is true).
    #[serde(default)]
    pub text: String,

    /// Use pattern matching (glob-style: * and ?).
    #[serde(default)]
    pub pattern: bool,

    /// Case-insensitive matching (default: true).
    #[serde(default = "default_true")]
    pub ignore_case: bool,

    /// Return all text on screen (ignores text/pattern/ignore_case).
    #[serde(default)]
    pub all: bool,
}

fn default_true() -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_request_serialization() {
        let req = Request::Connect(ConnectRequest {
            host: "192.168.1.100".to_string(),
            port: 3389,
            username: "admin".to_string(),
            password: "secret".to_string(),
            domain: Some("WORKGROUP".to_string()),
            width: 1920,
            height: 1080,
            drives: vec![],
            enable_win_automation: false,
            ..Default::default()
        });

        let json = serde_json::to_string(&req).unwrap();
        let parsed: Request = serde_json::from_str(&json).unwrap();

        match parsed {
            Request::Connect(c) => {
                assert_eq!(c.host, "192.168.1.100");
                assert_eq!(c.port, 3389);
            }
            _ => panic!("unexpected request type"),
        }
    }

    #[test]
    fn test_type_delay() {
        let json = r#"{"type":"keyboard","action":"type","text":"ü"}"#;
        match serde_json::from_str::<Request>(json).unwrap() {
            Request::Keyboard(KeyboardRequest::Type { text, delay_ms }) => {
                assert_eq!(text, "ü");
                assert_eq!(delay_ms, None);
            }
            _ => panic!("unexpected request type"),
        }
        let json = r#"{"type":"keyboard","action":"type","text":"@","delay_ms":0}"#;
        match serde_json::from_str::<Request>(json).unwrap() {
            Request::Keyboard(KeyboardRequest::Type { delay_ms, .. }) => assert_eq!(delay_ms, Some(0)),
            _ => panic!("unexpected request type"),
        }
    }

    #[test]
    fn test_connect_keyboard_layout() {
        // An older client leaves the field out: no layout named, the daemon's default applies.
        let json = r#"{"type":"connect","host":"h","port":3389,"username":"u","password":"p","width":1280,"height":800}"#;
        match serde_json::from_str::<Request>(json).unwrap() {
            Request::Connect(c) => assert_eq!(c.keyboard_layout, None),
            _ => panic!("unexpected request type"),
        }
        let json = r#"{"type":"connect","host":"h","port":3389,"username":"u","password":"p","width":1280,"height":800,"keyboard_layout":1031}"#;
        match serde_json::from_str::<Request>(json).unwrap() {
            Request::Connect(c) => assert_eq!(c.keyboard_layout, Some(0x407)),
            _ => panic!("unexpected request type"),
        }
    }

    #[test]
    fn test_connect_with_drives() {
        let req = Request::Connect(ConnectRequest {
            host: "192.168.1.100".to_string(),
            port: 3389,
            username: "admin".to_string(),
            password: "secret".to_string(),
            domain: None,
            width: 1920,
            height: 1080,
            drives: vec![
                DriveMapping {
                    path: "/home/user/docs".to_string(),
                    name: "Documents".to_string(),
                },
                DriveMapping {
                    path: "/tmp/shared".to_string(),
                    name: "Shared".to_string(),
                },
            ],
            enable_win_automation: false,
            ..Default::default()
        });

        let json = serde_json::to_string(&req).unwrap();
        assert!(json.contains("\"drives\""));
        assert!(json.contains("Documents"));
        assert!(json.contains("Shared"));

        let parsed: Request = serde_json::from_str(&json).unwrap();
        match parsed {
            Request::Connect(c) => {
                assert_eq!(c.drives.len(), 2);
                assert_eq!(c.drives[0].name, "Documents");
                assert_eq!(c.drives[1].path, "/tmp/shared");
            }
            _ => panic!("unexpected request type"),
        }
    }

    #[test]
    fn test_mouse_request_serialization() {
        let req = Request::Mouse(MouseRequest::Click { x: 100, y: 200 });
        let json = serde_json::to_string(&req).unwrap();
        assert!(json.contains("\"action\":\"click\""));
        assert!(json.contains("\"x\":100"));
    }

    #[test]
    fn test_button_with_and_without_position() {
        let with: Request = serde_json::from_str(r#"{"type":"mouse","action":"button_down","button":"left","x":10,"y":20}"#).unwrap();
        match with {
            Request::Mouse(MouseRequest::ButtonDown { button, x, y }) => {
                assert_eq!(button, MouseButton::Left);
                assert_eq!((x, y), (Some(10), Some(20)));
            }
            _ => panic!("unexpected request type"),
        }
        // the form of the original protocol still reads
        let without: Request = serde_json::from_str(r#"{"type":"mouse","action":"button_up","button":"right"}"#).unwrap();
        match without {
            Request::Mouse(MouseRequest::ButtonUp { button, x, y }) => {
                assert_eq!(button, MouseButton::Right);
                assert_eq!((x, y), (None, None));
            }
            _ => panic!("unexpected request type"),
        }
    }

    #[test]
    fn test_keyboard_request_serialization() {
        let req = Request::Keyboard(KeyboardRequest::Press {
            keys: "ctrl+c".to_string(),
        });
        let json = serde_json::to_string(&req).unwrap();
        assert!(json.contains("\"action\":\"press\""));
        assert!(json.contains("ctrl+c"));
    }
}
