//! A picture file, read once and made smaller for every size it is drawn in.

use std::path::Path;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;

use windows::core::{w, Interface, HSTRING};
use windows::Win32::Foundation::GENERIC_READ;
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_WICPixelFormat32bppRGBA, IWICBitmapFrameDecode, IWICBitmapSource, IWICImagingFactory,
    WICBitmapCacheOnLoad, WICBitmapInterpolationModeFant, WICBitmapTransformFlipHorizontal, WICBitmapTransformOptions,
    WICBitmapTransformRotate0, WICBitmapTransformRotate180, WICBitmapTransformRotate270, WICBitmapTransformRotate90,
    WICConvertBitmapSource, WICDecodeMetadataCacheOnDemand,
};
use windows::Win32::System::Com::StructuredStorage::{PropVariantClear, PROPVARIANT};
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
use windows::Win32::System::Variant::VT_UI2;

use crate::{locked, said, Com, Pixels, Wake};

/// A larger picture is refused before memory is taken for it: this is one gigabyte of pixels.
const MAX_PIXELS: u64 = 256 * 1024 * 1024;
/// The largest side that is drawn, and how many pixels; a larger picture is drawn smaller.
const MAX_SIDE: u32 = 16_384;
const MAX_DRAWN: u64 = 64_000_000;

#[derive(Default)]
struct Read {
    /// Width and height, turned as the camera held it.
    own: Option<Result<(u32, u32), String>>,
    pixels: Option<Arc<Pixels>>,
}

pub struct PictureFile {
    read: Arc<Mutex<Read>>,
    sizes: Sender<(u32, u32)>,
    asked: Option<(u32, u32)>,
}

impl PictureFile {
    /// Starts to read. The thread ends when this is dropped.
    pub fn open(path: &Path, wake: Wake) -> Self {
        let read = Arc::new(Mutex::new(Read::default()));
        let (sizes, wanted) = channel();
        let (shared, path) = (Arc::clone(&read), path.to_owned());
        let started = thread::Builder::new().name("picture".to_owned()).spawn(move || {
            if let Err(why) = work(&path, &shared, &wanted, &wake) {
                locked(&shared).own = Some(Err(why));
                wake();
            }
        });
        if let Err(error) = started {
            locked(&read).own = Some(Err(error.to_string()));
        }
        Self { read, sizes, asked: None }
    }

    /// Its own width and height; `None` while it is read.
    pub fn own(&self) -> Option<Result<(u32, u32), String>> {
        locked(&self.read).own.clone()
    }

    /// Draws it in this many pixels of the screen from now on. It is never made larger than it is.
    pub fn want(&mut self, width: u32, height: u32) {
        let size = (width.max(1), height.max(1));
        if self.asked != Some(size) {
            self.asked = Some(size);
            // The thread is gone only after a failure, which `own` tells.
            let _ = self.sizes.send(size);
        }
    }

    /// The pixels that are ready, perhaps still in the size asked for before.
    pub fn pixels(&self) -> Option<Arc<Pixels>> {
        locked(&self.read).pixels.clone()
    }
}

fn work(path: &Path, shared: &Mutex<Read>, wanted: &Receiver<(u32, u32)>, wake: &Wake) -> Result<(), String> {
    let _com = Com::start()?;
    // SAFETY: COM runs on this thread as long as what is made here.
    let factory: IWICImagingFactory =
        unsafe { CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER) }.map_err(said)?;
    let whole = decoded(&factory, path)?;
    let own = size_of(&whole)?;
    locked(shared).own = Some(Ok(own));
    wake();
    while let Ok(mut size) = wanted.recv() {
        // Only the last size counts while the window is being made larger.
        while let Ok(later) = wanted.try_recv() {
            size = later;
        }
        let size = (size.0.min(own.0), size.1.min(own.1));
        let pixels = drawn(&factory, &whole, own, within(size))?;
        locked(shared).pixels = Some(Arc::new(pixels));
        wake();
    }
    Ok(())
}

/// Small enough to draw, with the same shape.
fn within((width, height): (u32, u32)) -> (u32, u32) {
    let (wide, high) = (f64::from(width), f64::from(height));
    let by_side = f64::from(MAX_SIDE) / wide.max(high);
    let by_pixels = (MAX_DRAWN as f64 / (wide * high)).sqrt();
    let by = by_side.min(by_pixels).min(1.0);
    (((wide * by) as u32).max(1), ((high * by) as u32).max(1))
}

