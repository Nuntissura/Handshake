//! The open files with their tabs, in one or more sides next to each other, as a part of the product window.
//!
//! [`open_files`] makes the one list of open files that the parts of a window share, and [`part`] shows the file that
//! [`OpenFiles::open`] or an [`handshake_shell_part::OpenTarget::File`] asked for. Reading and writing is the work of
//! `handshake_code_documents`; what happens in the text that of `handshake_text_pane`.

mod bar;
mod choose;
mod format;
mod part;
mod path_line;
mod picker;
mod side_by_side;
mod status;
mod tabs;
mod views;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use handshake_code_documents::{AutoSave, Options, TabChoices};
use handshake_code_editor_editor_config::settings_for;
use handshake_code_editor_text_encoding::Encoding;
use handshake_shell_part::Part;

pub use format::{Choices, Format, FormatChoice};
pub use handshake_code_documents::OpenFiles;
pub use handshake_text_view_session::{Assist, PathAbove, TextDocument};

/// The open files of a window, with what the settings start with: saving by hand, and the rules of `.editorconfig`.
///
/// # Errors
///
/// Windows gives no thread.
pub fn open_files() -> std::io::Result<OpenFiles> {
    OpenFiles::new(Options { auto_save: AutoSave::Off, other: Encoding::default(), on_save: Arc::new(settings_for), typing: Arc::default(), tabs: TabChoices::default() })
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

/// Gives the part that stands between two lines of a text, under the line from 0. It is asked before every drawing, with a
/// number of its own for each text, 0 at first. The outer `None`: nothing changed since that number.
pub type MakeInset = Box<dyn FnMut(&Arc<TextDocument>, &mut u64) -> Option<Option<(usize, Box<dyn Part>)>>>;

/// Who changed a line last, for the line under the text.
pub enum LineAuthor {
    Nobody,
    /// Ask again after this time: the person is still typing.
    Later(Duration),
    Says(String),
}

/// Says who changed this line from 0 of the text of a file. It is asked before every drawing; what comes later wakes the
/// window.
pub type LineAuthors = Box<dyn Fn(&Path, &TextDocument, usize) -> LineAuthor>;

/// What of the window it works with. Without one, its commands do nothing.
#[derive(Default)]
pub struct Given {
    pub terminal: Option<Terminal>,
    pub inset: Option<MakeInset>,
    pub path_above: Option<Box<dyn PathAbove>>,
    pub choices: Option<Box<dyn Choices>>,
    /// It formats only what the choices say.
    pub format: Option<Box<dyn Format>>,
    pub authors: Option<LineAuthors>,
}

/// The part with the id `text`.
pub fn part(files: OpenFiles, assist: MakeAssist) -> Box<dyn Part> {
    part_with(files, assist, Given::default())
}

/// The same with the other things of the window.
pub fn part_with(files: OpenFiles, assist: MakeAssist, given: Given) -> Box<dyn Part> {
    Box::new(side_by_side::SideBySide::new(files, part::Shared::new(assist, given)))
}
