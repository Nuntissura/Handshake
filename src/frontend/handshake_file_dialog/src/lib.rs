//! The dialogs of Windows to choose a file or a folder. They take the keyboard, so open one only after a person asked for it.
//!
//! Every function waits until the person has chosen: call it on a thread of its own, never on that of the window.
//! `Ok(None)` means that the person chose nothing.

use std::path::{Path, PathBuf};

/// The files that are offered: what they are, and their pattern: `("Settings", "*.json")`.
pub type Files<'a> = (&'a str, &'a str);

/// A file that is there.
pub fn open(title: &str, files: Files<'_>) -> Result<Option<PathBuf>, String> {
    platform::open(title, files)
}

/// A folder that is there.
pub fn folder(title: &str) -> Result<Option<PathBuf>, String> {
    platform::folder(title)
}

/// A place for a new file, under this name unless the person chooses another. `extension` (without a dot) is added
/// when the person leaves it out. The dialog asks before it gives the name of a file that is there.
pub fn save(title: &str, files: Files<'_>, name: &str, extension: &str) -> Result<Option<PathBuf>, String> {
    platform::save(title, files, name, extension)
}

/// Opens the folder of a file or folder in Windows Explorer with it selected. This one does not wait.
pub fn reveal(path: &Path) -> Result<(), String> {
    platform::reveal(path)
}

#[cfg(windows)]
mod platform {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use std::path::PathBuf;

    use windows::core::{Interface, Result, HSTRING, PCWSTR};
    use windows::Win32::Foundation::{ERROR_CANCELLED, HWND};
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED,
    };
    use windows::Win32::System::Threading::GetCurrentProcessId;
    use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
    use windows::Win32::UI::Shell::{
        FileOpenDialog, FileSaveDialog, IFileDialog, IFileOpenDialog, IFileSaveDialog, FOS_FILEMUSTEXIST,
        FOS_FORCEFILESYSTEM, FOS_NOCHANGEDIR, FOS_OVERWRITEPROMPT, FOS_PICKFOLDERS, SIGDN_FILESYSPATH,
    };
    use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};

    use crate::Files;

    pub fn reveal(path: &std::path::Path) -> std::result::Result<(), String> {
        use std::os::windows::process::CommandExt;

        // Windows Explorer reads its own command line; a path holds no quotation marks.
        let mut selected = OsString::from("/select,\"");
        selected.push(path);
        selected.push("\"");
        let started = std::process::Command::new("explorer.exe").raw_arg(selected).spawn();
        started.map(drop).map_err(|error| format!("Windows Explorer could not be opened: {error}"))
    }

    /// COM of this thread, until it is dropped.
    struct Com;

    impl Com {
        fn start() -> Result<Self> {
            unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.ok().map(|()| Self)
        }
    }

    impl Drop for Com {
        fn drop(&mut self) {
            unsafe { CoUninitialize() };
        }
    }

    pub fn open(title: &str, files: Files<'_>) -> std::result::Result<Option<PathBuf>, String> {
        let ask = || {
            let _com = Com::start()?;
            let dialog: IFileOpenDialog = unsafe { CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER) }?;
            unsafe { dialog.SetOptions(dialog.GetOptions()? | FOS_FILEMUSTEXIST) }?;
            choose(&dialog.cast()?, title, Some(files))
        };
        ask().map_err(|error| error.message())
    }

    pub fn folder(title: &str) -> std::result::Result<Option<PathBuf>, String> {
        let ask = || {
            let _com = Com::start()?;
            let dialog: IFileOpenDialog = unsafe { CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER) }?;
            unsafe { dialog.SetOptions(dialog.GetOptions()? | FOS_PICKFOLDERS) }?;
            choose(&dialog.cast()?, title, None)
        };
        ask().map_err(|error| error.message())
    }

    pub fn save(title: &str, files: Files<'_>, name: &str, extension: &str) -> std::result::Result<Option<PathBuf>, String> {
        let ask = || {
            let _com = Com::start()?;
            let dialog: IFileSaveDialog = unsafe { CoCreateInstance(&FileSaveDialog, None, CLSCTX_INPROC_SERVER) }?;
            unsafe {
                dialog.SetOptions(dialog.GetOptions()? | FOS_OVERWRITEPROMPT)?;
                dialog.SetFileName(&HSTRING::from(name))?;
                dialog.SetDefaultExtension(&HSTRING::from(extension))?;
            }
            choose(&dialog.cast()?, title, Some(files))
        };
        ask().map_err(|error| error.message())
    }

    /// The window of this program that the person is in. The dialog stays above it, and it takes no input meanwhile.
    fn own_window() -> Option<HWND> {
        let mut process = 0;
        let window = unsafe { GetForegroundWindow() };
        unsafe { GetWindowThreadProcessId(window, Some(&mut process)) };
        (process == unsafe { GetCurrentProcessId() }).then_some(window)
    }

    fn choose(dialog: &IFileDialog, title: &str, files: Option<Files<'_>>) -> Result<Option<PathBuf>> {
        let files = files.map(|(words, pattern)| (HSTRING::from(words), HSTRING::from(pattern)));
        let kinds = files.as_ref().map(|(words, pattern)| COMDLG_FILTERSPEC {
            pszName: PCWSTR(words.as_ptr()),
            pszSpec: PCWSTR(pattern.as_ptr()),
        });
        // SAFETY: the strings live until the dialog is closed, and Windows gives the path to us to free.
        unsafe {
            dialog.SetOptions(dialog.GetOptions()? | FOS_FORCEFILESYSTEM | FOS_NOCHANGEDIR)?;
            dialog.SetTitle(&HSTRING::from(title))?;
            if let Some(kinds) = kinds {
                dialog.SetFileTypes(&[kinds])?;
            }
            match dialog.Show(own_window()) {
                Err(error) if error.code() == ERROR_CANCELLED.to_hresult() => return Ok(None),
                shown => shown?,
            }
            let path = dialog.GetResult()?.GetDisplayName(SIGDN_FILESYSPATH)?;
            let chosen = PathBuf::from(OsString::from_wide(path.as_wide()));
            CoTaskMemFree(Some(path.as_ptr().cast()));
            Ok(Some(chosen))
        }
    }
}

#[cfg(not(windows))]
mod platform {
    use std::path::PathBuf;

    use crate::Files;

    pub fn open(_title: &str, _files: Files<'_>) -> Result<Option<PathBuf>, String> {
        Err("A file can only be chosen on Windows.".to_owned())
    }

    pub fn reveal(_path: &std::path::Path) -> Result<(), String> {
        Err("This works only on Windows.".to_owned())
    }

    pub fn folder(_title: &str) -> Result<Option<PathBuf>, String> {
        Err("A folder can only be chosen on Windows.".to_owned())
    }

    pub fn save(_title: &str, _files: Files<'_>, _name: &str, _extension: &str) -> Result<Option<PathBuf>, String> {
        Err("A file can only be chosen on Windows.".to_owned())
    }
}
