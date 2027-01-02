//! New, rename and delete in the opened folder. Nothing here replaces or removes another file.

use std::path::{Path, PathBuf};

use crate::text::plain;

/// Names that Windows would turn into another file, or that are no single file name.
fn check_name(name: &str) -> Result<(), String> {
    if name.is_empty() || name == "." || name == ".." {
        return Err("Type a name.".to_owned());
    }
    if name.chars().any(|c| c.is_control() || r#"\/<>:"|?*"#.contains(c)) {
        return Err(r#"A name cannot contain \ / < > : " | ? or *."#.to_owned());
    }
    if name.ends_with('.') || name.ends_with(' ') {
        return Err("A name cannot end with a dot or a space.".to_owned());
    }
    let stem = name.split('.').next().unwrap_or_default().trim_end().to_ascii_uppercase();
    let numbered = stem.len() == 4
        && (stem.starts_with("COM") || stem.starts_with("LPT"))
        && stem.ends_with(|c: char| c.is_ascii_digit() && c != '0');
    if numbered || ["CON", "PRN", "AUX", "NUL"].contains(&stem.as_str()) {
        return Err(format!("Windows keeps the name {stem} for a device."));
    }
    Ok(())
}

/// A new empty file; an existing one is never touched.
pub fn new_file(dir: &Path, name: &str) -> Result<PathBuf, String> {
    check_name(name)?;
    let path = dir.join(name);
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .map_err(|error| format!("Cannot create {name}: {error}"))?;
    Ok(path)
}

pub fn new_folder(dir: &Path, name: &str) -> Result<PathBuf, String> {
    check_name(name)?;
    let path = dir.join(name);
    std::fs::create_dir(&path).map_err(|error| format!("Cannot create {name}: {error}"))?;
    Ok(path)
}

#[cfg(windows)]
fn wide(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    path.as_os_str().encode_wide().chain([0]).collect()
}

/// Move without replacing: what is already under the new name stays.
#[cfg(windows)]
fn move_without_replacing(from: &Path, to: &Path) -> std::io::Result<()> {
    use windows_sys::Win32::Storage::FileSystem::MoveFileExW;
    let (from, to) = (wide(from), wide(to));
    // SAFETY: both are NUL-terminated wide strings that live through the call.
    let moved = unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), 0) };
    if moved == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(windows))]
fn move_without_replacing(from: &Path, to: &Path) -> std::io::Result<()> {
    if to.exists() {
        return Err(std::io::ErrorKind::AlreadyExists.into());
    }
    std::fs::rename(from, to)
}

pub fn rename(path: &Path, new_name: &str) -> Result<PathBuf, String> {
    check_name(new_name)?;
    let target = path.parent().ok_or("This cannot be renamed.")?.join(new_name);
    move_checked(path, &target)?;
    Ok(target)
}

/// To another folder in `root`, which must be there, or to another name. A link that leads out of `root` is no way.
pub fn move_to(root: &Path, path: &Path, target: &Path) -> Result<(), String> {
    keep_inside(Some(root), path.parent())?;
    keep_inside(Some(root), target.parent())?;
    move_checked(path, target)
}

/// To `dir`, with its name. To another drive it is copied first, and then the original goes to the Recycle Bin.
pub fn move_into(path: &Path, dir: &Path) -> Result<PathBuf, String> {
    let name = path.file_name().ok_or("This cannot be moved.")?;
    if is_inside(path, dir) {
        return Err(format!("{} cannot be moved into itself.", name.to_string_lossy()));
    }
    let target = dir.join(name);
    match move_without_replacing(path, &target) {
        Ok(()) => Ok(target),
        Err(error) if error.kind() == std::io::ErrorKind::CrossesDevices => {
            if target.symlink_metadata().is_ok() {
                return Err(format!("{} is already there. It was not moved.", name.to_string_lossy()));
            }
            let (copy, left_out) = copy_into(path, dir)?;
            if !left_out.is_empty() {
                return Err(format!("{} was copied but not removed: links in it were left out.", name.to_string_lossy()));
            }
            delete_to_recycle_bin(path)?;
            Ok(copy)
        }
        Err(error) => Err(format!("Cannot move {}: {error}", name.to_string_lossy())),
    }
}

