use std::sync::{Arc, Mutex};

use handshake_code_editor_helper_process::FolderTrust;
use serde::{Deserialize, Serialize};
use tokio::runtime::Handle;
use tokio::sync::watch;

use crate::breakpoints::{Breakpoints, Changes};
use crate::host::DebugHost;
use crate::lock;
use crate::protocol::Capabilities;
use crate::session::{Session, SessionId, StartRequest};
use crate::state::SessionState;

/// So many ended sessions stay, so that a person can still read their console.
const KEPT_ENDED: usize = 5;
const KEPT_TYPED: usize = 200;

/// An expression that is shown at every stop.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Watch {
    /// Stays the same. Its value is in each session under [`watch_node`](crate::watch_node).
    pub id: u64,
    pub expression: String,
}

/// What to keep between two runs of Handshake.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SavedDebug {
    pub breakpoints: Breakpoints,
    pub watches: Vec<Watch>,
    /// What the person typed in the debug console, oldest first.
    pub typed: Vec<String>,
}

/// All debugging of the editor. Nothing here waits; results appear in the state of the sessions.
pub struct Debugger {
    shared: Arc<Shared>,
}

pub(crate) struct Shared {
    pub(crate) host: Arc<dyn DebugHost>,
    pub(crate) trust: Arc<dyn FolderTrust>,
    pub(crate) runtime: Handle,
    breakpoints: Mutex<Breakpoints>,
    watches: Mutex<Vec<Watch>>,
    typed: Mutex<Vec<String>>,
    sessions: Mutex<Sessions>,
    changes: watch::Sender<u64>,
}

#[derive(Default)]
struct Sessions {
    all: Vec<Arc<Session>>,
    last_id: u64,
    focused: Option<SessionId>,
}

impl Debugger {
    pub fn new(host: Arc<dyn DebugHost>, trust: Arc<dyn FolderTrust>, saved: SavedDebug, runtime: Handle) -> Self {
        let shared = Shared {
            host,
            trust,
            runtime,
            breakpoints: Mutex::new(saved.breakpoints),
            watches: Mutex::new(saved.watches),
            typed: Mutex::new(saved.typed),
            sessions: Mutex::default(),
            changes: watch::Sender::new(0),
        };
        Self { shared: Arc::new(shared) }
    }

    /// Changes whenever there is something new to draw or to save.
    pub fn changes(&self) -> watch::Receiver<u64> {
        self.shared.changes.subscribe()
    }

    pub fn saved(&self) -> SavedDebug {
        SavedDebug { breakpoints: lock(&self.shared.breakpoints).clone(), watches: self.shared.watches(), typed: self.typed() }
    }

    /// Starts a session. Whether that worked is in its state.
    pub fn start(&self, request: StartRequest) -> Arc<Session> {
        self.shared.start(request, None)
    }

    /// In the order of their start; a child session stands after its parent.
    pub fn sessions(&self) -> Vec<Arc<Session>> {
        lock(&self.shared.sessions).all.clone()
    }

    pub fn session(&self, id: SessionId) -> Option<Arc<Session>> {
        self.shared.session(id)
    }

    /// The session that the buttons and keys are for.
    pub fn focused(&self) -> Option<Arc<Session>> {
        let id = lock(&self.shared.sessions).focused?;
        self.session(id)
    }

    pub fn focus(&self, id: SessionId) {
        lock(&self.shared.sessions).focused = Some(id);
        self.shared.changed();
    }

    /// Goes to the next session in the list, or to the previous one, and after the last one to the first.
    pub fn focus_next(&self, forward: bool) {
        {
            let mut sessions = lock(&self.shared.sessions);
            let (count, focused) = (sessions.all.len(), sessions.focused);
            if count == 0 {
                return;
            }
            let place = sessions.all.iter().position(|session| Some(session.id()) == focused).unwrap_or(0);
            let next = (place + if forward { 1 } else { count - 1 }) % count;
            sessions.focused = Some(sessions.all[next].id());
        }
        self.shared.changed();
    }

    /// What the person typed in the debug console of any session, oldest first, for the keys that bring it back.
    pub fn typed(&self) -> Vec<String> {
        lock(&self.shared.typed).clone()
    }

    /// Takes an ended session off the list.
    pub fn forget(&self, id: SessionId) {
        lock(&self.shared.sessions).all.retain(|session| session.id() != id || !session.has_ended());
        self.shared.changed();
    }

    pub fn breakpoints<R>(&self, read: impl FnOnce(&Breakpoints) -> R) -> R {
        self.shared.breakpoints(read)
    }

    /// Changes breakpoints; running debuggers hear of it by themselves.
    pub fn change_breakpoints<R>(&self, change: impl FnOnce(&mut Breakpoints) -> R) -> R {
        self.shared.change_breakpoints(change)
    }

    pub fn watches(&self) -> Vec<Watch> {
        self.shared.watches()
    }

    pub fn add_watch(&self, expression: &str) -> u64 {
        let id = {
            let mut watches = lock(&self.shared.watches);
            let id = watches.iter().map(|watch| watch.id).max().unwrap_or(0) + 1;
            watches.push(Watch { id, expression: expression.to_owned() });
            id
        };
        self.load_watch(id, expression);
        id
    }

    pub fn change_watch(&self, id: u64, expression: &str) {
        for watch in lock(&self.shared.watches).iter_mut().filter(|watch| watch.id == id) {
            watch.expression = expression.to_owned();
        }
        self.load_watch(id, expression);
    }

