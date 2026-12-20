//! Clipboard handler.
//!
//! Uses CLIPRDR to sync clipboard with remote Windows machine.

use std::sync::Arc;

use agent_rdp_protocol::{ClipboardRequest, ErrorCode, Response, ResponseData};
use base64::Engine;
use tokio::sync::Mutex;

use crate::rdp_session::clipboard::LocalClipboard;
use crate::rdp_session::RdpSession;

/// A base64 field of the request; None when absent or empty.
fn decode(value: Option<String>, what: &str) -> Result<Option<Vec<u8>>, String> {
    match value {
        Some(s) if !s.is_empty() => base64::engine::general_purpose::STANDARD
            .decode(s.as_bytes())
            .map(Some)
            .map_err(|e| format!("{} is not base64: {}", what, e)),
        _ => Ok(None),
    }
}

/// Handle a clipboard request using the RDP session's CLIPRDR integration.
pub async fn handle(
    rdp_session: &Arc<Mutex<Option<RdpSession>>>,
    action: ClipboardRequest,
) -> Response {
    let session = rdp_session.lock().await;

    let Some(ref rdp) = *session else {
        return Response::error(ErrorCode::NotConnected, "Not connected to an RDP server");
    };

    match action {
        ClipboardRequest::Get => {
            match rdp.clipboard_get().await {
                Ok(Some(text)) => Response::success(ResponseData::Clipboard { text }),
                Ok(None) => Response::success(ResponseData::Clipboard { text: String::new() }),
                Err(e) => Response::error(ErrorCode::ClipboardError, format!("Failed to get clipboard: {}", e)),
            }
        }

        ClipboardRequest::Set { text, dib, png } => {
            let (dib, png) = match (decode(dib, "dib"), decode(png, "png")) {
                (Ok(dib), Ok(png)) => (dib, png),
                (Err(e), _) | (_, Err(e)) => return Response::error(ErrorCode::ClipboardError, e),
            };
            // A picture alone offers no text: an empty text beside it is "no text".
            let text = if text.is_empty() && (dib.is_some() || png.is_some()) { None } else { Some(text) };
            match rdp.clipboard_set(LocalClipboard { text, dib, png }).await {
                Ok(()) => Response::ok(),
                Err(e) => Response::error(ErrorCode::ClipboardError, format!("Failed to set clipboard: {}", e)),
            }
        }
    }
}
