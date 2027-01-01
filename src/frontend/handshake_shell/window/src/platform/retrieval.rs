//! How the message a window procedure of the loop handles reached it (MT-214 E3-F5).
//!
//! `InSendMessageEx` says whether the thread handles a message that another thread sent ("the current window procedure
//! is processing a message that was sent from another thread"), and it keeps saying so while a loop that runs inside
//! that message, a dialog's or the system's move loop, dispatches posted ones (E3-F5). So it cannot tell a key the
//! Operator typed into such a loop from one another thread sends.
//!
//! A `WH_GETMESSAGE` hook can: the system calls it "whenever the GetMessage or PeekMessage function has retrieved a
//! message from an application message queue", before the caller gets it, with `PM_REMOVE` when the message was taken
//! out (learn.microsoft.com/windows/win32/winmsg/getmsgproc). A sent message never passes it. Installed for this thread
//! only (`dwThreadId` the thread's own, `hmod` NULL for a procedure of this process; SetWindowsHookExW), it sees this
//! thread's own queue and nothing of other threads or programs; it reads and changes nothing. It notes the newest
//! message taken out and whether the thread was inside a sent message then. `DispatchMessage` follows the retrieval
//! with no look at the queue between, so a window procedure that gets the same message in the same state gets it out
//! of the queue; the note is used up by it.
//!
//! What it cannot tell: a copy another thread sends of a message that was taken out and not dispatched, while this
//! thread handles a sent message and before it takes out the next one. Outside a sent message a copy is always told
//! apart (it comes inside one), which is where the loop and every loop the host runs from an event or a wake take
//! messages out.
//!
//! The hook also notes the text each key press gives, before the system makes its character messages: the system's own
//! answer for that key and the keys held with it, without using up a waiting accent (`ToUnicode`, flag 4). Only
//! character messages in the same window that are this text, in this order, are the key's ([`is_typed`]); any program can post others.
//!
//! Lifetime as `guard.rs`: installed on the loop's thread before the window library makes its first window, removed
//! when the loop is over, also when it unwinds. One per thread. The hook neither panics nor unwinds into the system.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::marker::PhantomData;

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetKeyboardState, ToUnicode};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, InSendMessageEx, SetWindowsHookExW, UnhookWindowsHookEx, HC_ACTION, HHOOK,
    ISMEX_NOSEND, MSG, PM_REMOVE, WH_GETMESSAGE, WM_CHAR, WM_DEADCHAR, WM_KEYDOWN, WM_KEYUP, WM_SYSCHAR,
    WM_SYSDEADCHAR, WM_SYSKEYDOWN, WM_SYSKEYUP,
};

/// How a message reached the window procedure that handles it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Arrival {
    /// Taken out of the thread's queue and dispatched: posted, by anybody, or input.
    Queue,
    /// Sent by this thread, or by the system on its behalf, outside any message another thread sent.
    ThisThread,
    /// Sent by another thread, or sent by this one while it handles a message another thread sent.
    OtherThread,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Taken {
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    /// The thread was inside a message another thread sent when it took this one out.
    inside_sent: bool,
}

#[derive(Default)]
struct State {
    hook: Cell<HHOOK>,
    newest: Cell<Option<Taken>>,
    /// The window of the newest key message and the text it still has to give; `None` stands for an accent that waits
    /// for its letter.
    text: RefCell<(HWND, VecDeque<Option<u16>>)>,
}

thread_local! {
    static STATE: State = State::default();
}

/// The hook, for as long as this value lives. Not `Send`: it belongs to the thread it was installed on.
pub(super) struct RetrievalWatch {
    hook: HHOOK,
    here: PhantomData<*const ()>,
}

/// Why no watch was installed.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum WatchRefused {
    /// This thread has one.
    AlreadyInstalled,
    /// The operating system refused, with its error number.
    System(u32),
}

impl RetrievalWatch {
    pub(super) fn install() -> Result<Self, WatchRefused> {
        if STATE.with(|state| state.hook.get()) != 0 {
            return Err(WatchRefused::AlreadyInstalled);
        }
        // SAFETY: a procedure of this process for this thread, so no module (setwindowshookexw, `hmod`).
        let hook =
            unsafe { SetWindowsHookExW(WH_GETMESSAGE, Some(on_get_message), 0, GetCurrentThreadId()) };
        if hook == 0 {
            return Err(WatchRefused::System(super::last_error()));
        }
        STATE.with(|state| {
            state.hook.set(hook);
            state.newest.set(None);
        });
        Ok(Self {
            hook,
            here: PhantomData,
        })
    }
}

