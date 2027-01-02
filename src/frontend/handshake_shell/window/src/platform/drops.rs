//! Files dropped on a window.
//!
//! The drop message and not a drop target: it carries all paths and the position at once, and needs no COM apartment
//! on the loop's thread. It reports nothing while files are dragged over the window.

use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use std::path::PathBuf;
use std::ptr;

use windows_sys::Win32::Foundation::{POINT, WPARAM};
use windows_sys::Win32::UI::Shell::{DragFinish, DragQueryFileW, DragQueryPoint, HDROP};

use crate::geometry::PhysicalPosition;
use crate::input::{FilesDropped, MAX_DROPPED_FILES};
use crate::origin::InputStamp;

/// The longest path Windows uses.
const MAX_PATH_UNITS: u32 = 32_768;

const COUNT: u32 = u32::MAX;

pub(super) struct Dropped {
    paths: Vec<PathBuf>,
    left_out: u32,
}

impl Dropped {
    pub(super) fn into_event(
        self,
        position: Option<PhysicalPosition>,
        stamp: InputStamp,
    ) -> FilesDropped {
        FilesDropped {
            paths: self.paths,
            left_out: self.left_out,
            position,
            stamp,
        }
    }
}

/// Take what a drop message carries, and release it.
pub(super) fn take(wparam: WPARAM) -> (Dropped, Option<PhysicalPosition>) {
    let drop = wparam as HDROP;
    // SAFETY: the message's own drop, released once, below. Every pointer outlives its call.
    unsafe {
        let (paths, count) = paths(drop);
        let mut point = POINT { x: 0, y: 0 };
        let in_client = DragQueryPoint(drop, &mut point) != 0;
        DragFinish(drop);
        let taken = u32::try_from(paths.len()).unwrap_or(u32::MAX);
        let dropped = Dropped {
            paths,
            left_out: count.saturating_sub(taken),
        };
        (
            dropped,
            in_client.then(|| PhysicalPosition::new(point.x, point.y)),
        )
    }
}

/// The paths, at most [`MAX_DROPPED_FILES`], and how many there are.
///
/// # Safety
///
/// `drop` is a drop that was not released.
pub(super) unsafe fn paths(drop: HDROP) -> (Vec<PathBuf>, u32) {
    // SAFETY: asks for the number only.
    let count = unsafe { DragQueryFileW(drop, COUNT, ptr::null_mut(), 0) };
    let paths = (0..count.min(MAX_DROPPED_FILES))
        // SAFETY: the caller's.
        .filter_map(|at| unsafe { path(drop, at) })
        .collect();
    (paths, count)
}

/// # Safety
///
/// `drop` is a drop that was not released.
unsafe fn path(drop: HDROP, at: u32) -> Option<PathBuf> {
    // SAFETY: asks for the length only.
    let units = unsafe { DragQueryFileW(drop, at, ptr::null_mut(), 0) };
    if units == 0 || units > MAX_PATH_UNITS {
        return None;
    }
    let mut buffer = vec![0u16; units as usize + 1];
    // SAFETY: room for the path and its end, as the call is told.
    let written = unsafe { DragQueryFileW(drop, at, buffer.as_mut_ptr(), units + 1) };
    buffer.truncate(written.min(units) as usize);
    (written != 0).then(|| PathBuf::from(OsString::from_wide(&buffer)))
}
