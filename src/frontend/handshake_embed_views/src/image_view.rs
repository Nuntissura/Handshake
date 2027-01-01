//! Single-image embed renderer (WP-KERNEL-012 MT-014).
//!
//! Renders a resolved `images` embed: the decoded image at aspect-correct width (bounded by
//! the available content width), click-to-enlarge into a full-size overlay, and an
//! AccessKit-addressable container. The DECODE is the load-bearing part:
//!
//! - **Off the UI thread (MC-001 / impl note 1):** `image::load_from_memory` is CPU-heavy for
//!   a large image, so it runs on `tokio::spawn_blocking`; ONLY the decoded RGBA bytes cross
//!   the thread boundary back to the egui thread.
//! - **TextureHandle on the egui thread (impl note 2):** the `egui::TextureHandle` is created
//!   via `ctx.load_texture` ON the egui thread from the RGBA bytes; the handle is cached per
//!   asset id in [`EmbedTextureCache`] so the image is not re-uploaded every frame.
//! - **Decode failure is fail-closed (MC-005):** a corrupt byte buffer makes
//!   `image::load_from_memory` return `Err`; that transitions the asset to
//!   [`EmbedError::MediaLoadFailed`] and the view renders the typed error chip — NEVER a
//!   panic, NEVER a corrupted/blank texture rect.

use egui::{ColorImage, TextureHandle, TextureOptions};

use handshake_asset_resolver::{
    EmbedError, ResolvedAsset, MAX_FULL_IMAGE_BYTES, MAX_IMAGE_DIMENSION, MAX_IMAGE_PIXELS,
};

/// Authoritative interaction contract for an image instance. Thumbnail/cell images are controls;
/// full-size, slideshow, album-modal, and video-poster images are static content.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageInteraction {
    Clickable,
    Static,
}

/// Decode `bytes` into a [`ColorImage`] (RGBA8) using the `image` crate. Returns a typed
/// [`EmbedError::MediaLoadFailed`] (NOT a panic) when the bytes are not a decodable image
/// (MC-005). This is the CPU-heavy step the caller runs on `tokio::spawn_blocking`; it returns
/// the platform-independent RGBA buffer that crosses the thread boundary to the egui thread.
pub fn decode_rgba(bytes: &[u8]) -> Result<ColorImage, EmbedError> {
    if bytes.len() > MAX_FULL_IMAGE_BYTES {
        return Err(EmbedError::ResourceLimit(format!(
            "encoded image is {} bytes; limit is {MAX_FULL_IMAGE_BYTES}",
            bytes.len()
        )));
    }
    let dimensions = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| EmbedError::MediaLoadFailed(format!("could not identify image: {e}")))?
        .into_dimensions()
        .map_err(|e| {
            EmbedError::MediaLoadFailed(format!("could not read image dimensions: {e}"))
        })?;
    let pixels = u64::from(dimensions.0) * u64::from(dimensions.1);
    if dimensions.0 > MAX_IMAGE_DIMENSION
        || dimensions.1 > MAX_IMAGE_DIMENSION
        || pixels > MAX_IMAGE_PIXELS
    {
        return Err(EmbedError::ResourceLimit(format!(
            "decoded image dimensions {}x{} exceed {}px/{} pixels",
            dimensions.0, dimensions.1, MAX_IMAGE_DIMENSION, MAX_IMAGE_PIXELS
        )));
    }
    let dynamic = image::load_from_memory(bytes)
        .map_err(|e| EmbedError::MediaLoadFailed(format!("could not decode image: {e}")))?;
    let rgba = dynamic.to_rgba8();
    let (w, h) = (rgba.width() as usize, rgba.height() as usize);
    if w == 0 || h == 0 {
        return Err(EmbedError::MediaLoadFailed(
            "decoded image has zero dimensions".to_owned(),
        ));
    }
    Ok(ColorImage::from_rgba_unmultiplied([w, h], rgba.as_raw()))
}

