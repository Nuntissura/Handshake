//! Gives the file tree the notes of whoever is signed in and of the workspace that is open. Without either the tree has
//! no notes. Notes Media stands under them, once its folder is given.

use std::sync::Arc;

use handshake_explorer_screen::Signs;
use handshake_note_client::NoteClient;
use handshake_note_interface::Actor;
use handshake_note_media::Media;
use handshake_note_places::{Files, MediaPlace, NotePlace, Order};
use handshake_rich_editor_embed_loading::naming;
use handshake_shell_backend::Backend;

struct Open {
    account: String,
    workspace: String,
    session: String,
    client: NoteClient,
    place: Arc<NotePlace>,
    media: Option<Arc<MediaPlace>>,
}

pub struct NotesInTree {
    signs: Signs,
    quick_notes: &'static str,
    media: Option<Box<dyn Fn() -> Media>>,
    open: Option<Open>,
    is_shown: bool,
}

impl NotesInTree {
    /// `signs` are those of the tree, and `quick_notes` is the folder that stands first.
    pub fn new(signs: Signs, quick_notes: &'static str) -> Self {
        NotesInTree { signs, quick_notes, media: None, open: None, is_shown: false }
    }

    /// Shows Notes Media too, and copies files there that are dropped on a folder of notes. `media` gives it with the
    /// folder that the settings have now; it is asked again at every [`follow`](Self::follow).
    pub fn with_media(mut self, media: Box<dyn Fn() -> Media>) -> Self {
        self.media = Some(media);
        self
    }

    /// To be called after everything that can change who is signed in or which workspace is open.
    pub fn follow(&mut self, backend: &Backend, workspace: Option<&str>) {
        let media = self.media.as_ref().map(|media| media());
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
        let notes = Arc::new(client.clone());
        let files = media.clone().map(|media| Files { media, naming });
        let place = Arc::new(NotePlace::new(Arc::clone(&notes) as _, Order::default(), self.quick_notes, files));
        let media = media.map(|media| Arc::new(MediaPlace::new(media, Arc::clone(&notes) as _, notes)));
        self.open = Some(Open { account: id, workspace: workspace.to_owned(), session, client, place, media });
        self.show(true);
    }

    fn show(&mut self, shown: bool) {
        if std::mem::replace(&mut self.is_shown, shown) == shown {
            return;
        }
        let open = self.open.as_ref().filter(|_| shown);
        let places = open.map(|open| {
            let mut places = vec![(NotePlace::root(), Arc::clone(&open.place) as _)];
            places.extend(open.media.as_ref().map(|media| (MediaPlace::root(), Arc::clone(media) as _)));
            places
        });
        self.signs.set_places(places.unwrap_or_default());
    }
}