/// The name of the copy beside what is already there: `a.txt`, `a copy.txt`, `a copy 2.txt`.
fn copy_name(name: &str, is_dir: bool, try_number: usize) -> String {
    let (stem, ending) = match name.rfind('.') {
        Some(at) if at > 0 && !is_dir => name.split_at(at),
        _ => (name, ""),
    };
    match try_number {
        0 => name.to_owned(),
        1 => format!("{stem} copy{ending}"),
        number => format!("{stem} copy {number}{ending}"),
    }
}

/// A copy in `dir` that replaces nothing. Links are not followed; those that were left out are in the answer.
pub fn copy_into(path: &Path, dir: &Path) -> Result<(PathBuf, Vec<PathBuf>), String> {
    let name = path.file_name().and_then(|name| name.to_str()).ok_or("This cannot be copied.")?;
    copy_as(path, dir, name)
}

/// The same with this name, or one made from it when that is taken.
pub fn copy_as(path: &Path, dir: &Path, name: &str) -> Result<(PathBuf, Vec<PathBuf>), String> {
    let fault = |error: std::io::Error| format!("Cannot copy {name}: {error}");
    let kind = path.symlink_metadata().map_err(fault)?;
    if kind.is_symlink() {
        return Err(format!("{name} is a link. Links are not copied."));
    }
    if kind.is_dir() && is_inside(path, dir) {
        return Err(format!("{name} cannot be copied into itself."));
    }
    for try_number in 0.. {
        let target = dir.join(copy_name(name, kind.is_dir(), try_number));
        let made = if kind.is_dir() { std::fs::create_dir(&target) } else { copy_file(path, &target) };
        match made {
            Ok(()) => {
                let mut left_out = Vec::new();
                if kind.is_dir() {
                    copy_inside(path, &target, &mut left_out)
                        .map_err(|error| format!("Only a part of {name} was copied to {}: {error}", plain(&target)))?;
                }
                return Ok((target, left_out));
            }
            Err(_) if target.symlink_metadata().is_ok() => {}
            Err(error) => return Err(fault(error)),
        }
    }
    unreachable!("one of the names is free")
}

fn copy_inside(from: &Path, to: &Path, left_out: &mut Vec<PathBuf>) -> std::io::Result<()> {
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let (kind, target) = (entry.file_type()?, to.join(entry.file_name()));
        if kind.is_symlink() {
            left_out.push(entry.path());
        } else if kind.is_dir() {
            std::fs::create_dir(&target)?;
            copy_inside(&entry.path(), &target, left_out)?;
        } else {
            copy_file(&entry.path(), &target)?;
        }
    }
    Ok(())
}

/// Never over another file.
#[cfg(windows)]
fn copy_file(from: &Path, to: &Path) -> std::io::Result<()> {
    use windows_sys::Win32::Storage::FileSystem::CopyFileW;
    let (from, to) = (wide(from), wide(to));
    // SAFETY: both are NUL-terminated wide strings that live through the call.
    if unsafe { CopyFileW(from.as_ptr(), to.as_ptr(), 1) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(windows))]
fn copy_file(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut target = std::fs::OpenOptions::new().write(true).create_new(true).open(to)?;
    std::io::copy(&mut std::fs::File::open(from)?, &mut target).map(drop)
}

/// Windows moves within one drive, as a whole or not at all. To a drive that is mounted in the folder it says no.
fn move_checked(path: &Path, target: &Path) -> Result<(), String> {
    let name = target.file_name().and_then(|name| name.to_str()).ok_or("The new name is not usable.")?;
    check_name(name)?;
    move_without_replacing(path, target).map_err(|error| format!("Cannot rename to {name}: {error}"))
}

/// Into the Windows Recycle Bin, or not at all: what Windows could only delete for good stays where it is.
pub fn delete_to_recycle_bin(path: &Path) -> Result<(), String> {
    recycle(path).map(drop)
}