impl Drop for RetrievalWatch {
    fn drop(&mut self) {
        // SAFETY: the hook this value installed, on its own thread.
        unsafe { UnhookWindowsHookEx(self.hook) };
        let _ = STATE.try_with(|state| {
            state.hook.set(0);
            state.newest.set(None);
        });
    }
}

/// The thread handles a message another thread sent, or a message a loop inside one dispatches.
fn inside_sent() -> bool {
    // SAFETY: the one argument is reserved and must be null.
    unsafe { InSendMessageEx(std::ptr::null()) != ISMEX_NOSEND }
}

/// How the message the calling window procedure handles reached it. Uses up the note of the message taken out, when
/// this is that message.
pub(super) fn arrival(hwnd: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> Arrival {
    let inside = inside_sent();
    let matched = STATE
        .try_with(|state| {
            let newest = state.newest.get()?;
            let same = newest.hwnd == hwnd
                && newest.message == message
                && newest.wparam == wparam
                && newest.lparam == lparam;
            if !same {
                return None;
            }
            state.newest.set(None);
            Some(newest.inside_sent)
        })
        .ok()
        .flatten();
    decide(matched, inside)
}

/// `matched`: the message is the one taken out last, and whether the thread was inside a sent message then.
fn decide(matched: Option<bool>, inside_sent: bool) -> Arrival {
    match (matched, inside_sent) {
        (Some(_), false) | (Some(true), true) => Arrival::Queue,
        // Inside a sent message, a message taken out outside one is a copy that arrived since.
        (Some(false) | None, true) => Arrival::OtherThread,
        (None, false) => Arrival::ThisThread,
    }
}

/// Whether this character message is the next text of the newest key, in that key's window. Anything else ends what that
/// key may give.
pub(super) fn is_typed(hwnd: HWND, message: u32, wparam: WPARAM) -> bool {
    STATE
        .try_with(|state| {
            let (window, text) = &mut *state.text.borrow_mut();
            let typed = *window == hwnd
                && match (text.pop_front(), message) {
                    (Some(None), WM_DEADCHAR | WM_SYSDEADCHAR) => true,
                    (Some(Some(unit)), WM_CHAR | WM_SYSCHAR) => usize::from(unit) == wparam,
                    _ => false,
                };
            if !typed {
                text.clear();
            }
            typed
        })
        .unwrap_or(false)
}

/// The text of a key press that was just taken out of the queue; none for a release.
fn text_of(message: &MSG) -> VecDeque<Option<u16>> {
    if !matches!(message.message, WM_KEYDOWN | WM_SYSKEYDOWN) {
        return VecDeque::new();
    }
    let (mut held, mut units) = ([0u8; 256], [0u16; 16]);
    // SAFETY: buffers of the sizes given, which outlive the calls. Flag 4: the keyboard's state is not changed.
    let count = unsafe {
        GetKeyboardState(held.as_mut_ptr());
        ToUnicode(
            message.wParam as u32,
            (message.lParam >> 16) as u32 & 0xFF,
            held.as_ptr(),
            units.as_mut_ptr(),
            units.len() as i32,
            4,
        )
    };
    match usize::try_from(count) {
        Ok(count) => units.iter().take(count).copied().map(Some).collect(),
        Err(_) => VecDeque::from([None]),
    }
}

unsafe extern "system" fn on_get_message(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    // A negative code goes on unseen (getmsgproc, `code`); `lparam` points to the message only for HC_ACTION.
    if code == HC_ACTION as i32 && (wparam as u32 & PM_REMOVE) != 0 && lparam != 0 {
        // SAFETY: for HC_ACTION the system passes the message it retrieved, valid during the call; read only.
        let message = unsafe { &*(lparam as *const MSG) };
        let taken = Taken {
            hwnd: message.hwnd,
            message: message.message,
            wparam: message.wParam,
            lparam: message.lParam,
            inside_sent: inside_sent(),
        };
        let key = matches!(message.message, WM_KEYDOWN | WM_KEYUP | WM_SYSKEYDOWN | WM_SYSKEYUP);
        let _ = STATE.try_with(|state| {
            state.newest.set(Some(taken));
            if key {
                state.text.replace((message.hwnd, text_of(message)));
            }
        });
    }
    let hook = STATE.try_with(|state| state.hook.get()).unwrap_or(0);
    // SAFETY: the values as they came, to the next hook in the chain.
    unsafe { CallNextHookEx(hook, code, wparam, lparam) }
}
