//! Processes that run on this computer, also those that Handshake did not start.

use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};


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
    /// When it started, to show it to a person.
    pub fn started_at(&self) -> SystemTime {
        // From 1601 to 1970.
        let before = 116_444_736_000_000_000;
        let since = self.started.saturating_sub(before);
        UNIX_EPOCH + Duration::from_secs(since / 10_000_000) + Duration::from_nanos(since % 10_000_000 * 100)
    }
}

/// Empty answers on other systems than Windows, where Handshake does not run.
#[cfg(not(windows))]
impl RunningProcess {
    pub fn still_runs(&self) -> bool {
        false
    }

    pub fn end(&self) -> bool {
        false
    }

    pub fn of_this_account() -> Vec<Self> {
        Vec::new()
    }

    pub fn find(_id: u32) -> Option<Self> {
        None
    }

    pub fn listening_on(_port: u16) -> Option<Self> {
        None
    }
}

#[cfg(windows)]
pub(crate) use windows::{processes, Process};

#[cfg(windows)]
mod windows {
    use std::ffi::{c_void, OsString};
    use std::os::windows::ffi::OsStringExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::ptr;

    use windows_sys::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, FILETIME, INVALID_HANDLE_VALUE, NO_ERROR, STILL_ACTIVE};
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        GetExtendedTcpTable, MIB_TCP6ROW_OWNER_PID, MIB_TCPROW_OWNER_PID, TCP_TABLE_OWNER_PID_LISTENER,
    };
    use windows_sys::Win32::Networking::WinSock::{AF_INET, AF_INET6};
    use windows_sys::Win32::Security::{EqualSid, GetTokenInformation, TokenUser, TOKEN_QUERY, TOKEN_USER};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
    };
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, GetExitCodeProcess, GetProcessTimes, OpenProcess, OpenProcessToken, QueryFullProcessImageNameW,
        TerminateProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE,
    };

    use super::*;

    impl RunningProcess {
        /// Whether this same process still runs. Handshake may have started again in between.
        pub fn still_runs(&self) -> bool {
            self.open().is_some()
        }

        /// Ends this process, when it is still the same one. False when it is not, or when Windows does not allow it.
        /// Nobody is asked here: call it only after the person chose this process.
        pub fn end(&self) -> bool {
            // The check and the end use one handle, so the number cannot go to another process in between.
            self.open().is_some_and(|process| process.end())
        }

        /// All processes of this Windows account that Handshake has a right to, by their number. This only lists them;
        /// whoever wants to do something with one must ask the person.
        pub fn of_this_account() -> Vec<Self> {
            let Some(own) = Account::own() else { return Vec::new() };
            let mut all: Vec<_> = processes().into_iter().filter_map(|(pid, _)| of_account(pid, &own)).collect();
            all.sort_by_key(|process| process.id);
            all
        }

        /// The process with this number. `None` when it belongs to another account. Nobody is asked here either.
        pub fn find(id: u32) -> Option<Self> {
            of_account(id, &Account::own()?)
        }

        /// The process of this account that waits for connections on this port. `None` also when several different ones
        /// do, because then nobody knows who answers. Nobody is asked here either.
        pub fn listening_on(port: u16) -> Option<Self> {
            let (v4, v6) = (listeners::<MIB_TCPROW_OWNER_PID>(AF_INET), listeners::<MIB_TCP6ROW_OWNER_PID>(AF_INET6));
            let v4 = v4.iter().map(|row| (row.dwLocalPort, row.dwOwningPid));
            let mut all = v4.chain(v6.iter().map(|row| (row.dwLocalPort, row.dwOwningPid)));
            // The port stands in the lower half, in the order of the network.
            let mut here = all.by_ref().filter(|(local, _)| u16::from_be(*local as u16) == port).map(|(_, pid)| pid);
            let first = here.next()?;
            here.all(|pid| pid == first).then(|| Self::find(first))?
        }

        fn open(&self) -> Option<Process> {
            Process::open(self.id).filter(|now| now.started == self.started && now.runs())
        }
    }

    pub(crate) struct Process {
        pub pid: u32,
        pub handle: OwnedHandle,
        /// In units of 100 ns.
        pub started: u64,
    }

    impl Process {
        pub fn open(pid: u32) -> Option<Self> {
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
        pub fn runs(&self) -> bool {
            let mut code = 0;
            // SAFETY: the handle was opened with the right to ask, and the place can be written.
            let told = unsafe { GetExitCodeProcess(self.handle.as_raw_handle(), &mut code) };
            told != 0 && code == STILL_ACTIVE as u32
        }

        pub fn describe(&self) -> RunningProcess {
            RunningProcess { id: self.pid, started: self.started, path: self.path() }
        }

        fn path(&self) -> Option<PathBuf> {
            let mut text = vec![0u16; 32_768];
            let mut length = text.len() as u32;
            let handle = self.handle.as_raw_handle();
            // SAFETY: the pointer and the length describe `text`.
            let told = unsafe { QueryFullProcessImageNameW(handle, PROCESS_NAME_WIN32, text.as_mut_ptr(), &mut length) };
            (told != 0).then(|| OsString::from_wide(&text[..length as usize]).into())
        }

        /// False for one that has ended already.
        pub fn end(&self) -> bool {
            // SAFETY: the handle was opened with the right to end it.
            unsafe { TerminateProcess(self.handle.as_raw_handle(), 1) != 0 }
        }
    }

    fn of_account(pid: u32, account: &Account) -> Option<RunningProcess> {
        let process = Process::open(pid).filter(Process::runs)?;
        // SAFETY: the handle is valid while `process` lives.
        let owner = unsafe { Account::of(process.handle.as_raw_handle()) }?;
        owner.is(account).then(|| process.describe())
    }

    /// What Windows says about the owner of a process: a `TOKEN_USER`, and behind it the id that it points to. In places
    /// of 8 bytes, because the first part must be aligned.
    struct Account(Vec<u64>);

    impl Account {
        fn own() -> Option<Self> {
            // SAFETY: this handle always stands for our own process and needs no closing.
            unsafe { Self::of(GetCurrentProcess()) }
        }

        /// # Safety
        /// `process` must be a valid handle with the right to ask.
        unsafe fn of(process: *mut c_void) -> Option<Self> {
            let mut token = ptr::null_mut();
            // SAFETY: the caller gives a valid handle, and the place can be written.
            if unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) } == 0 {
                return None;
            }
            // SAFETY: `token` is a valid handle that nothing else owns.
            let token = unsafe { OwnedHandle::from_raw_handle(token) };
            // More than the largest id of an account needs.
            let mut user = vec![0u64; 32];
            let size = size_of_val(&user[..]) as u32;
            let mut needed = 0;
            // SAFETY: the pointer and the size describe `user`.
            let told = unsafe {
                GetTokenInformation(token.as_raw_handle(), TokenUser, user.as_mut_ptr().cast(), size, &mut needed)
            };
            (told != 0).then_some(Self(user))
        }

        fn is(&self, other: &Self) -> bool {
            let id = |account: &Self| {
                // SAFETY: Windows filled it with a `TOKEN_USER`, whose id stands in the same memory.
                unsafe { (*account.0.as_ptr().cast::<TOKEN_USER>()).User.Sid }
            };
            // SAFETY: both ids are valid while both accounts live.
            unsafe { EqualSid(id(self), id(other)) != 0 }
        }
    }

    /// The rows of everything that waits for connections. `Row` must be the one that Windows has for this `family`.
    fn listeners<Row: Copy>(family: u16) -> Vec<Row> {
        let mut table: Vec<u32> = Vec::new();
        let mut size = 0;
        // It can grow between the question for its size and the answer.
        for _ in 0..5 {
            table = vec![0; (size as usize).div_ceil(4)];
            // SAFETY: `size` is never more than the bytes of `table`, and Windows writes no more than that.
            let result = unsafe {
                let kind = TCP_TABLE_OWNER_PID_LISTENER;
                GetExtendedTcpTable(table.as_mut_ptr().cast(), &mut size, 0, u32::from(family), kind, 0)
            };
            match result {
                NO_ERROR => break,
                ERROR_INSUFFICIENT_BUFFER => table.clear(),
                _ => return Vec::new(),
            }
        }
        // The number of rows, and then the rows, which consist of numbers of 32 bits and bytes.
        let Some((count, rows)) = table.split_first() else { return Vec::new() };
        let places = size_of::<Row>() / 4;
        let rows = rows.chunks_exact(places).take(*count as usize);
        // SAFETY: each part has the size of a `Row`, and any content is valid for it.
        rows.map(|row| unsafe { row.as_ptr().cast::<Row>().read_unaligned() }).collect()
    }

    /// The number of every process and of the one that started it.
    pub(crate) fn processes() -> Vec<(u32, u32)> {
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
}