/// The same, and says where it is in the Recycle Bin, for [`restore`]. `None`: Windows did not tell.
#[cfg(windows)]
pub fn recycle(path: &Path) -> Result<Option<PathBuf>, String> {
    let shown = PathBuf::from(plain(path));
    let name = shown.file_name().and_then(|name| name.to_str()).unwrap_or_default().to_owned();
    // A name Windows rewrites would delete a different file.
    if !shown.is_absolute() || check_name(&name).is_err() {
        return Err(format!("{name} cannot be moved to the Recycle Bin from here. It was not deleted."));
    }
    // Refused before the call: on network and removable drives Windows deletes for good.
    if !shown.parent().is_some_and(on_fixed_drive) {
        return Err(format!(
            "{name} is on a network or removable drive, which has no Recycle Bin. It was not deleted."
        ));
    }
    // A thread of its own: the shell needs a COM apartment.
    let outcome = std::thread::spawn(move || bin::into_the_bin(&shown))
        .join()
        .unwrap_or_else(|_| Err("the Windows shell call ended early".to_owned()));
    let still_there = path.symlink_metadata().is_ok();
    match outcome {
        Ok(bin::Outcome::Refused) => Err(format!(
            "{name} cannot go to the Recycle Bin (it is too large, or this drive has none). It was not deleted."
        )),
        Ok(bin::Outcome::ForGood) => {
            Err(format!("Windows deleted {name} for good: it did not go to the Recycle Bin."))
        }
        Ok(bin::Outcome::Moved(place)) if !still_there => Ok(place),
        Ok(bin::Outcome::Moved(_)) => Err(format!("{name} was not moved to the Recycle Bin.")),
        Err(why) => Err(format!("{name} was not moved to the Recycle Bin: {why}")),
    }
}

/// Out of the Recycle Bin to the place where it was. What stands there by now stays, and so does the one in the bin.
pub fn restore(in_the_bin: &Path, path: &Path) -> Result<(), String> {
    let name = path.file_name().and_then(|name| name.to_str()).unwrap_or_default();
    if in_the_bin.symlink_metadata().is_err() {
        return Err(format!("{name} is not in the Recycle Bin any more."));
    }
    move_without_replacing(in_the_bin, path).map_err(|error| format!("Cannot put {name} back: {error}"))?;
    // Windows keeps the old place of `$Rxyz` in `$Ixyz` beside it. Without this the bin still shows an empty entry.
    let record = in_the_bin.file_name().and_then(|name| name.to_str()).and_then(|name| name.strip_prefix("$R"));
    if let Some(rest) = record {
        let _ = std::fs::remove_file(in_the_bin.with_file_name(format!("$I{rest}")));
    }
    Ok(())
}

/// Whether `dir` is on a drive built into this computer. Unknown counts as not.
#[cfg(windows)]
fn on_fixed_drive(dir: &Path) -> bool {
    use windows_sys::Win32::Storage::FileSystem::{GetDriveTypeW, GetVolumePathNameW};
    // `DRIVE_FIXED` of the Windows headers.
    const DRIVE_FIXED: u32 = 3;
    let dir = wide(dir);
    let mut volume = [0_u16; 1024];
    // SAFETY: `dir` ends in NUL, and the length passed is that of `volume`.
    unsafe {
        GetVolumePathNameW(dir.as_ptr(), volume.as_mut_ptr(), volume.len() as u32) != 0
            && GetDriveTypeW(volume.as_ptr()) == DRIVE_FIXED
    }
}

