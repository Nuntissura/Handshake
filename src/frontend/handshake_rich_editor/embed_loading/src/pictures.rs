//! The pictures of a note: their files, and their pixels in the size that each place draws.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use handshake_asset_resolver::{EmbedError, MediaTier};
use handshake_embed_views_model::{decode, fit, Asked, Picture, Pixels};
use tokio::sync::Semaphore;

/// The numbers of pictures begin here and stay below 2^24; the page has the ones below for itself.
pub const FIRST_IMAGE: u32 = 0x40_0000;
const LAST_IMAGE: u32 = 0xFF_FFFF;
/// More than this is kept only for what is in view.
const KEPT_BYTES: usize = 256 * 1024 * 1024;
/// One picture may take some hundred megabytes while it is read.
const READ_AT_ONCE: usize = 2;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Owner {
    Place(u64),
    Enlarged,
}

/// The size that is wanted.
#[derive(Clone, Copy, PartialEq)]
pub(crate) struct Wish {
    pub asked: Asked,
    pub room: (f32, f32),
    pub scale: f32,
}

impl Wish {
    fn pixels(&self, own: (u32, u32)) -> (u32, u32) {
        let (width, height) = fit(Some(own), self.asked, self.room);
        ((width * self.scale).round() as u32, (height * self.scale).round() as u32)
    }
}

type FileKey = (String, MediaTier);

enum Bytes {
    /// Never asked for, or let go of.
    Away,
    Loading,
    Here(Arc<Vec<u8>>),
    Failed(EmbedError),
}

struct File {
    bytes: Bytes,
    own: Option<(u32, u32)>,
    used: u64,
}

struct Drawing {
    pixels: Option<Pixels>,
    number: u32,
    /// What the pixels were last made for, also while that is going on.
    wish: Option<Wish>,
    busy: bool,
    used: u64,
}

#[derive(Default)]
pub(crate) struct Pictures {
    files: HashMap<FileKey, File>,
    drawings: HashMap<(FileKey, Owner), Drawing>,
    frame: u64,
    numbers: u32,
}

pub(crate) enum Work {
    Load,
    Decode(Decode),
}

pub(crate) struct Decode {
    key: FileKey,
    owner: Owner,
    bytes: Arc<Vec<u8>>,
    wish: Wish,
}

pub(crate) enum Arrived {
    Bytes(String, MediaTier, Result<Vec<u8>, EmbedError>),
    Pixels(FileKey, Owner, Result<(Pixels, (u32, u32)), EmbedError>),
}

impl Decode {
    pub async fn run(self) -> Arrived {
        static READING: OnceLock<Semaphore> = OnceLock::new();
        let Self { key, owner, bytes, wish } = self;
        let _permit = READING.get_or_init(|| Semaphore::new(READ_AT_ONCE)).acquire().await;
        let read = tokio::task::spawn_blocking(move || decode(&bytes, |own| wish.pixels(own))).await;
        Arrived::Pixels(key, owner, read.unwrap_or_else(|error| Err(EmbedError::MediaLoadFailed(error.to_string()))))
    }
}

impl Pictures {
    /// The picture as far as it is there, and what has to be started for the rest. `known`: its own size, when the
    /// backend knows it.
    pub fn view(
        &mut self,
        owner: Owner,
        asset: &str,
        tier: MediaTier,
        known: Option<(u32, u32)>,
        wish: Wish,
    ) -> (Result<Picture, EmbedError>, Option<Work>) {
        let key = (asset.to_owned(), tier);
        let frame = self.frame;
        let file = self.files.entry(key.clone()).or_insert(File { bytes: Bytes::Away, own: known, used: frame });
        file.used = frame;
        let new = Drawing { pixels: None, number: 0, wish: None, busy: false, used: frame };
        let drawing = self.drawings.entry((key.clone(), owner)).or_insert(new);
        drawing.used = frame;
        let mut work = None;
        if let Bytes::Failed(error) = &file.bytes {
            return (Err(error.clone()), None);
        }
        if !drawing.busy && drawing.wish != Some(wish) {
            match &file.bytes {
                Bytes::Here(bytes) => {
                    drawing.busy = true;
                    drawing.wish = Some(wish);
                    work = Some(Work::Decode(Decode { key, owner, bytes: bytes.clone(), wish }));
                }
                Bytes::Away => {
                    file.bytes = Bytes::Loading;
                    work = Some(Work::Load);
                }
                Bytes::Loading | Bytes::Failed(_) => {}
            }
        }
        let (width, height) = fit(file.own, wish.asked, wish.room);
        let image = drawing.pixels.is_some().then_some(drawing.number);
        (Ok(Picture { image, width, height }), work)
    }

