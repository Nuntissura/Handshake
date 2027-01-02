//! The store of the file history.

use std::io::{Read, Write};
use std::sync::Arc;

use base64::{engine::general_purpose::STANDARD, Engine};
use flate2::{read::DeflateDecoder, write::DeflateEncoder, Compression};
use handshake_app_state_session::AuthenticatedContext;
use handshake_code_editor_file_history::{Fault, FileKey, Limits, Store, Version, Why};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::{read, Backend};

/// Larger than any version that the backend takes.
const LARGEST: u64 = 64 * 1024 * 1024;

/// For [`History`](handshake_code_editor_file_history::History). Its calls wait for the backend, so they come from a
/// thread that may wait, and not from a task of the runtime.
pub struct VersionStore {
    backend: Backend,
    /// The same path on another computer is another file.
    computer: String,
    runtime: tokio::runtime::Handle,
}

#[derive(Serialize, Deserialize)]
struct Row {
    version: String,
    computer: String,
    project: String,
    name: String,
    at: i64,
    since: i64,
    why: String,
    missed: u32,
    size: u64,
    hash: String,
}

#[derive(Deserialize)]
struct Rows {
    versions: Vec<Row>,
}

#[derive(Deserialize)]
struct Files {
    files: Vec<Place>,
    more: bool,
}

#[derive(Deserialize)]
struct Place {
    project: String,
    name: String,
}

#[derive(Deserialize)]
struct Cleaned {
    more: bool,
}

fn hash(text: &str) -> Option<[u8; 32]> {
    let mut hash = [0; 32];
    if text.len() != 64 || !text.is_ascii() {
        return None;
    }
    for (at, byte) in hash.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[at * 2..at * 2 + 2], 16).ok()?;
    }
    Some(hash)
}

impl Row {
    fn version(self) -> Option<Version> {
        Some(Version {
            id: self.version,
            file: FileKey { project: self.project, name: self.name },
            at: self.at,
            since: self.since,
            why: match self.why.as_str() {
                "before" => Why::Before,
                "saved" => Why::Saved,
                "put_back" => Why::PutBack,
                _ => return None,
            },
            size: self.size,
            hash: hash(&self.hash)?,
            missed: self.missed,
        })
    }
}

fn limits(limits: &Limits) -> Value {
    json!({ "per_file": limits.per_file, "days": limits.days, "all_bytes": limits.all_bytes })
}

impl VersionStore {
    /// `computer` is the name of this computer, as its backend has it.
    pub fn new(
        address: impl Into<String>,
        account: Option<Arc<AuthenticatedContext>>,
        computer: impl Into<String>,
        runtime: tokio::runtime::Handle,
    ) -> Self {
        Self { backend: Backend { address: address.into(), account }, computer: computer.into(), runtime }
    }

    fn post(&self, what: &str, body: Value) -> Result<Vec<u8>, Fault> {
        self.runtime.block_on(self.backend.post(&format!("file-versions/{what}"), body))
    }

    fn file(&self, file: &FileKey) -> Value {
        json!({ "computer": self.computer, "project": file.project, "name": file.name })
    }
}

impl Store for VersionStore {
    fn versions(&self, file: &FileKey) -> Result<Vec<Version>, Fault> {
        let rows: Rows = read(&self.post("list", json!({ "file": self.file(file) }))?)?;
        let versions: Option<Vec<_>> = rows.versions.into_iter().map(Row::version).collect();
        versions.ok_or_else(|| Fault::Refused("The backend answered something else than versions.".to_owned()))
    }

    fn files(&self) -> Result<Vec<FileKey>, Fault> {
        let mut all = Vec::new();
        loop {
            let page: Files = read(&self.post("files", json!({ "computer": self.computer, "start": all.len() }))?)?;
            let is_empty = page.files.is_empty();
            all.extend(page.files.into_iter().map(|file| FileKey { project: file.project, name: file.name }));
            if !page.more || is_empty {
                return Ok(all);
            }
        }
    }

    fn content(&self, id: &str) -> Result<Vec<u8>, Fault> {
        let packed = self.runtime.block_on(self.backend.get(&format!("file-versions/{id}/content")))?;
        let mut content = Vec::new();
        // The history compares the content with its hash, so a part is never taken for the whole.
        let unpacked = DeflateDecoder::new(packed.as_slice()).take(LARGEST).read_to_end(&mut content);
        unpacked.map_err(|_| Fault::Refused("This version is damaged in the history, so it is not used.".to_owned()))?;
        Ok(content)
    }

    fn keep(&self, version: &Version, content: &[u8], replaces: Option<&str>, limit: &Limits) -> Result<(), Fault> {
        let mut packer = DeflateEncoder::new(Vec::new(), Compression::default());
        let packed = packer.write_all(content).and_then(|()| packer.finish());
        let packed = packed.map_err(|error| Fault::Refused(error.to_string()))?;
        let row = Row {
            version: version.id.clone(),
            computer: self.computer.clone(),
            project: version.file.project.clone(),
            name: version.file.name.clone(),
            at: version.at,
            since: version.since,
            why: match version.why {
                Why::Before => "before",
                Why::Saved => "saved",
                Why::PutBack => "put_back",
            }
            .to_owned(),
            missed: version.missed,
            size: version.size,
            hash: version.hash.iter().map(|byte| format!("{byte:02x}")).collect(),
        };
        let body = json!({
            "version": row, "packed": STANDARD.encode(packed), "replaces": replaces, "limits": limits(limit),
        });
        self.post("keep", body).map(drop)
    }

    fn forget(&self, ids: &[String]) -> Result<(), Fault> {
        self.post("forget", json!({ "versions": ids })).map(drop)
    }

    fn forget_file(&self, file: &FileKey) -> Result<(), Fault> {
        self.post("forget-file", json!({ "file": self.file(file) })).map(drop)
    }

    fn moved(&self, from: &FileKey, to: &FileKey) -> Result<(), Fault> {
        self.post("move", json!({ "from": self.file(from), "to": self.file(to) })).map(drop)
    }

    fn clean(&self, limit: &Limits, now: i64) -> Result<(), Fault> {
        while read::<Cleaned>(&self.post("clean", json!({ "limits": limits(limit), "now": now }))?)?.more {}
        Ok(())
    }
}
