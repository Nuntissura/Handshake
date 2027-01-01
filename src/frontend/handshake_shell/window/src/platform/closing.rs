//! Requests to close one window, and whether the Operator's own close gesture made one (MT-214 E3-F6, E4-F2).
//!
//! The hook of the window (`window.rs`) tells this what it sees before the window library does, and when the library
//! is done with it: the Operator's presses, the system's close command (`WM_SYSCOMMAND`, `SC_CLOSE`) and the close
//! message (`WM_CLOSE`). The request is opened at the close message, not at the library's event for it, which the
//! library can hold back. The decision is `policy::CloseWatch`.
//!
//! A gesture counts only through the command the system makes of it while it handles the gesture's message (E4-F2).
//! The system sends that command from within the handling (the close button and a double-click on the system menu, as
//! the evaluation's probe saw for the latter), or posts it then (Wine's default window procedure does for Alt+F4;
//! Windows' own is not documented). A sent one arrives while the press is being handled; a posted one is seen in the
//! queue once the handling ended ([`queued_close`]), when none was queued before it, and is the next close command
//! taken out of the queue. A gesture whose handling made no command lends nothing to a close command that comes after.
//!
//! Only Alt+F4 may have its command posted (E5-F4). The handling of a press on the close button lasts as long as the
//! button is held, and another program can see that hold (the button's window captures the mouse) and post a close
//! command meanwhile; were a posted command counted for it, a press dragged off the button would credit that program's
//! command to the Operator. The close button and the system menu send theirs, so a posted one is never theirs.

use std::cell::Cell;

use windows_sys::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::VK_F4;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    PeekMessageW, HTCLOSE, HTSYSMENU, MSG, PM_NOREMOVE, PM_NOYIELD, PM_QS_POSTMESSAGE, SC_CLOSE,
    WM_CLOSE, WM_KEYDOWN, WM_LBUTTONDOWN, WM_MBUTTONDOWN, WM_NCLBUTTONDBLCLK, WM_NCLBUTTONDOWN,
    WM_NCMBUTTONDOWN, WM_NCRBUTTONDOWN, WM_NCXBUTTONDOWN, WM_POINTERDOWN, WM_RBUTTONDOWN,
    WM_SYSCOMMAND, WM_SYSKEYDOWN, WM_XBUTTONDOWN,
};

use super::retrieval::Arrival;
use crate::origin::{EventTime, OPERATOR_AUTHORITY_LIFETIME};
use crate::policy::{CloseWatch, CommandFrom};

#[derive(Clone, Copy)]
struct Request {
    at: EventTime,
    operators: bool,
}

/// What [`Closing::before`] leaves for [`Closing::after`].
#[derive(Clone, Copy, Debug)]
pub(super) enum Pending {
    /// A close command ended, and whether one that the Operator's gesture made was under way before it.
    Command(bool),
    /// The handling of the Operator's press ended. `before`: whether a close gesture was being handled before it;
    /// `may_post`: this press is Alt+F4, whose handling may post its close command (E5-F4), and no close command
    /// waited in the queue before it.
    Press { before: bool, may_post: bool },
}

#[derive(Default)]
pub(super) struct Closing {
    /// The newest request, while it is open.
    request: Cell<Option<Request>>,
    watch: Cell<CloseWatch>,
}

impl Closing {
    /// A request to close the window is open: made within [`OPERATOR_AUTHORITY_LIFETIME`], and neither used nor
    /// overtaken by a show or the Operator's input since. Whether the Operator's own close gesture made it.
    pub(super) fn open(&self, now: EventTime) -> Option<bool> {
        self.request
            .get()
            .filter(|request| now.since(request.at) <= OPERATOR_AUTHORITY_LIFETIME)
            .map(|request| request.operators)
    }

    pub(super) fn end(&self) {
        self.request.set(None);
    }

    fn change<T>(&self, change: impl FnOnce(&mut CloseWatch) -> T) -> T {
        let mut watch = self.watch.get();
        let result = change(&mut watch);
        self.watch.set(watch);
        result
    }

