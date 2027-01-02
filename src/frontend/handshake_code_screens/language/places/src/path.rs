//! The path above a text, and what stands beside each of its steps.

use std::path::Path;
use std::sync::Arc;

use handshake_text_view_session::{Icon, PathAbove, Stand, Step, Steps, TextDocument};

use crate::outline::{around, Entry};
use crate::state::Places;

fn name(path: &Path) -> String {
    path.file_name().map_or_else(|| path.display().to_string(), |name| name.to_string_lossy().into_owned())
}

fn folder(path: &Path) -> Step {
    Step { text: name(path), icon: Icon::Folder, level: 0, stand: Stand::Folder(path.to_path_buf()) }
}

fn file(path: &Path) -> Step {
    Step { text: name(path), icon: Icon::File, level: 0, stand: Stand::File(path.to_path_buf()) }
}

fn symbol(entry: &Entry, level: u8) -> Step {
    Step { text: entry.name.clone(), icon: entry.icon, level, stand: Stand::Symbol(entry.at.clone()) }
}

/// Folders first, then files, each by name.
fn inside(path: &Path) -> Vec<Step> {
    let Ok(entries) = std::fs::read_dir(path) else { return Vec::new() };
    let mut all: Vec<(bool, String, Step)> = entries
        .flatten()
        .map(|entry| {
            let (path, is_folder) = (entry.path(), entry.file_type().is_ok_and(|kind| kind.is_dir()));
            let step = if is_folder { folder(&path) } else { file(&path) };
            (!is_folder, step.text.to_lowercase(), step)
        })
        .collect();
    all.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
    all.into_iter().map(|(_, _, step)| step).collect()
}

impl PathAbove for Places {
    fn steps(&self, document: &Arc<TextDocument>, at: usize) -> Vec<Step> {
        let Some(path) = document.path() else { return Vec::new() };
        let root = self.folders().into_iter().find(|folder| path.starts_with(folder));
        let mut steps: Vec<Step> = match &root {
            Some(root) => path.ancestors().skip(1).take_while(|above| above.starts_with(root)).map(folder).collect(),
            None => path.parent().map(folder).into_iter().collect(),
        };
        steps.reverse();
        steps.push(file(&path));
        let rows = self.outline(document);
        steps.extend(around(&rows, at).into_iter().map(|row| symbol(&rows[row], 0)));
        steps
    }

    fn beside(&self, document: &Arc<TextDocument>, step: &Step) -> Steps {
        let all: Vec<Step> = match &step.stand {
            Stand::Folder(path) if self.folders().contains(path) => self.folders().iter().map(|path| folder(path)).collect(),
            Stand::Folder(path) | Stand::File(path) => path.parent().map(inside).unwrap_or_default(),
            Stand::Symbol(_) => self.outline(document).iter().map(|entry| symbol(entry, entry.level)).collect(),
        };
        let chosen = all.iter().position(|other| other.stand == step.stand).unwrap_or_default();
        Steps { all, chosen }
    }

    fn pick(&self, document: &Arc<TextDocument>, step: &Step) -> Option<Steps> {
        match &step.stand {
            Stand::Folder(path) => return Some(Steps { all: inside(path), chosen: 0 }),
            Stand::File(path) => drop(self.languages().files().open(path, None, None)),
            Stand::Symbol(at) => self.open_symbol(document, at.start),
        }
        None
    }
}
