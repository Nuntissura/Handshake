//! The parts of the product window, in their order: the first two that stand beside others are shown at the start, the
//! rest when asked for (Ctrl+F6, or another part's `show` or `open`). Each part adds its one line here and its crate to
//! this crate's Cargo.toml.

use std::rc::Rc;
use std::sync::Arc;

use handshake_backend_loom::LoomBackend;
use handshake_code_search::{Rules, SearchRules};
use handshake_explorer_screen::Signs;
use handshake_git::PullHow;
use handshake_settings_registry::Place;
use handshake_settings_view::{DependenciesPage, Entry};
use handshake_shell_app::{Act, App};
use handshake_shell_backend::{Backend, Event};
use handshake_shell_part::Part;
use handshake_source_control_host::{Access, BackendHost, Given};
use handshake_source_control_screen::Choices;
use handshake_terminal_part::Door;
use handshake_text_part::OpenFiles;
use handshake_text_view_session::Assist;

use crate::following::SharedOwner;

/// Typing without completion, snippets and spelling: every function of [`Assist`] may be left out.
struct PlainTyping;

impl Assist for PlainTyping {}

/// The runtime of `backend` does the work of the parts that is not done on the window's thread. `files` are the open
/// files and folders of the whole window, and `owner` whose they are.
pub(crate) fn parts(
    backend: &Rc<Backend>,
    app: &Rc<App>,
    files: &OpenFiles,
    terminals: &Door,
    owner: &SharedOwner,
) -> Vec<Box<dyn Part>> {
    let runtime = backend.runtime();
    let dependencies = DependenciesPage::new(runtime.clone(), Vec::new(), Box::new(|| {}));
    let source_control = BackendHost::new(source_control(backend, app, files, owner), runtime.clone());
    let (source_control, _margin) = handshake_source_control_screen::part(Box::new(source_control));
    let rules: Rules = Rc::new(SearchRules::default);
    vec![
        handshake_explorer_screen::part(files.clone(), Signs::default()),
        handshake_text_part::part(files.clone(), Box::new(|| Box::new(PlainTyping))),
        handshake_terminal_part::part(runtime.clone(), handshake_terminal_part::Settings::default(), terminals),
        source_control,
        handshake_code_search::search_view(files.clone(), Rc::clone(&rules)),
        handshake_code_search::todo_list(files.clone(), Rc::clone(&rules)),
        handshake_code_search::quick_search(files.clone(), rules),
        handshake_code_tools::open_file(files.clone()),
        handshake_settings_view::part(vec![Entry::of(Place::Dependencies, Box::new(dependencies))]),
    ]
}

fn source_control(backend: &Rc<Backend>, app: &Rc<App>, files: &OpenFiles, owner: &SharedOwner) -> Given {
    let (client, state) = (Rc::clone(backend), Rc::clone(app));
    let access = move || -> Option<Access> {
        let account = client.account()?;
        let workspace = state.seen().workspace.clone()?;
        Some((Arc::new(LoomBackend::new(client.address(), Some(account))), workspace))
    };
    let (client, state, owner, opened) = (Rc::clone(backend), Rc::clone(app), Rc::clone(owner), files.clone());
    let unsaved = files.clone();
    Given {
        access: Box::new(access),
        opened: Box::new(move || {
            // Only the folders that belong to this account and workspace.
            let now = (client.account()?.account_id.clone(), state.seen().workspace.clone()?);
            let same = owner.borrow().as_ref().and_then(Option::as_ref) == Some(&now);
            same.then(|| opened.folders())
        }),
        unsaved: Box::new(move || {
            unsaved.files().into_iter().filter(|file| file.unsaved).filter_map(|file| file.path).collect()
        }),
        choices: Box::new(|| Choices { fetch_every: None, pull: PullHow::Merge }),
    }
}

/// The workspaces, settings and layout follow who is signed in, and are stored before the session ends.
pub(crate) fn connect(backend: &Backend, app: &Rc<App>) {
    let follower = Rc::clone(app);
    backend.follow(move |event| {
        follower.act(match event {
            Event::Account(account) => Act::Account(account.clone()),
            Event::Reach { down } => Act::Backend { down: *down },
            Event::WorkspaceCreated => Act::ReadWorkspaces,
        });
    });
    let stored = Rc::clone(app);
    backend.store_first(move || stored.store_now());
}
