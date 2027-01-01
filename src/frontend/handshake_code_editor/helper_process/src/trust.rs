use std::path::Path;

/// Says whether the person trusts a project folder. A helper program can run code of the project: build scripts,
/// macros, settings files.
pub trait FolderTrust: Send + Sync {
    /// `folder` is absolute. Answer from what the person has already decided; do not ask here. An agent cannot give trust.
    fn is_trusted(&self, folder: &Path) -> bool;
}

/// The answer without a connected host: no folder is trusted.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoFolderTrusted;

impl FolderTrust for NoFolderTrusted {
    fn is_trusted(&self, _folder: &Path) -> bool {
        false
    }
}
