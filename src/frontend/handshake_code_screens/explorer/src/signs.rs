//! What others say about the files: the settings of the tree, Git and the problems.

use std::sync::{Arc, Mutex, MutexGuard};

use handshake_app_state_problems::File;
use handshake_code_editor_explorer::View;
use handshake_code_editor_explorer_rules::{Hidden, Nesting};
use handshake_code_editor_folder_search::ALWAYS_HIDDEN;
use handshake_shell_part::PartWaker;
use handshake_source_control::Changes;

#[derive(Default)]
struct Now {
    view: View,
    changes: Vec<Arc<Changes>>,
    problems: Vec<File>,
    /// Goes up with every change.
    number: u64,
    waker: Option<PartWaker>,
}

/// A clone is the same one. Every part that knows something gives it here, from any thread.
#[derive(Clone)]
pub struct Signs(Arc<Mutex<Now>>);

impl Default for Signs {
    /// The tree as the settings start: see `files.exclude` of the catalogue.
    fn default() -> Self {
        // A pattern of our own list that cannot be read would hide nothing.
        let hidden = Hidden::new(ALWAYS_HIDDEN.iter().map(|pattern| (*pattern, None))).unwrap_or_default();
        let view = View {
            hidden,
            nesting: Nesting::default(),
            compact: true,
            hide_ignored: false,
            hidden_from_filter: ALWAYS_HIDDEN.iter().map(|pattern| (*pattern).to_owned()).collect(),
        };
        Self(Arc::new(Mutex::new(Now { view, number: 1, ..Now::default() })))
    }
}

impl Signs {
    fn lock(&self) -> MutexGuard<'_, Now> {
        self.0.lock().unwrap_or_else(|error| error.into_inner())
    }

    fn change(&self, change: impl FnOnce(&mut Now)) {
        let mut now = self.lock();
        change(&mut now);
        now.number += 1;
        let waker = now.waker.clone();
        drop(now);
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    pub fn set_view(&self, view: View) {
        self.change(|now| now.view = view);
    }

    /// Of every repository among the opened folders.
    pub fn set_changes(&self, changes: Vec<Arc<Changes>>) {
        self.change(|now| now.changes = changes);
    }

    pub fn set_problems(&self, problems: Vec<File>) {
        self.change(|now| now.problems = problems);
    }

    pub(crate) fn started(&self, waker: PartWaker) {
        self.lock().waker = Some(waker);
    }

    pub(crate) fn number(&self) -> u64 {
        self.lock().number
    }

    pub(crate) fn view(&self) -> View {
        self.lock().view.clone()
    }

    pub(crate) fn changes_and_problems(&self) -> (Vec<Arc<Changes>>, Vec<File>) {
        let now = self.lock();
        (now.changes.clone(), now.problems.clone())
    }
}
