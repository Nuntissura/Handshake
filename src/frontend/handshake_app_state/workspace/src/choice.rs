//! What the window says while no workspace is open.

use crate::list::{FetchState, WorkspaceList};
use crate::opening::{Conditions, Opening, NOT_READY};

/// What the person can do, in one sentence, and the technical text behind it.
pub fn line(
    opening: &Opening,
    list: &WorkspaceList,
    now: Conditions<'_>,
    setup_required: bool,
) -> (String, Option<String>) {
    let technical = opening.error().map(str::to_owned);
    if now.backend_down {
        return ("Handshake cannot reach its backend at the moment. It keeps trying.".to_owned(), technical);
    }
    if !now.account.is_some_and(|account| account.is_active()) {
        let text = if setup_required { "First-time setup" } else { "Signed out" };
        return (text.to_owned(), technical);
    }
    if let Some(workspace) = opening.being_opened(now) {
        let name = workspace
            .and_then(|id| list.projects().iter().find(|project| project.id == id))
            .map_or("the workspace", |project| project.name.as_str());
        let text = match opening.error() {
            None => format!("Opening {name}, please wait."),
            Some(NOT_READY) => format!(
                "The backend opened {name}, but this window is not ready yet. Handshake keeps trying. \
                 If this stays, close Handshake and open it again."
            ),
            Some(_) => format!(
                "It is not clear yet whether {name} was opened. Handshake keeps asking. \
                 If this stays, close Handshake and open it again."
            ),
        };
        return (text, technical);
    }
    match list.fetch_state() {
        FetchState::Loading => return ("Loading your workspaces, please wait.".to_owned(), technical),
        FetchState::Error(error) => {
            return ("Your workspaces could not be loaded. Choose \"Try again\".".to_owned(), Some(error.clone()))
        }
        FetchState::Idle => {}
    }
    if list.projects().is_empty() {
        return ("Create your first workspace.".to_owned(), technical);
    }
    if technical.is_some() {
        return ("The workspace could not be opened. Choose it again above.".to_owned(), technical);
    }
    ("Choose a workspace above.".to_owned(), None)
}
