//! Source control in the product window.
//!
//! [`part`] gives the part: at the left the repositories, the message and the changed files; beside or under them the
//! differences, a conflict with its three versions, the history, branches, tags, stashes, worktrees and remotes. What it
//! asks for goes through a [`Host`]. [`Margin`] gives the code editor the changed lines and who changed a line.
//!
//! What can lose work is never done at once: the backend says what would be lost, and the page asks.

mod changes;
mod conflict;
mod difference;
mod history;
mod host;
mod margin;
mod new;
mod part;
mod refs;
mod screen;

pub use host::{Choices, Folder, Host, New, News, OutputLine};
pub use margin::{Author, Authors, Margin, Older};
pub use part::{part, PART};
