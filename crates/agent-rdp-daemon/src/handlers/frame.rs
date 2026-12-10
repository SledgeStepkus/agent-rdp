//! Frame handler: the changed parts of the picture as JPEG.

use std::sync::Arc;
use std::time::Duration;

use agent_rdp_protocol::{ErrorCode, FrameRequest, Response, ResponseData};
use tokio::sync::Mutex;

use crate::rdp_session::RdpSession;

/// The longest a request may wait for a change.
const MAX_WAIT: Duration = Duration::from_secs(30);

/// Handle a frame request: the response line and the JPEG bytes that follow it.
///
/// The session is held only to take the picture's handle - a request that waits for a change
/// keeps nobody else's request (an input, a screenshot) waiting.
pub async fn handle(rdp_session: &Arc<Mutex<Option<RdpSession>>>, params: FrameRequest) -> (Response, Vec<u8>) {
    let source = rdp_session.lock().await.as_ref().map(|rdp| rdp.frame_source());
    let Some(mut source) = source else {
        return (Response::error(ErrorCode::NotConnected, "Not connected to an RDP server"), Vec::new());
    };

    let wait = Duration::from_millis(u64::from(params.wait_ms)).min(MAX_WAIT);
    source.wait(params.since, params.epoch, wait).await;

    let started = std::time::Instant::now();
    let capture = source.capture(params.since, params.epoch, params.full);
    let (epoch, generation, width, height) = (capture.epoch, capture.generation, capture.width, capture.height);
    let quality = params.quality;
    let parts = capture.parts;
    let encoded = if parts.is_empty() {
        Ok((Vec::new(), Vec::new()))
    } else {
        // off the async threads: a whole picture is some milliseconds of pure computing
        match tokio::task::spawn_blocking(move || crate::frames::encode(parts, quality)).await {
            Ok(r) => r,
            Err(e) => Err(format!("JPEG encoding failed: {e}")),
        }
    };
    match encoded {
        Ok((rects, bytes)) => (
            Response::success(ResponseData::Frame {
                epoch,
                generation,
                width,
                height,
                format: "jpeg".to_string(),
                rects,
                bytes: bytes.len() as u32,
                ms: started.elapsed().as_millis().min(u128::from(u32::MAX)) as u32,
            }),
            bytes,
        ),
        Err(e) => (Response::error(ErrorCode::InternalError, e), Vec::new()),
    }
}
