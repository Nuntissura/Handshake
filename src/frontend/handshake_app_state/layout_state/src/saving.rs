//! Loading and storing the window layout of the open workspace.
//!
//! The layout is loaded when its workspace opens. Until the backend has said what is stored nothing is saved, because
//! that would replace it unseen. After that every difference with the last layout is a change, and it is stored a moment
//! after the last one. The layout itself is a document that only the host reads.

use std::time::{Duration, Instant};

use serde_json::Value;

/// How long after the last change the layout is stored, so that a drag is one save.
pub const SAVE_DELAY: Duration = Duration::from_millis(600);
/// How long a load or save that did not reach the backend waits for the next try.
const RETRY_DELAY: Duration = Duration::from_secs(5);
/// How often a save that did not reach the backend is repeated at once.
const REPEATS: u32 = 3;

/// A call to the backend. The host carries it out and gives its [`Answer`] to the next update.
#[derive(Clone, Debug, PartialEq)]
pub enum Request {
    Load { workspace: String, generation: u64 },
    Save { workspace: String, layout: Value },
}

#[derive(Clone, Debug, PartialEq)]
pub enum Answer {
    /// `None` when nothing is stored yet. An error when the backend did not say.
    Loaded { generation: u64, result: Result<Option<Value>, String> },
    Saved { workspace: String, layout: Value, result: Result<(), SaveError> },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SaveError {
    Unreached(String),
    /// This layout is not taken, or not from this person. The same save would be refused again.
    Refused(String),
}

/// What the host sees this moment.
pub struct Inputs<'a> {
    pub workspace: &'a str,
    /// The layout as it is on the screen.
    pub layout: Value,
    /// A change that `layout` may not show.
    pub announced: bool,
    /// The person or a model is using the window.
    pub in_use: bool,
    /// Whether the backend can be asked again: it answers, and the workspace is open there.
    pub may_ask: bool,
}