/// `IFileOperation` asks before each delete and says whether the item goes to the bin. Without that
/// answer Windows deletes for good what the bin cannot take.
#[cfg(windows)]
mod bin {
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    use ::windows::Win32::Foundation::E_ABORT;
    use ::windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL, COINIT_APARTMENTTHREADED,
    };
    use ::windows::Win32::UI::Shell::{
        FileOperation, IFileOperation, IFileOperationProgressSink, IFileOperationProgressSink_Impl, IShellItem,
        SHCreateItemFromParsingName, FOFX_RECYCLEONDELETE, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_NOERRORUI,
        FOF_SILENT, SIGDN_FILESYSPATH, TSF_DELETE_RECYCLE_IF_POSSIBLE,
    };
    use windows_core::{implement, Ref, HRESULT, PCWSTR};

    pub(super) enum Outcome {
        /// And where it is now, when Windows tells.
        Moved(Option<PathBuf>),
        /// Windows had no place for it in the bin; the delete was stopped.
        Refused,
        ForGood,
    }

    #[derive(Default)]
    struct Seen {
        refused: AtomicBool,
        for_good: AtomicBool,
        place: Mutex<Option<PathBuf>>,
    }

    #[implement(IFileOperationProgressSink)]
    struct OnlyIntoTheBin {
        seen: Arc<Seen>,
    }

    impl IFileOperationProgressSink_Impl for OnlyIntoTheBin_Impl {
        fn PreDeleteItem(&self, flags: u32, _item: Ref<'_, IShellItem>) -> windows_core::Result<()> {
            if flags & TSF_DELETE_RECYCLE_IF_POSSIBLE.0 as u32 == 0 {
                self.seen.refused.store(true, Ordering::SeqCst);
                return Err(E_ABORT.into());
            }
            Ok(())
        }

        fn PostDeleteItem(
            &self,
            _flags: u32,
            _item: Ref<'_, IShellItem>,
            deleted: HRESULT,
            in_the_bin: Ref<'_, IShellItem>,
        ) -> windows_core::Result<()> {
            match in_the_bin.as_ref() {
                _ if deleted.is_err() => {}
                // Called once for what was asked, and not for what is in a folder.
                Some(item) => *self.seen.place.lock().unwrap_or_else(|held| held.into_inner()) = place_of(item),
                None => self.seen.for_good.store(true, Ordering::SeqCst),
            }
            Ok(())
        }

        fn StartOperations(&self) -> windows_core::Result<()> {
            Ok(())
        }
        fn FinishOperations(&self, _: HRESULT) -> windows_core::Result<()> {
            Ok(())
        }
        fn PreRenameItem(&self, _: u32, _: Ref<'_, IShellItem>, _: &PCWSTR) -> windows_core::Result<()> {
            Ok(())
        }
        fn PostRenameItem(
            &self,
            _: u32,
            _: Ref<'_, IShellItem>,
            _: &PCWSTR,
            _: HRESULT,
            _: Ref<'_, IShellItem>,
        ) -> windows_core::Result<()> {
            Ok(())
        }
        fn PreMoveItem(
            &self,
            _: u32,
            _: Ref<'_, IShellItem>,
            _: Ref<'_, IShellItem>,
            _: &PCWSTR,
        ) -> windows_core::Result<()> {
            Ok(())
        }
        fn PostMoveItem(
            &self,
            _: u32,
            _: Ref<'_, IShellItem>,
            _: Ref<'_, IShellItem>,
            _: &PCWSTR,
            _: HRESULT,
            _: Ref<'_, IShellItem>,
        ) -> windows_core::Result<()> {
            Ok(())
        }
        fn PreCopyItem(
            &self,
            _: u32,
            _: Ref<'_, IShellItem>,
            _: Ref<'_, IShellItem>,
            _: &PCWSTR,
        ) -> windows_core::Result<()> {
            Ok(())
        }
        fn PostCopyItem(
            &self,
            _: u32,
            _: Ref<'_, IShellItem>,
            _: Ref<'_, IShellItem>,
            _: &PCWSTR,
            _: HRESULT,
            _: Ref<'_, IShellItem>,
        ) -> windows_core::Result<()> {
            Ok(())
        }
        fn PreNewItem(&self, _: u32, _: Ref<'_, IShellItem>, _: &PCWSTR) -> windows_core::Result<()> {
            Ok(())
        }
        fn PostNewItem(
            &self,
            _: u32,
            _: Ref<'_, IShellItem>,
            _: &PCWSTR,
            _: &PCWSTR,
            _: u32,
            _: HRESULT,
            _: Ref<'_, IShellItem>,
        ) -> windows_core::Result<()> {
            Ok(())
        }
        fn UpdateProgress(&self, _: u32, _: u32) -> windows_core::Result<()> {
            Ok(())
        }
        fn ResetTimer(&self) -> windows_core::Result<()> {
            Ok(())
        }
        fn PauseTimer(&self) -> windows_core::Result<()> {
            Ok(())
        }
        fn ResumeTimer(&self) -> windows_core::Result<()> {
            Ok(())
        }
    }

    fn place_of(item: &IShellItem) -> Option<PathBuf> {
        // SAFETY: Windows gives a NUL-terminated string, which is copied before it is freed once.
        unsafe {
            let name = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
            let place = name.to_string().ok().map(PathBuf::from);
            CoTaskMemFree(Some(name.0.cast_const().cast()));
            place
        }
    }

    pub(super) fn into_the_bin(path: &Path) -> Result<Outcome, String> {
        // SAFETY: the thread is new, and the apartment is left after every COM object is released.
        unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.ok().map_err(|error| error.to_string())?;
        let outcome = delete(path);
        // SAFETY: pairs with the call above.
        unsafe { CoUninitialize() };
        outcome
    }

    fn delete(path: &Path) -> Result<Outcome, String> {
        let wide = super::wide(path);
        let seen = Arc::new(Seen::default());
        let sink: IFileOperationProgressSink = OnlyIntoTheBin { seen: Arc::clone(&seen) }.into();
        // SAFETY: `wide` is NUL-terminated and lives through the calls.
        let done: windows_core::Result<()> = unsafe {
            (|| -> windows_core::Result<()> {
                let operation: IFileOperation = CoCreateInstance(&FileOperation, None, CLSCTX_ALL)?;
                operation.SetOperationFlags(
                    FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_NOERRORUI | FOF_SILENT | FOFX_RECYCLEONDELETE,
                )?;
                let item: IShellItem = SHCreateItemFromParsingName(PCWSTR(wide.as_ptr()), None)?;
                operation.DeleteItem(&item, &sink)?;
                operation.PerformOperations()
            })()
        };
        if seen.refused.load(Ordering::SeqCst) {
            return Ok(Outcome::Refused);
        }
        if seen.for_good.load(Ordering::SeqCst) {
            return Ok(Outcome::ForGood);
        }
        let place = seen.place.lock().unwrap_or_else(|held| held.into_inner()).take();
        done.map(|()| Outcome::Moved(place)).map_err(|error| error.to_string())
    }
}

