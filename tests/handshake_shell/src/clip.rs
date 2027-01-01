//! A clipboard of this process's own in place of the system's, so the Operator's is never opened: the window crate's
//! calls are redirected in this program's import table. It can refuse a write, as Windows can.

use std::ffi::{c_void, CStr};
use std::sync::atomic::{AtomicU32, Ordering::SeqCst};
use std::sync::Mutex;

use windows_sys::Win32::Foundation::SetLastError;
use windows_sys::Win32::System::Diagnostics::Debug::{IMAGE_DIRECTORY_ENTRY_IMPORT, IMAGE_NT_HEADERS64};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Memory::{
    GlobalAlloc, GlobalLock, GlobalUnlock, VirtualProtect, GMEM_MOVEABLE, PAGE_READWRITE,
};
use windows_sys::Win32::System::SystemServices::{IMAGE_DOS_HEADER, IMAGE_IMPORT_DESCRIPTOR};

const TEXT: u32 = 13;

#[derive(Default)]
struct Board {
    data: Vec<(u32, isize)>,
    opened_by: isize,
    owner: isize,
}

static BOARD: Mutex<Board> = Mutex::new(Board { data: Vec::new(), opened_by: 0, owner: 0 });
static SEQUENCE: AtomicU32 = AtomicU32::new(1);
static REFUSE: AtomicU32 = AtomicU32::new(0);

unsafe extern "system" fn open(window: isize) -> i32 {
    BOARD.lock().unwrap().opened_by = window;
    1
}
unsafe extern "system" fn close() -> i32 {
    1
}
unsafe extern "system" fn empty() -> i32 {
    let mut board = BOARD.lock().unwrap();
    board.data.clear();
    board.owner = board.opened_by;
    SEQUENCE.fetch_add(1, SeqCst);
    1
}
unsafe extern "system" fn set(format: u32, memory: isize) -> isize {
    if REFUSE.load(SeqCst) > 0 {
        REFUSE.fetch_sub(1, SeqCst);
        SetLastError(5);
        return 0;
    }
    BOARD.lock().unwrap().data.push((format, memory));
    SEQUENCE.fetch_add(1, SeqCst);
    memory
}
unsafe extern "system" fn get(format: u32) -> isize {
    BOARD.lock().unwrap().data.iter().find(|held| held.0 == format).map_or(0, |held| held.1)
}
unsafe extern "system" fn next_format(after: u32) -> u32 {
    let board = BOARD.lock().unwrap();
    let at = board.data.iter().position(|held| held.0 == after).map_or(0, |at| at + 1);
    board.data.get(at).map_or(0, |held| held.0)
}
unsafe extern "system" fn has(format: u32) -> i32 {
    i32::from(get(format) != 0)
}
unsafe extern "system" fn owner() -> isize {
    BOARD.lock().unwrap().owner
}
unsafe extern "system" fn sequence() -> u32 {
    SEQUENCE.load(SeqCst)
}

/// Redirect every clipboard function this program imports. Fails when one the window crate uses was not found, and then
/// no clipboard may be used.
pub fn install() -> Result<(), String> {
    redirect(&[
        (c"OpenClipboard", open as _),
        (c"CloseClipboard", close as _),
        (c"EmptyClipboard", empty as _),
        (c"SetClipboardData", set as _),
        (c"GetClipboardData", get as _),
        (c"EnumClipboardFormats", next_format as _),
        (c"IsClipboardFormatAvailable", has as _),
        (c"GetClipboardOwner", owner as _),
        (c"GetClipboardSequenceNumber", sequence as _),
    ])
}

/// Put our functions in place of the system's that this program imports, by name.
pub fn redirect(ours: &[(&CStr, *const c_void)]) -> Result<(), String> {
    let mut found = vec![false; ours.len()];
    // SAFETY: this program's own loaded image, walked as its headers describe; each slot holds a function of the same
    // signature as the one put there.
    unsafe {
        let base = GetModuleHandleW(std::ptr::null()) as *const u8;
        let headers = base.offset((*base.cast::<IMAGE_DOS_HEADER>()).e_lfanew as isize).cast::<IMAGE_NT_HEADERS64>();
        let table = (*headers).OptionalHeader.DataDirectory[IMAGE_DIRECTORY_ENTRY_IMPORT as usize];
        let mut library = base.add(table.VirtualAddress as usize).cast::<IMAGE_IMPORT_DESCRIPTOR>();
        while (*library).FirstThunk != 0 {
            let mut name = base.add((*library).Anonymous.OriginalFirstThunk as usize).cast::<u64>();
            let mut slot = base.add((*library).FirstThunk as usize).cast::<*const c_void>().cast_mut();
            while *name != 0 {
                if *name >> 63 == 0 {
                    let import = CStr::from_ptr(base.add(*name as usize + 2).cast());
                    if let Some(at) = ours.iter().position(|(ours, _)| *ours == import) {
                        let mut before = 0;
                        if VirtualProtect(slot.cast(), 8, PAGE_READWRITE, &mut before) != 0 {
                            slot.write_volatile(ours[at].1);
                            VirtualProtect(slot.cast(), 8, before, &mut before);
                            found[at] = true;
                        }
                    }
                }
                name = name.add(1);
                slot = slot.add(1);
            }
            library = library.add(1);
        }
    }
    match found.iter().position(|found| !found) {
        None => Ok(()),
        Some(missing) => Err(format!("{:?} is not redirected", ours[missing].0)),
    }
}

/// Another program puts plain text there.
pub fn put(text: &str) {
    let units = crate::wide(text);
    // SAFETY: as many bytes as were allocated, into memory that is ours alone.
    unsafe {
        let memory = GlobalAlloc(GMEM_MOVEABLE, size_of_val(&units[..]));
        std::ptr::copy_nonoverlapping(units.as_ptr(), GlobalLock(memory).cast(), units.len());
        GlobalUnlock(memory);
        open(0);
        empty();
        set(TEXT, memory as isize);
    }
}

/// Windows refuses the next write.
pub fn refuse_next() {
    REFUSE.store(1, SeqCst);
}
