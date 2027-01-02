//! What Windows knows of Handshake, for the person who is signed in to Windows only. Handshake never makes itself the
//! program that opens a kind of file: the person chooses that in Windows.

use std::collections::BTreeSet;

use handshake_code_editor_highlight::Language;
use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, ERROR_SUCCESS};
use windows_sys::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteKeyValueW, RegDeleteTreeW, RegGetValueW, RegSetValueExW, HKEY, HKEY_CURRENT_USER,
    KEY_SET_VALUE, REG_OPTION_NON_VOLATILE, REG_SZ, RRF_RT_REG_SZ,
};
use windows_sys::Win32::UI::Shell::{SHChangeNotify, SHCNE_ASSOCCHANGED, SHCNF_IDLIST};

const CLASSES: &str = r"Software\Classes";
/// The kind of file that the list of Windows shows with the name of Handshake.
const KIND: &str = "Handshake.CodeFile";
const LINK: &str = "handshake";

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

fn said(code: u32) -> Result<(), String> {
    match code {
        ERROR_SUCCESS => Ok(()),
        code => Err(format!("Windows did not take it: {}", std::io::Error::from_raw_os_error(code as i32))),
    }
}

fn set(key: &str, name: &str, value: &str) -> Result<(), String> {
    let (key, name, value) = (wide(&format!(r"{CLASSES}\{key}")), wide(name), wide(value));
    let mut open: HKEY = std::ptr::null_mut();
    // SAFETY: every text ends with 0 and outlives the calls; the key is closed once.
    unsafe {
        said(RegCreateKeyExW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            0,
            std::ptr::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            std::ptr::null(),
            &mut open,
            std::ptr::null_mut(),
        ))?;
        let done = RegSetValueExW(open, name.as_ptr(), 0, REG_SZ, value.as_ptr().cast(), (value.len() * 2) as u32);
        RegCloseKey(open);
        said(done)
    }
}

fn get(key: &str) -> Option<String> {
    let key = wide(&format!(r"{CLASSES}\{key}"));
    let mut text = vec![0_u16; 4096];
    let mut size = (text.len() * 2) as u32;
    // SAFETY: the texts end with 0, and `size` is that of `text` in bytes.
    let code = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            std::ptr::null(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            text.as_mut_ptr().cast(),
            &mut size,
        )
    };
    let end = text.iter().position(|unit| *unit == 0).unwrap_or(text.len());
    (code == ERROR_SUCCESS).then(|| String::from_utf16_lossy(&text[..end]))
}

/// What is not there counts as gone.
fn gone(code: u32) -> Result<(), String> {
    if matches!(code, ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND) { Ok(()) } else { said(code) }
}

fn delete(key: &str) -> Result<(), String> {
    let key = wide(&format!(r"{CLASSES}\{key}"));
    // SAFETY: the text ends with 0.
    gone(unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, key.as_ptr()) })
}

fn delete_value(key: &str, name: &str) -> Result<(), String> {
    let (key, name) = (wide(&format!(r"{CLASSES}\{key}")), wide(name));
    // SAFETY: both texts end with 0.
    gone(unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr()) })
}

/// Runs this program with what Windows gives for `%1`.
fn command() -> Result<String, String> {
    let program = std::env::current_exe().map_err(|error| error.to_string())?;
    Ok(format!("\"{}\" \"%1\"", program.display()))
}

fn extensions() -> BTreeSet<String> {
    let all = Language::all().iter().flat_map(|language| language.extensions);
    all.map(|extension| extension.trim_start_matches('.').to_lowercase()).filter(|extension| !extension.is_empty()).collect()
}

fn tell_windows() {
    // SAFETY: this event has no data.
    unsafe { SHChangeNotify(SHCNE_ASSOCCHANGED as i32, SHCNF_IDLIST, std::ptr::null(), std::ptr::null()) };
}

fn opens(key: &str) -> Option<String> {
    get(&format!(r"{key}\shell\open\command"))
}

pub(crate) enum Known {
    No,
    Yes,
    /// Windows starts another program, or Handshake from another place.
    Other(String),
}

pub(crate) fn known() -> Known {
    let (Ok(own), found) = (command(), opens(KIND).or_else(|| opens(LINK))) else { return Known::No };
    match found {
        None => Known::No,
        Some(found) if found == own => Known::Yes,
        Some(found) => Known::Other(found),
    }
}

pub(crate) fn register() -> Result<(), String> {
    let command = command()?;
    // The links of another program stay those of that program.
    if opens(LINK).is_some_and(|found| found != command) && opens(KIND).is_none() {
        return Err("Another program opens handshake: links already. Nothing was changed.".to_owned());
    }
    set(KIND, "", "Code or text")?;
    set(&format!(r"{KIND}\shell\open"), "FriendlyAppName", "Handshake")?;
    set(&format!(r"{KIND}\shell\open\command"), "", &command)?;
    set(LINK, "", "URL:Handshake")?;
    set(LINK, "URL Protocol", "")?;
    set(&format!(r"{LINK}\shell\open\command"), "", &command)?;
    set(r"*\shell\Handshake", "", "Open with Handshake")?;
    set(r"*\shell\Handshake\command", "", &command)?;
    for extension in extensions() {
        set(&format!(r".{extension}\OpenWithProgids"), KIND, "")?;
    }
    tell_windows();
    Ok(())
}

/// Takes away what [`register`] wrote, and nothing else.
pub(crate) fn unregister() -> Result<(), String> {
    for extension in extensions() {
        delete_value(&format!(r".{extension}\OpenWithProgids"), KIND)?;
    }
    for key in [KIND, LINK, r"*\shell\Handshake"] {
        delete(key)?;
    }
    tell_windows();
    Ok(())
}
