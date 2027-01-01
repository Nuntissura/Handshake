//! Which keyboard messages the window library sees (MT-214 W6, R2-N2, E3-F5).
//!
//! winit 0.30.13 builds one key event over several messages (`keyboard.rs`, `process_message`). On a key down it looks
//! at the queue with `PeekMessageW(.., PM_NOREMOVE)` (`next_kbd_msg`, line 115) and keeps the key open only after that
//! look (124-135); on a dead key it unwraps the open key (161) and panics without one, and its panic ends the loop.
//!
//! The look itself is the hazard: during it the system dispatches the messages other threads sent to the thread's
//! windows, and only those (PeekMessage, Remarks). A dead key another thread sends then reaches winit inside its own
//! key down, before it opened the key. So does a dead key that a loop dispatches which runs inside such a sent message.
//!
//! So, before winit sees a message: (1) a keyboard message another thread sent is answered with 0 and never reaches
//! it, wherever it comes, also inside its look at the queue. A key that was posted and taken out of the queue is none,
//! also when a loop that runs inside a message another thread sent dispatches it (`retrieval.rs`, E3-F5): the
//! Operator's keys, and those an on-screen keyboard, a remote desktop or `SendInput` puts into the input stream, pass.
//! Where a key came from is said by its stamp, not here. (2) A dead key that would find no open key is answered with 0
//! as well: one posted by another program or out of order, and any dead key that comes while winit still handles a
//! keyboard message of the window, before it opened or closed its key. The gate follows winit's decision, looking at
//! the queue before it does, and takes it over when winit returns; if another keyboard message reached winit
//! meanwhile, from a loop inside that one, it counts no key as open. With (1) nothing changes the queue between the two
//! looks but posts added behind, which can only make winit open a key the gate did not; a dead key the gate then keeps
//! from it leaves that key open in winit until its next key down resets it (125). No path of winit's unwraps there.

use std::cell::Cell;

use windows_sys::Win32::Foundation::{HWND, WPARAM};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::VK_F4;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    PeekMessageW, MSG, PM_NOREMOVE, WM_CHAR, WM_DEADCHAR, WM_KEYDOWN, WM_KEYFIRST, WM_KEYLAST,
    WM_KEYUP, WM_SYSCHAR, WM_SYSDEADCHAR, WM_SYSKEYDOWN, WM_SYSKEYUP,
};

/// Why the gate kept a message from the window library.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kept {
    /// Sent from another thread.
    Sent,
    /// A dead key without an open key.
    StrayDeadKey,
}

/// A keyboard message the window library is handling. Hand it back with [`KeyGate::done`] when the library returns.
#[derive(Debug)]
#[must_use]
pub(super) struct Passed {
    /// Whether the library holds a key open once it is done with this message; `None` when it does not change that.
    open_after: Option<bool>,
    /// The number of this message among those the library got.
    number: u64,
}

/// The gate of one window.
#[derive(Debug, Default)]
pub(super) struct KeyGate {
    /// The window library holds a key press open.
    open: Cell<bool>,
    /// Keyboard messages the library is handling now, one inside another.
    inside: Cell<u32>,
    /// Keyboard messages the library got so far.
    passed: Cell<u64>,
}

impl KeyGate {
    /// Whether `message` reaches the window library. `sent`: from another thread. `next` gives the next keyboard
    /// message in the queue, as the library looks for it; it is asked only where the library asks. `None` for a
    /// message that is not a keyboard message.
    pub(super) fn check(
        &self,
        message: u32,
        wparam: WPARAM,
        sent: bool,
        next: impl Fn() -> Option<u32>,
    ) -> Result<Option<Passed>, Kept> {
        if !(WM_KEYFIRST..=WM_KEYLAST).contains(&message) {
            return Ok(None);
        }
        if sent {
            return Err(Kept::Sent);
        }
        let open_after = match message {
            // The library leaves Alt+F4 alone.
            WM_SYSKEYDOWN if wparam == usize::from(VK_F4) => None,
            WM_KEYDOWN | WM_SYSKEYDOWN => {
                let belongs = next().is_some_and(|next| {
                    !matches!(next, WM_KEYDOWN | WM_SYSKEYDOWN | WM_KEYUP | WM_SYSKEYUP)
                });
                Some(belongs)
            }
            WM_DEADCHAR | WM_SYSDEADCHAR => {
                // Inside another keyboard message the library may not have opened its key yet.
                if self.inside.get() > 0 || !self.open.replace(false) {
                    return Err(Kept::StrayDeadKey);
                }
                None
            }
            WM_CHAR | WM_SYSCHAR => {
                let more = next().is_some_and(|next| matches!(next, WM_CHAR | WM_SYSCHAR));
                Some(self.open.get() && more)
            }
            _ => None,
        };
        let number = self.passed.get().wrapping_add(1);
        self.passed.set(number);
        self.inside.set(self.inside.get().saturating_add(1));
        Ok(Some(Passed { open_after, number }))
    }

    /// The window library returned from a message [`KeyGate::check`] let through.
    pub(super) fn done(&self, passed: Passed) {
        self.inside.set(self.inside.get().saturating_sub(1));
        if let Some(open) = passed.open_after {
            // Another keyboard message reached the library meanwhile: what it left open is not known.
            let alone = self.passed.get() == passed.number;
            self.open.set(open && alone);
        }
    }
}

/// The next keyboard message of `hwnd` in the queue, as the window library looks for it.
pub(super) fn next_key_message(hwnd: HWND) -> Option<u32> {
    // SAFETY: a message structure that outlives the call; nothing is taken out of the queue.
    unsafe {
        let mut message: MSG = std::mem::zeroed();
        (PeekMessageW(&mut message, hwnd, WM_KEYFIRST, WM_KEYLAST, PM_NOREMOVE) != 0)
            .then_some(message.message)
    }
}
