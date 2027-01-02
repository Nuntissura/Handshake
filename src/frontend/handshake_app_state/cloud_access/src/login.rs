//! Logging in with the program of a provider, which the backend runs: its prompt is shown here and the answer goes back.
//! There is one login at a time, and one that started after the settings changed is stopped again.

use std::time::{Duration, Instant};

use zeroize::Zeroizing;

use crate::takes_login;

const POLL: Duration = Duration::from_millis(500);

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Stage {
    /// Started, and the program has printed nothing yet.
    #[default]
    Pending,
    /// The program has printed something and still runs.
    AwaitingInput,
    Succeeded,
    Failed,
    TimedOut,
    Cancelled,
}

impl Stage {
    pub fn from_wire(value: &str) -> Option<Self> {
        Some(match value {
            "pending" => Self::Pending,
            "awaiting_input" => Self::AwaitingInput,
            "succeeded" => Self::Succeeded,
            "failed" => Self::Failed,
            "timed_out" => Self::TimedOut,
            "cancelled" => Self::Cancelled,
            _ => return None,
        })
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Pending => "Starting the provider's login…",
            Self::AwaitingInput => "Waiting for you — read the prompt below and answer it here.",
            Self::Succeeded => "Login finished successfully.",
            Self::Failed => "The provider's login exited with an error.",
            Self::TimedOut => "Login timed out and was stopped.",
            Self::Cancelled => "Login stopped.",
        }
    }

    pub const fn is_over(self) -> bool {
        !matches!(self, Self::Pending | Self::AwaitingInput)
    }
}

/// What the backend says about one login.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Session {
    pub id: String,
    pub stage: Stage,
    /// What the program printed, without control codes.
    pub transcript: String,
}

/// Has no `Debug`, because it may hold an answer that is a secret.
#[derive(Default)]
pub struct Panel {
    pub provider: String,
    pub label: String,
    /// Empty until the backend answers the start.
    session: String,
    pub stage: Stage,
    pub transcript: String,
    pub typed: Zeroizing<String>,
    pub error: Option<String>,
}

impl Panel {
    /// Whether the program runs or is being started.
    pub fn is_live(&self) -> bool {
        !self.stage.is_over() && !(self.session.is_empty() && self.error.is_some())
    }
}

/// Has no `Debug`, for the same reason.
pub enum Act {
    Start { provider: String },
    Send,
    Stop,
    Close,
    /// The settings closed or moved to another window: what was asked before this no longer counts.
    SettingsMoved,
}

pub enum Ask {
    Start { turn: u64, provider: String },
    Poll { turn: u64, session: String },
    Send { turn: u64, session: String, text: Zeroizing<String> },
    Cancel { turn: u64, session: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Start,
    Poll,
    Send,
    Cancel,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answer {
    pub turn: u64,
    pub kind: Kind,
    pub result: Result<Session, ()>,
}

#[derive(Debug, Clone, Copy)]
pub struct Inputs<'a> {
    pub now: Instant,
    pub shown: bool,
    pub signed_in: bool,
    /// The providers with their names.
    pub rows: &'a [crate::providers::LoginRow],
}

#[derive(Default)]
pub struct Update {
    pub asks: Vec<Ask>,
    pub changed: bool,
    /// Whether each act was taken up, in their order.
    pub accepted: Vec<bool>,
    /// A login is over, so the list of providers is out of date.
    pub ended: bool,
    /// When to come back to read how the login goes on.
    pub wake: Option<Duration>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Starting {
    Wanted,
    /// Stop was pressed, or the settings changed, before the backend named the login.
    Unwanted { settings_moved: bool },
}

#[derive(Default)]
pub struct Login {
    panel: Option<Panel>,
    /// The provider whose start still has to be confirmed.
    confirming: Option<String>,
    note: Option<(String, &'static str)>,
    /// Counts what was sent; an answer to something earlier says nothing any more.
    turn: u64,
    /// The turn of the start that is on its way.
    starting: Option<(u64, Starting)>,
    polling: bool,
    poll_at: Option<Instant>,
}

impl Login {
    pub fn update(&mut self, acts: Vec<Act>, answers: Vec<Answer>, inputs: Inputs<'_>) -> Update {
        let mut update = Update { changed: !(acts.is_empty() && answers.is_empty()), ..Update::default() };
        for answer in answers {
            self.take(answer, inputs.now, &mut update);
        }
        for act in acts {
            let accepted = self.act(act, &inputs, &mut update);
            update.accepted.push(accepted);
        }
        self.poll(&inputs, &mut update);
        update
    }

    fn act(&mut self, act: Act, inputs: &Inputs<'_>, update: &mut Update) -> bool {
        match act {
            Act::Start { provider } => self.start(provider, inputs, update),
            Act::Send => {
                let text = self.panel.as_mut().map(|panel| std::mem::take(&mut panel.typed)).unwrap_or_default();
                self.to_session(inputs, update, |turn, session| Ask::Send { turn, session, text })
            }
            Act::Stop => {
                let Some((_, starting)) = &mut self.starting else {
                    return self.to_session(inputs, update, |turn, session| Ask::Cancel { turn, session });
                };
                if *starting == Starting::Wanted {
                    *starting = Starting::Unwanted { settings_moved: false };
                }
                if let Some(panel) = &self.panel {
                    self.note =
                        Some((panel.provider.clone(), "Stop requested — waiting for the backend session identifier."));
                }
                true
            }
            Act::Close => {
                let over = self.panel.as_ref().is_some_and(|panel| !panel.is_live());
                if over {
                    (self.panel, self.note) = (None, None);
                }
                over
            }
            Act::SettingsMoved => {
                if let Some((_, starting)) = &mut self.starting {
                    *starting = Starting::Unwanted { settings_moved: true };
                } else {
                    self.turn += 1;
                }
                true
            }
        }
    }

