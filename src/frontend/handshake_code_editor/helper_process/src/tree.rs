//! A program together with every process it starts.

use std::io;

use tokio::process::{Child, Command};

use crate::StartError;

#[cfg(windows)]
pub(crate) use windows::Tree;

#[cfg(unix)]
pub(crate) use unix::Tree;

#[cfg(windows)]
mod windows {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::ptr;

    use windows_sys::Win32::Foundation::{APPMODEL_ERROR_NO_PACKAGE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::Packaging::Appx::GetPackageFullName;
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Thread32First, Thread32Next, TH32CS_SNAPTHREAD, THREADENTRY32,
    };
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation, SetInformationJobObject,
        TerminateJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION,
        JOB_OBJECT_LIMIT_JOB_MEMORY, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };
    use windows_sys::Win32::System::Threading::{
        OpenThread, ResumeThread, CREATE_NO_WINDOW, CREATE_SUSPENDED, THREAD_SUSPEND_RESUME,
    };

    use super::*;

    /// A job object. Windows ends everything in it when this handle closes, also when Handshake crashes.
    pub(crate) struct Tree(OwnedHandle);

    impl Tree {
        pub(crate) fn spawn(command: &mut Command, memory: Option<usize>) -> Result<(Child, Self), StartError> {
            let tree = Self::new(memory).map_err(StartError::Io)?;
            // It starts suspended, so that it cannot start another process before it is in the job.
            command.creation_flags(CREATE_NO_WINDOW | CREATE_SUSPENDED);
            let mut child = command.spawn().map_err(StartError::Io)?;
            let taken_in = match is_from_store(&child) {
                true => Err(StartError::FromStore(command.as_std().get_program().into())),
                false => tree.take_in(&child).map_err(StartError::Io),
            };
            if let Err(error) = taken_in {
                let _ = child.start_kill();
                return Err(error);
            }
            Ok((child, tree))
        }

        fn new(memory: Option<usize>) -> io::Result<Self> {
            // SAFETY: no name and no security attributes; the result is checked before it is owned.
            let job = unsafe { CreateJobObjectW(ptr::null(), ptr::null()) };
            if job.is_null() {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: `job` is a valid handle that nothing else owns.
            let job = unsafe { OwnedHandle::from_raw_handle(job) };
            let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            limits.BasicLimitInformation.LimitFlags =
                JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION;
            if let Some(memory) = memory {
                limits.BasicLimitInformation.LimitFlags |= JOB_OBJECT_LIMIT_JOB_MEMORY;
                limits.JobMemoryLimit = memory;
            }
            // SAFETY: the pointer and the size describe `limits`, which this class of information expects.
            let set = unsafe {
                SetInformationJobObject(
                    job.as_raw_handle(),
                    JobObjectExtendedLimitInformation,
                    ptr::from_ref(&limits).cast(),
                    size_of_val(&limits) as u32,
                )
            };
            check(set)?;
            Ok(Self(job))
        }

        fn take_in(&self, child: &Child) -> io::Result<()> {
            let (Some(process), Some(pid)) = (child.raw_handle(), child.id()) else {
                return Err(io::Error::other("the process has already ended"));
            };
            // SAFETY: both handles are valid while `self` and `child` live.
            check(unsafe { AssignProcessToJobObject(self.0.as_raw_handle(), process) })?;
            resume(pid)
        }

        pub(crate) fn end(&self) {
            // SAFETY: the handle is valid while `self` lives. A job without processes is no error.
            unsafe { TerminateJobObject(self.0.as_raw_handle(), 1) };
        }
    }

    /// Windows takes the children of a program of the Microsoft Store out of our job, so we could not end them.
    /// The process tells it, because such a program can also be reached through a link elsewhere.
    fn is_from_store(child: &Child) -> bool {
        let Some(process) = child.raw_handle() else {
            return false;
        };
        let mut length = 0;
        // SAFETY: the handle is valid while `child` lives; with a length of zero nothing is written.
        unsafe { GetPackageFullName(process, &mut length, ptr::null_mut()) != APPMODEL_ERROR_NO_PACKAGE }
    }

    /// Lets the suspended process run. The standard library does not give the handle of its first thread.
    fn resume(pid: u32) -> io::Result<()> {
        // SAFETY: the result is checked before it is owned.
        let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
        if snapshot == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `snapshot` is a valid handle that nothing else owns.
        let snapshot = unsafe { OwnedHandle::from_raw_handle(snapshot) };
        let mut entry = THREADENTRY32 { dwSize: size_of::<THREADENTRY32>() as u32, ..Default::default() };
        // SAFETY: `entry` has its size filled in, as both calls require.
        let mut more = unsafe { Thread32First(snapshot.as_raw_handle(), &mut entry) };
        while more != 0 {
            if entry.th32OwnerProcessID == pid {
                // SAFETY: the result is checked before it is owned.
                let thread = unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID) };
                if thread.is_null() {
                    return Err(io::Error::last_os_error());
                }
                // SAFETY: `thread` is a valid handle that nothing else owns.
                let thread = unsafe { OwnedHandle::from_raw_handle(thread) };
                // SAFETY: the handle was opened with the right to resume.
                if unsafe { ResumeThread(thread.as_raw_handle()) } == u32::MAX {
                    return Err(io::Error::last_os_error());
                }
                return Ok(());
            }
            // SAFETY: as above.
            more = unsafe { Thread32Next(snapshot.as_raw_handle(), &mut entry) };
        }
        Err(io::Error::other("the process has no thread"))
    }

    fn check(result: i32) -> io::Result<()> {
        if result == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

#[cfg(unix)]
mod unix {
    use super::*;

    /// A process group.
    pub(crate) struct Tree(i32);

    impl Tree {
        pub(crate) fn spawn(command: &mut Command, _memory: Option<usize>) -> Result<(Child, Self), StartError> {
            let child = command.process_group(0).spawn().map_err(StartError::Io)?;
            let ended = || StartError::Io(io::Error::other("the process has already ended"));
            let group = child.id().ok_or_else(ended)?;
            Ok((child, Self(group as i32)))
        }

        pub(crate) fn end(&self) {
            // SAFETY: sends a signal to the group of our own child; a group that is gone is no error.
            unsafe { libc::killpg(self.0, libc::SIGKILL) };
        }
    }

    impl Drop for Tree {
        fn drop(&mut self) {
            self.end();
        }
    }
}
