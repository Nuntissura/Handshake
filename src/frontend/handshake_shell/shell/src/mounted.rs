//! The parts of the product window, in their order: the first two that stand beside others are shown at the start, the
//! rest when asked for (Ctrl+F6, or another part's `show` or `open`). Each part adds its one line here and its crate to
//! this crate's Cargo.toml.

use handshake_shell_part::Part;

pub(crate) fn parts() -> Vec<Box<dyn Part>> {
    vec![]
}
