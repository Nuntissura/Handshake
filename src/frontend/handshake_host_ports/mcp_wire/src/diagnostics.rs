//! What an Argus request came to, as closed content-free codes for the host's internal diagnostics (AC215-10).
//! The numbers are the two counters of the diagnostics record, so both hosts write the same record: the operation in
//! `counter_a`, the outcome in `counter_b`. The outcome numbers are the host's existing GUI observation phases.

use crate::argus::ArgusMethod;
use crate::tools::{McpResponse, ERR_TOOL_FAILED, ERR_UNAUTHORIZED};

/// A typed addition to the host's GUI observation operations.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u64)]
pub enum ArgusOperation {
    Action = 0x4755_4900_0000_0013,
    Snapshot = 0x4755_4900_0000_0014,
    Capture = 0x4755_4900_0000_0015,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u64)]
pub enum ArgusOutcome {
    /// Admitted and not yet settled.
    Accepted = 1,
    Completed = 3,
    Rejected = 4,
    Stale = 5,
    Unavailable = 6,
    Failed = 7,
}

/// The outcome of one answered request. `None` for a method that is not an Argus method, and for a caller without
/// the session token, who must not be able to write diagnostics.
pub fn classify(method: &str, response: &McpResponse) -> Option<(ArgusOperation, ArgusOutcome)> {
    let operation = match ArgusMethod::from_wire_name(method)? {
        ArgusMethod::Click | ArgusMethod::SetValue | ArgusMethod::ShowContextMenu => ArgusOperation::Action,
        ArgusMethod::Inspect | ArgusMethod::ListWindows => ArgusOperation::Snapshot,
        ArgusMethod::Screenshot => ArgusOperation::Capture,
    };
    let outcome = match &response.payload {
        Ok(value) => match operation {
            ArgusOperation::Action => match value.get("status").and_then(|status| status.as_str()) {
                Some("applied") => ArgusOutcome::Completed,
                Some("rejected") => ArgusOutcome::Rejected,
                Some("indeterminate") => ArgusOutcome::Failed,
                _ => ArgusOutcome::Accepted,
            },
            ArgusOperation::Snapshot if value.get("snapshot").is_some_and(|tree| tree.is_null()) => ArgusOutcome::Stale,
            ArgusOperation::Snapshot | ArgusOperation::Capture => ArgusOutcome::Completed,
        },
        Err(error) if error.code == ERR_UNAUTHORIZED => return None,
        Err(error) if error.code == ERR_TOOL_FAILED => match operation {
            ArgusOperation::Snapshot => ArgusOutcome::Unavailable,
            ArgusOperation::Action | ArgusOperation::Capture => ArgusOutcome::Failed,
        },
        Err(_) => ArgusOutcome::Rejected,
    };
    Some((operation, outcome))
}
