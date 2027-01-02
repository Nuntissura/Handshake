//! The workspaces of the signed-in person: the list, and the one that is open.

use handshake_app_state_workspace::{Answer, Ask, Choice, Conditions, Effect, Opening, ProjectItem, WorkspaceList};

use crate::work::{Message, Work};

pub(crate) struct Workspaces {
    pub(crate) list: WorkspaceList,
    pub(crate) opening: Opening,
    /// The workspace that the window shows, open or not.
    pub(crate) shown: String,
    /// Which reading of the list counts.
    asked: u64,
}

impl Default for Workspaces {
    fn default() -> Self {
        Self {
            list: WorkspaceList::new(Vec::new(), ""),
            opening: Opening::default(),
            shown: String::new(),
            asked: 0,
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
        let Workspaces { opening, list, .. } = &self.workspaces;
        handshake_app_state_workspace::choice::line(opening, list, conditions!(self), false)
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

    pub(crate) fn drive_workspaces(&mut self, answers: Vec<Answer>) {
        for effect in self.workspaces.opening.update(conditions!(self), answers) {
            match effect {
                Effect::Ask(ask) => self.send_opening(ask),
                // In this order. A later one waits behind the first that is on its way.
                Effect::Choose(chosen) => {
                    for workspace in chosen {
                        self.open_workspace(&workspace);
                        if !self.workspaces.opening.has_request() {
                            break;
                        }
                    }
                }
                Effect::Opened { binding, send_again } => {
                    self.workspaces.list.set_active_id(&binding.workspace);
                    self.show_workspace(&binding.workspace);
                    if send_again {
                        self.retry_waiting();
                    }
                }
            }
        }
    }
}
