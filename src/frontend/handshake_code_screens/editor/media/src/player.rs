//! Plays one sound or video file. Windows plays the sound itself; of a video it gives the picture of the moment.

use std::path::Path;
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use windows::core::{implement, IUnknown, Interface, BSTR};
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_WICPixelFormat32bppBGRA, IWICBitmap, IWICImagingFactory, WICBitmapCacheOnDemand,
};
use windows::Win32::Media::MediaFoundation::{
    CLSID_MFMediaEngineClassFactory, IMFAttributes, IMFMediaEngine, IMFMediaEngineClassFactory, IMFMediaEngineNotify,
    IMFMediaEngineNotify_Impl, MFCreateAttributes, MFShutdown, MFStartup, MFARGB, MFSTARTUP_FULL,
    MF_MEDIA_ENGINE_CALLBACK, MF_MEDIA_ENGINE_ERR_DECODE, MF_MEDIA_ENGINE_ERR_SRC_NOT_SUPPORTED, MF_MEDIA_ENGINE_EVENT_ERROR,
    MF_MEDIA_ENGINE_VIDEO_OUTPUT_FORMAT, MF_VERSION,
};
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};

use crate::{locked, said, Com, Pixels, Wake};

/// How often is looked for the next picture of a video, and for the place while only sound plays.
const PICTURES: Duration = Duration::from_millis(8);
const PLACE: Duration = Duration::from_millis(100);
/// The largest picture that is taken of a video.
const MAX_SIDE: u32 = 3_840;

/// What a player does now.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Playing {
    /// It is read far enough to play.
    pub ready: bool,
    pub plays: bool,
    pub ended: bool,
    /// In seconds.
    pub at: f64,
    /// In seconds; 0 while it is not known.
    pub length: f64,
    /// Width and height of the video; `None` for sound.
    pub size: Option<(u32, u32)>,
    /// From 0 to 1.
    pub volume: f64,
    pub muted: bool,
    /// 1 is as it was recorded.
    pub speed: f64,
    pub repeats: bool,
    /// Why it cannot be played.
    pub failed: Option<String>,
}

enum Ask {
    /// The engine has something to tell.
    Told(u32),
    Play(bool),
    Seek(f64),
    Volume(f64),
    Mute(bool),
    Speed(f64),
    Repeat(bool),
    Size(u32, u32),
    Stop,
}

#[derive(Default)]
struct Shared {
    playing: Playing,
    picture: Option<Arc<Pixels>>,
}

/// Nothing plays before [`Player::play`]. It stops when this is dropped.
pub struct Player {
    shared: Arc<Mutex<Shared>>,
    asks: Sender<Ask>,
    size: Option<(u32, u32)>,
}

impl Player {
    pub fn open(path: &Path, wake: Wake) -> Self {
        let shared = Arc::new(Mutex::new(Shared::default()));
        let (asks, asked) = channel();
        let (own, told, path) = (Arc::clone(&shared), asks.clone(), path.to_string_lossy().into_owned());
        let started = thread::Builder::new().name("player".to_owned()).spawn(move || {
            if let Err(why) = work(&path, &own, told, &asked, &wake) {
                locked(&own).playing.failed = Some(why);
                wake();
            }
        });
        if let Err(error) = started {
            locked(&shared).playing.failed = Some(error.to_string());
        }
        Self { shared, asks, size: None }
    }

    pub fn now(&self) -> Playing {
        locked(&self.shared).playing.clone()
    }

    /// The picture of the moment.
    pub fn picture(&self) -> Option<Arc<Pixels>> {
        locked(&self.shared).picture.clone()
    }

    fn ask(&self, ask: Ask) {
        // The thread is gone only after a failure, which `now` tells.
        let _ = self.asks.send(ask);
    }

    /// Plays, from the start when it was at its end, or holds still.
    pub fn play(&self, plays: bool) {
        self.ask(Ask::Play(plays));
    }

    pub fn seek(&self, seconds: f64) {
        self.ask(Ask::Seek(seconds));
    }

    pub fn set_volume(&self, volume: f64) {
        self.ask(Ask::Volume(volume.clamp(0.0, 1.0)));
    }

    pub fn mute(&self, muted: bool) {
        self.ask(Ask::Mute(muted));
    }

    pub fn set_speed(&self, speed: f64) {
        self.ask(Ask::Speed(speed.clamp(0.25, 4.0)));
    }

    pub fn repeat(&self, repeats: bool) {
        self.ask(Ask::Repeat(repeats));
    }

    /// Gives the pictures in this many pixels of the screen from now on, never larger than the video is.
    pub fn want(&mut self, width: u32, height: u32) {
        let size = (width.clamp(1, MAX_SIDE), height.clamp(1, MAX_SIDE));
        if self.size != Some(size) {
            self.size = Some(size);
            self.ask(Ask::Size(size.0, size.1));
        }
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.ask(Ask::Stop);
    }
}

