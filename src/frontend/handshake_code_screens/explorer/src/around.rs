//! The folders and open files, as of one drawing.

use std::path::PathBuf;

use handshake_code_documents::{FileId, FileInfo};

#[derive(Default)]
pub(crate) struct Around {
    /// The opened folders, in their order.
    pub folders: Vec<PathBuf>,
    /// Shown while no folder is open, the last one first.
    pub recent_folders: Vec<PathBuf>,
    /// In the order of the tabs.
    pub open: Vec<FileInfo>,
    pub front: Option<FileId>,
}
