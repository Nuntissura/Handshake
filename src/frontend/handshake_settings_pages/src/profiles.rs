//! Settings > Profiles.

use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Instant;

use handshake_app_state_settings_host::Shared;
use handshake_code_editor_files::{atomic_save, plain, read_text_file};
use handshake_page_view::{Act, Actor, Ask, Block, Button, Card, Field, Look, Page, Words};
use handshake_settings_registry::Level;
use handshake_settings_values::{export, import, Change, Imported, LeftOut, Profile, Target, FIRST_PROFILE};

use crate::parts::{by, button, left_out, not_loaded, text};

const MESSAGE: &str = "settings.profiles.message";
const AGAIN: &str = "settings.profiles.again";
const NEW: &str = "settings.profiles.new";
const AS_EVERYWHERE: &str = "settings.profiles.as-everywhere";
const FROM_FILE: &str = "settings.profiles.from-file";
const TAKEN: &str = "settings.profiles.taken";
const TAKEN_NAME: &str = "settings.profiles.taken.name";
const TAKEN_ALL: &str = "settings.profiles.taken.all";
const TAKE: &str = "settings.profiles.taken.take";
const CANCEL: &str = "settings.profiles.taken.cancel";
const FILES: (&str, &str) = ("Settings", "*.json");

enum Answer {
    /// Nothing was chosen.
    None,
    Read { name: String, text: String },
    Saved { path: PathBuf, left_out: Vec<LeftOut> },
    Failed(String),
}

/// A file that was read and is not taken over yet.
struct Taken {
    text: String,
    name: String,
    /// Also what starts a program or opens access.
    all: bool,
    read: Imported,
}

/// The profiles of the person: make, copy, rename, remove and use them, and pass them on as a file.
pub struct ProfilesPage {
    host: Shared,
    answers: mpsc::Receiver<Answer>,
    sender: mpsc::Sender<Answer>,
    /// A dialog of Windows is open, or a file is being written.
    busy: bool,
    message: Option<Words>,
    left_out: Vec<LeftOut>,
    taken: Option<Taken>,
}

fn id_of(profile: &str) -> String {
    let mut hasher = DefaultHasher::new();
    profile.hash(&mut hasher);
    format!("settings.profiles.p{:016x}", hasher.finish())
}

/// A name that every disk takes.
fn file_name(profile: &str) -> String {
    let name: String = profile.chars().map(|c| if c.is_alphanumeric() { c } else { '-' }).collect();
    format!("{name}.handshake-profile.json")
}

impl ProfilesPage {
    pub fn new(host: Shared) -> Self {
        let (sender, answers) = mpsc::channel();
        Self { host, answers, sender, busy: false, message: None, left_out: Vec::new(), taken: None }
    }

    fn change(&self, change: Change, actor: Actor) -> Result<(), String> {
        self.host.borrow_mut().change(change, by(actor), Instant::now())
    }

    fn workspace(&self) -> Option<String> {
        match self.host.borrow().settings().target(Level::Workspace) {
            Some(Target::Workspace(id)) => Some(id),
            _ => None,
        }
    }

    /// Away from the window: a dialog waits for the person.
    fn beside(&mut self, work: impl FnOnce() -> Answer + Send + 'static) -> Result<(), String> {
        if self.busy {
            return Err("Finish the other file first.".to_owned());
        }
        let (sender, wake) = (self.sender.clone(), self.host.borrow().wake());
        let thread = std::thread::Builder::new().name("settings-profile-file".to_owned());
        let started = thread.spawn(move || {
            // Nobody listens any more when the page is closed.
            let _ = sender.send(work());
            wake();
        });
        started.map_err(|error| error.to_string())?;
        (self.busy, self.message) = (true, None);
        self.left_out.clear();
        Ok(())
    }

    fn take_from_file(&mut self) -> Result<(), String> {
        self.beside(|| match handshake_file_dialog::open("Take over a profile", FILES) {
            Ok(None) => Answer::None,
            Err(why) => Answer::Failed(why),
            Ok(Some(path)) => match read_text_file(&path) {
                Ok(read) => Answer::Read { name: name_from(&path), text: read.text },
                Err(why) => Answer::Failed(why),
            },
        })
    }

    fn pass_on(&mut self, name: &str) -> Result<(), String> {
        let made = {
            let host = self.host.borrow();
            let settings = host.settings();
            let profile = settings.account().profile(name).ok_or("This profile is not there any more.")?;
            export(settings.registry(), profile)?
        };
        let name = file_name(name);
        self.beside(move || match handshake_file_dialog::save("Pass on a profile", FILES, &name, "json") {
            Ok(None) => Answer::None,
            Err(why) => Answer::Failed(why),
            Ok(Some(path)) => match atomic_save(&path, made.text.as_bytes(), None) {
                Ok(()) => Answer::Saved { path, left_out: made.left_out },
                Err(why) => Answer::Failed(why),
            },
        })
    }