/// A layout to put on the screen. The host calls [`LayoutSaving::shown`] when that is done.
#[derive(Clone, Debug, PartialEq)]
pub struct Stored {
    /// `None` when nothing is stored yet: what is on the screen stays.
    pub layout: Option<Value>,
    /// The window was changed before this came, and that has to be stored with it.
    pub changed: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WakeReason {
    /// A load without an answer is tried again.
    Load,
    /// The last change is long enough ago to store it, or a save is tried again.
    Save,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Wake {
    pub after: Duration,
    pub reason: WakeReason,
}

#[derive(Debug, Default)]
pub struct Update {
    pub stored: Option<Stored>,
    pub request: Option<Request>,
    /// When the next update must come, even if nothing else happens. An [`Answer`] needs an update as well.
    pub wake: Option<Wake>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum Load {
    #[default]
    Wanted,
    Asked,
    /// The backend did not answer.
    RetryAt(Instant),
    Known,
}

#[derive(Debug, Default)]
pub struct LayoutSaving {
    workspace: String,
    /// Counts the loads, so that an answer for an earlier workspace is known.
    generation: u64,
    load: Load,
    /// Before the stored layout is known: whether somebody used the window, and whether that changed it.
    used: bool,
    changed: bool,
    /// The layout as it was settled last. A difference with it is a change.
    settled: Option<Value>,
    save_at: Option<Instant>,
    saving: bool,
    repeats: u32,
    save_failed: bool,
    /// The last layout the backend is known to have, with its workspace.
    last_good: Option<(String, Value)>,
}

impl LayoutSaving {
    /// Whether it is known what is stored.
    pub fn is_known(&self) -> bool {
        self.load == Load::Known
    }

    /// Whether the stored layout could not be loaded so far.
    pub fn load_failed(&self) -> bool {
        matches!(self.load, Load::RetryAt(_))
    }

    /// Whether the last save did not go through. It stays until one does.
    pub fn save_failed(&self) -> bool {
        self.save_failed
    }

    /// The person wants what is on the screen in place of the stored layout, also if that is still being loaded.
    pub fn replace_stored(&mut self, now: Instant) {
        self.load = Load::Known;
        self.generation = self.generation.wrapping_add(1);
        self.save_at = Some(now + SAVE_DELAY);
        self.repeats = 0;
    }

    pub fn update(&mut self, now: Instant, inputs: Inputs<'_>, answers: Vec<Answer>) -> Update {
        let mut update = Update::default();
        let Inputs { workspace, layout, announced, in_use, may_ask } = inputs;
        if self.workspace != workspace {
            *self = Self {
                workspace: workspace.to_owned(),
                generation: self.generation.wrapping_add(1),
                settled: Some(layout.clone()),
                saving: self.saving,
                save_failed: self.save_failed,
                last_good: self.last_good.take(),
                ..Self::default()
            };
        } else if self.is_known() {
            if self.differs(&layout) || announced {
                self.settled = Some(layout.clone());
                self.save_at = Some(now + SAVE_DELAY);
                self.repeats = 0;
            }
        } else {
            self.used |= in_use;
            self.changed |= self.used && self.differs(&layout);
            self.settled = Some(layout.clone());
        }
        for answer in answers {
            match answer {
                Answer::Loaded { generation, result } if generation == self.generation => {
                    update.stored = self.loaded(now, result);
                }
                Answer::Loaded { .. } => {}
                Answer::Saved { workspace, layout, result } => self.saved(now, workspace, layout, result),
            }
        }
        let asks = match self.load {
            Load::Wanted => true,
            Load::RetryAt(at) => at <= now && may_ask,
            Load::Asked | Load::Known => false,
        };
        if asks && !self.workspace.is_empty() {
            self.load = Load::Asked;
            self.generation = self.generation.wrapping_add(1);
            update.request = Some(Request::Load { workspace: self.workspace.clone(), generation: self.generation });
        } else if update.stored.is_none() && !self.saving && self.is_known() && self.save_at.is_some_and(|at| at <= now) {
            self.save_at = None;
            self.saving = true;
            update.request = Some(Request::Save { workspace: self.workspace.clone(), layout });
        }
        update.wake = match (self.load, self.save_at) {
            // Without a backend there is nothing to wait for: its return wakes the host.
            (Load::RetryAt(at), _) if may_ask => Some((at, WakeReason::Load)),
            (Load::Known, Some(at)) if !self.saving => Some((at, WakeReason::Save)),
            _ => None,
        }
        .map(|(at, reason)| Wake { after: at.saturating_duration_since(now), reason });
        update
    }

    fn differs(&self, layout: &Value) -> bool {
        self.settled.as_ref().is_some_and(|settled| settled != layout)
    }

    fn loaded(&mut self, now: Instant, result: Result<Option<Value>, String>) -> Option<Stored> {
        let changed = self.changed;
        match result {
            Ok(layout) => {
                self.load = Load::Known;
                (self.used, self.changed) = (false, false);
                Some(Stored { layout, changed })
            }
            Err(_) => {
                self.load = Load::RetryAt(now + RETRY_DELAY);
                self.used = true;
                // The layout this app stored or loaded before serves meanwhile, if the person did nothing yet.
                let layout = self.last_good().filter(|_| !changed)?;
                Some(Stored { layout: Some(layout), changed })
            }
        }
    }

    /// The last layout the backend is known to have for the open workspace, for a host that cannot read the stored one.
    pub fn last_good(&self) -> Option<Value> {
        self.last_good.as_ref().filter(|(workspace, _)| *workspace == self.workspace).map(|(_, layout)| layout.clone())
    }

    /// The host has put a [`Stored`] on the screen, which now shows `layout`. `read` is the stored document if it could
    /// be read. `changed` says that something of the earlier window is in it.
    pub fn shown(&mut self, now: Instant, layout: Value, read: Option<Value>, changed: bool) {
        if let Some(read) = read {
            self.last_good = Some((self.workspace.clone(), read));
        }
        self.settled = Some(layout);
        if changed {
            if self.is_known() {
                self.save_at = Some(now + SAVE_DELAY);
            } else {
                self.changed = true;
            }
        }
    }

    fn saved(&mut self, now: Instant, workspace: String, layout: Value, result: Result<(), SaveError>) {
        self.saving = false;
        let open = self.workspace == workspace;
        match result {
            Ok(()) => {
                self.save_failed = false;
                self.repeats = 0;
                self.last_good = Some((workspace, layout));
            }
            Err(SaveError::Refused(_)) => self.save_failed = true,
            Err(SaveError::Unreached(_)) => {
                let wait = if self.repeats < REPEATS { Duration::ZERO } else { RETRY_DELAY };
                self.save_failed |= self.repeats >= REPEATS;
                self.repeats = self.repeats.saturating_add(1);
                // A newer change has its own time already.
                if open && self.save_at.is_none() {
                    self.save_at = Some(now + wait);
                }
            }
        }
    }

    /// The change that still has to go out, for a host that cannot wait for another update. The backend takes it only
    /// while the workspace is open. The answer goes to the next update, if there is one.
    pub fn take_waiting(&mut self, layout: Value, announced: bool) -> Option<Request> {
        if self.workspace.is_empty() || !self.is_known() {
            return None;
        }
        let changed = announced || self.differs(&layout);
        if self.save_at.take().is_none() && !changed {
            return None;
        }
        self.settled = Some(layout.clone());
        self.saving = true;
        Some(Request::Save { workspace: self.workspace.clone(), layout })
    }
}
