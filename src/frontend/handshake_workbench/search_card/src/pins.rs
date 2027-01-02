//! Which quick notes are pinned, in the folder of the account, for each workspace. The notes themselves are in the
//! database.

use std::collections::BTreeMap;
use std::path::PathBuf;

use handshake_code_editor_files::{atomic_save, read_text_file, recovery_dir};
use handshake_note_part::{Earlier, NoteId};
use serde_json::{json, Value};

const FILE: &str = "quick-notes.json";

#[derive(Default)]
pub(crate) struct Pins {
    /// The account and the workspace that are open.
    of: Option<(String, String)>,
    file: Option<PathBuf>,
    workspaces: BTreeMap<String, Vec<Earlier>>,
}

fn read(one: &Value) -> Option<Earlier> {
    Some(Earlier {
        id: NoteId(one["id"].as_str()?.to_owned()),
        title: one["title"].as_str()?.to_owned(),
        is_saved: one["saved"].as_bool()?,
    })
}

fn write(one: &Earlier) -> Value {
    json!({ "id": one.id.0, "title": one.title, "saved": one.is_saved })
}

impl Pins {
    /// Follows who is signed in and what is open. Gives the pins of a workspace that was not open before.
    pub fn follow(&mut self, now: Option<(String, String)>) -> Option<Vec<Earlier>> {
        if now == self.of {
            return None;
        }
        self.of = now;
        let Some((account, workspace)) = &self.of else { return Some(Vec::new()) };
        let file = recovery_dir(account).map(|folder| folder.join(FILE));
        if self.file != file {
            // The first time there is no such file.
            let kept = file.as_deref().and_then(|file| read_text_file(file).ok());
            let kept: Option<Value> = kept.and_then(|kept| serde_json::from_str(&kept.text).ok());
            let all = kept.as_ref().and_then(Value::as_object).into_iter().flatten();
            let pins = |list: &Value| list.as_array().into_iter().flatten().filter_map(read).collect();
            self.workspaces = all.map(|(workspace, list)| (workspace.clone(), pins(list))).collect();
            self.file = file;
        }
        Some(self.workspaces.get(workspace).cloned().unwrap_or_default())
    }

    pub fn workspace(&self) -> Option<&str> {
        self.of.as_ref().map(|(_, workspace)| workspace.as_str())
    }

    /// These are the pins of the open workspace now.
    ///
    /// # Errors
    ///
    /// What the person has to know.
    pub fn keep(&mut self, pins: Vec<Earlier>) -> Result<(), String> {
        let (Some((_, workspace)), Some(file)) = (&self.of, &self.file) else { return Ok(()) };
        if self.workspaces.get(workspace).map_or(pins.is_empty(), |known| *known == pins) {
            return Ok(());
        }
        self.workspaces.insert(workspace.clone(), pins);
        if let Some(folder) = file.parent() {
            std::fs::create_dir_all(folder).map_err(|why| format!("The pins were not kept for the next time: {why}"))?;
        }
        let all = self.workspaces.iter().filter(|(_, pins)| !pins.is_empty());
        let all: BTreeMap<_, Vec<_>> = all.map(|(workspace, pins)| (workspace, pins.iter().map(write).collect())).collect();
        let saved = atomic_save(file, json!(all).to_string().as_bytes(), None);
        saved.map_err(|why| format!("The pins were not kept for the next time: {why}"))
    }
}