    pub fn remove_watch(&self, id: u64) {
        lock(&self.shared.watches).retain(|watch| watch.id != id);
        self.sessions().iter().for_each(|session| session.forget_watch(id));
        self.shared.changed();
    }

    fn load_watch(&self, id: u64, expression: &str) {
        for session in self.sessions() {
            session.forget_watch(id);
            let expression = expression.to_owned();
            self.shared.runtime.spawn(async move { session.load_watch(id, &expression).await });
        }
        self.shared.changed();
    }
}

impl Drop for Debugger {
    fn drop(&mut self) {
        // The sessions hold the shared part, so the list must let go of them.
        let sessions = std::mem::take(&mut lock(&self.shared.sessions).all);
        for session in sessions {
            session.end_now();
        }
    }
}

impl Shared {
    pub(crate) fn start(self: &Arc<Self>, mut request: StartRequest, parent: Option<Arc<Session>>) -> Arc<Session> {
        // Takes `..` out, so that the question about trust is about the folder that is really meant.
        request.project = std::path::absolute(&request.project).unwrap_or(request.project);
        let session = {
            let mut sessions = lock(&self.sessions);
            sessions.last_id += 1;
            let id = SessionId(sessions.last_id);
            let after = parent.as_ref().and_then(|parent| {
                let related = |session: &Arc<Session>| session.id() == parent.id() || session.parent() == Some(parent.id());
                sessions.all.iter().rposition(related)
            });
            let session = Arc::new(Session::new(id, parent, request, Arc::clone(self)));
            let place = after.map_or(sessions.all.len(), |after| after + 1);
            sessions.all.insert(place, Arc::clone(&session));
            let waits = sessions.focused.is_none_or(|focused| {
                !sessions.all.iter().any(|session| session.id() == focused && session.read(SessionState::is_stopped))
            });
            if waits {
                sessions.focused = Some(id);
            }
            session
        };
        self.runtime.spawn(Arc::clone(&session).run());
        self.changed();
        session
    }

    pub(crate) fn changed(&self) {
        self.changes.send_modify(|number| *number += 1);
    }

    fn session(&self, id: SessionId) -> Option<Arc<Session>> {
        lock(&self.sessions).all.iter().find(|session| session.id() == id).cloned()
    }

    pub(crate) fn breakpoints<R>(&self, read: impl FnOnce(&Breakpoints) -> R) -> R {
        read(&lock(&self.breakpoints))
    }

    /// For what a debugger reports. What the person changes goes through [`Self::change_breakpoints`].
    pub(crate) fn with_breakpoints<R>(&self, change: impl FnOnce(&mut Breakpoints) -> R) -> R {
        let result = change(&mut lock(&self.breakpoints));
        self.changed();
        result
    }

    pub(crate) fn change_breakpoints<R>(&self, change: impl FnOnce(&mut Breakpoints) -> R) -> R {
        let (result, changes) = {
            let mut breakpoints = lock(&self.breakpoints);
            (change(&mut breakpoints), breakpoints.take_changes())
        };
        self.tell(changes);
        self.changed();
        result
    }

    fn tell(&self, changes: Changes) {
        if changes.is_empty() {
            return;
        }
        let sessions = lock(&self.sessions).all.clone();
        for session in sessions {
            session.breakpoints_changed(changes.clone());
            self.runtime.spawn(async move { session.send_breakpoints().await });
        }
    }

    pub(crate) fn offer_exceptions(&self, adapter: &str, can: &Capabilities) {
        self.with_breakpoints(|points| points.offer_exceptions(adapter, can));
    }

    /// The same text stands in the list once, at its last place.
    pub(crate) fn typed_in_console(&self, text: &str) {
        let mut typed = lock(&self.typed);
        typed.retain(|known| known != text);
        typed.push(text.to_owned());
        let too_many = typed.len().saturating_sub(KEPT_TYPED);
        typed.drain(..too_many);
    }

    pub(crate) fn watches(&self) -> Vec<Watch> {
        lock(&self.watches).clone()
    }

    /// Goes to the session that stopped, unless the person looks at another one that stands still.
    pub(crate) fn session_stopped(&self, id: SessionId) {
        let focused = lock(&self.sessions).focused.filter(|focused| *focused != id);
        let busy = focused.and_then(|focused| self.session(focused));
        if !busy.is_some_and(|session| session.read(SessionState::is_stopped)) {
            lock(&self.sessions).focused = Some(id);
            self.changed();
        }
    }

    pub(crate) fn forget_bound(&self, id: SessionId) {
        self.with_breakpoints(|points| points.session_ended(id));
    }

    pub(crate) fn session_ended(&self, ended: &Session) {
        let mut sessions = lock(&self.sessions);
        for other in sessions.all.iter().filter(|other| other.id() != ended.id() && !other.has_ended()) {
            let child = other.parent() == Some(ended.id());
            let together = ended.request().end_with.is_some() && ended.request().end_with == other.request().end_with;
            if child || together {
                other.stop_once();
            }
        }
        if sessions.focused == Some(ended.id()) {
            let running = sessions.all.iter().rfind(|session| !session.has_ended()).map(|session| session.id());
            sessions.focused = running.or(sessions.focused);
        }
        let mut too_many = sessions.all.iter().filter(|session| session.has_ended()).count().saturating_sub(KEPT_ENDED);
        sessions.all.retain(|session| {
            let goes = too_many > 0 && session.has_ended();
            too_many -= usize::from(goes);
            !goes
        });
        drop(sessions);
        self.changed();
    }
}
