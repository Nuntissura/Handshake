//! The page of the settings: whether Windows knows Handshake, and the button that changes it.

use handshake_page_view::{Act, Actor, Ask, Block, Button, Look, Page, Words};

const ON: &str = "settings.windows.on";
const OFF: &str = "settings.windows.off";
const STATUS: &str = "settings.windows.status";

struct FromWindows {
    status: Words,
    is_known: bool,
}

/// Opening files from Windows and from links.
pub fn page() -> Box<dyn Page> {
    let mut page = FromWindows { status: Words::new("", Look::Quiet), is_known: false };
    page.look();
    Box::new(page)
}

#[cfg(windows)]
impl FromWindows {
    fn look(&mut self) {
        use crate::registry::Known;
        let (is_known, words) = match crate::registry::known() {
            Known::No => (false, Words::new("Windows does not know Handshake.", Look::Quiet)),
            Known::Yes => (true, Words::new("Windows opens files and handshake: links with this Handshake.", Look::Good)),
            Known::Other(found) => (true, Words::new(format!("Windows starts another program: {found}"), Look::Busy)),
        };
        (self.is_known, self.status) = (is_known, words);
    }

    fn change(&mut self, on: bool) -> Result<(), String> {
        let done = if on { crate::registry::register() } else { crate::registry::unregister() };
        self.look();
        done
    }
}

#[cfg(not(windows))]
impl FromWindows {
    fn look(&mut self) {}

    fn change(&mut self, _on: bool) -> Result<(), String> {
        Err("This works only on Windows.".to_owned())
    }
}

impl Page for FromWindows {
    fn blocks(&self) -> Vec<Block> {
        let button = |id: &str, label: &str, question: &str| Button {
            id: id.to_owned(),
            label: label.to_owned(),
            name: label.to_owned(),
            ask: Some(Ask::Yes(question.to_owned())),
            disabled: None,
            on: None,
        };
        let mut buttons = vec![button(
            ON,
            "Add Handshake to Windows",
            "Windows then offers Handshake under \"Open with\" for code and text, and opens handshake: links with it. Add it?",
        )];
        if self.is_known {
            buttons.push(button(OFF, "Take Handshake out of Windows", "Windows then opens no files and links with Handshake. Take it out?"));
        }
        vec![
            Block::Heading(Words::new("Opening from Windows", Look::Strong)),
            Block::Text(Words::new(
                "With this, a file opens in Handshake from Windows Explorer, and a link such as \
                 handshake://file/C:/folder/name.rs:12 opens it at that line. Which program opens a file with a double click \
                 stays as it is; you choose that in Windows. It only changes your own account of Windows.",
                Look::Normal,
            )),
            Block::Message { id: STATUS.to_owned(), words: self.status.clone() },
            Block::Buttons(buttons),
        ]
    }

    fn act(&mut self, act: Act, by: Actor) -> Result<(), String> {
        let Act::Press(id) = act else { return Ok(()) };
        if by == Actor::Model {
            return Err("Only the person at this computer changes what Windows opens with Handshake.".to_owned());
        }
        match id.as_str() {
            ON => self.change(true),
            OFF => self.change(false),
            _ => Ok(()),
        }
    }
}