/// The engine tells on its own threads; the work is done on ours.
#[implement(IMFMediaEngineNotify)]
struct Listener(Sender<Ask>);

impl IMFMediaEngineNotify_Impl for Listener_Impl {
    fn EventNotify(&self, event: u32, _: usize, _: u32) -> windows::core::Result<()> {
        let _ = self.0.send(Ask::Told(event));
        Ok(())
    }
}

/// The parts of Windows that play; made once for each thread.
struct Foundation;

impl Foundation {
    fn start() -> Result<Self, String> {
        // SAFETY: ended once by `drop`.
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_FULL) }
            .map_err(|error| format!("The media features of Windows are missing. {}", said(error)))?;
        Ok(Self)
    }
}

impl Drop for Foundation {
    fn drop(&mut self) {
        // SAFETY: pairs with the successful start.
        let _ = unsafe { MFShutdown() };
    }
}

struct Engine(IMFMediaEngine);

impl Drop for Engine {
    fn drop(&mut self) {
        // SAFETY: nothing is asked of it after this.
        let _ = unsafe { self.0.Shutdown() };
    }
}

fn engine(told: Sender<Ask>) -> Result<Engine, String> {
    let listener: IMFMediaEngineNotify = Listener(told).into();
    let mut attributes: Option<IMFAttributes> = None;
    // SAFETY: plain calls with objects that live here; the engine keeps the listener itself.
    unsafe {
        MFCreateAttributes(&mut attributes, 2).map_err(said)?;
        let attributes = attributes.ok_or("Windows gave no place for the settings of the player.")?;
        attributes.SetUnknown(&MF_MEDIA_ENGINE_CALLBACK, &listener).map_err(said)?;
        attributes.SetUINT32(&MF_MEDIA_ENGINE_VIDEO_OUTPUT_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM.0 as u32).map_err(said)?;
        let maker: IMFMediaEngineClassFactory =
            CoCreateInstance(&CLSID_MFMediaEngineClassFactory, None, CLSCTX_INPROC_SERVER).map_err(said)?;
        maker.CreateInstance(0, &attributes).map(Engine).map_err(said)
    }
}

fn work(path: &str, shared: &Mutex<Shared>, told: Sender<Ask>, asked: &Receiver<Ask>, wake: &Wake) -> Result<(), String> {
    let _com = Com::start()?;
    let _foundation = Foundation::start()?;
    // SAFETY: COM runs on this thread as long as what is made here.
    let painter: IWICImagingFactory =
        unsafe { CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER) }.map_err(said)?;
    let engine = engine(told)?;
    let engine = &engine.0;
    // SAFETY: the engine lives until the end of this function, and is used on this thread only.
    unsafe {
        engine.SetAutoPlay(false).map_err(said)?;
        engine.SetSource(&BSTR::from(path)).map_err(said)?;
    }
    let mut canvas = Canvas { painter, bitmap: None, size: None, asked: None, shown: None };
    loop {
        // SAFETY: as above.
        let (plays, has_video) = unsafe { (!engine.IsPaused().as_bool(), engine.HasVideo().as_bool()) };
        let after = if has_video { PICTURES } else { PLACE };
        // While it holds still a picture can still come, after a seek; the engine tells of that.
        let ask = if plays {
            asked.recv_timeout(after)
        } else {
            asked.recv().map_err(|_| RecvTimeoutError::Disconnected)
        };
        match ask {
            Ok(Ask::Stop) | Err(RecvTimeoutError::Disconnected) => return Ok(()),
            Ok(Ask::Size(width, height)) => canvas.asked = Some((width, height)),
            Ok(ask) => carry_out(engine, ask)?,
            Err(RecvTimeoutError::Timeout) => {}
        }
        let picture = if has_video { canvas.take(engine)? } else { None };
        let now = state(engine);
        let mut shared = locked(shared);
        let mut is_new = shared.playing != now;
        shared.playing = now;
        if let Some(picture) = picture {
            shared.picture = Some(Arc::new(picture));
            is_new = true;
        }
        drop(shared);
        if is_new {
            wake();
        }
    }
}

fn carry_out(engine: &IMFMediaEngine, ask: Ask) -> Result<(), String> {
    // SAFETY: the engine lives, and is used on this thread only.
    let done = unsafe {
        match ask {
            Ask::Told(event) if event == MF_MEDIA_ENGINE_EVENT_ERROR.0 as u32 => return Err(failure(engine)),
            Ask::Play(true) => {
                if engine.IsEnded().as_bool() {
                    let _ = engine.SetCurrentTime(0.0);
                }
                engine.Play()
            }
            Ask::Play(false) => engine.Pause(),
            Ask::Seek(at) => {
                let length = engine.GetDuration();
                engine.SetCurrentTime(if length.is_finite() { at.clamp(0.0, length) } else { at.max(0.0) })
            }
            Ask::Volume(volume) => engine.SetVolume(volume),
            Ask::Mute(muted) => engine.SetMuted(muted),
            Ask::Speed(speed) => {
                // The first is for when it plays from the start again.
                engine.SetDefaultPlaybackRate(speed).and_then(|()| engine.SetPlaybackRate(speed))
            }
            Ask::Repeat(repeats) => engine.SetLoop(repeats),
            Ask::Told(_) | Ask::Size(..) | Ask::Stop => Ok(()),
        }
    };
    done.map_err(said)
}

