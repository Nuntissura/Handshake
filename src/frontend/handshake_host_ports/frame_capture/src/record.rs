//! A read-back frame and what is remembered about a capture of it.

use sha2::{Digest, Sha256};

use crate::ScreenshotError;

/// The largest frame the port encodes: 8192 x 8192 four-byte texels.
pub const MAX_FRAME_BYTES: usize = 8192 * 8192 * 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PixelFormat {
    Rgba8,
    Bgra8,
}

/// The pixels of one presented frame, tightly packed rows, top row first.
#[derive(Clone, Debug)]
pub struct RawFrame {
    pub width: u32,
    pub height: u32,
    pub format: PixelFormat,
    pub texels: Vec<u8>,
    /// Which renderer drew it (adapter and backend).
    pub renderer: String,
    /// The presented frame's number.
    pub revision: u64,
}

/// The part of the window a capture covers, in physical pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Region {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CaptureAttribution {
    pub agent_label: String,
    /// The token-qualified participant or connection, never the token.
    pub session: String,
    /// SHA-256 of the JSON request id.
    pub correlation: String,
    /// The registration and publication admitted by the wire's window capture ticket.
    pub window_epoch: u64,
    pub admitted_revision: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CaptureRecord {
    pub window_id: String,
    pub attribution: Option<CaptureAttribution>,
    pub renderer: String,
    pub revision: u64,
    pub region: Region,
    /// Lower-case hex SHA-256 of the PNG bytes.
    pub content_sha256: String,
    pub captured_at_utc: String,
}

impl RawFrame {
    /// Encode as an RGBA PNG.
    pub fn to_png(&self) -> Result<Vec<u8>, ScreenshotError> {
        let expected = (self.width as usize)
            .checked_mul(self.height as usize)
            .and_then(|pixels| pixels.checked_mul(4))
            .filter(|bytes| *bytes > 0 && *bytes <= MAX_FRAME_BYTES)
            .ok_or_else(|| ScreenshotError("captured frame size is outside the capture limit".to_owned()))?;
        if self.texels.len() != expected {
            return Err(ScreenshotError("captured frame does not match its own size".to_owned()));
        }
        let mut rgba = self.texels.clone();
        if self.format == PixelFormat::Bgra8 {
            for pixel in rgba.chunks_exact_mut(4) {
                pixel.swap(0, 2);
            }
        }
        let mut png_bytes = Vec::new();
        let failed = |error: png::EncodingError| ScreenshotError(format!("PNG encoding failed: {error}"));
        let mut encoder = png::Encoder::new(&mut png_bytes, self.width, self.height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().map_err(failed)?;
        writer.write_image_data(&rgba).map_err(failed)?;
        writer.finish().map_err(failed)?;
        Ok(png_bytes)
    }
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|byte| format!("{byte:02x}")).collect()
}
