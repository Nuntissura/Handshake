//! The open folders and files follow who is signed in and which workspace is open. Without an account the lists of this
//! computer count, so that folders and files work without a backend.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;

use handshake_code_editor_files::recovery_dir;
use handshake_shell_app::App;
use handshake_shell_backend::Backend;
use handshake_shell_part::{Layout, MotionPreference, PartWaker, WindowKeeper};
use handshake_terminal_part::Door;
use handshake_text_part::OpenFiles;

/// The lists while nobody is signed in. No account has this id: theirs are longer.
const THIS_COMPUTER: &str = "this-computer";

/// The account and the workspace whose lists are open; inside, `None` for those of this computer.
pub(crate) type Owner = Option<(String, String)>;
/// `None` before the first look. Parts compare it with who is signed in, so that no folder reaches another account.
pub(crate) type SharedOwner = Rc<RefCell<Option<Owner>>>;

/// Goes around the keeper of the layout, because that is asked after everything that happens in the window.
pub(crate) struct Following {
    pub(crate) keeper: Box<dyn WindowKeeper>,
    pub(crate) backend: Rc<Backend>,
    pub(crate) app: Rc<App>,
    pub(crate) files: OpenFiles,
    pub(crate) terminals: Door,
    pub(crate) owner: SharedOwner,
    /// The workspace and the folder that the terminals were told of.
    pub(crate) project: Option<(String, PathBuf)>,
}

impl Following {
    fn follow(&mut self) {
        self.follow_owner();
        let workspace = self.owner.borrow().clone().flatten().map(|(_, workspace)| workspace);
        let project = workspace.zip(self.files.folders().first().cloned());
        if project != self.project {
            self.project.clone_from(&project);
            self.terminals.set_project(project);
        }
    }

    fn follow_owner(&self) {
        let account = self.backend.account();
        let workspace = self.app.seen().workspace.clone();
        let owner = account.as_ref().zip(workspace).map(|(account, workspace)| (account.account_id.clone(), workspace));
        // Signed in, but no workspace is open yet: the lists stay as they are until then.
        let before = self.owner.borrow().clone();
        if before.as_ref() == Some(&owner) || (account.is_some() && owner.is_none() && before == Some(None)) {
            return;
        }
        *self.owner.borrow_mut() = Some(owner.clone());
        if before.is_some() {
            self.files.signed_out();
        }
        let (account, workspace) = owner.unwrap_or_else(|| (THIS_COMPUTER.to_owned(), THIS_COMPUTER.to_owned()));
        if let Some(dir) = recovery_dir(&account) {
            self.files.belongs_to(dir, &workspace);
        }
    }
}

impl WindowKeeper for Following {
    fn started(&mut self, waker: PartWaker) {
        self.keeper.started(waker);
        self.follow();
    }

    fn motion(&self) -> MotionPreference {
        self.keeper.motion()
    }

    fn restore(&mut self) -> Option<Layout> {
        self.follow();
        self.keeper.restore()
    }

    fn changed(&mut self, layout: &Layout) {
        self.keeper.changed(layout);
    }

    fn ending(&mut self) {
        self.files.finish();
        self.keeper.ending();
    }
}
