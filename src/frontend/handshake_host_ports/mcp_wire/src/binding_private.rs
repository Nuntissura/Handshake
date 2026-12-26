#[cfg(windows)]
fn win32_full_verbatim_path(
    path: &std::path::Path,
    operand: &'static str,
) -> std::io::Result<Vec<u16>> {
    use std::os::windows::ffi::OsStrExt as _;

    #[link(name = "kernel32")]
    extern "system" {
        fn GetFullPathNameW(
            file_name: *const u16,
            buffer_length: u32,
            buffer: *mut u16,
            file_part: *mut *mut u16,
        ) -> u32;
    }

    let mut input = path.as_os_str().encode_wide().collect::<Vec<_>>();
    if input.contains(&0) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("{operand} MoveFileExW operand contains an interior NUL"),
        ));
    }
    input.push(0);

    // First pass asks Win32 for the required UTF-16 capacity. The second pass resolves an absolute,
    // dot-segment-normalized path even when the destination does not exist.
    let required = unsafe {
        GetFullPathNameW(
            input.as_ptr(),
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if required == 0 {
        return Err(std::io::Error::new(
            std::io::Error::last_os_error().kind(),
            format!(
                "resolve {operand} MoveFileExW operand {} with GetFullPathNameW: {}",
                path.display(),
                std::io::Error::last_os_error()
            ),
        ));
    }
    let mut output = vec![0_u16; required as usize];
    loop {
        let written = unsafe {
            GetFullPathNameW(
                input.as_ptr(),
                u32::try_from(output.len()).map_err(|_| {
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        format!("{operand} MoveFileExW operand is too long for Win32"),
                    )
                })?,
                output.as_mut_ptr(),
                std::ptr::null_mut(),
            )
        };
        if written == 0 {
            let error = std::io::Error::last_os_error();
            return Err(std::io::Error::new(
                error.kind(),
                format!(
                    "resolve {operand} MoveFileExW operand {} with GetFullPathNameW: {error}",
                    path.display()
                ),
            ));
        }
        if written as usize >= output.len() {
            output.resize(written as usize + 1, 0);
            continue;
        }
        output.truncate(written as usize);
        return win32_apply_verbatim_prefix(output, operand);
    }
}

#[cfg(windows)]
fn win32_apply_verbatim_prefix(
    mut absolute: Vec<u16>,
    operand: &'static str,
) -> std::io::Result<Vec<u16>> {
    const BACKSLASH: u16 = b'\\' as u16;
    const SLASH: u16 = b'/' as u16;
    const COLON: u16 = b':' as u16;
    const VERBATIM: &[u16] = &[BACKSLASH, BACKSLASH, b'?' as u16, BACKSLASH];
    const DEVICE: &[u16] = &[BACKSLASH, BACKSLASH, b'.' as u16, BACKSLASH];
    const UNC: &[u16] = &[BACKSLASH, BACKSLASH];
    const VERBATIM_UNC: &[u16] = &[
        BACKSLASH,
        BACKSLASH,
        b'?' as u16,
        BACKSLASH,
        b'U' as u16,
        b'N' as u16,
        b'C' as u16,
        BACKSLASH,
    ];

    for unit in &mut absolute {
        if *unit == SLASH {
            *unit = BACKSLASH;
        }
    }
    if absolute.starts_with(DEVICE) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("{operand} MoveFileExW operand resolved to an unsupported device path"),
        ));
    }
    let mut result = if absolute.starts_with(VERBATIM) {
        absolute
    } else if absolute.starts_with(UNC) {
        VERBATIM_UNC
            .iter()
            .copied()
            .chain(absolute[UNC.len()..].iter().copied())
            .collect()
    } else if absolute.len() >= 3
        && absolute[1] == COLON
        && absolute[2] == BACKSLASH
        && (absolute[0] as u8).is_ascii_alphabetic()
    {
        VERBATIM.iter().copied().chain(absolute).collect()
    } else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!(
                "{operand} MoveFileExW operand did not resolve to a drive, UNC, or verbatim path"
            ),
        ));
    };
    result.push(0);
    Ok(result)
}

/// Persistent coordination file used to serialize publication and owner-checked teardown across app
/// processes. The file itself carries no token; the OS lock on its open handle is the authority.
const BINDING_LOCK_FILE_NAME: &str = "swarm_mcp_binding.lock";

