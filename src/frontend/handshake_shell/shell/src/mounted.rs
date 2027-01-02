//! The parts of the product window, in their order: the first two that stand beside others are shown at the start, the
//! rest when asked for (Ctrl+F6, or another part's `show` or `open`). Each part adds its one line here and its crate to
//! this crate's Cargo.toml.

use handshake_settings_registry::Place;
use handshake_settings_view::{DependenciesPage, Entry};
use handshake_shell_part::Part;
use tokio::runtime::Runtime;

/// `runtime` does the work of the parts that is not done on the window's thread.
pub(crate) fn parts(runtime: &Runtime) -> Vec<Box<dyn Part>> {
    let dependencies = DependenciesPage::new(runtime.handle().clone(), Vec::new(), Box::new(|| {}));
    vec![handshake_settings_view::part(vec![Entry::of(Place::Dependencies, Box::new(dependencies))])]
}
