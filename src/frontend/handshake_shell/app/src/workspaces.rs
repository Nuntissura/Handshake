//! The workspaces of the signed-in person: the list, and the one that is open.

use std::time::{Duration, Instant};

use handshake_app_state_workspace::list::FetchState;
use handshake_app_state_workspace::{Answer, Ask, Choice, Conditions, Effect, Opening, ProjectItem, Seen, WorkspaceList};

use crate::seen::Waiting;
use crate::work::{Message, Work};

pub(crate) struct Workspaces {
    pub(crate) list: WorkspaceList,
    pub(crate) opening: Opening,
    /// The workspace that the window shows, open or not.
    pub(crate) shown: String,
    /// Which reading of the list counts.
    asked: u64,
    pub(crate) waits: Waits,
}

/// The time between an answer that the workspace is not open and a new beginning: the backend can have lost the first.
const SETTLES_WITHIN: Duration = Duration::from_secs(10);
/// The pause before a new beginning. It doubles each time.
const FIRST_PAUSE: Duration = Duration::from_secs(3);
const LONGEST_PAUSE: Duration = Duration::from_secs(30);

/// Since when the person waits, and when everything is asked anew.
#[derive(Default)]
pub(crate) struct Waits {
    since: Option<Instant>,
    /// The first answer that the workspace is not open.
    unsettled: Option<Instant>,
    again_at: Option<Instant>,
    tries: u32,
}

impl Default for Workspaces {
    fn default() -> Self {
        Self {
            list: WorkspaceList::new(Vec::new(), ""),
            opening: Opening::default(),
            shown: String::new(),
            asked: 0,
            waits: Waits::default(),
        }
    }
}

impl Workspaces {
    /// For the next account.
    pub(crate) fn following(before: &Self) -> Self {
        Self { opening: Opening::following(&before.opening), asked: before.asked + 1, ..Self::default() }
    }
}

/// From its parts, so that the opening itself can be changed meanwhile.
macro_rules! conditions {
    ($work:expr) => {
        Conditions {
            backend_down: $work.backend_down,
            account: $work.account.as_ref(),
            shown: &$work.workspaces.shown,
        }
    };
}

impl Work {
    pub(crate) fn workspace_is_open(&self) -> bool {
        self.workspaces.opening.is_open(conditions!(self))
    }

    /// What the window says while no workspace is open.
    pub(crate) fn workspace_line(&self) -> (String, Option<String>) {
        let Workspaces { opening, list, waits, .. } = &self.workspaces;
        let (line, details) = handshake_app_state_workspace::choice::line(opening, list, conditions!(self), false);
        let fails = opening.error().is_some() && opening.has_request() || waits.again_at.is_some();
        if self.backend_down || !fails {
            return (line, details);
        }
        let reads = matches!(list.fetch_state(), FetchState::Error(_));
        let what = if reads { "The list of your workspaces did not come" } else { "The workspace is not open" };
        (format!("{what} yet. Handshake keeps trying by itself."), details)
    }

    /// Since when the person waits for a workspace, and when everything is asked anew.
    pub(crate) fn waiting(&self) -> Option<Waiting> {
        let waits = &self.workspaces.waits;
        waits.since.map(|since| Waiting { since, again_at: waits.again_at })
    }

    /// Asks anew what does not come, so that waiting always ends. Gives when it has to be called again.
    fn end_waiting(&mut self, now: Instant) -> Option<Duration> {
        let Workspaces { opening, list, .. } = &self.workspaces;
        let (reads, no_list) =
            (*list.fetch_state() == FetchState::Loading, matches!(list.fetch_state(), FetchState::Error(_)));
        let (asks, failed) = (opening.has_request(), opening.error().is_some());
        let signed_in = self.account.as_ref().is_some_and(|account| account.is_active());
        let waits_for_it = signed_in && !self.workspace_is_open() && (reads || no_list || asks || failed);
        let waits = &mut self.workspaces.waits;
        if !waits_for_it {
            *waits = Waits::default();
            return None;
        }
        waits.since.get_or_insert(now);
        let is_lost = waits.unsettled.is_some_and(|since| now.duration_since(since) >= SETTLES_WITHIN);
        // While the backend is away it is watched, and what waits goes on once it is back.
        if self.backend_down {
            (waits.unsettled, waits.again_at) = (None, None);
            return None;
        }
        if !(is_lost || no_list || failed && !asks) {
            waits.again_at = None;
            return waits.unsettled.map(|since| (since + SETTLES_WITHIN).saturating_duration_since(now));
        }
        let pause = (FIRST_PAUSE * 2_u32.saturating_pow(waits.tries.min(8))).min(LONGEST_PAUSE);
        let at = *waits.again_at.get_or_insert(now + pause);
        if at > now {
            return Some(at - now);
        }
        waits.tries += 1;
        self.try_again();
        None
    }