fn failure(engine: &IMFMediaEngine) -> String {
    // SAFETY: as in `carry_out`.
    let Ok(error) = (unsafe { engine.GetError() }) else { return "Windows cannot play this file.".to_owned() };
    // SAFETY: the error belongs to us.
    let code = unsafe { error.GetErrorCode() };
    if code == MF_MEDIA_ENGINE_ERR_SRC_NOT_SUPPORTED.0 as u16 {
        "Windows has no codec for this file, or it is not a sound or video file.".to_owned()
    } else if code == MF_MEDIA_ENGINE_ERR_DECODE.0 as u16 {
        "A part of this file cannot be read.".to_owned()
    } else {
        "Windows cannot play this file.".to_owned()
    }
}

fn state(engine: &IMFMediaEngine) -> Playing {
    let (mut width, mut height) = (0, 0);
    // SAFETY: as in `carry_out`; both are places for one number.
    unsafe {
        let has_size = engine.HasVideo().as_bool() && engine.GetNativeVideoSize(Some(&mut width), Some(&mut height)).is_ok();
        let length = engine.GetDuration();
        Playing {
            // HAVE_CURRENT_DATA of the web, whose numbers the engine has.
            ready: engine.GetReadyState() >= 2,
            plays: !engine.IsPaused().as_bool() && !engine.IsEnded().as_bool(),
            ended: engine.IsEnded().as_bool(),
            at: engine.GetCurrentTime(),
            length: if length.is_finite() { length } else { 0.0 },
            size: (has_size && width > 0 && height > 0).then_some((width, height)),
            volume: engine.GetVolume(),
            muted: engine.GetMuted().as_bool(),
            speed: engine.GetPlaybackRate(),
            repeats: engine.GetLoop().as_bool(),
            failed: None,
        }
    }
}

/// Where the engine puts the picture of the moment.
struct Canvas {
    painter: IWICImagingFactory,
    bitmap: Option<IWICBitmap>,
    size: Option<(u32, u32)>,
    asked: Option<(u32, u32)>,
    /// The time of the picture that was taken last.
    shown: Option<i64>,
}

impl Canvas {
    /// A new picture, when there is one, or when another size was asked for.
    fn take(&mut self, engine: &IMFMediaEngine) -> Result<Option<Pixels>, String> {
        // SAFETY: as in `carry_out`.
        let tick = unsafe { engine.OnVideoStreamTick() }.ok();
        // SAFETY: as in `carry_out`.
        if unsafe { engine.GetReadyState() } < 2 {
            return Ok(None);
        }
        let (mut wide, mut high) = (0, 0);
        // SAFETY: as in `carry_out`; both are places for one number.
        if unsafe { engine.GetNativeVideoSize(Some(&mut wide), Some(&mut high)) }.is_err() || wide == 0 || high == 0 {
            return Ok(None);
        }
        let (width, height) = self.asked.unwrap_or((wide, high));
        let size = (width.min(wide).min(MAX_SIDE), height.min(high).min(MAX_SIDE));
        if self.size == Some(size) && (tick.is_none() || tick == self.shown) {
            return Ok(None);
        }
        if self.size != Some(size) {
            // SAFETY: a plain call; the size is at least 1 and has a limit.
            let made = unsafe {
                self.painter.CreateBitmap(size.0, size.1, &GUID_WICPixelFormat32bppBGRA, WICBitmapCacheOnDemand)
            };
            self.bitmap = Some(made.map_err(said)?);
        }
        let Some(bitmap) = &self.bitmap else { return Ok(None) };
        let place = RECT { left: 0, top: 0, right: size.0 as i32, bottom: size.1 as i32 };
        let black = MFARGB { rgbBlue: 0, rgbGreen: 0, rgbRed: 0, rgbAlpha: 255 };
        let mut rgba = vec![0; size.0 as usize * size.1 as usize * 4];
        // SAFETY: the bitmap is as large as the place, and the buffer has four bytes for each pixel.
        unsafe {
            let target: IUnknown = bitmap.cast().map_err(said)?;
            if engine.TransferVideoFrame(&target, None, &place, Some(&black)).is_err() {
                // There is no picture yet, for example just after a seek.
                return Ok(None);
            }
            bitmap.CopyPixels(std::ptr::null(), size.0 * 4, &mut rgba).map_err(said)?;
        }
        (self.size, self.shown) = (Some(size), tick.or(self.shown));
        for pixel in rgba.chunks_exact_mut(4) {
            pixel.swap(0, 2);
            pixel[3] = 255;
        }
        Ok(Some(Pixels { width: size.0, height: size.1, rgba }))
    }
}
