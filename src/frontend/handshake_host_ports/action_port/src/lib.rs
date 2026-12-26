//! MT-215 action port. [`ActionChannel`] queues a model's actions, sends them into the frame a host is drawing only
//! after they pass against the current tree, and keeps a receipt of what was observed afterwards. A host implements
//! [`ActionHost`].

mod channel;
mod host;

pub use channel::*;
pub use host::*;