    pub fn take(&mut self, arrived: Arrived) {
        match arrived {
            Arrived::Bytes(asset, tier, bytes) => {
                if let Some(file) = self.files.get_mut(&(asset, tier)) {
                    file.bytes = match bytes {
                        Ok(bytes) => Bytes::Here(Arc::new(bytes)),
                        Err(error) => Bytes::Failed(error),
                    };
                }
            }
            Arrived::Pixels(key, owner, read) => {
                let (Some(file), Some(drawing)) = (self.files.get_mut(&key), self.drawings.get_mut(&(key, owner))) else {
                    return;
                };
                drawing.busy = false;
                match read {
                    Ok((pixels, own)) => {
                        // A new number for new pixels: nobody draws the old ones in the new size.
                        drawing.number = FIRST_IMAGE + self.numbers % (LAST_IMAGE - FIRST_IMAGE);
                        self.numbers = self.numbers.wrapping_add(1);
                        drawing.pixels = Some(pixels);
                        file.own = Some(own);
                    }
                    Err(error) => file.bytes = Bytes::Failed(error),
                }
            }
        }
    }

    /// Lets go of what was not in view in the last frame, the longest unused first, until the rest is small enough.
    pub fn next_frame(&mut self) {
        let bytes_of = |file: &File| if let Bytes::Here(bytes) = &file.bytes { bytes.len() } else { 0 };
        let pixels_of = |drawing: &Drawing| drawing.pixels.as_ref().map_or(0, |pixels| pixels.rgba.len());
        let mut kept = self.files.values().map(bytes_of).sum::<usize>() + self.drawings.values().map(pixels_of).sum::<usize>();
        if kept > KEPT_BYTES {
            let mut unused: Vec<u64> = self.files.values().map(|file| file.used).filter(|used| *used < self.frame).collect();
            unused.sort_unstable();
            unused.dedup();
            for frame in unused {
                if kept <= KEPT_BYTES {
                    break;
                }
                for file in self.files.values_mut().filter(|file| file.used == frame) {
                    let bytes = bytes_of(file);
                    if bytes > 0 {
                        // Its size stays known, so the page does not jump when it comes back.
                        file.bytes = Bytes::Away;
                        kept -= bytes;
                    }
                }
                self.drawings.retain(|_, drawing| {
                    let keep = drawing.used != frame || drawing.busy;
                    if !keep {
                        kept -= pixels_of(drawing);
                    }
                    keep
                });
            }
        }
        self.frame += 1;
    }

    pub fn forget_failures(&mut self, asset: &str) {
        self.files.retain(|(of, _), file| of != asset || !matches!(file.bytes, Bytes::Failed(_)));
        let files = &self.files;
        self.drawings.retain(|(key, _), _| files.contains_key(key));
    }

    pub fn drop_enlarged(&mut self) {
        self.drawings.retain(|(_, owner), _| *owner != Owner::Enlarged);
    }

    pub fn image(&self, number: u32) -> Option<&Pixels> {
        self.drawings.values().find(|drawing| drawing.number == number)?.pixels.as_ref()
    }
}
