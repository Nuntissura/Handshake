//! What Git does now and did before, for the progress and the Git output on the screen. It is not stored: receipts are
//! in the ledger, and after a restart of the server this starts empty.

use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use handshake_git::LogLine;
use serde::Serialize;
use tokio::sync::watch;

/// How many commands are kept of one workspace.
const KEPT: usize = 2000;
/// At most this many bytes of what Git said about one command.
const LONGEST: usize = 8 * 1024;
/// How long a question may wait for something new.
const MAX_WAIT: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, Serialize)]
struct Line {
    place: u64,
    at: chrono::DateTime<chrono::Utc>,
    run: Option<String>,
    #[serde(flatten)]
    line: LogLine,
}

#[derive(Debug, Default, Serialize)]
pub(super) struct News {
    lines: Vec<Line>,
    /// What Git said last about each action that runs, by the `run` that came with the request.
    running: BTreeMap<String, String>,
    /// Ask the next time with it.
    next: u64,
}

#[derive(Default)]
struct Kept {
    lines: VecDeque<Line>,
    running: BTreeMap<String, String>,
}

/// Of one account in one workspace.
pub(super) struct Activity {
    kept: Mutex<Kept>,
    /// Counts everything that happened.
    count: watch::Sender<u64>,
}

#[derive(Clone, Default)]
pub(super) struct Activities(Arc<Mutex<HashMap<(String, String), Arc<Activity>>>>);

impl Activities {
    pub(super) fn of(&self, account_id: &str, workspace_id: &str) -> Arc<Activity> {
        let mut all = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let new = || Arc::new(Activity { kept: Mutex::default(), count: watch::Sender::new(0) });
        all.entry((account_id.to_owned(), workspace_id.to_owned())).or_insert_with(new).clone()
    }
}

impl Activity {
    fn kept(&self) -> MutexGuard<'_, Kept> {
        self.kept.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn add(&self, run: Option<String>, line: &LogLine) {
        let mut line = line.clone();
        if line.said.len() > LONGEST {
            let end = (0..=LONGEST).rev().find(|end| line.said.is_char_boundary(*end)).unwrap_or_default();
            line.said.truncate(end);
            line.said.push('…');
        }
        let mut kept = self.kept();
        let place = *self.count.borrow() + 1;
        kept.lines.push_back(Line { place, at: chrono::Utc::now(), run, line });
        if kept.lines.len() > KEPT {
            kept.lines.pop_front();
        }
        self.count.send_replace(place);
    }

    fn change_running(&self, change: impl FnOnce(&mut BTreeMap<String, String>)) {
        let mut kept = self.kept();
        change(&mut kept.running);
        self.count.send_modify(|count| *count += 1);
    }

    /// Everything after `since`. When there is nothing yet, it waits for at most `wait`.
    pub(super) async fn news(&self, since: u64, wait: Duration) -> News {
        let mut count = self.count.subscribe();
        // From before a restart of the server.
        let since = if since > *count.borrow_and_update() { 0 } else { since };
        let _ = tokio::time::timeout(wait.min(MAX_WAIT), count.wait_for(|count| *count > since)).await;
        let kept = self.kept();
        News {
            lines: kept.lines.iter().filter(|line| line.place > since).cloned().collect(),
            running: kept.running.clone(),
            next: *self.count.borrow(),
        }
    }
}

/// An action that is shown as running until this is dropped.
pub(super) struct Running {
    activity: Arc<Activity>,
    run: String,
}

impl Running {
    pub(super) fn start(activity: Arc<Activity>, run: String) -> Self {
        activity.change_running(|running| drop(running.insert(run.clone(), String::new())));
        Self { activity, run }
    }
}

impl Activity {
    pub(super) fn said(&self, run: &str, text: &str) {
        self.change_running(|running| {
            if let Some(said) = running.get_mut(run) {
                *said = text.to_owned();
            }
        });
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.activity.change_running(|running| drop(running.remove(&self.run)));
    }
}
