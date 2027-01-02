//! Keeps the invisible window alive through which the event loop wakes itself.
//!
//! winit has one window per program that nobody sees, but it is a top-level window, so a program that asks all windows
//! of a process to close also asks this one. Windows would then destroy it, and after that no repaint request arrives
//! any more: the question about unsaved work would stand still on the screen. Only the main window closes Handshake.

#[cfg(windows)]
pub fn keep_alive() {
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
            WM_NCDESTROY => {
                unsafe { RemoveWindowSubclass(window, Some(ignore_close), ID) };
            }
            _ => {}
        }
        unsafe { DefSubclassProc(window, message, wide, long) }
    }

    unsafe extern "system" fn look(window: HWND, kept: LPARAM) -> i32 {
        let mut name = [0u16; 64];
        let length = unsafe { GetClassNameW(window, name.as_mut_ptr(), name.len() as i32) };
        if String::from_utf16_lossy(&name[..length.max(0) as usize]) == "Winit Thread Event Target" {
            let done = unsafe { SetWindowSubclass(window, Some(ignore_close), ID, 0) };
            // `kept` is the counter below, which lives for the whole of this synchronous call.
            unsafe { *(kept as *mut u32) += u32::from(done != 0) };
        }
        1
    }

    let mut kept = 0u32;
    unsafe { EnumThreadWindows(GetCurrentThreadId(), Some(look), &mut kept as *mut u32 as LPARAM) };
    if kept == 0 {
        tracing::warn!("the event window was not found: a close sent to all windows can stop repaints");
    }
}

#[cfg(not(windows))]
pub fn keep_alive() {}
