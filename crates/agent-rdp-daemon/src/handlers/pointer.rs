//! Pointer handler: the shape of the session's mouse pointer.

use std::sync::Arc;
use std::time::Duration;

use agent_rdp_protocol::{ErrorCode, PointerRequest, PointerShape, Response, ResponseData};
use base64::Engine;
use tokio::sync::Mutex;

use crate::pointer::{png, Shape};
use crate::rdp_session::RdpSession;

/// The longest a request may wait for another shape.
const MAX_WAIT: Duration = Duration::from_secs(30);

/// Handle a pointer request. The session is held only to take the receiver - a request that waits
/// keeps nobody else's request waiting.
pub async fn handle(rdp_session: &Arc<Mutex<Option<RdpSession>>>, params: PointerRequest) -> Response {
    let receiver = rdp_session.lock().await.as_ref().map(|rdp| rdp.pointer());
    let Some(mut receiver) = receiver else {
        return Response::error(ErrorCode::NotConnected, "Not connected to an RDP server");
    };
    let wait = Duration::from_millis(u64::from(params.wait_ms)).min(MAX_WAIT);
    let changed = receiver.wait_for(|p| p.seq != params.since);
    let _ = tokio::time::timeout(wait, changed).await;
    let now = receiver.borrow().clone();

    let (shape, bitmap) = match &now.shape {
        Shape::Default => (PointerShape::Default, None),
        Shape::Hidden => (PointerShape::Hidden, None),
        Shape::Bitmap(p) => (PointerShape::Bitmap, Some(p)),
    };
    // the client has it already
    let bitmap = bitmap.filter(|_| now.seq != params.since);
    let png = match bitmap.map(|p| png(p)).transpose() {
        Ok(png) => png.map(|bytes| base64::engine::general_purpose::STANDARD.encode(bytes)),
        Err(e) => return Response::error(ErrorCode::InternalError, e),
    };
    Response::success(ResponseData::Pointer {
        seq: now.seq,
        shape,
        hotspot_x: bitmap.map_or(0, |p| p.hotspot_x),
        hotspot_y: bitmap.map_or(0, |p| p.hotspot_y),
        png,
    })
}
