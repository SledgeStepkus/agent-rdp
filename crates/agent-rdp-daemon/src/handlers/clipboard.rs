//! Clipboard handler.
//!
//! Uses CLIPRDR to sync clipboard with remote Windows machine.

use std::sync::Arc;
use std::time::Duration;

use agent_rdp_protocol::{ClipboardRequest, ErrorCode, Response, ResponseData};
use base64::Engine;
use tokio::sync::Mutex;

use crate::rdp_session::clipboard::LocalClipboard;
use crate::rdp_session::RdpSession;

/// The longest a `watch` may wait for a copy.
const MAX_WAIT: Duration = Duration::from_secs(30);

/// The longest the target may take to hand over a copied text.
const TEXT_WAIT: Duration = Duration::from_secs(10);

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

/// Waits for a copy in the session. The session is held only to take the watcher - a request that
/// waits keeps nobody else's request (an input, a paste) waiting.
async fn watch(rdp_session: &Arc<Mutex<Option<RdpSession>>>, since: Option<u64>, wait_ms: u32) -> Response {
    let watcher = rdp_session.lock().await.as_ref().map(|rdp| rdp.clipboard_watcher());
    let Some(mut watcher) = watcher else {
        return Response::error(ErrorCode::NotConnected, "Not connected to an RDP server");
    };
    let Some(since) = since else {
        return Response::success(ResponseData::ClipboardChange { seq: watcher.seq(), text: None });
    };
    let wait = Duration::from_millis(u64::from(wait_ms)).min(MAX_WAIT);
    // The number is read before the text: a copy that comes in between is the next answer.
    let seq = watcher.wait(since, wait).await;
    if seq == since || !watcher.has_text() {
        return Response::success(ResponseData::ClipboardChange { seq, text: None });
    }
    match tokio::time::timeout(TEXT_WAIT, watcher.text()).await {
        Ok(Ok(text)) => Response::success(ResponseData::ClipboardChange { seq, text }),
        Ok(Err(e)) => Response::error(ErrorCode::ClipboardError, format!("Failed to get clipboard: {}", e)),
        Err(_) => Response::error(ErrorCode::ClipboardError, "The remote clipboard did not hand over its text"),
    }
}

/// Handle a clipboard request using the RDP session's CLIPRDR integration.
pub async fn handle(
    rdp_session: &Arc<Mutex<Option<RdpSession>>>,
    action: ClipboardRequest,
) -> Response {
    if let ClipboardRequest::Watch { since, wait_ms } = action {
        return watch(rdp_session, since, wait_ms).await;
    }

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

        ClipboardRequest::Watch { .. } => unreachable!("answered above"),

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
