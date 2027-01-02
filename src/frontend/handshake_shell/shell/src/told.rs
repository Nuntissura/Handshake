//! What the program says when it cannot open its window. It has no console of its own, so a person who started it with a
//! double click gets a message; one who started it in a terminal or a script reads the error stream.

use windows_sys::Win32::System::Console::{GetStdHandle, STD_ERROR_HANDLE};
use windows_sys::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK};

pub(crate) fn cannot_start(text: &str) {
    eprintln!("{text}");
    // SAFETY: reads a handle of this process, and shows two texts that end in a zero and live through the call.
    unsafe {
        if GetStdHandle(STD_ERROR_HANDLE).is_null() {
            let wide = |text: &str| text.encode_utf16().chain([0]).collect::<Vec<u16>>();
            let (text, title) = (wide(text), wide("Handshake cannot start"));
            MessageBoxW(std::ptr::null_mut(), text.as_ptr(), title.as_ptr(), MB_OK | MB_ICONERROR);
        }
    }
}
