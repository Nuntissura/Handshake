//! The open file in front, as a part of the product window.
//!
//! [`open_files`] makes the one list of open files that the parts of a window share, and [`part`] shows the file that
//! [`OpenFiles::open`] or an [`handshake_shell_part::OpenTarget::File`] asked for. Reading and writing is the work of
//! `handshake_code_documents`; what happens in the text that of `handshake_text_pane`.

mod bar;
mod choose;
mod part;
mod picker;
mod status;
mod tabs;
mod views;

use std::path::PathBuf;
use std::sync::Arc;

use handshake_code_documents::{AutoSave, Options};
use handshake_code_editor_editor_config::settings_for;
use handshake_code_editor_text_encoding::Encoding;
use handshake_shell_part::Part;

pub use handshake_code_documents::OpenFiles;
pub use handshake_text_view_session::Assist;

/// The open files of a window, with what the settings start with: saving by hand, and the rules of `.editorconfig`.
///
/// # Errors
///
/// Windows gives no thread.
pub fn open_files() -> std::io::Result<OpenFiles> {
    OpenFiles::new(Options { auto_save: AutoSave::Off, other: Encoding::default(), on_save: Arc::new(settings_for) })
}

/// Gives each view of a file what helps with typing in it.
pub type MakeAssist = Box<dyn Fn() -> Box<dyn Assist>>;

/// The terminal of the window, for the commands that run something of a file in it.
pub struct Terminal {
    /// Runs this text.
    pub run: Box<dyn Fn(String)>,
    /// Runs this file.
    pub run_file: Box<dyn Fn(PathBuf)>,
}

/// The part with the id `text`.
pub fn part(files: OpenFiles, assist: MakeAssist) -> Box<dyn Part> {
    Box::new(part::TextPart::new(files, assist, None))
}

/// The same with the commands that run something in the terminal.
pub fn part_with_terminal(files: OpenFiles, assist: MakeAssist, terminal: Terminal) -> Box<dyn Part> {
    Box::new(part::TextPart::new(files, assist, Some(terminal)))
}
