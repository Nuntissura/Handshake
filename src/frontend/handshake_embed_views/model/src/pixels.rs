//! From the bytes of a picture file to pixels of the size that is drawn.

use std::io::Cursor;

use handshake_asset_resolver::{EmbedError, MAX_FULL_IMAGE_BYTES, MAX_IMAGE_DIMENSION, MAX_IMAGE_PIXELS};
use image::imageops::FilterType;
use image::{DynamicImage, ImageDecoder, ImageReader};

/// Red, green, blue and opacity of every pixel, line by line.
#[derive(Clone, PartialEq, Eq)]
pub struct Pixels {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

impl std::fmt::Debug for Pixels {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Pixels({} x {})", self.width, self.height)
    }
}

/// Reads a picture, turned as the camera held it. `size` gives the size to draw, in pixels of the screen, for the
/// picture's own size; it is made smaller here, never larger. Also gives the own size. Slow: not for the thread of a window.
pub fn decode(bytes: &[u8], size: impl FnOnce((u32, u32)) -> (u32, u32)) -> Result<(Pixels, (u32, u32)), EmbedError> {
    let unreadable = |error: image::ImageError| EmbedError::MediaLoadFailed(error.to_string());
    if bytes.len() > MAX_FULL_IMAGE_BYTES {
        return Err(EmbedError::ResourceLimit(format!("the file has {} bytes; the limit is {MAX_FULL_IMAGE_BYTES}", bytes.len())));
    }
    let reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|error| EmbedError::MediaLoadFailed(error.to_string()))?;
    let mut decoder = reader.into_decoder().map_err(unreadable)?;
    let (width, height) = decoder.dimensions();
    if width == 0 || height == 0 {
        return Err(EmbedError::MediaLoadFailed("the picture is empty".to_owned()));
    }
    let pixels = u64::from(width) * u64::from(height);
    if width > MAX_IMAGE_DIMENSION || height > MAX_IMAGE_DIMENSION || pixels > MAX_IMAGE_PIXELS {
        return Err(EmbedError::ResourceLimit(format!("the picture has {width} x {height} pixels")));
    }
    let orientation = decoder.orientation().map_err(unreadable)?;
    let mut picture = DynamicImage::from_decoder(decoder).map_err(unreadable)?;
    picture.apply_orientation(orientation);
    let own = (picture.width(), picture.height());
    let wanted = size(own);
    let wanted = (wanted.0.clamp(1, own.0), wanted.1.clamp(1, own.1));
    if wanted != own {
        picture = picture.resize_exact(wanted.0, wanted.1, FilterType::CatmullRom);
    }
    let rgba = picture.into_rgba8();
    Ok((Pixels { width: rgba.width(), height: rgba.height(), rgba: rgba.into_raw() }, own))
}
