//! The screenshot port (MT-215 AC215-5).
//!
//! [`ScreenshotResult`] is the wire shape, unchanged from the egui host. A host that reads its own presented frame
//! back uses [`CaptureSlot`]: a blocking worker asks for a window and waits at most [`CAPTURE_DEADLINE`]; the UI
//! thread drives a [`CapturePump`] over its [`CaptureProvider`]. The PNG is encoded on the worker.
//! Each settled capture leaves a [`CaptureRecord`] (renderer identity, revision, region, content hash); the slot
//! keeps the last [`MAX_RECORDS`]. No pixels are retained.

mod record;
mod slot;

pub use record::*;
pub use slot::*;

use std::task::Poll;
use std::time::{SystemTime, UNIX_EPOCH};

/// A host's UI-thread adapter. The pending value identifies the exact window and first successful
/// presentation requested by `begin`. Neither method waits for the device.
pub trait CaptureProvider {
    type Pending;

    fn begin(&self, window_id: &str) -> Result<Self::Pending, CaptureFailure>;
    fn poll(&self, pending: &mut Self::Pending) -> Poll<Result<RawFrame, CaptureFailure>>;
}

/// Retain the host's readback until settlement, even if its worker timed out or lost access.
pub struct CapturePump<P> {
    pending: Option<(CaptureOrder, P)>,
}

impl<P> Default for CapturePump<P> {
    fn default() -> Self {
        Self { pending: None }
    }
}

impl<P> CapturePump<P> {
    /// Drive once per UI turn. A pending readback needs another wake even when no redraw is due.
    pub fn drive(&mut self, slot: &CaptureSlot, provider: &impl CaptureProvider<Pending = P>) -> bool {
        if let Some((order, mut pending)) = self.pending.take() {
            match provider.poll(&mut pending) {
                Poll::Pending => {
                    self.pending = Some((order, pending));
                    return true;
                }
                Poll::Ready(result) => order.finish(result),
            }
        }
        if let Some(order) = slot.take_order() {
            match provider.begin(order.window_id()) {
                Ok(pending) => self.pending = Some((order, pending)),
                Err(error) => order.finish(Err(error)),
            }
        }
        self.pending.is_some()
    }
}

/// A captured screenshot, ready to serialize to the `VisualCaptureResult`-compatible JSON shape.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScreenshotResult {
    /// The PNG bytes, base64-encoded (RFC 4648 STANDARD alphabet, with `=` padding).
    pub png_base64: String,
    /// Image width in pixels (> 0 for a real frame).
    pub width: u32,
    /// Image height in pixels (> 0 for a real frame).
    pub height: u32,
    /// RFC3339-ish UTC capture timestamp (`<unix_seconds>.<nanos>Z`), matching the snapshot's clock
    /// format (no chrono dependency).
    pub captured_at_utc: String,
    /// SHA-256 of the decoded PNG bytes, to match the reply with stored evidence.
    pub sha256: String,
    /// The viewport, the window title and the owning process of a capture of a window.
    pub viewport_id: Option<String>,
    pub title: Option<String>,
    pub pid: Option<u32>,
}

impl ScreenshotResult {
    /// Project to the `VisualCaptureResult`-compatible JSON value (`{png_base64, width, height,
    /// captured_at_utc, sha256, viewport_id, title, pid}`) the MCP `screenshot` tool returns.
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "png_base64": self.png_base64,
            "width": self.width,
            "height": self.height,
            "captured_at_utc": self.captured_at_utc,
            "sha256": self.sha256,
            "viewport_id": self.viewport_id,
            "title": self.title,
            "pid": self.pid,
        })
    }
}

/// A screenshot failure (the render path returned an error). Surfaced (never panicked) so the tool
/// layer returns a well-formed JSON-RPC error instead of bringing down the caller (red-team: never
/// panic on the model-vision path).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScreenshotError(pub String);

impl std::fmt::Display for ScreenshotError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "screenshot capture failed: {}", self.0)
    }
}

impl std::error::Error for ScreenshotError {}

/// Encode raw PNG bytes into a [`ScreenshotResult`] with the given dimensions and a fresh timestamp.
pub fn screenshot_from_png(png_bytes: &[u8], width: u32, height: u32) -> ScreenshotResult {
    ScreenshotResult {
        sha256: record::sha256_hex(png_bytes),
        viewport_id: None,
        title: None,
        pid: None,
        png_base64: encode_base64(png_bytes),
        width,
        height,
        captured_at_utc: now_utc_string(),
    }
}

/// RFC3339-ish UTC timestamp without a chrono dependency: `<unix_seconds>.<9-digit-nanos>Z`. Same
/// format the MT-026 snapshot uses, so a reader can correlate a screenshot with a tree snapshot by time.
pub fn now_utc_string() -> String {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(d) => format!("{}.{:09}Z", d.as_secs(), d.subsec_nanos()),
        Err(_) => "0.000000000Z".to_owned(),
    }
}

/// Standard (RFC 4648) base64 encode with `=` padding via the `base64` crate's STANDARD engine, so
/// `png_base64` decodes with any standard base64 reader.
pub fn encode_base64(bytes: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(bytes)
}
