//! The start allowance: what the application window may use before the limit of the installation can be read, for
//! example before sign-in or on the first start (GPU-QUOTA-017).
//!
//! It is at most [`ALLOWANCE_BYTES`] for the whole installation, in [`PARTS`] parts of [`PART_BYTES`]. A part is a named
//! object of the operating system that one process at a time has: two processes never hold the same part, and the system
//! gives the parts of a process back when that process ends, however it ends. The size is fixed here; no caller can raise
//! it. It is for the application window only, and permits nothing by itself: `device.gpu.shell` stays needed.
//!
//! Keep the value until the window's memory is gone from the device. When the ledger of the installation can be reached,
//! enter what is held there (`handshake_gpu_quota::Ledger::enter_start`) and keep the parts as long as that memory lives.

/// The whole allowance: 1 GiB.
pub const ALLOWANCE_BYTES: u64 = 1 << 30;
/// How many parts it has.
pub const PARTS: u32 = 4;
/// One part: 256 MiB.
pub const PART_BYTES: u64 = ALLOWANCE_BYTES / PARTS as u64;

/// The parts this process holds. Dropping it gives them back.
#[derive(Debug)]
pub struct StartAllowance {
    /// Names the installation in the system's objects.
    installation: String,
    held: Vec<part::Part>,
}

impl StartAllowance {
    /// The allowance of one installation, with no part taken. `installation` is the same text in every process of it,
    /// such as the full path of the program's folder; only its digest is used.
    pub fn of(installation: &str) -> Self {
        use sha2::{Digest, Sha256};
        Self {
            installation: hex::encode(&Sha256::digest(installation.as_bytes())[..16]),
            held: Vec::new(),
        }
    }

    /// Take free parts until this process holds `bytes`, or there is none left. Returns the bytes it holds now.
    pub fn take(&mut self, bytes: u64) -> u64 {
        for number in 0..PARTS {
            if self.held_bytes() >= bytes {
                break;
            }
            if self.held.iter().all(|part| part.number() != number) {
                self.held.extend(part::Part::take(&self.installation, number));
            }
        }
        self.held_bytes()
    }

    /// The bytes this process holds.
    pub fn held_bytes(&self) -> u64 {
        self.held.len() as u64 * PART_BYTES
    }
}

#[cfg(windows)]
mod part {
    use std::os::windows::io::{FromRawHandle, OwnedHandle};
    use std::ptr::null;

    use windows_sys::Win32::Foundation::{GetLastError, SetLastError, ERROR_ALREADY_EXISTS};
    use windows_sys::Win32::System::Threading::CreateMutexW;

    /// A named object that exists as long as a process has it open. Nobody ever waits on it.
    #[derive(Debug)]
    pub(crate) struct Part {
        number: u32,
        _object: OwnedHandle,
    }

    impl Part {
        /// `None` when another process has it, or the system gives no answer.
        pub(crate) fn take(installation: &str, number: u32) -> Option<Self> {
            // Global: the installation is one for every person signed in to Windows.
            let name: Vec<u16> = format!("Global\\HandshakeGpuStartAllowance-{installation}-{number}")
                .encode_utf16()
                .chain([0])
                .collect();
            // SAFETY: `name` ends with a zero and lives through the call; the handle is checked and then owned once. No
            // security attributes: a child process does not inherit it.
            let (object, existed) = unsafe {
                SetLastError(0);
                let handle = CreateMutexW(null(), 0, name.as_ptr());
                let existed = GetLastError() == ERROR_ALREADY_EXISTS;
                if handle.is_null() {
                    return None;
                }
                (OwnedHandle::from_raw_handle(handle), existed)
            };
            (!existed).then_some(Self { number, _object: object })
        }

        pub(crate) fn number(&self) -> u32 {
            self.number
        }
    }
}

/// Only Windows is built for so far: elsewhere there is no part, and so no memory.
#[cfg(not(windows))]
mod part {
    #[derive(Debug)]
    pub(crate) struct Part(u32);

    impl Part {
        pub(crate) fn take(_installation: &str, _number: u32) -> Option<Self> {
            None
        }

        pub(crate) fn number(&self) -> u32 {
            self.0
        }
    }
}
