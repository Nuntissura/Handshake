//! The terminals of the signed-in person as a part of the product window. It opens the first one by itself as soon as
//! somebody is signed in and a project is open.
//!
//! What a terminal shows is private: the accessibility tree has the names of terminals, never their text. Only a person
//! types, clicks and chooses here; a model is refused.

mod bar;
mod choices;
mod deed;
mod door;
mod pane;
mod screen;
mod sheet;
mod suggest;
mod terminal;
mod window;

pub use door::Door;
pub use handshake_terminal_panel::Settings;

use handshake_shell_part::Part;

/// The id of the part, for `PartContext::show`.
pub const ID: &str = "terminal";

/// `runtime` does the work with the backend. It follows the sign-in of the window; the rest comes through `door`.
pub fn part(runtime: tokio::runtime::Handle, settings: Settings, door: &Door) -> Box<dyn Part> {
    Box::new(terminal::TerminalPart::new(runtime, settings, door.clone()))
}
