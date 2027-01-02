//! The parts of the product window, in their order: the first two that stand beside others are shown at the start, the
//! rest when asked for (Ctrl+F6, or another part's `show` or `open`). Each part adds its one line here and its crate to
//! this crate's Cargo.toml.

use std::rc::Rc;

use handshake_settings_registry::Place;
use handshake_settings_view::{DependenciesPage, Entry};
use handshake_shell_app::{Act, App};
use handshake_shell_backend::{Backend, Event};
use handshake_shell_part::Part;

/// The runtime of `backend` does the work of the parts that is not done on the window's thread.
pub(crate) fn parts(backend: &Backend) -> Vec<Box<dyn Part>> {
    let dependencies = DependenciesPage::new(backend.runtime().clone(), Vec::new(), Box::new(|| {}));
    vec![handshake_settings_view::part(vec![Entry::of(Place::Dependencies, Box::new(dependencies))])]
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
