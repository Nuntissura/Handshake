use std::{
    io::Write as _,
    path::{Path, PathBuf},
};

use palmistry::cli::PalmistryConfig;

use super::WatcherRingEvents;

pub(super) fn write_shutdown_receipt(
    config: &PalmistryConfig,
    events: &WatcherRingEvents,
) -> std::io::Result<()> {
    use handshake_diag_ring::{schema::DiagEventV2, DiagEventCode, DiagPhase, DiagSeverity};
    use std::{ffi::OsStr, io::ErrorKind};
    use windows_sys::Win32::{
        Foundation::FILETIME,
        System::Threading::{GetCurrentProcess, GetProcessTimes},
    };

    if std::env::var_os("HSK_MT214_P8B_SHUTDOWN_RECEIPT").as_deref() != Some(OsStr::new("1"))
        || config.signing_process_instance.is_none()
    {
        return Ok(());
    }
    let WatcherRingEvents::V2(events) = events else {
        return Err(ErrorKind::InvalidData.into());
    };
    let proof_path = |variable| -> std::io::Result<PathBuf> {
        let value = std::env::var_os(variable).ok_or(ErrorKind::NotFound)?;
        p8b_local_path(Path::new(&value))
    };
    let owner = proof_path("HANDSHAKE_ARTIFACTS_ROOT")?.join("WP-KERNEL-012/MT-214/eval-agent");
    let proof = proof_path("HSK_MT214_P8_PROOF_DIR")?;
    let case = proof.join("p8b");
    if proof == owner
        || !proof.starts_with(&owner)
        || p8b_local_path(Path::new(&config.ring_path))? != case.join("watcher.ring")
    {
        return Err(ErrorKind::PermissionDenied.into());
    }

    let mut shutdown = events
        .iter()
        .filter(|row| row.event.event_code == DiagEventCode::Shutdown.as_u16());
    let row = shutdown.next().ok_or(ErrorKind::InvalidData)?;
    let event = row.event;
    if shutdown.next().is_some()
        || event.phase_marker != DiagPhase::End as u8
        || event.severity != DiagSeverity::Info as u8
        || !event.is_survivable_ordinary()
        || DiagEventV2::ordinary(event) != Some(*row)
    {
        return Err(ErrorKind::InvalidData.into());
    }
    let session = uuid::Uuid::parse_str(&config.session_id).map_err(|_| ErrorKind::InvalidData)?;
    let parent_birth = config
        .signing_runtime_identity
        .as_ref()
        .ok_or(ErrorKind::InvalidData)?
        .parent_os_creation_time_100ns;
    let [mut birth, mut exit, mut kernel, mut user] = [FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    }; 4];
    if unsafe {
        GetProcessTimes(
            GetCurrentProcess(),
            &mut birth,
            &mut exit,
            &mut kernel,
            &mut user,
        )
    } == 0
    {
        return Err(std::io::Error::last_os_error());
    }
    let watcher_birth = (u64::from(birth.dwHighDateTime) << 32) | u64::from(birth.dwLowDateTime);
    let receipt = format!(
        "{} {} {} {} {}\n{} {} {} {} {} {} {} {} {} {}\n",
        session,
        config.parent_pid,
        std::process::id(),
        parent_birth,
        watcher_birth,
        event.event_code,
        event.phase_marker,
        event.severity,
        u32::from_le_bytes(event._reserved),
        event.thread_id,
        event.sequence_id,
        event.counter_a,
        event.counter_b,
        event.metric_micros,
        event.timestamp_nanos,
    );
    write_p8b_receipt_in_case(&case, receipt.as_bytes())
}

fn p8b_local_path(path: &Path) -> std::io::Result<PathBuf> {
    use std::{
        io::ErrorKind,
        path::{Component, Prefix},
    };

    let mut parts = path.components();
    let Some(Component::Prefix(prefix)) = parts.next() else {
        return Err(ErrorKind::PermissionDenied.into());
    };
    let (Prefix::Disk(letter) | Prefix::VerbatimDisk(letter)) = prefix.kind() else {
        return Err(ErrorKind::PermissionDenied.into());
    };
    if parts.next() != Some(Component::RootDir) {
        return Err(ErrorKind::PermissionDenied.into());
    }

    let mut local = PathBuf::from(format!("{}:\\", char::from(letter.to_ascii_uppercase())));
    for part in parts {
        let Component::Normal(name) = part else {
            return Err(ErrorKind::PermissionDenied.into());
        };
        let name = name.to_str().ok_or(ErrorKind::PermissionDenied)?;
        if name.contains([':', '/', '\\', '\0']) || name.ends_with([' ', '.']) {
            return Err(ErrorKind::PermissionDenied.into());
        }
        local.push(name);
    }
    Ok(local)
}

