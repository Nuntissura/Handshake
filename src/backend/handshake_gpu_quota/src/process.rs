//! Whether exactly one process has ended, as the operating system says it.

use crate::Process;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Standing {
    Running,
    /// Proven: no process has this number, another one has it by now, or the system says this one has ended.
    Ended,
    /// The system did not say. Never taken for an end.
    Unknown,
}

#[cfg(windows)]
pub(crate) fn standing(process: Process) -> Standing {
    use windows_sys::Win32::Foundation::{
        CloseHandle, GetLastError, ERROR_INVALID_PARAMETER, FILETIME, WAIT_OBJECT_0, WAIT_TIMEOUT,
    };
    use windows_sys::Win32::System::Threading::{
        GetProcessTimes, OpenProcess, WaitForSingleObject, PROCESS_QUERY_LIMITED_INFORMATION,
        PROCESS_SYNCHRONIZE,
    };

    if process.id == 0 {
        return Standing::Unknown;
    }
    // SAFETY: plain calls with values of this function; the handle is checked before use and closed once.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE, 0, process.id);
        if handle.is_null() {
            // This error means that no process has the number. Any other one, such as no access, proves nothing.
            return if GetLastError() == ERROR_INVALID_PARAMETER { Standing::Ended } else { Standing::Unknown };
        }
        let mut times = [FILETIME::default(); 4];
        let [birth, exit, kernel, user] = &mut times;
        let known = GetProcessTimes(handle, birth, exit, kernel, user) != 0;
        let birth = (u64::from(birth.dwHighDateTime) << 32) | u64::from(birth.dwLowDateTime);
        let waited = WaitForSingleObject(handle, 0);
        CloseHandle(handle);
        match (known, waited) {
            (false, _) => Standing::Unknown,
            (true, _) if birth != process.birth_100ns => Standing::Ended,
            (true, WAIT_OBJECT_0) => Standing::Ended,
            (true, WAIT_TIMEOUT) => Standing::Running,
            (true, _) => Standing::Unknown,
        }
    }
}

/// Start times are read on Windows only, so elsewhere nothing is proven and nothing is admitted.
#[cfg(not(windows))]
pub(crate) fn standing(_process: Process) -> Standing {
    Standing::Unknown
}