    /// Forgets the opening that did not end, and begins anew.
    pub(crate) fn try_again(&mut self) {
        let waits = &mut self.workspaces.waits;
        (waits.unsettled, waits.again_at) = (None, None);
        if self.workspace_is_open() {
            return;
        }
        if self.workspaces.list.projects().is_empty() {
            return self.read_workspaces();
        }
        let shown = self.workspaces.shown.clone();
        let mut chosen = self.workspaces.opening.backend_restarted(&shown);
        if chosen.is_empty() {
            chosen.push(self.workspaces.list.active_id().to_owned());
        }
        self.choose_all(chosen);
        // What the backend refused meanwhile goes out again once the workspace is open.
        self.workspaces.opening.mark_backend_lost();
    }

    /// In this order. A later one waits behind the first that is on its way.
    fn choose_all(&mut self, chosen: Vec<String>) {
        for workspace in chosen {
            self.open_workspace(&workspace);
            if !self.workspaces.opening.has_request() {
                break;
            }
        }
    }

    pub(crate) fn read_workspaces(&mut self) {
        self.workspaces.list.set_loading();
        self.workspaces.asked += 1;
        let asked = self.workspaces.asked;
        let (backend, account) = (self.backend.clone(), self.account.clone());
        self.ask(async move {
            Message::Workspaces { asked, list: handshake_backend_workspaces::list(&backend, account).await }
        });
    }

    pub(crate) fn take_workspaces(&mut self, asked: u64, list: Result<Vec<ProjectItem>, String>) {
        if asked != self.workspaces.asked {
            return;
        }
        let projects = match list {
            Ok(projects) => projects,
            Err(error) => return self.workspaces.list.apply_fetch_error(error),
        };
        self.workspaces.list.apply_fetched(projects);
        let chosen = self.workspaces.list.active_id().to_owned();
        let known = self.workspaces.list.projects().iter().any(|project| project.id == chosen);
        if known && !self.workspace_is_open() {
            self.open_workspace(&chosen);
        }
    }

    pub(crate) fn open_workspace(&mut self, workspace: &str) {
        if self.workspaces.opening.choose(conditions!(self), workspace) != Choice::Ready {
            return;
        }
        let Some(account) = self.account.clone() else { return };
        // The backend takes settings and layout only while their workspace is open.
        self.store_waiting();
        let ask = self.workspaces.opening.start(uuid::Uuid::new_v4(), account, workspace);
        self.send_opening(ask);
    }

    fn send_opening(&self, ask: Ask) {
        let backend = self.backend.clone();
        self.ask(async move { Message::Opening(handshake_backend_workspaces::open(&backend, ask).await) });
    }

    /// Gives when it has to be called again although nothing happens.
    pub(crate) fn drive_workspaces(&mut self, now: Instant, answers: Vec<Answer>) -> Option<Duration> {
        if answers.iter().any(|answer| answer.seen != Ok(Seen::Ready)) {
            self.workspaces.waits.unsettled.get_or_insert(now);
        }
        for effect in self.workspaces.opening.update(conditions!(self), answers) {
            match effect {
                Effect::Ask(ask) => self.send_opening(ask),
                Effect::Choose(chosen) => self.choose_all(chosen),
                Effect::Opened { binding, send_again } => {
                    self.workspaces.list.set_active_id(&binding.workspace);
                    self.show_workspace(&binding.workspace);
                    if send_again {
                        self.retry_waiting();
                    }
                }
            }
        }
        self.end_waiting(now)
    }
}
