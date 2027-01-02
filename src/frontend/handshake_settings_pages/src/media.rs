//! On Settings > Notes: where Notes Media is, the one folder with the files of all notes.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use handshake_app_state_settings_host::Shared;
use handshake_code_editor_files::plain;
use handshake_page_view::{Act, Actor, Block, Button, Card, Look, Page, Words};
use handshake_settings_catalogue::media::{start_folder, MEDIA_FOLDER};
use handshake_settings_registry::Level;
use handshake_settings_values::Change;

use crate::beside::Beside;
use crate::parts::{by, button, not_loaded, text};

const CARD: &str = "settings.notes.media";
const MESSAGE: &str = "settings.notes.media.message";
const AGAIN: &str = "settings.notes.media.again";
const CHOOSE: &str = "settings.notes.media.choose";
const TO_START: &str = "settings.notes.media.to-start";
const ALONG: &str = "settings.notes.media.along";
const STAY: &str = "settings.notes.media.stay";
const CANCEL: &str = "settings.notes.media.cancel";

/// Moves all files of Notes Media from the first folder to the second one, which need not be there yet. When it fails,
/// every file is where it was. It is called away from the window.
pub type MoveFiles = Arc<dyn Fn(&Path, &Path) -> Result<(), String> + Send + Sync>;

/// A folder that the person wants. `None` is the one at the start.
type Wanted = Option<PathBuf>;

enum Answer {
    Chosen(Result<Option<PathBuf>, String>),
    Moved(Wanted, Result<(), String>),
}

pub struct MediaPage {
    host: Shared,
    move_files: Option<MoveFiles>,
    beside: Beside<Answer>,
    /// Chosen, and not yet said what happens to the files.
    wanted: Option<Wanted>,
    message: Option<Words>,
}

fn folder_of(wanted: &Wanted) -> Option<PathBuf> {
    wanted.clone().or_else(start_folder)
}

impl MediaPage {
    /// Without `move_files` no part uses the folder yet, and the page says so.
    pub fn new(host: Shared, move_files: Option<MoveFiles>) -> Self {
        Self { host, move_files, beside: Beside::new(), wanted: None, message: None }
    }

    fn now(&self) -> Option<PathBuf> {
        self.host.borrow().options().media_folder.clone()
    }

    fn want(&mut self, wanted: Wanted) {
        self.message = None;
        if folder_of(&wanted) != self.now() {
            self.wanted = Some(wanted);
        }
    }

    fn set(&mut self, wanted: Wanted, actor: Actor) -> Result<(), String> {
        let mut host = self.host.borrow_mut();
        let target = host.settings().target(Level::Person).ok_or("Your settings are not there.")?;
        let (key, language) = (MEDIA_FOLDER.to_owned(), None);
        let change = match wanted {
            Some(folder) => Change::Set { target, key, language, value: plain(&folder).into() },
            None => Change::Reset { target, key, language },
        };
        host.change(change, by(actor), Instant::now())
    }

    fn move_along(&mut self, wanted: Wanted) -> Result<(), String> {
        let (Some(from), Some(to), Some(move_files)) = (self.now(), folder_of(&wanted), self.move_files.clone()) else {
            return Err("The files cannot be moved now.".to_owned());
        };
        let wake = self.host.borrow().wake();
        self.beside.start(move || wake(), move || Answer::Moved(wanted, move_files(&from, &to)))
    }

    fn question(&self, wanted: &Wanted) -> Block {
        let to = folder_of(wanted).map(|folder| plain(&folder)).unwrap_or_default();
        let mut blocks = vec![text(format!("Notes Media goes to {to}"), Look::Strong)];
        let mut buttons = Vec::new();
        if self.move_files.is_some() {
            blocks.push(text("Do the files that are there now move along?", Look::Normal));
            buttons.push(button(ALONG.to_owned(), "Move the files", "Move the files along".to_owned(), None));
            buttons.push(button(STAY.to_owned(), "Leave them", "Leave the files where they are".to_owned(), None));
        } else {
            blocks.push(text("No files were put into Notes Media yet, so nothing has to move.", Look::Normal));
            buttons.push(button(STAY.to_owned(), "Use this folder", "Use this folder for Notes Media".to_owned(), None));
        }
        buttons.push(button(CANCEL.to_owned(), "Cancel", "Keep the folder of now".to_owned(), None));
        blocks.push(Block::Buttons(buttons));
        Block::Card(Card { id: format!("{CARD}.question"), name: "Another folder for Notes Media".to_owned(), value: to, blocks })
    }
}

