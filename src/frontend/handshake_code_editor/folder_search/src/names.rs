//! Quick open: the files of a folder by name.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;

use handshake_code_editor_quick_open::best;
use ignore::WalkState;

use crate::scope::{Files, Scope};

/// Paths inside a folder, with `/`. Reading them walks the folder, so that belongs on another thread.
#[derive(Debug, Clone, Default)]
pub struct Names(Vec<String>);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NameFound {
    pub name: String,
    /// The bytes in `name` at which the matching letters start.
    pub marks: Vec<usize>,
}

/// `main.rs:12:5` is the file and the line and column to go to, both counted from 1.
pub fn split_place(query: &str) -> (&str, Option<(usize, usize)>) {
    let query = query.trim();
    let number = |text: &str| text.parse::<usize>().ok().filter(|number| *number > 0);
    let Some((head, last)) = query.rsplit_once(':') else { return (query, None) };
    let last = if last.is_empty() { Some(1) } else { number(last) };
    match (head.rsplit_once(':').and_then(|(name, line)| Some((name, number(line)?))), last) {
        (Some((name, line)), Some(column)) => (name, Some((line, column))),
        (None, Some(line)) => (head, Some((line, 1))),
        _ => (query, None),
    }
}

/// Names that do not come from the disk.
impl From<Vec<String>> for Names {
    fn from(mut names: Vec<String>) -> Self {
        names.sort_unstable();
        Self(names)
    }
}

impl Names {
    /// The files of the scope, until `stop` is set.
    pub fn read(scope: &Scope, stop: &AtomicBool) -> Result<Self, String> {
        let files = Files::of(scope)?;
        let (send, names) = mpsc::channel();
        files.walk().run(|| {
            let (send, files) = (send.clone(), &files);
            Box::new(move |entry| {
                if stop.load(Ordering::Relaxed) {
                    return WalkState::Quit;
                }
                if let Ok(entry) = entry {
                    if files.wanted(&entry) {
                        let _ = send.send(files.name(entry.path()));
                    }
                }
                WalkState::Continue
            })
        });
        drop(send);
        let mut names: Vec<String> = names.into_iter().collect();
        names.sort_unstable();
        Ok(Self(names))
    }

    pub fn all(&self) -> &[String] {
        &self.0
    }

    /// The best files for what is typed, in which letters may be left out. Every word has to match. A match in
    /// the name of the file comes before one that needs its folders.
    pub fn find(&self, query: &str, limit: usize) -> Vec<NameFound> {
        let query = query.replace('\\', "/");
        if query.trim().is_empty() {
            return Vec::new();
        }
        let own = |name: &str| name.rfind('/').map_or(0, |at| at + 1)..name.len();
        best(&self.0, own, &query, limit)
            .into_iter()
            .map(|found| NameFound { name: self.0[found.index].clone(), marks: found.marks })
            .collect()
    }
}
