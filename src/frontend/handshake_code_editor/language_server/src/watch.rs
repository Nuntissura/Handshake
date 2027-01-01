//! Tells the watcher program Palmistry that a request to a helper process runs, so that a hang is recorded.

use std::path::PathBuf;
use std::time::Duration;

pub(crate) struct RequestWatch {
    pid: u32,
    session: u64,
    file: PathBuf,
}

impl RequestWatch {
    /// `request` must be unique in this process.
    pub(crate) fn new(pid: u32, request: i64, limit: Duration) -> Option<Self> {
        let session = (u64::from(std::process::id()) << 32) | (request as u64 & 0xFFFF_FFFF);
        let file = std::env::temp_dir().join(format!("handshake-lsp-child-{}-{session}.progress", std::process::id()));
        std::fs::write(&file, b"1\n").ok()?;
        palmistry_launch::enqueue_palmistry_child_liveness_file(pid, session, &file, limit);
        Some(Self { pid, session, file })
    }
}

impl Drop for RequestWatch {
    fn drop(&mut self) {
        palmistry_launch::enqueue_palmistry_child_deregister(self.pid, self.session);
        let _ = std::fs::remove_file(&self.file);
    }
}
