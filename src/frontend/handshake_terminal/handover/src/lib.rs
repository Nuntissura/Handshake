//! Who types in the terminal of a model.
//!
//! A person watches it, takes it over and gives it back. The backend decides and records; this crate keeps the app to
//! what the backend confirmed. Typing is possible only between a confirmed and recorded takeover and the next change
//! of hands, and only with the number of that turn, so that no key of an earlier turn arrives later. No calls here.

use serde::Deserialize;

/// What this person may do with the terminals of a model.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct Rights {
    pub watch: bool,
    pub take_over: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Holder {
    Model,
    /// This sign-in.
    You,
    /// Another person, or the same one at another computer; by name.
    Person(String),
}

/// The state of a terminal as the backend tells it.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Hands {
    pub holder: Holder,
    /// Goes up with every change of hands.
    pub turn: u64,
    /// The record of the last change. Without one it was not recorded.
    #[serde(default)]
    pub record: Option<String>,
}

/// What to ask of the backend.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Request {
    /// Refused by the backend when the turn is no longer this one.
    TakeOver {
        turn: u64,
    },
    GiveBack {
        turn: u64,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    NoRightToWatch,
    NoRightToTakeOver,
    /// Another person has it.
    HeldByAnother,
    /// A change of hands is under way.
    Busy,
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::NoRightToWatch => "this account may not watch the terminals of models",
            Self::NoRightToTakeOver => "this account may not take over the terminals of models",
            Self::HeldByAnother => "another person has taken over this terminal",
            Self::Busy => "the terminal is changing hands",
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Watching,
    /// Asked for, not confirmed.
    Taking,
    Holding,
    /// Typing has stopped; the backend has not confirmed yet that the model has it again.
    Returning,
}

#[derive(Debug)]
pub struct Handover {
    rights: Rights,
    hands: Hands,
    phase: Phase,
    /// A request is on its way.
    asked: bool,
}

impl Handover {
    /// Starts as a watcher, also when the backend says that this sign-in has the terminal: that is a leftover, and the
    /// first [`Self::observe`] gives it back.
    pub fn watch(rights: Rights, hands: Hands) -> Result<Self, Refusal> {
        if !rights.watch {
            return Err(Refusal::NoRightToWatch);
        }
        Ok(Self { rights, hands, phase: Phase::Watching, asked: false })
    }

    pub fn phase(&self) -> Phase {
        self.phase
    }

    pub fn holder(&self) -> &Holder {
        &self.hands.holder
    }

    pub fn rights(&self) -> Rights {
        self.rights
    }

    /// The turn to send typed text with. `None` while this person may not type.
    pub fn may_type(&self) -> Option<u64> {
        (self.phase == Phase::Holding).then_some(self.hands.turn)
    }

    pub fn take_over(&mut self) -> Result<Request, Refusal> {
        if !self.rights.take_over {
            return Err(Refusal::NoRightToTakeOver);
        }
        if self.phase != Phase::Watching {
            return Err(Refusal::Busy);
        }
        match self.hands.holder {
            Holder::Model => {}
            Holder::Person(_) => return Err(Refusal::HeldByAnother),
            Holder::You => return Err(Refusal::Busy),
        }
        self.phase = Phase::Taking;
        self.asked = true;
        Ok(Request::TakeOver { turn: self.hands.turn })
    }

    /// Typing stops at once. `None` when there is nothing to give back. Also for when the person closes the view.
    pub fn give_back(&mut self) -> Option<Request> {
        match self.phase {
            Phase::Holding => Some(self.hand_back()),
            // The takeover may still succeed; the answer then gives it back.
            Phase::Taking => {
                self.phase = Phase::Returning;
                None
            }
            Phase::Watching | Phase::Returning => None,
        }
    }

    fn hand_back(&mut self) -> Request {
        self.phase = Phase::Returning;
        self.asked = true;
        Request::GiveBack { turn: self.hands.turn }
    }

    /// The request could not be carried out. What the backend did with it shows in the next state it tells.
    pub fn failed(&mut self) {
        self.asked = false;
        if self.phase == Phase::Taking {
            self.phase = Phase::Watching;
        }
    }

    /// The answer to a request arrived, with the state after it.
    pub fn answered(&mut self, hands: Hands) -> Option<Request> {
        self.asked = false;
        self.observe(hands)
    }

    /// The state as the backend tells it with every piece of output. Returns what has to be asked because of it.
    pub fn observe(&mut self, hands: Hands) -> Option<Request> {
        // An answer that was overtaken by a later one.
        if hands.turn < self.hands.turn {
            return None;
        }
        self.hands = hands;
        if self.hands.holder != Holder::You {
            // While asking, this is still the state from before.
            if !(self.asked && matches!(self.phase, Phase::Taking | Phase::Returning)) {
                self.phase = Phase::Watching;
            }
            return None;
        }
        let recorded = self.hands.record.as_ref().is_some_and(|record| !record.is_empty());
        match self.phase {
            Phase::Taking | Phase::Holding if recorded && self.rights.take_over => {
                self.phase = Phase::Holding;
                None
            }
            // Not wanted, not recorded or no longer allowed: the model gets it back.
            _ if !self.asked => Some(self.hand_back()),
            _ => None,
        }
    }

    /// The person's rights changed. Without the right to take over, a held terminal goes back.
    pub fn set_rights(&mut self, rights: Rights) -> Option<Request> {
        self.rights = rights;
        if rights.take_over && rights.watch {
            None
        } else {
            self.give_back()
        }
    }
}
