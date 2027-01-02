//! What belongs to the window itself, without drawing code: the commands for the search bar, the messages, and the output
//! of programs. [`parts`] gives the last two as parts of the product window, [`commands`] the first.

mod card;
mod coming;
mod commands;
mod found_settings;
mod messages;
mod output;
mod setting;

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;

use handshake_app_state_settings_host::Shared;
use handshake_messages::{Messages, Output};
use handshake_page_view::{part, Context, Place};
use handshake_search_source::Source;
use handshake_shell_part::Part;
use handshake_shortcuts::Shortcuts;

use coming::ComingMessages;
use commands::CommandSource;
use messages::MessagesPage;
use output::OutputPage;

/// The ids of the parts, for who wants to show one.
pub const MESSAGES: &str = "messages";
pub const OUTPUT: &str = "output";

/// What they share with the rest of the window.
#[derive(Clone)]
pub struct Workbench {
    pub settings: Shared,
    /// The same as the window gets.
    pub shortcuts: Rc<RefCell<Shortcuts>>,
    /// Where the person worked before the search bar opened. The window writes it.
    pub place: Rc<RefCell<Context>>,
    /// Where the recently used commands of the person are kept who is signed in now. Without it they are forgotten.
    pub recent: Rc<dyn Fn() -> Option<PathBuf>>,
    pub messages: Rc<RefCell<Messages>>,
    pub output: Rc<RefCell<Output>>,
}

/// The commands, for the search bar.
pub fn commands(given: &Workbench) -> Box<dyn Source> {
    let Workbench { settings, shortcuts, place, recent, .. } = given.clone();
    Box::new(CommandSource::new(settings, shortcuts, place, recent))
}

/// The settings, for the search bar.
pub fn settings(given: &Workbench) -> Box<dyn Source> {
    Box::new(found_settings::SettingSource(given.settings.clone()))
}

/// The plug-ins, which are the helper programs on the page Dependencies, for the search bar.
pub fn plug_ins(given: &Workbench) -> Box<dyn Source> {
    Box::new(found_settings::PlugInSource(given.settings.clone()))
}

pub fn parts(given: &Workbench) -> Vec<Box<dyn Part>> {
    let Workbench { settings, messages, output, .. } = given.clone();
    let all = MessagesPage::new(messages.clone(), settings.clone());
    let coming = ComingMessages::new(messages, settings.clone());
    vec![
        part(MESSAGES, "Messages", Place::Beside, Box::new(all)),
        part(OUTPUT, "Output", Place::Beside, Box::new(OutputPage::new(output, settings))),
        part("new-messages", "New messages", Place::Corner { width: 380.0 }, Box::new(coming)),
    ]
}
