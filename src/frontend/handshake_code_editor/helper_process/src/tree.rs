//! A program together with every process it starts.

use std::io;
use std::path::PathBuf;

use tokio::process::{Child, Command};

use crate::StartError;

/// A process that runs. The id alone is not enough to know it again, because Windows uses ids again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunningProcess {
    pub id: u32,
    /// In units of 100 ns since 1601, as Windows counts.
    pub started: u64,
    /// The program file, where Windows tells it.
    pub path: Option<PathBuf>,
}

impl RunningProcess {
    /// Whether this same process still runs. Handshake may have started again in between.
    pub fn still_runs(&self) -> bool {
        #[cfg(windows)]
        return windows::still_runs(self);
        #[cfg(not(windows))]
        false
    }
}

#[cfg(windows)]
pub(crate) use windows::Tree;

#[cfg(unix)]
pub(crate) use unix::Tree;

#[cfg(windows)]
mod windows {
    use std::collections::HashMap;
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::ptr;

    use windows_sys::Win32::Foundation::{APPMODEL_ERROR_NO_PACKAGE, FILETIME, INVALID_HANDLE_VALUE, STILL_ACTIVE};
    use windows_sys::Win32::Storage::Packaging::Appx::GetPackageFullName;
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, Thread32First, Thread32Next, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS, TH32CS_SNAPTHREAD, THREADENTRY32,
    };
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, IsProcessInJob, JobObjectBasicProcessIdList,
        JobObjectExtendedLimitInformation, QueryInformationJobObject, SetInformationJobObject, TerminateJobObject,
        JOBOBJECT_BASIC_PROCESS_ID_LIST, JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION,
        JOB_OBJECT_LIMIT_JOB_MEMORY, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, GetProcessTimes, OpenProcess, OpenThread, QueryFullProcessImageNameW, ResumeThread,
        TerminateProcess, CREATE_NO_WINDOW, CREATE_SUSPENDED, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
        PROCESS_TERMINATE, THREAD_SUSPEND_RESUME,
    };

    use super::*;

    /// A job object. Windows ends everything in it when this handle closes, also when Handshake crashes.
    pub(crate) struct Tree {
        job: OwnedHandle,
        /// The program itself. While this is open, no other process gets its number.
        first: Option<Process>,
    }

    /// How often to look again for what was started while the rest was being ended.
    const ROUNDS: usize = 10;
    /// Of how many processes in the job the children are looked for.
    const MANY: usize = 1024;

    impl Tree {
        pub(crate) fn spawn(command: &mut Command, memory: Option<usize>) -> Result<(Child, Self), StartError> {
            let mut tree = Self::new(memory).map_err(StartError::Io)?;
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
            Ok(Self { job, first: None })
        }

        fn take_in(&mut self, child: &Child) -> io::Result<()> {
            let (Some(process), Some(pid)) = (child.raw_handle(), child.id()) else {
                return Err(io::Error::other("the process has already ended"));
            };
            // SAFETY: both handles are valid while `self` and `child` live.
            check(unsafe { AssignProcessToJobObject(self.job.as_raw_handle(), process) })?;
            self.first = Process::open(pid);
            resume(pid)
        }

        /// Ends everything in the job, and every program of the Microsoft Store that was started from it: Windows takes
        /// such a program out of the job, but its parents still tell where it comes from.
        pub(crate) fn end(&self) {
            let mut known = self.all();
            // SAFETY: the handle is valid while `self` lives. A job without processes is no error.
            unsafe { TerminateJobObject(self.job.as_raw_handle(), 1) };
            for _ in 0..ROUNDS {
                known.values().filter(|process| !self.holds(process)).for_each(Process::end);
                if !self.look(&mut known) {
                    return;
                }
            }
        }

        /// Everything that runs in it now, also outside the job.
        pub(crate) fn running(&self) -> Vec<RunningProcess> {
            let all = self.all().into_values().filter(Process::runs);
            all.map(|process| RunningProcess { id: process.pid, started: process.started, path: process.path() }).collect()
        }

        fn all(&self) -> HashMap<u32, Process> {
            let inside = self.inside().into_iter();
            let mut known = inside.filter_map(|pid| Some((pid, Process::open(pid)?))).collect();
            self.look(&mut known);
            known
        }

        /// Adds the descendants that run now, by their number. True when there were new ones.
        fn look(&self, known: &mut HashMap<u32, Process>) -> bool {
            let (all, before) = (processes(), known.len());
            loop {
                let mut found = Vec::new();
                for (pid, parent) in all.iter().filter(|(pid, _)| !known.contains_key(pid)) {
                    let parent = known.get(parent).or(self.first.as_ref().filter(|first| first.pid == *parent));
                    let Some((parent, process)) = parent.and_then(|parent| Some((parent, Process::open(*pid)?))) else {
                        continue;
                    };
                    // A number is used again after a process has ended; a real child is younger than its parent.
                    if parent.started <= process.started {
                        found.push((*pid, process));
                    }
                }
                if found.is_empty() {
                    return known.len() > before;
                }
                known.extend(found);
            }
        }

        /// The numbers of the processes in the job.
        fn inside(&self) -> Vec<u32> {
            // The list starts with two numbers of 32 bits, which fill one place on a computer with 64 bits and two on one
            // with 32.
            let mut list = vec![0usize; MANY + 2];
            let ids = std::mem::offset_of!(JOBOBJECT_BASIC_PROCESS_ID_LIST, ProcessIdList) / size_of::<usize>();
            // SAFETY: the pointer and the size describe `list`, which is aligned for this class of information. With more
            // processes than fit, Windows fills it as far as it goes.
            unsafe {
                QueryInformationJobObject(
                    self.job.as_raw_handle(),
                    JobObjectBasicProcessIdList,
                    list.as_mut_ptr().cast(),
                    size_of_val(&list[..]) as u32,
                    ptr::null_mut(),
                )
            };
            list[ids..].iter().take_while(|pid| **pid != 0).map(|pid| *pid as u32).collect()
        }

        fn holds(&self, process: &Process) -> bool {
            let mut inside = 0;
            // SAFETY: both handles are valid while `self` and `process` live.
            let told = unsafe { IsProcessInJob(process.handle.as_raw_handle(), self.job.as_raw_handle(), &mut inside) };
            told != 0 && inside != 0
        }
    }

    impl Drop for Tree {
        fn drop(&mut self) {
            self.end();
        }
    }

    struct Process {
        pid: u32,
        handle: OwnedHandle,
        /// In units of 100 ns.
        started: u64,
    }

    impl Process {
        fn open(pid: u32) -> Option<Self> {
            // SAFETY: the result is checked before it is owned.
            let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE, 0, pid) };
            if handle.is_null() {
                return None;
            }
            // SAFETY: `handle` is a valid handle that nothing else owns.
            let handle = unsafe { OwnedHandle::from_raw_handle(handle) };
            let (mut started, mut other) = (FILETIME::default(), [FILETIME::default(); 3]);
            let [ended, kernel, user] = &mut other;
            // SAFETY: the handle was opened with the right to ask, and all four places can be written.
            let told = unsafe { GetProcessTimes(handle.as_raw_handle(), &mut started, ended, kernel, user) };
            let started = u64::from(started.dwHighDateTime) << 32 | u64::from(started.dwLowDateTime);
            (told != 0).then_some(Self { pid, handle, started })
        }

        /// One that has ended stays visible while somebody holds it open.
        fn runs(&self) -> bool {
            let mut code = 0;
            // SAFETY: the handle was opened with the right to ask, and the place can be written.
            let told = unsafe { GetExitCodeProcess(self.handle.as_raw_handle(), &mut code) };
            told != 0 && code == STILL_ACTIVE as u32
        }

        fn path(&self) -> Option<PathBuf> {
            let mut text = vec![0u16; 32_768];
            let mut length = text.len() as u32;
            let handle = self.handle.as_raw_handle();
            // SAFETY: the pointer and the length describe `text`.
            let told = unsafe { QueryFullProcessImageNameW(handle, PROCESS_NAME_WIN32, text.as_mut_ptr(), &mut length) };
            (told != 0).then(|| OsString::from_wide(&text[..length as usize]).into())
        }

        fn end(&self) {
            // SAFETY: the handle was opened with the right to end it. One that has ended already is no error.
            unsafe { TerminateProcess(self.handle.as_raw_handle(), 1) };
        }
    }

    pub(super) fn still_runs(process: &RunningProcess) -> bool {
        Process::open(process.id).is_some_and(|now| now.started == process.started && now.runs())
    }

    /// The number of every process and of the one that started it.
    fn processes() -> Vec<(u32, u32)> {
        let mut all = Vec::new();
        // SAFETY: the result is checked before it is owned.
        let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
        if snapshot == INVALID_HANDLE_VALUE {
            return all;
        }
        // SAFETY: `snapshot` is a valid handle that nothing else owns.
        let snapshot = unsafe { OwnedHandle::from_raw_handle(snapshot) };
        let mut entry = PROCESSENTRY32W { dwSize: size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        // SAFETY: `entry` has its size filled in, as both calls require.
        let mut more = unsafe { Process32FirstW(snapshot.as_raw_handle(), &mut entry) };
        while more != 0 {
            all.push((entry.th32ProcessID, entry.th32ParentProcessID));
            // SAFETY: as above.
            more = unsafe { Process32NextW(snapshot.as_raw_handle(), &mut entry) };
        }
        all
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

        /// Only read on Windows, where Handshake runs.
        pub(crate) fn running(&self) -> Vec<RunningProcess> {
            Vec::new()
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
