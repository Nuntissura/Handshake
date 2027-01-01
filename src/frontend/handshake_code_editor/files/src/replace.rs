//! Replaces a file in one step. When Windows stops halfway, the old file and the new text both stay on disk.

use std::io::Write;
use std::path::Path;

use crate::text::{disk_hash, Hash, CHANGED_ON_DISK};

static CODE_SAVE_TEMP_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
#[cfg(windows)]
static CODE_SAVE_REPLACEFILE_AVAILABLE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(true);

#[cfg(windows)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReplaceFileFailureClass {
    Unsupported,
    RetryableSharing,
    UnableToRemoveReplaced,
    UnableToMoveReplacement,
    UnableToMoveReplacementTwo,
    Fatal,
}

#[cfg(windows)]
fn classify_replace_file_failure(raw_error: Option<i32>) -> ReplaceFileFailureClass {
    match raw_error {
        // ERROR_INVALID_FUNCTION / ERROR_NOT_SUPPORTED / ERROR_CALL_NOT_IMPLEMENTED.
        Some(1 | 50 | 120) => ReplaceFileFailureClass::Unsupported,
        // Access/sharing/lock denials can clear while antivirus/indexers release their handle.
        Some(5 | 32 | 33) => ReplaceFileFailureClass::RetryableSharing,
        // ReplaceFileW explicitly documents these as potentially partially applied states.
        Some(1175) => ReplaceFileFailureClass::UnableToRemoveReplaced,
        Some(1176) => ReplaceFileFailureClass::UnableToMoveReplacement,
        Some(1177) => ReplaceFileFailureClass::UnableToMoveReplacementTwo,
        _ => ReplaceFileFailureClass::Fatal,
    }
}

/// The two Windows calls that a save rests on. Apart from [`atomic_save`] because Windows can stop halfway.
#[cfg(windows)]
pub trait FileReplacer {
    /// `replacement` takes the place of `replaced`, which becomes `backup`.
    fn replace(
        &mut self,
        replaced: &Path,
        replacement: &Path,
        backup: &Path,
    ) -> std::io::Result<()>;

    /// Move `source` over `target`.
    fn move_replace(&mut self, source: &Path, target: &Path) -> std::io::Result<()>;
}

#[cfg(windows)]
struct WindowsReplacer;

#[cfg(windows)]
impl FileReplacer for WindowsReplacer {
    fn replace(
        &mut self,
        replaced: &Path,
        replacement: &Path,
        backup: &Path,
    ) -> std::io::Result<()> {
        use std::os::windows::ffi::OsStrExt;
        #[link(name = "Kernel32")]
        unsafe extern "system" {
            fn ReplaceFileW(
                replaced: *const u16,
                replacement: *const u16,
                backup: *const u16,
                flags: u32,
                exclude: *const std::ffi::c_void,
                reserved: *const std::ffi::c_void,
            ) -> i32;
        }
        let replaced: Vec<u16> = replaced.as_os_str().encode_wide().chain(Some(0)).collect();
        let replacement: Vec<u16> = replacement
            .as_os_str()
            .encode_wide()
            .chain(Some(0))
            .collect();
        let backup: Vec<u16> = backup.as_os_str().encode_wide().chain(Some(0)).collect();
        let succeeded = unsafe {
            ReplaceFileW(
                replaced.as_ptr(),
                replacement.as_ptr(),
                backup.as_ptr(),
                0,
                std::ptr::null(),
                std::ptr::null(),
            )
        };
        if succeeded != 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    }

