//! Pixels with the number by which a drawing names them.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

use handshake_media_files::Pixels;
use kumihimo_ui::display::ImageId;
use kumihimo_ui::paint::ImageRef;

/// Every picture of this part has its own number below this, so that new pixels are never drawn as the old ones.
const NUMBERS: u32 = 1 << 24;
static NEXT: AtomicU32 = AtomicU32::new(1);

#[derive(Default)]
pub(super) struct Shown(Option<(ImageId, Arc<Pixels>)>);

impl Shown {
    pub fn show(&mut self, pixels: Arc<Pixels>) -> ImageId {
        match &self.0 {
            Some((number, before)) if Arc::ptr_eq(before, &pixels) => *number,
            _ => {
                let number = ImageId(NEXT.fetch_add(1, Ordering::Relaxed) % NUMBERS);
                self.0 = Some((number, pixels));
                number
            }
        }
    }

    pub fn image(&self, image: ImageId) -> Option<ImageRef<'_>> {
        let (_, pixels) = self.0.as_ref().filter(|(number, _)| *number == image)?;
        Some(ImageRef { width: pixels.width, height: pixels.height, rgba: &pixels.rgba })
    }
}
