//! From a later start of Handshake to the window that is open, through a named pipe of this sign-in of Windows.

use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{Read, Write};
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::time::Duration;

use windows_sys::core::BOOL;
use windows_sys::Win32::Foundation::{GetLastError, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, HWND, INVALID_HANDLE_VALUE, LPARAM};
use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_INBOUND};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, GetNamedPipeServerProcessId, PIPE_READMODE_BYTE,
    PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT,
};
use windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetWindow, GetWindowThreadProcessId, IsIconic, IsWindowVisible, SetForegroundWindow, ShowWindow, GW_OWNER, SW_RESTORE,
};

use crate::asked::Arrival;

/// More than any command line of Windows.
const MOST: u64 = 1 << 20;

/// Of this program in this sign-in. Another copy of Handshake has another one.
fn name() -> Option<String> {
    let mut session = 0;
    // SAFETY: the number of this process, and a place for the answer.
    if unsafe { ProcessIdToSessionId(std::process::id(), &mut session) } == 0 {
        return None;
    }
    let mut hash = DefaultHasher::new();
    std::env::current_exe().ok()?.to_string_lossy().to_lowercase().hash(&mut hash);
    Some(format!(r"\\.\pipe\handshake-open-{session}-{:016x}", hash.finish()))
}

/// Waits on a thread of its own. What Windows gives a pipe by default lets only this person write to it.
pub(crate) fn listen(arrived: impl Fn(Vec<Arrival>) + Send + 'static) {
    let Some(name) = name() else { return };
    // Without a thread a later start opens a window of its own.
    let _ = std::thread::Builder::new().name("files-from-windows".to_owned()).spawn(move || {
        let name: Vec<u16> = name.encode_utf16().chain([0]).collect();
        // SAFETY: the name ends with 0 and lives until the call is over.
        let pipe = unsafe {
            CreateNamedPipeW(
                name.as_ptr(),
                PIPE_ACCESS_INBOUND | FILE_FLAG_FIRST_PIPE_INSTANCE,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                1,
                0,
                1 << 16,
                0,
                std::ptr::null(),
            )
        };
        if pipe == INVALID_HANDLE_VALUE {
            return;
        }
        // SAFETY: the handle was made above and belongs to nobody else.
        let mut file = unsafe { std::fs::File::from_raw_handle(pipe) };
        loop {
            // SAFETY: the pipe is open as long as `file` is.
            let came = unsafe { ConnectNamedPipe(pipe, std::ptr::null_mut()) } != 0
                || unsafe { GetLastError() } == ERROR_PIPE_CONNECTED;
            if !came {
                return;
            }
            let mut sent = Vec::new();
            // The end of a pipe is an error when the other side closed it first; what came counts.
            let _ = (&mut file).take(MOST).read_to_end(&mut sent);
            if let Ok(files) = serde_json::from_slice::<Vec<Arrival>>(&sent) {
                arrived(files);
            }
            // SAFETY: as above.
            unsafe { DisconnectNamedPipe(pipe) };
        }
    });
}

/// False: no window listens.
pub(crate) fn send(files: &[Arrival]) -> bool {
    let (Some(name), Ok(bytes)) = (name(), serde_json::to_vec(files)) else { return false };
    for _ in 0..20 {
        match std::fs::OpenOptions::new().write(true).open(&name) {
            Ok(mut pipe) => {
                // It returns when the window has read it.
                if pipe.write_all(&bytes).and_then(|()| pipe.sync_all()).is_err() {
                    return false;
                }
                let mut process = 0;
                // SAFETY: the pipe is open, and there is a place for the answer.
                if unsafe { GetNamedPipeServerProcessId(pipe.as_raw_handle(), &mut process) } != 0 {
                    bring_to_front(process);
                }
                return true;
            }
            // Another start is giving it something.
            Err(error) if error.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) => std::thread::sleep(Duration::from_millis(100)),
            Err(_) => return false,
        }
    }
    false
}

struct Search {
    process: u32,
    window: HWND,
}

unsafe extern "system" fn look(window: HWND, search: LPARAM) -> BOOL {
    // SAFETY: `bring_to_front` gives a `Search` that lives until `EnumWindows` is over.
    let search = unsafe { &mut *(search as *mut Search) };
    let mut process = 0;
    // SAFETY: Windows gives a window of this desktop, and there is a place for the answer.
    let is_it = unsafe {
        GetWindowThreadProcessId(window, &mut process);
        process == search.process && IsWindowVisible(window) != 0 && GetWindow(window, GW_OWNER).is_null()
    };
    if is_it {
        search.window = window;
    }
    i32::from(!is_it)
}

/// This start is what the person just asked for, so Windows lets it pass the front on. Only on the same desktop.
fn bring_to_front(process: u32) {
    let mut search = Search { process, window: std::ptr::null_mut() };
    // SAFETY: `search` outlives the call, and only `look` uses it meanwhile.
    unsafe {
        EnumWindows(Some(look), &mut search as *mut Search as LPARAM);
        if !search.window.is_null() {
            if IsIconic(search.window) != 0 {
                ShowWindow(search.window, SW_RESTORE);
            }
            SetForegroundWindow(search.window);
        }
    }
}
