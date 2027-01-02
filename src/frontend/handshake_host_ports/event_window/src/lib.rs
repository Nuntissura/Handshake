//! Keeps the invisible window alive through which the event loop wakes itself.
//!
//! winit has one window per program that nobody sees, but it is a top-level window, so a program that asks all windows
//! of a process to close also asks this one. Windows would then destroy it, and after that no repaint request arrives
//! any more: a question about unsaved work would stand still on the screen. Only the host's own windows close a program.

/// Call on the loop's thread, once its event loop exists. Whether the window was found: without it, a close sent to all
/// windows can stop repaints.
#[cfg(windows)]
pub fn keep_alive() -> bool {
    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows_sys::Win32::System::Threading::GetCurrentThreadId;
    use windows_sys::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
    use windows_sys::Win32::UI::WindowsAndMessaging::{EnumThreadWindows, GetClassNameW, WM_CLOSE, WM_NCDESTROY};

    const ID: usize = 1;

    unsafe extern "system" fn ignore_close(
        window: HWND, message: u32, wide: WPARAM, long: LPARAM, _: usize, _: usize,
    ) -> LRESULT {
        match message {
            WM_CLOSE => return 0,
            // SAFETY: the window this was set on, in its last message.
            WM_NCDESTROY => unsafe {
                RemoveWindowSubclass(window, Some(ignore_close), ID);
            },
            _ => {}
        }
        // SAFETY: the message as it came.
        unsafe { DefSubclassProc(window, message, wide, long) }
    }

    unsafe extern "system" fn look(window: HWND, kept: LPARAM) -> i32 {
        let mut name = [0u16; 64];
        // SAFETY: a buffer of the length given.
        let length = unsafe { GetClassNameW(window, name.as_mut_ptr(), name.len() as i32) };
        if String::from_utf16_lossy(&name[..length.max(0) as usize]) == "Winit Thread Event Target" {
            // SAFETY: a window of this thread; `kept` is the flag below, which outlives this synchronous call.
            unsafe { *(kept as *mut bool) |= SetWindowSubclass(window, Some(ignore_close), ID, 0) != 0 };
        }
        1
    }

    let mut kept = false;
    // SAFETY: the callback is called during this call only.
    unsafe { EnumThreadWindows(GetCurrentThreadId(), Some(look), &raw mut kept as LPARAM) };
    kept
}

/// Other systems have no such window.
#[cfg(not(windows))]
pub fn keep_alive() -> bool {
    true
}