fn size_of(source: &IWICBitmapSource) -> Result<(u32, u32), String> {
    let (mut width, mut height) = (0, 0);
    // SAFETY: both are places for one number.
    unsafe { source.GetSize(&mut width, &mut height) }.map_err(said)?;
    Ok((width, height))
}

/// The first picture of the file, turned upright, in memory: the file is free again after this.
fn decoded(factory: &IWICImagingFactory, path: &Path) -> Result<IWICBitmapSource, String> {
    let name = HSTRING::from(path);
    // SAFETY: plain calls with objects that live here; the sizes are checked before pixels are asked for.
    unsafe {
        let decoder = factory
            .CreateDecoderFromFilename(&name, None, GENERIC_READ, WICDecodeMetadataCacheOnDemand)
            .map_err(said)?;
        let frame = decoder.GetFrame(0).map_err(said)?;
        let (width, height) = size_of(&frame.cast().map_err(said)?)?;
        if width == 0 || height == 0 {
            return Err("The picture is empty.".to_owned());
        }
        if u64::from(width) * u64::from(height) > MAX_PIXELS {
            return Err(format!("The picture has {width} x {height} pixels, which is more than can be shown."));
        }
        let plain = WICConvertBitmapSource(&GUID_WICPixelFormat32bppRGBA, &frame).map_err(said)?;
        // Turning reads its source many times, so that is in memory first.
        let kept = factory.CreateBitmapFromSource(&plain, WICBitmapCacheOnLoad).map_err(said)?;
        let turn = turned(&frame);
        if turn == WICBitmapTransformRotate0 {
            return kept.cast().map_err(said);
        }
        let turner = factory.CreateBitmapFlipRotator().map_err(said)?;
        turner.Initialize(&kept, turn).map_err(said)?;
        factory.CreateBitmapFromSource(&turner, WICBitmapCacheOnLoad).and_then(|kept| kept.cast()).map_err(said)
    }
}

/// What makes the picture upright, from the note that a camera writes beside it.
fn turned(frame: &IWICBitmapFrameDecode) -> WICBitmapTransformOptions {
    let mut note = PROPVARIANT::default();
    // SAFETY: the value is cleared after its one number was copied, and that only when it says that it holds one.
    let held = unsafe {
        let asked = frame
            .GetMetadataQueryReader()
            .and_then(|reader| reader.GetMetadataByName(w!("System.Photo.Orientation"), &mut note));
        let inner = &note.Anonymous.Anonymous;
        let held = if asked.is_ok() && inner.vt == VT_UI2 { inner.Anonymous.uiVal } else { 1 };
        let _ = PropVariantClear(&mut note);
        held
    };
    let flipped = |turn: WICBitmapTransformOptions| WICBitmapTransformOptions(turn.0 | WICBitmapTransformFlipHorizontal.0);
    match held {
        2 => flipped(WICBitmapTransformRotate0),
        3 => WICBitmapTransformRotate180,
        4 => flipped(WICBitmapTransformRotate180),
        5 => flipped(WICBitmapTransformRotate270),
        6 => WICBitmapTransformRotate90,
        7 => flipped(WICBitmapTransformRotate90),
        8 => WICBitmapTransformRotate270,
        _ => WICBitmapTransformRotate0,
    }
}

fn drawn(
    factory: &IWICImagingFactory,
    whole: &IWICBitmapSource,
    own: (u32, u32),
    (width, height): (u32, u32),
) -> Result<Pixels, String> {
    let mut rgba = vec![0; width as usize * height as usize * 4];
    // SAFETY: the buffer has four bytes for each pixel, and a line is as long as is said.
    unsafe {
        if (width, height) == own {
            whole.CopyPixels(std::ptr::null(), width * 4, &mut rgba).map_err(said)?;
        } else {
            let scaler = factory.CreateBitmapScaler().map_err(said)?;
            scaler.Initialize(whole, width, height, WICBitmapInterpolationModeFant).map_err(said)?;
            // The scaler may choose another order of the colours.
            let plain = WICConvertBitmapSource(&GUID_WICPixelFormat32bppRGBA, &scaler).map_err(said)?;
            plain.CopyPixels(std::ptr::null(), width * 4, &mut rgba).map_err(said)?;
        }
    }
    Ok(Pixels { width, height, rgba })
}
