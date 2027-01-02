//! Breakpoints go along with the text of files that another program changes.

use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use crate::programs::Inner;

const LOOK_EVERY: Duration = Duration::from_secs(1);

pub(crate) async fn files_with_breakpoints(inner: Arc<Inner>) {
    let mut known: HashMap<PathBuf, (Option<SystemTime>, String)> = HashMap::new();
    loop {
        let files: BTreeSet<PathBuf> =
            inner.debugger.breakpoints(|points| points.lines().map(|point| point.file.clone()).collect());
        known.retain(|file, _| files.contains(file));
        for file in files {
            let Ok(about) = tokio::fs::metadata(&file).await else { continue };
            let changed = about.modified().ok();
            if known.get(&file).is_some_and(|(time, _)| *time == changed) {
                continue;
            }
            let Ok(bytes) = tokio::fs::read(&file).await else { continue };
            let text = String::from_utf8_lossy(&bytes).into_owned();
            if let Some((_, before)) = known.get(&file).filter(|(_, before)| *before != text) {
                inner.debugger.change_breakpoints(|points| {
                    points.text_changed(&file, before, &text);
                    points.file_saved(&file);
                });
            }
            known.insert(file, (changed, text));
        }
        tokio::time::sleep(LOOK_EVERY).await;
    }
}
