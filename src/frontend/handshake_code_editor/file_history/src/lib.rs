//! Earlier versions of the files that were saved, over a [`Store`] that the host gives.

mod history;
mod rules;
mod store;

pub use history::{History, Kept};
pub use rules::{Limits, Rules, ALWAYS_LEFT_OUT};
pub use store::{FileKey, Store, Version, Why};