fn write_p8b_receipt_in_case(case: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::{
        ffi::OsStr,
        fs::File,
        io::{Error, ErrorKind},
        mem::size_of,
        os::windows::{
            ffi::OsStrExt,
            io::{AsRawHandle, FromRawHandle},
        },
        path::Component,
        ptr::{null, null_mut},
    };
    use windows_sys::{
        Wdk::{
            Foundation::OBJECT_ATTRIBUTES,
            Storage::FileSystem::{
                NtCreateFile, FILE_CREATE, FILE_NON_DIRECTORY_FILE, FILE_OPEN,
                FILE_OPEN_REPARSE_POINT, FILE_SYNCHRONOUS_IO_NONALERT,
            },
        },
        Win32::{
            Foundation::{
                RtlNtStatusToDosError, GENERIC_WRITE, INVALID_HANDLE_VALUE, OBJ_CASE_INSENSITIVE,
                OBJ_DONT_REPARSE, STATUS_SUCCESS, UNICODE_STRING,
            },
            Storage::FileSystem::{
                CreateFileW, FileAttributeTagInfo, FileIdInfo, GetFileInformationByHandleEx,
                GetFileType, DELETE, FILE_ATTRIBUTE_DEVICE, FILE_ATTRIBUTE_DIRECTORY,
                FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_TAG_INFO,
                FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_ID_INFO,
                FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE,
                FILE_TYPE_DISK, OPEN_EXISTING, SYNCHRONIZE,
            },
            System::{WindowsProgramming::FILE_CREATED, IO::IO_STATUS_BLOCK},
        },
    };

    let ordinary_identity = |file: &File, directory: bool| -> std::io::Result<(u64, [u8; 16])> {
        let handle = file.as_raw_handle();
        let mut tag = FILE_ATTRIBUTE_TAG_INFO::default();
        if unsafe {
            GetFileInformationByHandleEx(
                handle,
                FileAttributeTagInfo,
                (&mut tag as *mut FILE_ATTRIBUTE_TAG_INFO).cast(),
                size_of::<FILE_ATTRIBUTE_TAG_INFO>() as u32,
            )
        } == 0
        {
            return Err(Error::last_os_error());
        }
        if unsafe { GetFileType(handle) } != FILE_TYPE_DISK
            || tag.FileAttributes & (FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_DEVICE) != 0
            || (tag.FileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0) != directory
        {
            return Err(ErrorKind::PermissionDenied.into());
        }
        let mut id = FILE_ID_INFO::default();
        if unsafe {
            GetFileInformationByHandleEx(
                handle,
                FileIdInfo,
                (&mut id as *mut FILE_ID_INFO).cast(),
                size_of::<FILE_ID_INFO>() as u32,
            )
        } == 0
        {
            return Err(Error::last_os_error());
        }
        Ok((id.VolumeSerialNumber, id.FileId.Identifier))
    };

    let directory_access = FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES | SYNCHRONIZE;
    let directory_sharing = FILE_SHARE_READ | FILE_SHARE_WRITE;
    let open_relative = |parent: &File, component: &OsStr, create: bool| -> std::io::Result<File> {
        let mut wide: Vec<u16> = component.encode_wide().collect();
        let length = wide
            .len()
            .checked_mul(2)
            .and_then(|size| u16::try_from(size).ok())
            .ok_or(ErrorKind::InvalidInput)?;
        let name = UNICODE_STRING {
            Length: length,
            MaximumLength: length,
            Buffer: wide.as_mut_ptr(),
        };
        let object = OBJECT_ATTRIBUTES {
            Length: size_of::<OBJECT_ATTRIBUTES>() as u32,
            RootDirectory: parent.as_raw_handle(),
            ObjectName: &name,
            Attributes: OBJ_CASE_INSENSITIVE | OBJ_DONT_REPARSE,
            SecurityDescriptor: null(),
            SecurityQualityOfService: null(),
        };
        let mut status = IO_STATUS_BLOCK::default();
        let mut handle = null_mut();
        let (access, sharing, disposition, options) = if create {
            (
                GENERIC_WRITE | FILE_READ_ATTRIBUTES | SYNCHRONIZE | DELETE,
                0,
                FILE_CREATE,
                FILE_NON_DIRECTORY_FILE,
            )
        } else {
            (directory_access, directory_sharing, FILE_OPEN, 0)
        };
        let result = unsafe {
            NtCreateFile(
                &mut handle,
                access,
                &object,
                &mut status,
                null(),
                FILE_ATTRIBUTE_NORMAL,
                sharing,
                disposition,
                options | FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT,
                null(),
                0,
            )
        };
        let file = if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            None
        } else {
            Some(unsafe { File::from_raw_handle(handle) })
        };
        if result != STATUS_SUCCESS {
            return Err(Error::from_raw_os_error(
                unsafe { RtlNtStatusToDosError(result) } as i32,
            ));
        }
        if create && status.Information != FILE_CREATED as usize {
            return Err(ErrorKind::InvalidData.into());
        }
        file.ok_or(ErrorKind::InvalidData.into())
    };

    // Start at the volume and retain each ordinary directory without delete sharing.
    // Each native open resolves only one component against the previous open handle.
    let mut parts = case.components();
    let (Some(Component::Prefix(drive)), Some(Component::RootDir)) = (parts.next(), parts.next())
    else {
        return Err(ErrorKind::PermissionDenied.into());
    };
    let volume: Vec<u16> = drive
        .as_os_str()
        .encode_wide()
        .chain([u16::from(b'\\'), 0])
        .collect();
    let handle = unsafe {
        CreateFileW(
            volume.as_ptr(),
            directory_access,
            directory_sharing,
            null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE || handle.is_null() {
        return Err(Error::last_os_error());
    }
    let mut directory = unsafe { File::from_raw_handle(handle) };
    let mut directory_id = ordinary_identity(&directory, true)?;
    let mut ancestors = Vec::new();
    for part in parts {
        let Component::Normal(name) = part else {
            return Err(ErrorKind::PermissionDenied.into());
        };
        let next = open_relative(&directory, name, false)?;
        let next_id = ordinary_identity(&next, true)?;
        if next_id.0 != directory_id.0 {
            return Err(ErrorKind::PermissionDenied.into());
        }
        ancestors.push(directory);
        directory = next;
        directory_id = next_id;
    }

    if ordinary_identity(&directory, true)? != directory_id {
        return Err(ErrorKind::PermissionDenied.into());
    }
    let mut file = open_relative(
        &directory,
        OsStr::new("palmistry-shutdown-event.pending"),
        true,
    )?;
    let file_id = ordinary_identity(&file, false)?;
    if file_id.0 != directory_id.0 || ordinary_identity(&directory, true)? != directory_id {
        return Err(ErrorKind::PermissionDenied.into());
    }

    file.write_all(bytes)?;
    file.sync_all()?;
    if ordinary_identity(&file, false)? != file_id
        || ordinary_identity(&directory, true)? != directory_id
    {
        return Err(ErrorKind::PermissionDenied.into());
    }
    // SAFETY: This is the staging handle opened with FILE_SYNCHRONOUS_IO_NONALERT
    // and SYNCHRONIZE, so publication completes before its buffers are dropped.
    unsafe { publish_receipt(&file) }
}

/// Requires the synchronous staging handle returned by the exclusive create.
unsafe fn publish_receipt(file: &std::fs::File) -> std::io::Result<()> {
    use std::{
        io::{Error, ErrorKind},
        mem::{align_of, size_of},
        os::windows::io::AsRawHandle,
        ptr::{addr_of_mut, copy_nonoverlapping, null_mut, write},
    };
    use windows_sys::{
        Wdk::Storage::FileSystem::{
            FileRenameInformation, NtSetInformationFile, FILE_RENAME_INFORMATION,
            FILE_RENAME_INFORMATION_0,
        },
        Win32::{
            Foundation::{RtlNtStatusToDosError, STATUS_SUCCESS},
            System::IO::IO_STATUS_BLOCK,
        },
    };

    const _: () = assert!(align_of::<FILE_RENAME_INFORMATION>() <= align_of::<u64>());

    let name: Vec<u16> = "palmistry-shutdown-event.txt".encode_utf16().collect();
    let name_bytes = name.len() * size_of::<u16>();
    let buffer_bytes = size_of::<FILE_RENAME_INFORMATION>() + name_bytes;
    let name_bytes = u32::try_from(name_bytes).map_err(|_| ErrorKind::InvalidInput)?;
    let info_bytes = u32::try_from(buffer_bytes).map_err(|_| ErrorKind::InvalidInput)?;
    let mut storage = vec![0u64; buffer_bytes.div_ceil(size_of::<u64>())];
    let info = storage.as_mut_ptr().cast::<FILE_RENAME_INFORMATION>();
    let mut status = IO_STATUS_BLOCK::default();
    // The aligned allocation holds the header and full UTF-16 tail. Native
    // rename with a null root and a bare leaf uses the source file's directory.
    let result = unsafe {
        write(
            info,
            FILE_RENAME_INFORMATION {
                Anonymous: FILE_RENAME_INFORMATION_0 { Flags: 0 },
                RootDirectory: null_mut(),
                FileNameLength: name_bytes,
                FileName: [0],
            },
        );
        copy_nonoverlapping(
            name.as_ptr(),
            addr_of_mut!((*info).FileName).cast::<u16>(),
            name.len(),
        );
        NtSetInformationFile(
            file.as_raw_handle(),
            &mut status,
            info.cast(),
            info_bytes,
            FileRenameInformation,
        )
    };
    if result != STATUS_SUCCESS {
        return Err(Error::from_raw_os_error(
            unsafe { RtlNtStatusToDosError(result) } as i32,
        ));
    }
    Ok(())
}
