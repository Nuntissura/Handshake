//! One dialog of Windows, a "task dialog".

use std::cell::Cell;
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::path::PathBuf;
use std::ptr;

use windows_sys::core::HRESULT;
use windows_sys::Win32::Foundation::{HWND, LPARAM, S_FALSE, S_OK, WPARAM};
use windows_sys::Win32::UI::Controls::{
    TaskDialogIndirect, TASKDIALOGCONFIG, TASKDIALOG_BUTTON, TDE_CONTENT, TDF_ALLOW_DIALOG_CANCELLATION,
    TDF_CALLBACK_TIMER, TDF_ENABLE_HYPERLINKS, TDF_EXPANDED_BY_DEFAULT, TDF_SHOW_PROGRESS_BAR, TDM_CLICK_BUTTON,
    TDM_SET_ELEMENT_TEXT, TDM_SET_PROGRESS_BAR_POS, TDN_HYPERLINK_CLICKED, TDN_TIMER, TDN_VERIFICATION_CLICKED,
};
use windows_sys::Win32::UI::Shell::ShellExecuteW;
use windows_sys::Win32::UI::WindowsAndMessaging::{SendMessageW, IDCANCEL, IDYES, SW_SHOWNORMAL};

#[derive(Default)]
pub struct Dialog {
    pub title: &'static str,
    pub text: String,
    /// More lines below it; the person can fold them away.
    pub details: String,
    /// A box to tick, and the text while it is ticked.
    pub tick: Option<(String, String)>,
    /// The file that the link in the text opens.
    pub link: Option<PathBuf>,
    pub yes: Option<&'static str>,
    /// Also the answer of Escape and of closing the window.
    pub no: &'static str,
    /// Called several times in a second. The dialog then has a bar.
    pub every_moment: Option<Box<dyn Fn(Handle)>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    Yes { ticked: bool },
    No,
}

/// The dialog while it is open.
#[derive(Clone, Copy)]
pub struct Handle(HWND);

impl Handle {
    pub fn close(self) {
        self.send(TDM_CLICK_BUTTON, IDCANCEL as WPARAM, 0);
    }

    pub fn progress(self, done: u64, of: u64) {
        self.send(TDM_SET_PROGRESS_BAR_POS, (done * 100 / of.max(1)) as WPARAM, 0);
    }

    pub fn text(self, text: &str) {
        let text = wide(text);
        self.send(TDM_SET_ELEMENT_TEXT, TDE_CONTENT as WPARAM, text.as_ptr() as LPARAM);
    }

    fn send(self, message: i32, first: WPARAM, second: LPARAM) {
        // SAFETY: Windows gave this handle to the callback, which is still running; a text lives until the call is over.
        unsafe { SendMessageW(self.0, message as u32, first, second) };
    }
}

struct Open<'a> {
    dialog: &'a Dialog,
    ticked: Cell<bool>,
}

impl Dialog {
    /// Returns when the person answered. Where Windows cannot show it, the answer is no.
    pub fn show(&self) -> Answer {
        let window = wide("Handshake");
        let (title, text, details) = (wide(self.title), wide(&self.text), wide(&self.details));
        let tick = self.tick.as_ref().map(|(tick, _)| wide(tick));
        let labels = [(IDYES, self.yes), (IDCANCEL, Some(self.no))];
        let labels: Vec<_> = labels.into_iter().filter_map(|(id, label)| Some((id, wide(label?)))).collect();
        let button = |(id, label): &(i32, Vec<u16>)| TASKDIALOG_BUTTON { nButtonID: *id, pszButtonText: label.as_ptr() };
        let buttons: Vec<TASKDIALOG_BUTTON> = labels.iter().map(button).collect();
        let open = Open { dialog: self, ticked: Cell::new(false) };

        let mut flags = TDF_ALLOW_DIALOG_CANCELLATION | TDF_EXPANDED_BY_DEFAULT;
        if self.link.is_some() {
            flags |= TDF_ENABLE_HYPERLINKS;
        }
        if self.every_moment.is_some() {
            flags |= TDF_CALLBACK_TIMER | TDF_SHOW_PROGRESS_BAR;
        }
        let config = TASKDIALOGCONFIG {
            cbSize: size_of::<TASKDIALOGCONFIG>() as u32,
            dwFlags: flags,
            pszWindowTitle: window.as_ptr(),
            pszMainInstruction: title.as_ptr(),
            pszContent: text.as_ptr(),
            cButtons: buttons.len() as u32,
            pButtons: buttons.as_ptr(),
            nDefaultButton: if self.yes.is_some() { IDYES } else { IDCANCEL },
            pszVerificationText: tick.as_ref().map_or(ptr::null(), |tick| tick.as_ptr()),
            pszExpandedInformation: if self.details.is_empty() { ptr::null() } else { details.as_ptr() },
            pfCallback: Some(happened),
            lpCallbackData: ptr::from_ref(&open) as isize,
            ..Default::default()
        };
        let mut pressed = 0;
        // SAFETY: everything that `config` points to lives until the call is over, and the texts end with a zero.
        let shown = unsafe { TaskDialogIndirect(&config, &mut pressed, ptr::null_mut(), ptr::null_mut()) };
        if shown == S_OK && pressed == IDYES { Answer::Yes { ticked: open.ticked.get() } } else { Answer::No }
    }
}

unsafe extern "system" fn happened(window: HWND, what: u32, first: WPARAM, _second: LPARAM, data: isize) -> HRESULT {
    // SAFETY: `show` passes its `Open`, which lives until the dialog is closed, and only this thread uses it.
    let open = unsafe { &*(data as *const Open) };
    let (dialog, window) = (open.dialog, Handle(window));
    match what as i32 {
        TDN_TIMER => {
            if let Some(every_moment) = &dialog.every_moment {
                every_moment(window);
            }
        }
        TDN_VERIFICATION_CLICKED => {
            open.ticked.set(first != 0);
            if let Some((_, ticked)) = &dialog.tick {
                window.text(if first != 0 { ticked } else { &dialog.text });
            }
        }
        TDN_HYPERLINK_CLICKED => {
            if let Some(file) = &dialog.link {
                let (open, file) = (wide("open"), wide(file));
                // SAFETY: both texts end with a zero and live until the call is over.
                unsafe { ShellExecuteW(window.0, open.as_ptr(), file.as_ptr(), ptr::null(), ptr::null(), SW_SHOWNORMAL) };
            }
            return S_FALSE;
        }
        _ => {}
    }
    S_OK
}

fn wide(text: impl AsRef<OsStr>) -> Vec<u16> {
    text.as_ref().encode_wide().chain([0]).collect()
}
