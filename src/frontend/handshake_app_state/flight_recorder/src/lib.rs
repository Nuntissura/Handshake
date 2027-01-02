//! The flight recorder page. It reads when it is first shown, when the person asks and when another
//! workspace opens; one reading at a time. A model can follow its click on a button to the result.

use std::time::Instant;

use handshake_app_state_operations::observed::{Channel, Observed, TargetMode};

pub mod events;

pub use events::{Event, Events};

pub const REFRESH_AUTHOR_ID: &str = "flight-recorder.refresh";
pub const RETRY_AUTHOR_ID: &str = "flight-recorder.retry";

pub const CHANNEL: Channel<'static> = Channel {
    effect: "mt036.flight-recorder-load",
    context: "wp-kernel-012-mt-036-v4",
    observer: "flight-recorder.action-completion",
    label: "Flight Recorder action completion",
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Button {
    Refresh,
    Retry,
}

impl Button {
    pub fn author_id(self) -> &'static str {
        match self {
            Self::Refresh => REFRESH_AUTHOR_ID,
            Self::Retry => RETRY_AUTHOR_ID,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Act {
    /// The page is on the screen.
    Show,
    /// The person opened the page from a menu: read again.
    Open,
    Press(Button),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ask {
    pub turn: u64,
    pub workspace: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answer {
    pub turn: u64,
    pub result: Result<Events, String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Shown {
    #[default]
    Nothing,
    Loading,
    Events(Events),
    Failed(String),
}

/// What happened, for the diagnostics of the host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    Started { turn: u64 },
    Loaded { turn: u64, count: usize },
    Failed { turn: u64, reason_length: usize },
}

#[derive(Debug, Default)]
pub struct Update {
    pub ask: Option<Ask>,
    pub steps: Vec<Step>,
}

#[derive(Debug, Clone, Default)]
pub struct FlightRecorder {
    shown: Shown,
    workspace: String,
    seen: bool,
    wanted: bool,
    turn: u64,
    reading: bool,
    observed: Observed,
    /// The reading that the pressed button waits for. A reading that already ran does not count.
    awaited: Option<u64>,
    /// The verdict is not yet in a tree that the model read: Refresh keeps its meaning and Retry stays away.
    unread: bool,
}

impl FlightRecorder {
    pub fn shown(&self) -> &Shown {
        &self.shown
    }

    pub fn turn(&self) -> u64 {
        self.turn
    }

    /// Call it when an act, an answer or another workspace may be there. It asks for nothing by itself.
    pub fn update(&mut self, now: Instant, acts: Vec<Act>, answers: Vec<Answer>, workspace: &str) -> Update {
        let mut update = Update::default();
        if self.workspace != workspace {
            let mut observed = std::mem::take(&mut self.observed);
            observed.reset();
            *self = Self {
                workspace: workspace.to_owned(),
                seen: self.seen,
                wanted: self.seen,
                turn: self.turn,
                observed,
                ..Self::default()
            };
        }
        for answer in answers {
            if self.reading && answer.turn == self.turn {
                self.finish(answer.result, &mut update);
            }
        }
        for act in acts {
            match act {
                Act::Show => self.wanted |= !std::mem::replace(&mut self.seen, true),
                Act::Open => self.wanted = true,
                Act::Press(button) => {
                    let target = button.author_id();
                    let semantic = semantic(button, self.observed.generation().wrapping_add(1));
                    if self.observed.begin(now, target.to_owned(), semantic) {
                        self.awaited = None;
                        self.unread = false;
                    }
                    self.wanted = true;
                }
            }
        }
        if self.wanted && !self.reading {
            self.wanted = false;
            self.turn += 1;
            self.reading = true;
            self.shown = Shown::Loading;
            if self.observed.is_pending() {
                self.awaited = Some(self.turn);
            }
            update.steps.push(Step::Started { turn: self.turn });
            if self.workspace.trim().is_empty() {
                self.finish(Err("open a workspace to see its events".to_owned()), &mut update);
            } else {
                update.ask = Some(Ask { turn: self.turn, workspace: self.workspace.clone() });
            }
        }
        update
    }

    /// The tree with the verdict was given out.
    pub fn verdict_was_read(&mut self) {
        self.unread = false;
    }

    /// Retry waits until its failure was read, else a model takes the new button for the one it pressed.
    pub fn offers_retry(&self) -> bool {
        matches!(self.shown, Shown::Failed(_))
            && !(self.unread && self.observed.target() == Some(RETRY_AUTHOR_ID))
    }

    pub fn declaration(&self, button: Button) -> Option<String> {
        let own = semantic(button, self.observed.generation().wrapping_add(1));
        match button {
            Button::Retry => self.observed.declare(&CHANNEL, TargetMode::Transient, &own),
            Button::Refresh if self.observed.is_pending() || self.unread => {
                let bound = self.observed.semantic().filter(|_| self.observed.target() == Some(REFRESH_AUTHOR_ID))?;
                self.observed.declare(&CHANNEL, TargetMode::Persistent, bound)
            }
            Button::Refresh => self.observed.declare(&CHANNEL, TargetMode::Persistent, &own),
        }
    }

    pub fn observer_value(&self) -> Option<String> {
        self.observed.observer_value(&CHANNEL)
    }

    fn finish(&mut self, result: Result<Events, String>, update: &mut Update) {
        self.reading = false;
        let (turn, awaited) = (self.turn, self.awaited == Some(self.turn));
        match result {
            Ok(events) => {
                if awaited {
                    self.unread = self.observed.applied(
                        serde_json::json!({
                            "request_generation": turn,
                            "row_count": events.shown.len(),
                            "quarantined_count": events.damaged.len(),
                            "load_state": "loaded",
                        })
                        .to_string(),
                    );
                }
                update.steps.push(Step::Loaded { turn, count: events.shown.len() });
                self.shown = Shown::Events(events);
            }
            Err(reason) => {
                if awaited {
                    let detail =
                        serde_json::json!({ "request_generation": turn, "load_state": "failed", "error": reason });
                    self.unread = self.observed.failed(reason.clone(), Some(detail.to_string()));
                }
                update.steps.push(Step::Failed { turn, reason_length: reason.len() });
                self.shown = Shown::Failed(reason);
            }
        }
    }
}

fn semantic(button: Button, generation: u64) -> String {
    serde_json::json!({
        "action": match button { Button::Refresh => "refresh", Button::Retry => "retry" },
        "target": button.author_id(),
        "next_action_generation": generation,
    })
    .to_string()
}
