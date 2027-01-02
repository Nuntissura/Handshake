//! Gives the file tree the notes of whoever is signed in and of the workspace that is open. Without either the tree has
//! no notes.

use std::sync::Arc;

use handshake_explorer_screen::Signs;
use handshake_note_client::NoteClient;
use handshake_note_interface::Actor;
use handshake_note_places::{NotePlace, Order};
use handshake_shell_backend::Backend;

struct Open {
    account: String,
    workspace: String,
    session: String,
    client: NoteClient,
    place: Arc<NotePlace>,
}

pub struct NotesInTree {
    signs: Signs,
    quick_notes: &'static str,
    open: Option<Open>,
    is_shown: bool,
}

impl NotesInTree {
    /// `signs` are those of the tree, and `quick_notes` is the folder that stands first.
    pub fn new(signs: Signs, quick_notes: &'static str) -> Self {
        NotesInTree { signs, quick_notes, open: None, is_shown: false }
    }

    /// To be called after everything that can change who is signed in or which workspace is open.
    pub fn follow(&mut self, backend: &Backend, workspace: Option<&str>) {
        let account = backend.account().filter(|account| account.is_active());
        let (Some(account), Some(workspace)) = (account, workspace) else {
            return self.show(false);
        };
        let same = self.open.as_mut().filter(|open| open.account == account.account_id && open.workspace == workspace);
        if let Some(open) = same {
            if open.session != account.session_id {
                open.session.clone_from(&account.session_id);
                open.client.signed_in(account);
            }
            return self.show(true);
        }
        self.show(false);
        let (id, session) = (account.account_id.clone(), account.session_id.clone());
        let (who, runtime) = (Actor::Person(id.clone()), backend.runtime().clone());
        let client = NoteClient::new(backend.address(), workspace, account, who, runtime);
        let place = Arc::new(NotePlace::new(Arc::new(client.clone()), Order::default(), self.quick_notes));
        self.open = Some(Open { account: id, workspace: workspace.to_owned(), session, client, place });
        self.show(true);
    }

    fn show(&mut self, shown: bool) {
        if std::mem::replace(&mut self.is_shown, shown) == shown {
            return;
        }
        let open = self.open.as_ref().filter(|_| shown);
        self.signs.set_places(open.map(|open| (NotePlace::root(), Arc::clone(&open.place) as _)).into_iter().collect());
    }
}
