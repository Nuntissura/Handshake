//! What is kept of a file, and the port to the place that keeps it.

use handshake_code_editor_files::Hash;

use crate::rules::Limits;

/// A file by the folder that the person opened, as the host writes it, and its path inside it with `/`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct FileKey {
    pub project: String,
    pub name: String,
}

/// What a version is the content of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Why {
    /// The file before a save or a putting back, when it was not in the history yet.
    Before,
    Saved,
    PutBack,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Version {
    /// Made by the history; unique in the store.
    pub id: String,
    pub file: FileKey,
    /// Milliseconds since 1970, in UTC.
    pub at: i64,
    /// The time of the first of the saves that were taken together into this version.
    pub since: i64,
    pub why: Why,
    /// Bytes.
    pub size: u64,
    pub hash: Hash,
    /// So many contents right before this one could not be kept.
    pub missed: u32,
}

/// Why the store did not do something. The text is a sentence for the person.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fault {
    /// The store is away or has no login now. Later it can go well.
    NotReached(String),
    /// Asking again does not help.
    Refused(String),
}

impl std::fmt::Display for Fault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (Self::NotReached(text) | Self::Refused(text)) = self;
        f.write_str(text)
    }
}

impl std::error::Error for Fault {}

/// The place that keeps the versions. It is private to the account, never lies inside a project folder, and is not
/// sent along with a project. Every call can take long.
///
/// The store applies the [`Limits`] by itself. They never remove the newest version of a file.
pub trait Store: Send + Sync {
    /// The versions of one file, in any order.
    fn versions(&self, file: &FileKey) -> Result<Vec<Version>, Fault>;
    /// Every file that has versions.
    fn files(&self) -> Result<Vec<FileKey>, Fault>;
    fn content(&self, id: &str) -> Result<Vec<u8>, Fault>;
    /// Keeps a version whole or not at all. With that, the version `replaces` of the same file goes.
    fn keep(&self, version: &Version, content: &[u8], replaces: Option<&str>, limits: &Limits) -> Result<(), Fault>;
    /// Removes versions with their content. One that is not there is no error.
    fn forget(&self, ids: &[String]) -> Result<(), Fault>;
    fn forget_file(&self, file: &FileKey) -> Result<(), Fault>;
    /// The versions of a file, or of everything in a folder, go with its new name. An empty name is the whole project.
    fn moved(&self, from: &FileKey, to: &FileKey) -> Result<(), Fault>;
    /// Applies the limits to everything that is kept. `now` is in milliseconds since 1970, in UTC.
    fn clean(&self, limits: &Limits, now: i64) -> Result<(), Fault>;
}