impl Page for MediaPage {
    fn person_left(&mut self) {
        (self.message, self.wanted) = (None, None);
    }

    fn blocks(&self) -> Vec<Block> {
        let now = self.now().map_or_else(|| "This computer has no folder for the data of Handshake.".to_owned(), |now| plain(&now));
        let mut blocks = vec![
            text("Notes Media", Look::Strong),
            text("The one folder with the pictures and other files of your notes. Several notes can use the same file.", Look::Normal),
            text(now.clone(), Look::Code),
        ];
        if self.move_files.is_none() {
            blocks.push(text("Notes do not put files here yet. The folder that you choose is kept.", Look::Quiet));
        }
        if let Some(instead) = not_loaded(&self.host.borrow(), MESSAGE, AGAIN) {
            blocks.extend(instead);
        } else {
            if let Some(words) = self.message.clone() {
                blocks.push(Block::Message { id: MESSAGE.to_owned(), words });
            }
            if let Some(wanted) = &self.wanted {
                blocks.push(self.question(wanted));
            } else {
                let disabled = self.beside.is_busy().then(|| "A folder is being chosen, or files are being moved.".to_owned());
                let choose = button(CHOOSE.to_owned(), "Choose another folder", "Choose another folder for Notes Media".to_owned(), None);
                let mut buttons = vec![Button { disabled: disabled.clone(), ..choose }];
                let is_chosen = self.host.borrow().settings().chosen(Level::Person, MEDIA_FOLDER, None).is_some();
                if is_chosen {
                    let name = "Put Notes Media back in the data of Handshake".to_owned();
                    buttons.push(Button { disabled, ..button(TO_START.to_owned(), "Back to the start folder", name, None) });
                }
                blocks.push(Block::Buttons(buttons));
            }
        }
        vec![Block::Card(Card { id: CARD.to_owned(), name: "Notes Media".to_owned(), value: now, blocks })]
    }

    fn act(&mut self, act: Act, actor: Actor) -> Result<(), String> {
        let Act::Press(id) = act else { return Ok(()) };
        if actor == Actor::Model {
            return Err("Only a person changes settings. A model can propose a change.".to_owned());
        }
        match id.as_str() {
            AGAIN => self.host.borrow_mut().try_again(Instant::now()),
            CHOOSE => {
                let wake = self.host.borrow().wake();
                let ask = || Answer::Chosen(handshake_file_dialog::folder("Folder for Notes Media"));
                self.beside.start(move || wake(), ask)?;
                self.message = None;
            }
            TO_START => self.want(None),
            CANCEL => self.wanted = None,
            ALONG => {
                if let Some(wanted) = self.wanted.clone() {
                    self.move_along(wanted)?;
                    self.wanted = None;
                    self.message = Some(Words::new("The files are being moved.", Look::Busy));
                }
            }
            STAY => {
                if let Some(wanted) = self.wanted.clone() {
                    self.set(wanted, actor)?;
                    self.wanted = None;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn update(&mut self) {
        let bad = |why: String| Some(Words::new(why, Look::Bad));
        match self.beside.take() {
            None | Some(Answer::Chosen(Ok(None))) => {}
            Some(Answer::Chosen(Ok(Some(folder)))) => self.want(Some(folder)),
            Some(Answer::Chosen(Err(why))) => self.message = bad(why),
            Some(Answer::Moved(_, Err(why))) => self.message = bad(format!("The files were not moved. {why}")),
            // The person asked for it with the button.
            Some(Answer::Moved(wanted, Ok(()))) => {
                self.message = match self.set(wanted, Actor::Person) {
                    Ok(()) => Some(Words::new("The files were moved.", Look::Good)),
                    Err(why) => bad(format!("The files were moved, but the new folder was not kept: {why}")),
                };
            }
        }
    }
}
