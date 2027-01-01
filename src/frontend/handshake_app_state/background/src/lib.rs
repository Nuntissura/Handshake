//! Work that the shell does by itself. So far that is one thing: [`BackendReach`], whether the backend answers.

pub mod backend_reach;

pub use backend_reach::{BackendReach, Edge, Health, HealthInfo, Update, Wake, WakeReason, ASK_AGAIN};
