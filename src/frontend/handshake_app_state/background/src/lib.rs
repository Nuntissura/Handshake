//! Work that the shell does by itself. [`BackendReach`] watches whether the backend
//! answers, and [`Ending`] ends the work before the program goes.

pub mod backend_reach;
pub mod ending;

pub use ending::{all_ended, Ending};
pub use backend_reach::{BackendReach, Edge, Health, HealthInfo, Update, Wake, WakeReason, ASK_AGAIN};