/// A per-editor cache of uploaded [`TextureHandle`]s keyed by asset id, so a resolved image is
/// uploaded to the GPU ONCE and reused across frames (impl note 4: cache the decoded
/// TextureHandle keyed by asset_id to avoid re-decoding/re-uploading every frame). Lives in
/// `RichEditorState` (owned by the shell frame) like the resolution cache.
#[derive(Default)]
pub struct EmbedTextureCache {
    handles: std::collections::HashMap<String, TextureHandle>,
}

impl EmbedTextureCache {
    /// An empty texture cache.
    pub fn new() -> Self {
        Self::default()
    }

    /// True when `asset_id` already has an uploaded texture (so the caller skips re-upload).
    pub fn contains(&self, asset_id: &str) -> bool {
        self.handles.contains_key(asset_id)
    }

    /// Get the cached handle for `asset_id`, if uploaded.
    pub fn get(&self, asset_id: &str) -> Option<&TextureHandle> {
        self.handles.get(asset_id)
    }

    /// Upload `image` as a texture (once) and cache it under `asset_id`, returning the handle.
    /// If already cached, returns the existing handle without re-uploading. The upload uses
    /// `ctx.load_texture`, which MUST be called on the egui thread (impl note 2).
    pub fn upload(
        &mut self,
        ctx: &egui::Context,
        asset_id: &str,
        image: ColorImage,
    ) -> TextureHandle {
        if let Some(existing) = self.handles.get(asset_id) {
            return existing.clone();
        }
        let handle = ctx.load_texture(
            format!("embed-texture-{asset_id}"),
            image,
            TextureOptions::LINEAR,
        );
        self.handles.insert(asset_id.to_owned(), handle.clone());
        handle
    }

    /// Number of cached textures (test/diagnostic helper).
    pub fn len(&self) -> usize {
        self.handles.len()
    }

    /// True when no textures are cached.
    pub fn is_empty(&self) -> bool {
        self.handles.is_empty()
    }

    /// Drop every uploaded texture when the editor rebinds to another workspace. Asset ids are
    /// workspace-local, so retaining handles across a workspace switch could display pixels from
    /// the previous workspace when both workspaces contain the same opaque id.
    pub fn clear(&mut self) {
        self.handles.clear();
    }

    pub fn remove(&mut self, key: &str) -> Option<TextureHandle> {
        self.handles.remove(key)
    }
}

/// Compute the aspect-correct on-screen size for an image of intrinsic `(tex_w, tex_h)` bounded
/// to `max_width` (the available content width). The image is never UPSCALED past its intrinsic
/// width (so a small thumbnail does not blur to fill the column), and the height follows the
/// aspect ratio. Returns `(width, height)` in points.
pub fn aspect_fit_size(tex_w: f32, tex_h: f32, max_width: f32) -> egui::Vec2 {
    if tex_w <= 0.0 || tex_h <= 0.0 {
        return egui::vec2(0.0, 0.0);
    }
    let target_w = tex_w.min(max_width.max(1.0));
    let scale = target_w / tex_w;
    egui::vec2(target_w, tex_h * scale)
}

/// Render a single resolved image into `ui` at aspect-correct width, returning the
/// [`egui::Response`] of the image. The texture must already be uploaded (the caller uploads via
/// [`EmbedTextureCache::upload`] after the off-thread decode). Only `Clickable` instances receive
/// `Sense::click`; static full-size/slideshow/poster instances use hover-only sense. The caller sets
/// the AccessKit author-id and clears/adds actions from this same authoritative interaction mode.
pub fn render_image(
    ui: &mut egui::Ui,
    texture: &TextureHandle,
    resolved: &ResolvedAsset,
    max_width: f32,
    interaction: ImageInteraction,
) -> egui::Response {
    let [w, h] = texture.size();
    let size = aspect_fit_size(w as f32, h as f32, max_width);
    let sense = match interaction {
        ImageInteraction::Clickable => egui::Sense::click(),
        ImageInteraction::Static => egui::Sense::hover(),
    };
    let image_widget = egui::Image::new(texture)
        .fit_to_exact_size(size)
        .sense(sense);
    let alt = resolved
        .asset
        .original_filename
        .clone()
        .unwrap_or_else(|| resolved.asset.asset_id.clone());
    ui.add(image_widget).on_hover_text(alt)
}
