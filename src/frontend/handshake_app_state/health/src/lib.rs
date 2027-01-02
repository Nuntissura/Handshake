//! What the health page shows. Every value comes from a list of allowed fields: what is not on it is never taken over,
//! only counted. So no password, key, name or text of a person can get here, whatever a log line or an event holds.

mod log;
mod page;
mod watching;

pub use log::{read_log, Level, Log, LogLine, LOG_FILE};
pub use page::{Event, Input, Line, Page, Program, Recent, State, Wrong};
pub use watching::{Watcher, Watching};