    fn read_again(&mut self, text: String, name: String, all: bool) -> Result<(), String> {
        let read = import(self.host.borrow().settings().registry(), &text, &name, all)?;
        self.taken = Some(Taken { name: read.profile.name.clone(), text, all, read });
        Ok(())
    }

    fn take(&mut self, actor: Actor) -> Result<(), String> {
        let Some(taken) = &self.taken else { return Ok(()) };
        let profile = Profile { name: taken.name.clone(), settings: taken.read.profile.settings.clone() };
        let message = format!("The profile {} is there. It is not in use yet.", profile.name.trim());
        self.change(Change::AddProfile(profile), actor)?;
        self.taken = None;
        self.message = Some(Words::new(message, Look::Good));
        Ok(())
    }

    /// A button of one profile.
    fn of_profile(&mut self, act: &Act, actor: Actor) -> Result<(), String> {
        let (Act::Press(id) | Act::Type(id, _)) = act else { return Ok(()) };
        let found = {
            let host = self.host.borrow();
            let mut profiles = host.settings().account().profiles().iter();
            profiles.find_map(|profile| Some((id.strip_prefix(&id_of(&profile.name))?.to_owned(), profile.clone())))
        };
        let (what, profile) = found.ok_or("This profile is not there any more.")?;
        let Profile { name, settings } = profile;
        match (what.as_str(), act) {
            (".use", _) => self.change(Change::UseProfile { workspace: None, profile: Some(name) }, actor),
            (".use-here", _) => {
                let workspace = Some(self.workspace().ok_or("No workspace is open.")?);
                self.change(Change::UseProfile { workspace, profile: Some(name) }, actor)
            }
            (".copy", Act::Type(_, copy)) => self.change(Change::AddProfile(Profile { name: copy.clone(), settings }), actor),
            (".rename", Act::Type(_, to)) => self.change(Change::RenameProfile { from: name, to: to.clone() }, actor),
            (".remove", _) => self.change(Change::RemoveProfile(name), actor),
            (".pass-on", _) => self.pass_on(&name),
            _ => Ok(()),
        }
    }

    fn card(&self, profile: &Profile, workspace: Option<&str>) -> Block {
        let host = self.host.borrow();
        let account = host.settings().account();
        let name = &profile.name;
        let everywhere = account.profile_in(None) == name;
        let here = workspace.is_some_and(|id| account.own_profile(id) == Some(name.as_str()));
        let value = match (everywhere, here) {
            (true, true) => "In use everywhere, and chosen for this workspace",
            (true, false) => "In use everywhere",
            (false, true) => "In use in this workspace",
            (false, false) => "Not in use",
        };
        let id = id_of(name);
        let ask_name = |question: String| Some(Ask::Text { question, hint: "Name of the profile".to_owned() });
        let mut buttons = Vec::new();
        let mut add = |what: &str, label: &str, name: String, ask| buttons.push(button(format!("{id}.{what}"), label, name, ask));
        if !everywhere {
            add("use", "Use everywhere", format!("Use {name} everywhere"), None);
        }
        if workspace.is_some() && !here {
            add("use-here", "Use in this workspace", format!("Use {name} in this workspace"), None);
        }
        add("copy", "Copy", format!("Copy {name}"), ask_name(format!("A new profile with the settings of {name}:")));
        if name != FIRST_PROFILE {
            add("rename", "Rename", format!("Rename {name}"), ask_name(format!("The new name of {name}:")));
        }
        add("pass-on", "Pass on as a file", format!("Pass on {name} as a file"), None);
        if name != FIRST_PROFILE {
            let question = format!("Remove the profile {name} with its settings? It cannot be put back.");
            add("remove", "Remove", format!("Remove {name}"), Some(Ask::Yes(question)));
        }
        if let Some(file) = buttons.iter_mut().find(|button| self.busy && button.id.ends_with(".pass-on")) {
            file.disabled = Some("Another file is being chosen.".to_owned());
        }
        let blocks = vec![
            Block::Line(vec![Words::new(name.clone(), Look::Strong)], Some(Words::new(value, Look::Small))),
            Block::Buttons(buttons),
        ];
        Block::Card(Card { id, name: name.clone(), value: value.to_owned(), blocks })
    }

    fn taken(&self, taken: &Taken) -> Block {
        let mut blocks = vec![Block::Field(Field {
            id: TAKEN_NAME.to_owned(),
            name: "Name of the new profile".to_owned(),
            value: taken.name.clone(),
            hint: "Name of the profile".to_owned(),
            error: None,
        })];
        if !taken.read.asks.is_empty() {
            blocks.push(text("These settings start a program or open access. They go along only when you say so:", Look::Bad));
            blocks.extend(left_out(&taken.read.asks));
        }
        if taken.all || !taken.read.asks.is_empty() {
            let name = "Take these settings too; I trust who made this file".to_owned();
            blocks.push(Block::Switch { id: TAKEN_ALL.to_owned(), name, on: taken.all });
        }
        if !taken.read.left_out.is_empty() {
            blocks.push(text("This does not go along:", Look::Quiet));
            blocks.extend(left_out(&taken.read.left_out));
        }
        blocks.push(Block::Buttons(vec![
            button(TAKE.to_owned(), "Take over", "Take over this profile".to_owned(), None),
            button(CANCEL.to_owned(), "Cancel", "Do not take over this profile".to_owned(), None),
        ]));
        let name = "Take over a profile".to_owned();
        Block::Card(Card { id: TAKEN.to_owned(), value: taken.name.clone(), name, blocks })
    }
}

