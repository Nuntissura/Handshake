//! What belongs to the window itself, without drawing code: the list of commands, the messages, and the output of
//! programs. [`parts`] gives them as parts of the product window.

mod card;
mod coming;
mod commands;
mod messages;
mod output;
mod setting;

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;

use handshake_app_state_settings_host::Shared;
use handshake_messages::{Messages, Output};
use handshake_page_view::{part, Context, Place};
use handshake_shell_part::Part;
use handshake_shortcuts::Shortcuts;

use coming::ComingMessages;
use commands::CommandsPage;
use messages::MessagesPage;
use output::OutputPage;

/// The ids of the parts, for who wants to show one.
pub const COMMANDS: &str = "commands";
pub const MESSAGES: &str = "messages";
pub const OUTPUT: &str = "output";

/// What they share with the rest of the window.
#[derive(Clone)]
pub struct Workbench {
    pub settings: Shared,
    /// The same as the window gets.
    pub shortcuts: Rc<RefCell<Shortcuts>>,
    /// Where the person worked before the list of commands opened. The window writes it.
    pub place: Rc<RefCell<Context>>,
    /// Keeps the recently used commands of this person; without it they are forgotten when the app ends.
    pub recent: Option<PathBuf>,
    pub messages: Rc<RefCell<Messages>>,
    pub output: Rc<RefCell<Output>>,
}

pub fn parts(given: &Workbench) -> Vec<Box<dyn Part>> {
    let Workbench { settings, shortcuts, place, recent, messages, output } = given.clone();
    let commands = CommandsPage::new(settings.clone(), shortcuts, place, recent);
    let all = MessagesPage::new(messages.clone(), settings.clone());
    let coming = ComingMessages::new(messages, settings.clone());
    let list = Place::Above { width: 640.0, height: 480.0 };
    vec![
        part(COMMANDS, "Commands", list, Box::new(commands)),
        part(MESSAGES, "Messages", Place::Beside, Box::new(all)),
        part(OUTPUT, "Output", Place::Beside, Box::new(OutputPage::new(output, settings))),
        part("new-messages", "New messages", Place::Corner { width: 380.0 }, Box::new(coming)),
    ]
}
