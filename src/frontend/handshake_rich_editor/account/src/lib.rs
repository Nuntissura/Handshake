//! The one thing the rich editor asks of a sign-in. It is a crate of its own, so that the editor does not depend on the
//! sign-in of its host, and that sign-in not on the editor.

/// The signed-in account session a document belongs to. Two sessions are the same only when they are the
/// same object, so a document never follows a change of account by itself.
pub trait AccountSession: Send + Sync {
    fn is_active(&self) -> bool;
}
