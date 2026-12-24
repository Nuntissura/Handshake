//! Dev Command Center, reliability view (MT-209): what runs, what waits and which limits hold, and the
//! person's acts on it. Every value is what the backend answered last; nothing is kept as own state of the
//! work. This module draws nothing: a pane draws [`projection::View`] and hands a clicked offer to
//! [`projection::Model::begin`].

pub mod client;
pub mod projection;
