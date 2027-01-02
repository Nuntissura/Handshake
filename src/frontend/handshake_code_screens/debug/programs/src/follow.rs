//! Breakpoints go along with the text, in the editor and when another program changes the file.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use handshake_code_documents::{OpenFiles, TextDocument};
use handshake_code_editor_debug_adapter::same_file;

use crate::programs::Inner;

const LOOK_EVERY: Duration = Duration::from_millis(250);

/// By what is seen that a text is another one.
#[derive(PartialEq, Clone, Copy)]
enum Version {
    Editor(u64),
    Disk(Option<SystemTime>),
}

struct Known {
    version: Version,
    text: String,
    /// The debugger has the lines of a text that is not on disk as it is here.
    unsaved: bool,
}

/// The text of this file in the editor, when it is open there.
pub fn open_text(files: &OpenFiles, file: &Path) -> Option<Arc<TextDocument>> {
    let is_it = |path: &PathBuf| same_file(path, file);
    let open = files.files().into_iter().find(|open| open.path.as_ref().is_some_and(is_it))?;
    files.text(open.id)
}

/// The text as a person sees it now. None: it is still the known one, or cannot be read.
async fn newer(files: &OpenFiles, file: &Path, known: Option<Version>) -> Option<Known> {
    if let Some(document) = open_text(files, file) {
        // Saving changes this without another text.
        let unsaved = document.is_unsaved();
        let (text, revision) = document.text();
        let version = Version::Editor(revision << 1 | u64::from(unsaved));
        return (known != Some(version)).then(|| Known { version, text: text.to_string(), unsaved });
    }
    let version = Version::Disk(tokio::fs::metadata(file).await.ok()?.modified().ok());
    if known == Some(version) {
        return None;
    }
    let bytes = tokio::fs::read(file).await.ok()?;
    Some(Known { version, text: String::from_utf8_lossy(&bytes).into_owned(), unsaved: false })
}

pub(crate) async fn files_with_breakpoints(inner: Arc<Inner>) {
    let mut known: HashMap<PathBuf, Known> = HashMap::new();
    loop {
        let files: BTreeSet<PathBuf> =
            inner.debugger.breakpoints(|points| points.lines().map(|point| point.file.clone()).collect());
        known.retain(|file, _| files.contains(file));
        for file in files {
            let before = known.get(&file);
            let Some(now) = newer(&inner.files, &file, before.map(|known| known.version)).await else { continue };
            if let Some(before) = before {
                let changed = before.text != now.text;
                let saved = !now.unsaved && (changed || before.unsaved);
                if changed || saved {
                    inner.debugger.change_breakpoints(|points| {
                        points.text_changed(&file, &before.text, &now.text);
                        if saved {
                            points.file_saved(&file);
                        }
                    });
                }
            }
            known.insert(file, now);
        }
        tokio::time::sleep(LOOK_EVERY).await;
    }
}