    fn move_replace(
        &mut self,
        source: &Path,
        target: &Path,
    ) -> std::io::Result<()> {
        use std::os::windows::ffi::OsStrExt;
        #[link(name = "Kernel32")]
        unsafe extern "system" {
            fn MoveFileExW(existing: *const u16, replacement: *const u16, flags: u32) -> i32;
        }
        const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
        const MOVEFILE_WRITE_THROUGH: u32 = 0x8;
        let source: Vec<u16> = source.as_os_str().encode_wide().chain(Some(0)).collect();
        let target: Vec<u16> = target.as_os_str().encode_wide().chain(Some(0)).collect();
        let succeeded = unsafe {
            MoveFileExW(
                source.as_ptr(),
                target.as_ptr(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        };
        if succeeded != 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    }
}

#[cfg(windows)]
fn sync_code_save_snapshot(path: &Path) -> std::io::Result<()> {
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)?
        .sync_all()
}

#[cfg(windows)]
fn code_save_bytes_match(path: &Path, expected: &[u8]) -> bool {
    std::fs::read(path).is_ok_and(|bytes| bytes == expected)
}

#[cfg(windows)]
fn preserve_code_save_snapshots_error(
    error: &std::io::Error,
    temp_path: &Path,
    backup_path: Option<&Path>,
    detail: &str,
) -> std::io::Error {
    let message = if let Some(backup_path) = backup_path {
        format!(
            "HSK_PRESERVE_TEMP_AND_BACKUP: {detail} ({error}); new snapshot='{}'; old snapshot='{}'",
            temp_path.display(),
            backup_path.display()
        )
    } else {
        format!(
            "HSK_PRESERVE_TEMP: {detail} ({error}); new snapshot='{}'",
            temp_path.display()
        )
    };
    std::io::Error::new(error.kind(), message)
}

#[cfg(windows)]
fn sync_recovered_code_save_pair(
    path: &Path,
    temp_path: &Path,
    backup_path: &Path,
    detail: &str,
) -> std::io::Result<()> {
    sync_code_save_snapshot(path)
        .and_then(|()| sync_code_save_snapshot(temp_path))
        .map_err(|sync_error| {
            preserve_code_save_snapshots_error(
                &sync_error,
                temp_path,
                backup_path.exists().then_some(backup_path),
                detail,
            )
        })
}

#[cfg(windows)]
// The recovery helper keeps the complete ReplaceFile failure context and all three snapshots explicit.
#[allow(clippy::too_many_arguments)]
fn reconcile_partial_code_save<A: FileReplacer>(
    api: &mut A,
    temp_path: &Path,
    path: &Path,
    backup_path: &Path,
    expected: &[u8],
    original: &[u8],
    replace_error: &std::io::Error,
    failure_class: ReplaceFileFailureClass,
) -> std::io::Result<()> {
    use handshake_app_state_document_lifecycle::code_save::{recover, Observation, Recovery};

    let restored = |error: &std::io::Error, detail: &str| -> std::io::Result<()> {
        sync_recovered_code_save_pair(
            path, temp_path, backup_path,
            "syncing the restored original and new recovery snapshot failed",
        )?;
        Err(preserve_code_save_snapshots_error(error, temp_path, None, detail))
    };

    let mut observation = Observation::Expected(code_save_bytes_match(path, expected));
    loop {
        observation = match recover(observation) {
            Recovery::Accept => {
                sync_code_save_snapshot(path)?;
                let _ = std::fs::remove_file(temp_path);
                let _ = std::fs::remove_file(backup_path);
                return Ok(());
            }
            Recovery::CheckOriginal => Observation::Original(code_save_bytes_match(path, original)),
            Recovery::CheckBackup => Observation::BackupOriginal(code_save_bytes_match(backup_path, original)),
            Recovery::CheckAbsent => Observation::TargetAbsent(!path.exists()),
            Recovery::OriginalUsable => {
                sync_recovered_code_save_pair(
                    path, temp_path, backup_path,
                    "syncing the usable original and new recovery snapshot failed",
                )?;
                if code_save_bytes_match(backup_path, original) {
                    let _ = std::fs::remove_file(backup_path);
                }
                return Err(preserve_code_save_snapshots_error(
                    replace_error, temp_path, None,
                    &format!("ReplaceFileW {failure_class:?}; original target remains usable"),
                ));
            }
            Recovery::Restore => {
                let result = api.move_replace(backup_path, path);
                Observation::Restored { result, original: code_save_bytes_match(path, original) }
            }
            Recovery::OriginalRestored => return restored(
                replace_error, &format!("ReplaceFileW {failure_class:?}; original target restored"),
            ),
            Recovery::SyncTempAndRecheck => {
                let error = std::io::Error::other(
                    "restore move completed without restoring the original bytes",
                );
                let _ = sync_code_save_snapshot(temp_path);
                Observation::AfterTempSync { error, original: code_save_bytes_match(path, original) }
            }
            Recovery::OriginalVerifiedAfterSync(error) => return restored(
                &error, "restore completed with the original usable at the target",
            ),
            Recovery::Ambiguous(error) => {
                let retained = code_save_bytes_match(backup_path, original).then_some(backup_path);
                return Err(preserve_code_save_snapshots_error(
                    &error, temp_path, retained, "ambiguous ReplaceFileW recovery state",
                ));
            }
            Recovery::RestoredDespiteError(error) => return restored(
                &error,
                &format!("ReplaceFileW {failure_class:?}; restore reported failure after restoring the original target"),
            ),
            Recovery::RestoreFailed(error) => {
                let _ = sync_code_save_snapshot(temp_path);
                let retained = code_save_bytes_match(backup_path, original).then(|| {
                    let _ = sync_code_save_snapshot(backup_path);
                    backup_path
                });
                return Err(preserve_code_save_snapshots_error(
                    &error, temp_path, retained,
                    &format!("ReplaceFileW {failure_class:?}; restoring the original target failed"),
                ));
            }
            Recovery::Unresolved => {
                let _ = sync_code_save_snapshot(temp_path);
                return Err(preserve_code_save_snapshots_error(
                    replace_error, temp_path, backup_path.exists().then_some(backup_path),
                    &format!("ReplaceFileW {failure_class:?}; unresolved partial-effect state"),
                ));
            }
        };
    }
}

#[cfg(windows)]
fn replace_temp<A: FileReplacer>(
    api: &mut A,
    temp_path: &Path,
    path: &Path,
    backup_path: &Path,
    expected: &[u8],
    original: Option<&[u8]>,
    still: Option<Option<Hash>>,
) -> std::io::Result<()> {
    if let Some(original) = original {
        if CODE_SAVE_REPLACEFILE_AVAILABLE.load(std::sync::atomic::Ordering::Relaxed) {
            match api.replace(path, temp_path, backup_path) {
                Ok(()) => {
                    sync_code_save_snapshot(path)?;
                    let _ = std::fs::remove_file(temp_path);
                    let _ = std::fs::remove_file(backup_path);
                    return Ok(());
                }
                Err(replace_error) => {
                    if code_save_bytes_match(path, expected) {
                        sync_code_save_snapshot(path)?;
                        let _ = std::fs::remove_file(temp_path);
                        let _ = std::fs::remove_file(backup_path);
                        return Ok(());
                    }
                    match classify_replace_file_failure(replace_error.raw_os_error()) {
                        ReplaceFileFailureClass::Unsupported => {
                            CODE_SAVE_REPLACEFILE_AVAILABLE
                                .store(false, std::sync::atomic::Ordering::Relaxed);
                        }
                        ReplaceFileFailureClass::RetryableSharing => {}
                        partial @ (ReplaceFileFailureClass::UnableToRemoveReplaced
                        | ReplaceFileFailureClass::UnableToMoveReplacement
                        | ReplaceFileFailureClass::UnableToMoveReplacementTwo) => {
                            return reconcile_partial_code_save(
                                api,
                                temp_path,
                                path,
                                backup_path,
                                expected,
                                original,
                                &replace_error,
                                partial,
                            );
                        }
                        ReplaceFileFailureClass::Fatal => return Err(replace_error),
                    }
                }
            }
        }
    }

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let mut attempt = 0_u64;
    loop {
        // Another program may have written while it held the file: the content that was checked is the only
        // one ever replaced, so it is checked again before every try.
        let unchanged = match still {
            None => Ok(true),
            Some(still) => disk_hash(path).map(|now| now == still),
        };
        use handshake_app_state_document_lifecycle::code_save::{update, Attempt, Effect};
        let mut input = Attempt::Compared(unchanged);
        loop {
            match update(std::time::Instant::now, deadline, &mut attempt, input) {
                Effect::Changed => return Err(std::io::Error::other(CHANGED_ON_DISK)),
                Effect::Unreadable(why) => return Err(std::io::Error::other(why)),
                Effect::Failed(error) => return Err(error),
                Effect::RecheckAfter(delay) => {
                    std::thread::sleep(delay);
                    break;
                }
                Effect::Move => match api.move_replace(temp_path, path) {
                    Ok(()) => {
                        sync_code_save_snapshot(path)?;
                        let _ = std::fs::remove_file(backup_path);
                        return Ok(());
                    }
                    Err(error) => {
                        if code_save_bytes_match(path, expected) {
                            let _ = std::fs::remove_file(temp_path);
                            sync_code_save_snapshot(path)?;
                            let _ = std::fs::remove_file(backup_path);
                            return Ok(());
                        }
                        let sharing_denied = matches!(error.raw_os_error(), Some(5 | 32 | 33));
                        input = Attempt::MoveFailed { error, sharing_denied };
                    }
                },
            }
        }
    }
}

/// Write `bytes` to `path` in one step. `still` is the content the file must still have when it is replaced
/// (`Some(None)`: there is no file). The error starts with [`CHANGED_ON_DISK`] when it has another.
pub fn atomic_save(path: &Path, bytes: &[u8], still: Option<Option<Hash>>) -> Result<(), String> {
    #[cfg(windows)]
    return atomic_save_with(&mut WindowsReplacer, path, bytes, still);
    #[cfg(not(windows))]
    save(path, bytes, still, |temp_path, _, _| {
        std::fs::rename(temp_path, path)?;
        std::fs::File::open(path.parent().unwrap_or_else(|| Path::new(".")))?.sync_all()
    })
}

/// [`atomic_save`] over the given calls.
#[cfg(windows)]
pub fn atomic_save_with(
    replacer: &mut impl FileReplacer,
    path: &Path,
    bytes: &[u8],
    still: Option<Option<Hash>>,
) -> Result<(), String> {
    save(path, bytes, still, |temp_path, backup_path, original| {
        replace_temp(replacer, temp_path, path, backup_path, bytes, original, still)
    })
}

/// `replace` gets the written temporary file, the name for the backup and the original content.
fn save(
    path: &Path,
    bytes: &[u8],
    still: Option<Option<Hash>>,
    replace: impl FnOnce(&Path, &Path, Option<&[u8]>) -> std::io::Result<()>,
) -> Result<(), String> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .ok_or_else(|| format!("'{}' has no writable parent directory", path.display()))?;
    if !parent.is_dir() {
        return Err(format!(
            "parent directory '{}' does not exist",
            parent.display()
        ));
    }
    let file_name = path
        .file_name()
        .ok_or_else(|| format!("'{}' is not a file path", path.display()))?;
    let nonce = CODE_SAVE_TEMP_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut temp_name = std::ffi::OsString::from(".");
    temp_name.push(file_name);
    temp_name.push(format!(".hsk-save-{}-{nonce}.tmp", std::process::id()));
    let temp_path = parent.join(temp_name);
    let mut backup_name = std::ffi::OsString::from(".");
    backup_name.push(file_name);
    backup_name.push(format!(".hsk-save-{}-{nonce}.bak", std::process::id()));
    let backup_path = parent.join(backup_name);
    let original_bytes = if path.is_file() {
        Some(std::fs::read(path).map_err(|error| {
            format!(
                "reading original snapshot '{}' before atomic save failed: {error}",
                path.display()
            )
        })?)
    } else {
        None
    };
    let original_permissions = std::fs::metadata(path)
        .ok()
        .map(|metadata| metadata.permissions());

