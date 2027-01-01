//! The save state machine of the rich editor; the HTTP transport is `backend_client::RichDocSaveBackend`.

pub use handshake_rich_editor_saving::*;

/// A monotonic-ish session run id seed for the document transports' per-request run-id headers. Uses
/// the process id + a process-lifetime atomic counter so each save/draft transport gets a distinct,
/// stable id without a new dependency (the same lightweight scheme other native-editor transports
/// use for traceability). NOT a security token — purely an attribution/trace correlation value.
pub(crate) fn new_session_run_id() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    format!("native-editor-{}-{}", std::process::id(), seq)
}