fn name_from(path: &Path) -> String {
    let name = path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
    let name = name.trim_end_matches(".json").trim_end_matches(".handshake-profile");
    if name == "settings" { "VS Code".to_owned() } else { name.to_owned() }
}

impl Page for ProfilesPage {
    fn person_left(&mut self) {
        (self.message, self.taken) = (None, None);
        self.left_out.clear();
    }

    fn blocks(&self) -> Vec<Block> {
        let mut blocks = vec![
            Block::Heading(Words::new("Profiles", Look::Normal)),
            text("A profile is a set of your settings. Use one everywhere, or another one in a workspace.", Look::Quiet),
        ];
        if let Some(instead) = not_loaded(&self.host.borrow(), MESSAGE, AGAIN) {
            blocks.extend(instead);
            return blocks;
        }
        if let Some(words) = self.message.clone() {
            blocks.push(Block::Message { id: MESSAGE.to_owned(), words });
            blocks.extend(left_out(&self.left_out));
        }
        let workspace = self.workspace();
        let ask = Ask::Text { question: "A new profile without choices:".to_owned(), hint: "Name of the profile".to_owned() };
        let mut buttons = vec![
            button(NEW.to_owned(), "New profile", "Make a new profile".to_owned(), Some(ask)),
            Button {
                disabled: self.busy.then(|| "Another file is being chosen.".to_owned()),
                ..button(FROM_FILE.to_owned(), "Take over from a file", "Take over a profile from a file".to_owned(), None)
            },
        ];
        let host = self.host.borrow();
        let account = host.settings().account();
        if workspace.as_deref().and_then(|id| account.own_profile(id)).is_some() {
            let name = "Use the same profile here as everywhere".to_owned();
            buttons.push(button(AS_EVERYWHERE.to_owned(), "Here the same as everywhere", name, None));
        }
        blocks.push(Block::Buttons(buttons));
        blocks.extend(self.taken.as_ref().map(|taken| self.taken(taken)));
        blocks.extend(account.profiles().iter().map(|profile| self.card(profile, workspace.as_deref())));
        blocks
    }

    fn act(&mut self, act: Act, actor: Actor) -> Result<(), String> {
        if actor == Actor::Model {
            return Err("Only a person changes profiles. A model can propose a change of a setting.".to_owned());
        }
        match &act {
            Act::Press(id) if id == AGAIN => {
                self.host.borrow_mut().try_again(Instant::now());
                Ok(())
            }
            Act::Type(id, name) if id == NEW => {
                self.change(Change::AddProfile(Profile { name: name.clone(), settings: String::new() }), actor)
            }
            Act::Press(id) if id == AS_EVERYWHERE => {
                let workspace = Some(self.workspace().ok_or("No workspace is open.")?);
                self.change(Change::UseProfile { workspace, profile: None }, actor)
            }
            Act::Press(id) if id == FROM_FILE => self.take_from_file(),
            Act::Type(id, name) if id == TAKEN_NAME => {
                if let Some(taken) = &mut self.taken {
                    taken.name.clone_from(name);
                }
                Ok(())
            }
            Act::Switch(id, all) if id == TAKEN_ALL => {
                let Some(Taken { text, name, .. }) = self.taken.take() else { return Ok(()) };
                self.read_again(text, name.clone(), *all)?;
                if let Some(taken) = &mut self.taken {
                    // The person may have given another name than the file has.
                    taken.name = name;
                }
                Ok(())
            }
            Act::Press(id) | Act::Enter(id) if id == TAKE || id == TAKEN_NAME => self.take(actor),
            Act::Press(id) if id == CANCEL => {
                self.taken = None;
                Ok(())
            }
            act => self.of_profile(act, actor),
        }
    }

    fn update(&mut self) {
        let Ok(answer) = self.answers.try_recv() else { return };
        self.busy = false;
        let bad = |why: String| Some(Words::new(why, Look::Bad));
        match answer {
            Answer::None => {}
            Answer::Failed(why) => self.message = bad(why),
            Answer::Read { name, text } => {
                if let Err(why) = self.read_again(text, name, false) {
                    self.message = bad(why);
                }
            }
            Answer::Saved { path, left_out } => {
                let rest = if left_out.is_empty() { "" } else { " This stayed behind:" };
                self.message = Some(Words::new(format!("The profile is in {}.{rest}", plain(&path)), Look::Good));
                self.left_out = left_out;
            }
        }
    }
}