/// Acquire the process-shared lock that makes binding replacement and owner-checked deletion one
/// serializable operation. A persistent sibling file is required: locking the binding itself would
/// not protect across the atomic rename that publishes a new inode/file identity.
fn acquire_binding_lock(binding_path: &std::path::Path) -> Result<std::fs::File, BindingError> {
    let parent = binding_path.parent().ok_or_else(|| {
        BindingError(format!(
            "binding path {} has no parent directory",
            binding_path.display()
        ))
    })?;
    prepare_private_binding_directory(parent)?;
    let lock_path = parent.join(BINDING_LOCK_FILE_NAME);
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|error| {
            BindingError(format!(
                "open binding lock {}: {error}",
                lock_path.display()
            ))
        })?;
    // Publishing holds this lock through owner-only ACL application plus a durable atomic replace.
    // On a loaded Windows host that bounded filesystem/ACL work can exceed 500 ms; competing app
    // startup/shutdown must serialize instead of falsely reporting a coordination failure.
    const LOCK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
    const LOCK_RETRY: std::time::Duration = std::time::Duration::from_millis(10);
    let deadline = std::time::Instant::now() + LOCK_TIMEOUT;
    loop {
        match file.try_lock() {
            Ok(()) => break,
            Err(std::fs::TryLockError::WouldBlock) if std::time::Instant::now() < deadline => {
                std::thread::sleep(LOCK_RETRY);
            }
            Err(error) => {
                return Err(BindingError(format!(
                    "lock binding coordination file {} within {} ms: {error}",
                    lock_path.display(),
                    LOCK_TIMEOUT.as_millis()
                )))
            }
        }
    }
    Ok(file)
}

fn prepare_private_binding_directory(path: &std::path::Path) -> Result<(), BindingError> {
    if let Ok(metadata) = std::fs::symlink_metadata(path) {
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return Err(BindingError(format!(
                "binding directory {} must be a real directory, not a symlink or file",
                path.display()
            )));
        }
    } else {
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt as _;
            builder.mode(0o700);
        }
        builder
            .create(path)
            .map_err(|error| BindingError(format!("create {}: {error}", path.display())))?;
    }
    restrict_binding_directory_to_owner(path)?;
    Ok(())
}

#[cfg(unix)]
fn restrict_binding_directory_to_owner(path: &std::path::Path) -> Result<(), BindingError> {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
        .map_err(|error| BindingError(format!("restrict {} to 0o700: {error}", path.display())))?;
    let mode = std::fs::metadata(path)
        .map_err(|error| BindingError(format!("inspect {}: {error}", path.display())))?
        .permissions()
        .mode()
        & 0o777;
    if mode != 0o700 {
        return Err(BindingError(format!(
            "binding directory {} has mode {mode:o}, expected 700",
            path.display()
        )));
    }
    Ok(())
}

#[cfg(target_os = "windows")]
fn restrict_binding_directory_to_owner(path: &std::path::Path) -> Result<(), BindingError> {
    restrict_to_owner_windows(path)
}

#[cfg(not(any(unix, target_os = "windows")))]
fn restrict_binding_directory_to_owner(path: &std::path::Path) -> Result<(), BindingError> {
    Err(BindingError(format!(
        "owner-only binding directories are unsupported for {}",
        path.display()
    )))
}

struct UnpublishedBindingTemp {
    path: PathBuf,
    armed: bool,
}

impl UnpublishedBindingTemp {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }
}

impl Drop for UnpublishedBindingTemp {
    fn drop(&mut self) {
        if self.armed {
            match std::fs::remove_file(&self.path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => {}
            }
        }
    }
}

/// Windows owner-only hardening via a quiet `icacls` subprocess: reset inherited ACEs and grant only
/// the current user full control. A non-zero exit prevents publication.
#[cfg(target_os = "windows")]
fn restrict_to_owner_windows(path: &std::path::Path) -> Result<(), BindingError> {
    use std::os::windows::process::CommandExt as _;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    // %USERNAME% is the current user; `icacls <file> /inheritance:r /grant:r "%USERNAME%":F`
    // removes inherited ACEs and grants only that user Full control.
    let user = std::env::var_os("USERNAME").ok_or_else(|| {
        BindingError("USERNAME unset; cannot harden MCP binding token file".to_owned())
    })?;
    let user = user.to_string_lossy().to_string();
    let grant = format!("{user}:F");
    let status = std::process::Command::new("icacls")
        .arg(path)
        .arg("/inheritance:r")
        .arg("/grant:r")
        .arg(&grant)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .status()
        .map_err(|error| BindingError(format!("run icacls for {}: {error}", path.display())))?;
    if !status.success() {
        return Err(BindingError(format!(
            "icacls rejected owner-only ACL for {} with status {status}",
            path.display()
        )));
    }
    Ok(())
}