    fn start(&mut self, provider: String, inputs: &Inputs<'_>, update: &mut Update) -> bool {
        if !takes_login(&provider) || self.starting.is_some() || self.panel.as_ref().is_some_and(Panel::is_live) {
            return false;
        }
        let label = inputs.rows.iter().find(|row| row.provider == provider).map_or(&provider, |row| &row.label).clone();
        let mut panel = Panel { provider: provider.clone(), label, ..Panel::default() };
        (self.confirming, self.note) = (None, None);
        if !inputs.signed_in {
            panel.error = Some("Account login required — login not started.".to_owned());
            self.panel = Some(panel);
            return false;
        }
        self.panel = Some(panel);
        self.turn += 1;
        self.starting = Some((self.turn, Starting::Wanted));
        update.asks.push(Ask::Start { turn: self.turn, provider });
        true
    }

    fn to_session(
        &mut self,
        inputs: &Inputs<'_>,
        update: &mut Update,
        ask: impl FnOnce(u64, String) -> Ask,
    ) -> bool {
        let Some(panel) = &mut self.panel else { return false };
        if panel.session.is_empty() || panel.stage.is_over() {
            panel.error = Some("No live login session to answer or stop.".to_owned());
            return false;
        }
        if !inputs.signed_in {
            return false;
        }
        self.turn += 1;
        update.asks.push(ask(self.turn, panel.session.clone()));
        true
    }

    fn take(&mut self, answer: Answer, now: Instant, update: &mut Update) {
        if answer.kind == Kind::Poll {
            self.polling = false;
            self.poll_at = Some(now + POLL);
        }
        let mut stop = None;
        if answer.kind == Kind::Start {
            match self.starting {
                Some((turn, starting)) if turn == answer.turn => {
                    self.starting = None;
                    self.note = None;
                    stop = match starting {
                        Starting::Wanted => None,
                        Starting::Unwanted { settings_moved } => Some(settings_moved),
                    };
                }
                _ => return,
            }
        }
        if answer.turn != self.turn {
            return;
        }
        let Some(panel) = &mut self.panel else { return };
        let session = match answer.result {
            Ok(session) => session,
            Err(()) => {
                let error = match answer.kind {
                    Kind::Start => "Could not start the official login — backend unavailable or request rejected.",
                    Kind::Poll => "Login session unavailable.",
                    Kind::Send | Kind::Cancel => "Login request failed — backend unavailable or request rejected.",
                };
                panel.error = Some(error.to_owned());
                return;
            }
        };
        if !panel.session.is_empty() && panel.session != session.id {
            panel.error = Some("CLI login receipt session mismatch.".to_owned());
            return;
        }
        panel.session.clone_from(&session.id);
        (panel.stage, panel.transcript, panel.error) = (session.stage, session.transcript, None);
        if panel.stage.is_over() {
            update.ended = true;
        } else if let Some(settings_moved) = stop {
            if settings_moved {
                panel.error = Some("Settings changed; the previous login is being stopped.".to_owned());
            }
            self.turn += 1;
            update.asks.push(Ask::Cancel { turn: self.turn, session: session.id });
        }
    }

    fn poll(&mut self, inputs: &Inputs<'_>, update: &mut Update) {
        let Some(panel) = self.panel.as_ref().filter(|panel| !panel.session.is_empty() && !panel.stage.is_over()) else {
            return;
        };
        if !inputs.shown || !inputs.signed_in || self.polling {
            return;
        }
        match self.poll_at.and_then(|at| at.checked_duration_since(inputs.now)).filter(|left| !left.is_zero()) {
            Some(left) => update.wake = Some(left),
            None => {
                self.polling = true;
                update.asks.push(Ask::Poll { turn: self.turn, session: panel.session.clone() });
            }
        }
    }

    pub fn panel(&self) -> Option<&Panel> {
        self.panel.as_ref()
    }

    /// For the field in which the answer is typed.
    pub fn panel_mut(&mut self) -> Option<&mut Panel> {
        self.panel.as_mut()
    }

    pub fn note(&self, provider: &str) -> Option<&'static str> {
        self.note.as_ref().filter(|(of, _)| of == provider).map(|(_, note)| *note)
    }

    /// Ask the person first; a login starts the program of another company.
    pub fn confirm(&mut self, provider: Option<String>) {
        self.confirming = provider;
    }

    pub fn confirming(&self) -> Option<&str> {
        self.confirming.as_deref()
    }

    /// The login itself stays: its program still runs and its prompt must remain in reach.
    pub fn clear_typed(&mut self) {
        self.confirming = None;
        if let Some(panel) = &mut self.panel {
            panel.typed = Zeroizing::default();
        }
    }

    pub(crate) fn without_typed(&self) -> Self {
        let panel = self.panel.as_ref().map(|panel| Panel {
            provider: panel.provider.clone(),
            label: panel.label.clone(),
            session: panel.session.clone(),
            stage: panel.stage,
            transcript: panel.transcript.clone(),
            typed: Zeroizing::default(),
            error: panel.error.clone(),
        });
        Self { panel, confirming: self.confirming.clone(), note: self.note.clone(), ..Self::default() }
    }
}