#[cfg(not(windows))]
pub fn recycle(_path: &Path) -> Result<Option<PathBuf>, String> {
    Err("Deleting to the Recycle Bin is available on Windows.".to_owned())
}

/// Deletes a file, or a folder with everything in it, without the Recycle Bin. Of a link only the link goes, not what it
/// leads to. The person was asked before, and told that it cannot be undone.
pub fn delete_for_good(path: &Path) -> Result<(), String> {
    let name = path.file_name().and_then(|name| name.to_str()).unwrap_or_default();
    // A name Windows rewrites would delete a different file.
    if !path.is_absolute() || check_name(name).is_err() {
        return Err(format!("{name} cannot be deleted from here. It was not deleted."));
    }
    let kind = path.symlink_metadata().map_err(|error| format!("{name} was not deleted: {error}"))?.file_type();
    if kind.is_dir() {
        return std::fs::remove_dir_all(path)
            .map_err(|error| format!("{name} was not deleted as a whole, a part of it can be gone: {error}"));
    }
    // Windows has links that count as a folder and links that count as a file.
    let deleted = std::fs::remove_file(path).or_else(|error| {
        if kind.is_symlink() { std::fs::remove_dir(path) } else { Err(error) }
    });
    deleted.map_err(|error| format!("{name} was not deleted: {error}"))
}

/// Changes go only into the opened folder `root`: a link that leads out of it is no way in.
pub fn keep_inside(root: Option<&Path>, dir: Option<&Path>) -> Result<(), String> {
    match (root, dir) {
        (Some(root), Some(dir)) if is_inside(root, dir) => Ok(()),
        _ => Err("That is outside the opened folder. Nothing was changed.".to_owned()),
    }
}

/// `path` really is inside `root`; a link that leads out is not.
pub fn is_inside(root: &Path, path: &Path) -> bool {
    matches!(
        (root.canonicalize(), path.canonicalize()),
        (Ok(root), Ok(path)) if path.starts_with(&root)
    )
}
