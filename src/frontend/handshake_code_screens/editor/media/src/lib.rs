//! Pictures, sound and video from files, for a view of them. Everything slow happens on threads of their own; `wake` is
//! called on those when there is something new to show.

mod picture;
mod player;

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};

pub use picture::PictureFile;
pub use player::{Player, Playing};

/// Asks for a new frame, from any thread.
pub type Wake = Arc<dyn Fn() + Send + Sync>;

/// Red, green, blue and opacity of every pixel, line by line.
#[derive(Clone, PartialEq, Eq)]
pub struct Pixels {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

fn locked<T>(shared: &Mutex<T>) -> MutexGuard<'_, T> {
    shared.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The rules of Windows for the thread that it is made on. Made first, so that it goes last.
struct Com;

impl Com {
    fn start() -> Result<Self, String> {
        // SAFETY: the thread is ours and did nothing with COM before; `drop` ends it on the same thread.
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.ok().map_err(said)?;
        Ok(Self)
    }
}

impl Drop for Com {
    fn drop(&mut self) {
        // SAFETY: pairs with the successful start on this thread.
        unsafe { CoUninitialize() };
    }
}

/// What Windows says about it, for the person.
fn said(error: windows::core::Error) -> String {
    let words = error.message();
    if words.is_empty() {
        format!("Windows refused it ({:#010X}).", error.code().0)
    } else {
        words
    }
}
