//! Pages of the window itself, without drawing code: the list of commands, the messages, and the output of programs.
//! Each implements [`Page`](handshake_page_view::Page).

mod commands;
mod messages;
mod output;
mod setting;

pub use commands::CommandsPage;
pub use messages::MessagesPage;
pub use output::OutputPage;
