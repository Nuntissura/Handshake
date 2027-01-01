//! Characters typed by their number: Alt held, digits on the numeric keypad, Alt released.
//!
//! The system posts the character when Alt is released. The window library knows no key for it then and drops it, so the
//! hook in `window.rs` reports it. It has the rights of the keys behind it only when the press of Alt, every digit and the
//! release came from the same kind of source and it is the character of that number; any other character that comes before the next
//! key is text without an origin, as anybody can post one.

use std::cell::Cell;

use windows_sys::Win32::Foundation::{LPARAM, WPARAM};
use windows_sys::Win32::Globalization::{MultiByteToWideChar, CP_ACP, CP_OEMCP};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    VK_CLEAR, VK_DOWN, VK_END, VK_HOME, VK_INSERT, VK_LEFT, VK_MENU, VK_NEXT, VK_NUMPAD0, VK_NUMPAD9, VK_RIGHT, VK_UP,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{WM_KEYDOWN, WM_SYSKEYDOWN};

use crate::origin::{DeviceKind, Origin};

type From = (Origin, DeviceKind);

#[derive(Clone, Copy, Debug)]
struct Code {
    /// `None` before the first digit.
    number: Option<u32>,
    /// Where Alt and all the digits came from; `None` when they differ, or when it was not seen from its start.
    from: Option<From>,
    /// Alt was released: the character is due.
    released: bool,
}

/// The number being typed into one window.
#[derive(Debug, Default)]
pub(super) struct AltCode(Cell<Option<Code>>);

impl AltCode {
    /// A key message taken out of the queue.
    pub(super) fn key(&self, message: u32, wparam: WPARAM, lparam: LPARAM, from: From) {
        let down = matches!(message, WM_KEYDOWN | WM_SYSKEYDOWN);
        let alt = wparam == usize::from(VK_MENU);
        let held = self.0.get().filter(|code| !code.released);
        let joined = |code: Code| code.from.filter(|first| *first == from);
        self.0.set(match (down, alt) {
            (false, true) => held
                .filter(|code| code.number.is_some())
                .map(|code| Code { from: joined(code), released: true, ..code }),
            // The release of any other key changes nothing.
            (false, false) => held,
            (true, true) => Some(match held {
                // Alt repeats while it is held.
                Some(code) if lparam >> 30 & 1 == 1 => Code { from: joined(code), ..code },
                // Only a press of Alt starts a code whose origin is known.
                _ => Code { number: None, from: Some(from), released: false },
            }),
            (true, false) => match digit(wparam, lparam).filter(|_| message == WM_SYSKEYDOWN) {
                Some(digit) => Some(Code {
                    number: Some(held.and_then(|code| code.number).unwrap_or(0).wrapping_mul(10).wrapping_add(digit)),
                    from: held.and_then(joined),
                    released: false,
                }),
                // Another key between the digits: what follows is not the number the person types.
                None => held.map(|code| Code { from: None, ..code }),
            },
        });
    }

    /// A character taken out of the queue, when one is due: the text, and where it came from if that is known.
    pub(super) fn character(&self, unit: WPARAM) -> Option<(char, Option<From>)> {
        let code = self.0.get().filter(|code| code.released)?;
        let character = char::from_u32(u32::try_from(unit).ok()?)?;
        let its = code.number.is_some_and(|number| is_of(number, character));
        if its {
            self.0.set(None);
        }
        Some((character, code.from.filter(|_| its)))
    }
}

/// The digit of a key of the numeric keypad, with Num Lock on or off. The same keys elsewhere are marked as extended.
fn digit(wparam: WPARAM, lparam: LPARAM) -> Option<u32> {
    let key = u16::try_from(wparam).ok()?;
    if (VK_NUMPAD0..=VK_NUMPAD9).contains(&key) {
        return Some(u32::from(key - VK_NUMPAD0));
    }
    let keys = [VK_INSERT, VK_END, VK_DOWN, VK_NEXT, VK_LEFT, VK_CLEAR, VK_RIGHT, VK_HOME, VK_UP];
    let at = keys.iter().position(|of| *of == key && lparam >> 24 & 1 == 0)?;
    u32::try_from(at).ok()
}

/// Whether `character` has this number: in the system's code pages, which take its lowest byte, or as it is.
fn is_of(number: u32, character: char) -> bool {
    let byte = number as u8;
    let in_page = |page| {
        let mut unit = 0u16;
        // SAFETY: one byte in, room for one unit out.
        let made = unsafe { MultiByteToWideChar(page, 0, &byte, 1, &mut unit, 1) };
        made == 1 && u32::from(unit) == u32::from(character)
    };
    number == u32::from(character) || in_page(CP_ACP) || in_page(CP_OEMCP)
}
