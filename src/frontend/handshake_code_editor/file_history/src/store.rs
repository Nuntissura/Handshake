//! What is kept of a file, and the port to the place that keeps it.

use handshake_code_editor_files::Hash;

/// A file by its project and its path inside it with `/`, so that a project can move on the disk.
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
}

/// The place that keeps the versions. It is private to the account, never lies inside a project folder, and is not
/// sent along with a project. Every call can take long, so the history is used away from the screen. An error is a
/// sentence for the person.
pub trait Store: Send + Sync {
    /// The versions of one file, in any order.
    fn versions(&self, file: &FileKey) -> Result<Vec<Version>, String>;
    /// All versions of all files, in any order.
    fn all(&self) -> Result<Vec<Version>, String>;
    /// The bytes of all versions together.
    fn size(&self) -> Result<u64, String>;
    fn content(&self, id: &str) -> Result<Vec<u8>, String>;
    /// Keeps a version whole or not at all.
    fn keep(&self, version: &Version, content: &[u8]) -> Result<(), String>;
    /// Removes versions with their content. One that is not there is no error.
    fn forget(&self, ids: &[String]) -> Result<(), String>;
    /// The versions of a file go with its new name.
    fn moved(&self, from: &FileKey, to: &FileKey) -> Result<(), String>;
}