    /// Before the window library sees `message` with its parameters. `operators_input`: the Operator's own input, which
    /// the operating system reported as hardware and the loop took out of its queue. `queued`: whether a close command
    /// for the window waits in the queue now ([`queued_close`]); asked only for Alt+F4, the one gesture whose command may
    /// be posted (E5-F4), and never while the watch changes, since a look at the queue may run messages other threads
    /// sent.
    pub(super) fn before(
        &self,
        now: EventTime,
        (message, wparam, lparam): (u32, WPARAM, LPARAM),
        arrival: Arrival,
        operators_input: bool,
        queued: impl FnOnce() -> bool,
    ) -> Option<Pending> {
        if operators_input {
            if let Some(gesture) = press(message, wparam, lparam) {
                let may_post = gesture && message == WM_SYSKEYDOWN && !queued();
                let before = self.change(|watch| watch.press_begins(gesture));
                return Some(Pending::Press { before, may_post });
            }
        }
        match message {
            WM_SYSCOMMAND if (wparam & 0xFFF0) == SC_CLOSE as usize => {
                let from = match arrival {
                    Arrival::Queue => CommandFrom::Queue,
                    Arrival::ThisThread => CommandFrom::ThisThread,
                    Arrival::OtherThread => CommandFrom::OtherThread,
                };
                let before = self.change(|watch| watch.command_begins(now, from));
                Some(Pending::Command(before))
            }
            WM_CLOSE => {
                let operators = self
                    .watch
                    .get()
                    .message_is_operators(arrival == Arrival::ThisThread);
                // Anybody else's request leaves an open one of the Operator's as it is.
                if operators || self.open(now) != Some(true) {
                    self.request.set(Some(Request { at: now, operators }));
                }
                None
            }
            _ => None,
        }
    }

    /// The window library handled the message [`Closing::before`] left `pending` for. `queued` as there: after Alt+F4,
    /// a close command in the queue that was not there before is the one the system posted for it.
    pub(super) fn after(&self, now: EventTime, pending: Pending, queued: impl FnOnce() -> bool) {
        match pending {
            Pending::Command(before) => self.change(|watch| watch.command_ends(before)),
            Pending::Press { before, may_post } => {
                // The handling is over before the queue is looked at.
                self.change(|watch| watch.press_ends(before));
                if may_post && queued() {
                    self.change(|watch| watch.command_posted(now));
                }
            }
        }
    }
}

/// Whether the first system command that waits in this thread's queue for `hwnd` is a close command. Takes nothing out,
/// looks at posted messages only, and does not yield.
pub(super) fn queued_close(hwnd: HWND) -> bool {
    // SAFETY: a message structure that outlives the call; nothing is taken out of the queue.
    unsafe {
        let mut message: MSG = std::mem::zeroed();
        let flags = PM_NOREMOVE | PM_NOYIELD | PM_QS_POSTMESSAGE;
        PeekMessageW(&mut message, hwnd, WM_SYSCOMMAND, WM_SYSCOMMAND, flags) != 0
            && (message.wParam & 0xFFF0) == SC_CLOSE as usize
    }
}

/// The context code of a key message: Alt was down (`WM_SYSKEYDOWN`, `lParam` bit 29).
const ALT_DOWN: LPARAM = 1 << 29;

/// A press of a key or a button: whether it is one the system turns into a close of the window (Alt+F4, its close
/// button, a double-click on its system menu); `None` for any other message. Whether the system does is what its
/// handling shows (E4-F2): F4 without Alt, or a press on the close button that is dragged off it, makes no command.
/// Alt+F4 is F4 with the context code set (MT-214 E6-F7): a `WM_SYSKEYDOWN` of F4 without it is no close gesture.
fn press(message: u32, wparam: WPARAM, lparam: LPARAM) -> Option<bool> {
    let close = match message {
        WM_SYSKEYDOWN => wparam == usize::from(VK_F4) && (lparam & ALT_DOWN) != 0,
        WM_NCLBUTTONDOWN => wparam == HTCLOSE as usize,
        WM_NCLBUTTONDBLCLK => wparam == HTSYSMENU as usize,
        WM_KEYDOWN | WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_XBUTTONDOWN
        | WM_NCRBUTTONDOWN | WM_NCMBUTTONDOWN | WM_NCXBUTTONDOWN | WM_POINTERDOWN => false,
        _ => return None,
    };
    Some(close)
}
