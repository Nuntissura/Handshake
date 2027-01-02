//! The crash watcher (Palmistry) records crashes and freezes of this window on this computer by itself. This crate
//! connects it with the backend, for the person who is signed in and the workspace that is open. Only then the backend
//! takes the reports of earlier runs, and the person is told what happened in them.

mod folders;
mod key;
mod link;
mod reports;

use std::collections::HashSet;
use std::sync::Arc;

use handshake_app_state_health::Watcher;
use handshake_shell_backend::{session::AuthenticatedContext, Backend};
use palmistry_launch::PalmistryHandle;
use uuid::Uuid;

pub use folders::for_reports;
pub use key::TransportKey;
use link::Link;

/// For one sign-in. Another one starts anew. Another workspace only does while nothing is registered, because a
/// registered watcher belongs to its workspace.
struct Of {
    account: Arc<AuthenticatedContext>,
    workspace: String,
    /// `None`: this watcher cannot be connected, and is not tried again at every look.
    link: Option<Link>,
}

/// The connection of the one watcher of this window.
pub struct Connection {
    key: TransportKey,
    of: Option<Of>,
    state: Watcher,
    /// Reports that are not sent again before the next start.
    settled: HashSet<Uuid>,
}

impl Connection {
    /// `key` is the one whose public half the watcher was started with.
    pub fn new(key: TransportKey) -> Self {
        Self { key, of: None, state: Watcher::Off, settled: HashSet::new() }
    }

    /// Goes on with what has arrived, and never waits; it is asked after everything that happens in the window. `handle`
    /// is the watcher that this window started, `workspace` the open one. The answer holds a sentence for each crash or
    /// freeze of an earlier run that the person was not told of yet.
    pub fn advance(&mut self, handle: Option<&mut PalmistryHandle>, backend: &Backend, workspace: Option<&str>) -> Vec<String> {
        let handle = handle.and_then(|handle| {
            let ended = handle.host_slot_and_child_probe().1.has_exited().unwrap_or(true);
            (!ended).then_some(handle)
        });
        let Some(handle) = handle else {
            (self.of, self.state) = (None, Watcher::Off);
            return Vec::new();
        };
        if !handle.handshake_acked() {
            self.state = Watcher::Unconfirmed;
            return Vec::new();
        }
        let signed_in = backend.account().filter(|account| account.is_active()).zip(workspace);
        let keep = self.of.as_ref().is_some_and(|of| {
            let refused = of.link.as_ref().is_some_and(Link::refused_for_its_workspace);
            match &signed_in {
                Some((account, workspace)) => Arc::ptr_eq(&of.account, account) && (of.workspace == *workspace || !refused),
                None => of.account.is_active() && !refused,
            }
        });
        if !keep {
            self.of = signed_in.map(|(account, workspace)| Of {
                link: Link::new(handle, &self.key, &account, workspace, backend)
                    .inspect_err(|error| tracing::warn!(%error, "the crash watcher cannot be connected"))
                    .ok(),
                account,
                workspace: workspace.to_owned(),
            });
        }
        let Some(of) = &mut self.of else {
            self.state = Watcher::SignedOut;
            return Vec::new();
        };
        let Some(link) = &mut of.link else {
            self.state = Watcher::NeedsRestart;
            return Vec::new();
        };
        link.advance(&self.key, backend);
        self.state = link.state();
        link.reports(backend, &mut self.settled)
    }

    pub fn state(&self) -> Watcher {
        self.state
    }
}
