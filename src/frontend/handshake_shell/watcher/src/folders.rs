//! Where the watcher puts its reports. The backend reads them in the same folder, and nowhere else.

use std::io::{self, Write};
use std::path::{Path, PathBuf};

const ROOT: &str = "HANDSHAKE_DIAGNOSTICS_DIR";
const REPORTS: &str = "HANDSHAKE_PALMISTRY_SURVIVOR_DIR";

pub(crate) struct Folders {
    pub(crate) root: PathBuf,
    pub(crate) reports: PathBuf,
    /// Holds a file for each report that the backend has stored.
    stored: PathBuf,
}

/// The folder for the reports, for this user alone. `None`: the watcher takes the one that the environment names.
///
/// # Errors
///
/// The folder cannot be made, or not be closed to others.
pub fn for_reports() -> io::Result<Option<PathBuf>> {
    if std::env::var_os(REPORTS).is_some() {
        return Ok(None);
    }
    Folders::make().map(|folders| Some(folders.reports))
}

impl Folders {
    pub(crate) fn make() -> io::Result<Self> {
        let root = std::env::var_os(ROOT).map(PathBuf::from).or_else(|| {
            std::env::var_os("LOCALAPPDATA").map(|local| PathBuf::from(local).join("Handshake").join("diagnostics"))
        });
        let root = root.ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no folder for the data of apps"))?;
        let folders = Self { reports: root.join("survivors"), stored: root.join("recovered"), root };
        for folder in [&folders.root, &folders.reports, &folders.stored] {
            std::fs::create_dir_all(folder)?;
            for_this_user(folder)?;
        }
        Ok(folders)
    }

    fn mark(&self, report: uuid::Uuid) -> PathBuf {
        self.stored.join(format!("{report}.ack"))
    }

    pub(crate) fn is_stored(&self, report: uuid::Uuid) -> bool {
        self.mark(report).is_file()
    }

    pub(crate) fn set_stored(&self, report: uuid::Uuid) -> io::Result<()> {
        let (mark, new) = (self.mark(report), self.stored.join(format!(".{report}-{}.tmp", uuid::Uuid::now_v7())));
        let mut file = std::fs::OpenOptions::new().create_new(true).write(true).open(&new)?;
        file.write_all(b"flight_recorder_imported\n")?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&new, &mark)?;
        for_this_user(&mark)
    }

    /// Puts a report aside that the backend will never take.
    pub(crate) fn reject(&self, name: &str) {
        let rejected = self.reports.join("rejected");
        let to = rejected.join(format!("{name}.rejected-{}", uuid::Uuid::now_v7()));
        let moved = std::fs::create_dir_all(&rejected).and_then(|()| std::fs::rename(self.reports.join(name), to));
        if let Err(error) = moved {
            tracing::warn!(%error, name, "a crash report could not be put aside");
        }
    }
}

/// Only its owner and Windows itself may open it.
#[cfg(windows)]
fn for_this_user(path: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
    };
    use windows_sys::Win32::Security::{
        SetFileSecurityW, DACL_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR,
    };

    let wide = |text: &std::ffi::OsStr| text.encode_wide().chain(Some(0)).collect::<Vec<u16>>();
    let (rights, name) = (wide("D:P(A;;FA;;;OW)(A;;FA;;;SY)".as_ref()), wide(path.as_os_str()));
    let mut descriptor: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    // SAFETY: both texts end with a zero, and the descriptor is freed once, after its last use.
    unsafe {
        let made = ConvertStringSecurityDescriptorToSecurityDescriptorW(
            rights.as_ptr(),
            SDDL_REVISION_1,
            &mut descriptor,
            std::ptr::null_mut(),
        );
        if made == 0 {
            return Err(io::Error::last_os_error());
        }
        let what = DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION;
        let set = SetFileSecurityW(name.as_ptr(), what, descriptor);
        let error = io::Error::last_os_error();
        LocalFree(descriptor.cast());
        if set == 0 { Err(error) } else { Ok(()) }
    }
}

#[cfg(not(windows))]
fn for_this_user(_: &Path) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}
