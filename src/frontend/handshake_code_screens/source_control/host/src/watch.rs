//! Looks from time to time whether something changed on disk, and follows what Git says.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use handshake_git::{Answer, Read};
use handshake_source_control_screen::{News, OutputLine};

use crate::calls::{Place, LOOK};
use crate::Shared;

const EVERY: Duration = Duration::from_secs(5);
/// Repositories are searched on disk, so that is done less often.
const SEARCH_EVERY: Duration = Duration::from_secs(30);
/// How long the backend waits for something new while Git works.
const FOLLOW: Duration = Duration::from_secs(5);
/// Between two looks at a Git that says much.
const BREATH: Duration = Duration::from_millis(200);
const TIME_EVERY: Duration = Duration::from_secs(10);
const KEPT_LINES: usize = 1000;
/// Of this many changed files it is seen when they are saved again.
const WATCHED_FILES: usize = 500;

/// What a repository looked like: its answers, and when its changed files were saved.
type Seen = (Vec<Answer>, Vec<Option<SystemTime>>);

#[derive(Default)]
struct Watch {
    place: Option<Place>,
    searched: Option<Instant>,
    looked: Option<Instant>,
    timed: Option<Instant>,
    /// The folders of the window that the backend knows.
    told: Vec<PathBuf>,
    opened: Vec<handshake_source_control_screen::Folder>,
    repositories: Vec<PathBuf>,
    seen: HashMap<PathBuf, Seen>,
    trouble: Option<String>,
    /// Of the lines of Git that were read.
    next: u64,
}

fn due(last: Option<Instant>, every: Duration) -> bool {
    last.is_none_or(|last| last.elapsed() >= every)
}

pub(crate) async fn watch(shared: Arc<Shared>) {
    let mut watch = Watch::default();
    loop {
        let (place, busy, wants_time) = shared.now(|now| (now.place.clone(), !now.running.is_empty(), now.wants_time));
        if watch.place != place {
            if watch.place.is_some() {
                shared.tell(News::Folders { opened: Vec::new(), repositories: Vec::new() });
            }
            watch = Watch { place, ..Watch::default() };
        }
        let asked = if watch.place.is_some() {
            watch.follow(&shared, if busy { FOLLOW } else { Duration::ZERO }).await;
            watch.search(&shared).await;
            watch.look(&shared).await;
            if wants_time && due(watch.timed, TIME_EVERY) {
                watch.timed = Some(Instant::now());
                shared.tell(News::Time);
            }
            tokio::time::timeout(if busy { BREATH } else { EVERY }, shared.look.notified()).await.is_ok()
        } else {
            // Signing in wakes the window, which then asks for a look.
            shared.look.notified().await;
            true
        };
        if asked {
            watch.searched = None;
        }
    }
}

impl Watch {
    async fn search(&mut self, shared: &Shared) {
        let Some(place) = self.place.clone().filter(|_| due(self.searched, SEARCH_EVERY)) else { return };
        let first = self.opened.is_empty() && self.trouble.is_none() && self.looked.is_none();
        self.searched = Some(Instant::now());
        // Only when they belong to the place that is looked at.
        let in_window = shared.now(|now| now.opened.clone().filter(|_| now.place.as_ref() == Some(&place)));
        if let Some(in_window) = in_window.filter(|folders| *folders != self.told) {
            let closed: Vec<PathBuf> = self.told.iter().filter(|one| !in_window.contains(one)).cloned().collect();
            match place.open_and_close(&in_window, &closed).await {
                Ok(()) => self.told = in_window,
                Err(why) if self.trouble.as_ref() != Some(&why) => {
                    self.trouble = Some(why.clone());
                    return shared.tell(News::Trouble(why));
                }
                Err(_) => return,
            }
        }
        let found = match place.folders().await {
            Ok(opened) => place.repositories().await.map(|repositories| (opened, repositories)),
            Err(error) => Err(error),
        };
        match found {
            Ok((opened, repositories)) => {
                let trouble = self.trouble.take().is_some();
                if first || trouble || opened != self.opened || repositories != self.repositories {
                    self.seen.retain(|root, _| repositories.contains(root));
                    (self.opened, self.repositories) = (opened.clone(), repositories.clone());
                    shared.tell(News::Folders { opened, repositories });
                }
            }
            Err(error) if self.trouble.as_ref() != Some(&error.reason) => {
                self.trouble = Some(error.reason.clone());
                shared.tell(News::Trouble(error.reason));
            }
            Err(_) => {}
        }
    }

    async fn look(&mut self, shared: &Shared) {
        let Some(place) = self.place.clone().filter(|_| due(self.looked, EVERY)) else { return };
        self.looked = Some(Instant::now());
        for root in self.repositories.clone() {
            // The screen shows by itself why it cannot read a repository.
            let (Ok(status), Ok(state)) = (place.look(&root, Read::Status).await, place.look(&root, Read::State).await) else {
                continue;
            };
            let saved = saved(&root, &status).await;
            let now = (vec![status, state], saved);
            let before = self.seen.insert(root.clone(), now);
            if before.is_some_and(|before| self.seen.get(&root) != Some(&before)) {
                shared.tell(News::Changed(root));
            }
        }
    }

    /// Takes the new lines of Git, and what it says about requests that run.
    async fn follow(&mut self, shared: &Shared, wait: Duration) {
        let Some(place) = self.place.clone() else { return };
        let Ok(activity) = place.activity(self.next, wait).await else { return };
        self.next = activity.next;
        let mut output = Vec::new();
        for line in activity.lines.into_iter().filter(|line| line.run.as_deref() != Some(LOOK)) {
            let name = line.folder.file_name().unwrap_or(line.folder.as_os_str()).to_string_lossy();
            let text = format!("{name}> {} ({} ms)", line.command, line.millis);
            output.push(OutputLine { text, worked: line.worked });
            let said = line.said.lines().filter(|said| !said.trim().is_empty());
            output.extend(said.map(|said| OutputLine { text: format!("    {said}"), worked: line.worked }));
        }
        let said = shared.now(|now| {
            if now.place.as_ref() == Some(&place) {
                now.output.append(&mut output);
                let many = now.output.len().saturating_sub(KEPT_LINES);
                now.output.drain(..many);
            }
            let said = activity.running.into_iter().filter(|(_, text)| !text.is_empty());
            said.filter_map(|(run, text)| Some((*now.running.get(&run)?, text))).collect::<Vec<_>>()
        });
        said.into_iter().for_each(|(ticket, text)| shared.tell(News::Said(ticket, text)));
    }
}

/// A file that was changed already has the same state after it is saved again; its time tells.
async fn saved(root: &Path, status: &Answer) -> Vec<Option<SystemTime>> {
    let Answer::Status(status) = status else { return Vec::new() };
    let files: Vec<PathBuf> = status.entries.iter().take(WATCHED_FILES).map(|entry| root.join(&entry.path)).collect();
    let times = move || files.iter().map(|file| file.metadata().and_then(|file| file.modified()).ok()).collect();
    tokio::task::spawn_blocking(times).await.unwrap_or_default()
}
