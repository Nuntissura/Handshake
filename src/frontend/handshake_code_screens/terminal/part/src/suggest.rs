//! The list of suggestions under the cursor. It is made on another thread, because it reads a folder.

use std::sync::{Arc, Mutex, OnceLock};

use handshake_terminal_panel::suggest::{Programs, Suggestion};
use handshake_terminal_panel::{TerminalId, Terminals};
use tokio::runtime::Handle;

use crate::door::Door;

const MOST: usize = 10;

/// What was typed when they were made, and the suggestions.
type Made = (String, Vec<Suggestion>);

pub(crate) struct Suggestions {
    pub terminal: TerminalId,
    asked_for: Option<String>,
    made: Arc<Mutex<Option<Made>>>,
    pub shown: Vec<Suggestion>,
    pub at: usize,
}

impl Suggestions {
    pub fn new(terminal: TerminalId) -> Self {
        Self { terminal, asked_for: None, made: Arc::default(), shown: Vec::new(), at: 0 }
    }

    /// Follows what is typed. False: there is nothing to suggest any more.
    pub fn update(&mut self, terminals: &Terminals, runtime: &Handle, programs: &Arc<OnceLock<Programs>>, door: &Door) -> bool {
        let Some(typed) = terminals.with_screen(self.terminal, |screen| screen.typed()).flatten() else {
            return false;
        };
        let made = self.made.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).take();
        if let Some((_, shown)) = made.filter(|(of, _)| *of == typed) {
            (self.shown, self.at) = (shown, 0);
            if self.shown.is_empty() {
                return false;
            }
        }
        if self.asked_for.as_ref() != Some(&typed) {
            // Those of an earlier text would put the wrong thing in the line.
            self.shown.clear();
            self.asked_for = Some(typed.clone());
            let Some(job) = terminals.suggestions(self.terminal) else {
                return false;
            };
            let (made, programs, door) = (self.made.clone(), programs.clone(), door.clone());
            runtime.spawn_blocking(move || {
                let shown = job.run(programs.get_or_init(Programs::read), MOST);
                *made.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some((typed, shown));
                door.wake();
            });
        }
        true
    }

    pub fn step(&mut self, back: bool) {
        let count = self.shown.len().max(1);
        self.at = if back { (self.at + count - 1) % count } else { (self.at + 1) % count };
    }
}