    let write_result = (|| -> std::io::Result<()> {
        // Clone an existing file first so Windows preserves its complete file metadata on the temp
        // replacement (CopyFileW semantics), then rewrite only the unnamed data stream. A new target
        // has no metadata to preserve and uses a fresh create-new temp.
        let mut temp = if path.is_file() {
            std::fs::copy(path, &temp_path).map_err(|error| {
                std::io::Error::new(error.kind(), format!("metadata clone failed: {error}"))
            })?;
            let mut writable = std::fs::metadata(&temp_path)?.permissions();
            if writable.readonly() {
                // This function is Windows-only; clearing READONLY restores the writable clone without
                // the Unix world-writable behavior guarded by this cross-platform Clippy lint.
                #[allow(clippy::permissions_set_readonly_false)]
                writable.set_readonly(false);
                std::fs::set_permissions(&temp_path, writable).map_err(|error| {
                    std::io::Error::new(
                        error.kind(),
                        format!("making metadata clone writable failed: {error}"),
                    )
                })?;
            }
            std::fs::OpenOptions::new()
                .write(true)
                .truncate(true)
                .open(&temp_path)
                .map_err(|error| {
                    std::io::Error::new(
                        error.kind(),
                        format!("opening metadata clone for rewrite failed: {error}"),
                    )
                })?
        } else {
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temp_path)?
        };
        temp.write_all(bytes).map_err(|error| {
            std::io::Error::new(
                error.kind(),
                format!("writing temp content failed: {error}"),
            )
        })?;
        temp.flush().map_err(|error| {
            std::io::Error::new(
                error.kind(),
                format!("flushing temp content failed: {error}"),
            )
        })?;
        temp.sync_all().map_err(|error| {
            std::io::Error::new(
                error.kind(),
                format!("syncing temp content failed: {error}"),
            )
        })?;
        if let Some(permissions) = original_permissions {
            std::fs::set_permissions(&temp_path, permissions).map_err(|error| {
                std::io::Error::new(
                    error.kind(),
                    format!("restoring temp permissions failed: {error}"),
                )
            })?;
            // Metadata changes happen after the content sync. Re-open and sync again so an atomic
            // replacement cannot become durable with bytes present but its permission state missing.
            temp.sync_all().map_err(|error| {
                std::io::Error::new(
                    error.kind(),
                    format!("syncing restored temp metadata failed: {error}"),
                )
            })?;
        }
        drop(temp);
        // Another program may have written since the file was checked: look once more, then replace.
        if let Some(still) = still {
            if disk_hash(path).map_err(std::io::Error::other)? != still {
                return Err(std::io::Error::other(CHANGED_ON_DISK));
            }
        }
        replace(&temp_path, &backup_path, original_bytes.as_deref()).map_err(|error| {
            // The caller knows this one by its words and asks the person.
            if error.to_string() == CHANGED_ON_DISK {
                return error;
            }
            std::io::Error::new(error.kind(), format!("atomic replacement failed: {error}"))
        })?;
        Ok(())
    })();
    if let Err(error) = write_result {
        let message = error.to_string();
        if message.contains("HSK_PRESERVE_TEMP_AND_BACKUP:")
            && temp_path.exists()
            && backup_path.exists()
        {
            return Err(format!(
                "{message}; recovery snapshots retained at '{}' and '{}'",
                temp_path.display(),
                backup_path.display()
            ));
        }
        if message.contains("HSK_PRESERVE_TEMP:") && temp_path.exists() {
            return Err(format!(
                "{message}; recovery snapshot retained at '{}'",
                temp_path.display()
            ));
        }
        let _ = std::fs::remove_file(&temp_path);
        let _ = std::fs::remove_file(&backup_path);
        return Err(message);
    }
    let _ = std::fs::remove_file(&backup_path);
    Ok(())
}
