//! The opened folders and the open files of the window, without a screen. Every part of the window asks them here.
//!
//! # Public interface
//!
//! - [`OpenFiles`]: which folders and files are open, opened lately and unsaved; opening, saving by hand and by itself,
//!   and what other programs do to the files. Every change calls the functions given to [`OpenFiles::on_change`].
//! - [`Text`]: what that needs of the text of a file.
//! - [`form`]: reading a file in its encoding, or in one that the person chose, and writing it back in the same form.
//!   A file that another program changed is never written over.
//! - [`viewer`]: in which view a file opens, and the lines of the view byte by byte.
//! - [`Recent`]: the order for Ctrl+Tab and for the files opened lately.

pub mod form;
mod kept;
mod open_files;
mod recent;
mod text;
pub mod viewer;

use std::path::Path;

use document_state::file_meta::Eol;
use handshake_source_control::same_file_key;

pub use document_state::Actor;
pub use open_files::{Asked, AutoSave, FileId, FileInfo, OpenFiles, Options, Outside, State};
pub use recent::Recent;
pub use text::Text;

/// The line ends of a new file when no setting says another.
const NEW_EOL: Eol = if cfg!(windows) { Eol::Crlf } else { Eol::Lf };

/// Whether both are the same file, however the path is written.
pub(crate) fn is_same(one: &Path, other: &Path) -> bool {
    same_file_key(one) == same_file_key(other)
}
