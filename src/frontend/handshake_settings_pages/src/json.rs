//! Settings > JSON: the choices as text, with what is wrong in it and what could stand there.

use std::path::PathBuf;
use std::time::Instant;

use handshake_app_state_settings_host::{SettingsHost, Shared};
use handshake_code_editor_files::plain;
use handshake_page_view::{Act, Actor, Area, Ask, Block, Choice, Command, Look, Mark, Page, Words};
use handshake_settings_registry::{Level, Registry};
use handshake_settings_values::{complete, marks, Change, Completion, Target, Weight};
use serde_json::Value;

use crate::parts::{by, button, not_loaded, text};

const MESSAGE: &str = "settings.json.message";
const AGAIN: &str = "settings.json.again";
const WHERE: &str = "settings.json.where";
const TEXT: &str = "settings.json.text";
const SAVE: &str = "settings.json.save";
const BACK: &str = "settings.json.back";
const STARTS: &str = "settings.json.starts";
const SHOW_STARTS: &str = "settings.json.show-starts";
/// How many marks are explained below the text.
const MISTAKES: usize = 5;
/// Lines in view.
const SHOWN: usize = 24;

/// What the text belongs to. Another profile or folder can come into use while the person types.
#[derive(Clone, PartialEq)]
enum Owner {
    Account(Target),
    Folder(PathBuf),
}

impl Owner {
    fn words(&self) -> String {
        match self {
            Self::Account(Target::Profile(name)) => format!("the profile {name}"),
            Self::Account(Target::Workspace(_)) => "another workspace".to_owned(),
            Self::Folder(path) => format!("the folder {}", plain(path)),
        }
    }
}

/// Text that differs from what is kept.
struct Draft {
    owner: Owner,
    /// What was kept when the person began.
    before: String,
    text: String,
}

/// The settings of the person, the workspace or the folder as JSON. They count once they are saved.
pub struct JsonPage {
    host: Shared,
    level: Level,
    draft: Option<Draft>,
    caret: usize,
    /// Completions are offered while the person types, not when the caret only moves.
    offers: bool,
    /// The caret moves once because of the last typed text.
    typed: bool,
    /// The start values stand under the text.
    starts: bool,
    /// All settings with their start values, as JSON.
    start_text: String,
}

fn title(level: Level) -> &'static str {
    match level {
        Level::Person => "For me, everywhere",
        Level::Workspace => "For me, in this workspace",
        Level::Folder => "In this folder, in .vscode/settings.json",
    }
}

fn owner(host: &SettingsHost, level: Level) -> Option<Owner> {
    match level {
        Level::Folder => host.folder().map(|folder| Owner::Folder(folder.to_owned())),
        level => host.settings().target(level).map(Owner::Account),
    }
}

/// The text that is kept there, and whether it may start programs. `None` when nothing can be kept there now.
fn kept(host: &SettingsHost, level: Level) -> Option<(&str, bool)> {
    match level {
        Level::Folder => host.folder_text(),
        level => host.settings().target(level).map(|target| (host.settings().account().text(&target), true)),
    }
}

fn levels(host: &SettingsHost) -> Vec<Level> {
    [Level::Person, Level::Workspace, Level::Folder].into_iter().filter(|level| kept(host, *level).is_some()).collect()
}

/// The nearest place at or before `at` where a letter begins.
fn letter(text: &str, at: usize) -> usize {
    (0..=at.min(text.len())).rev().find(|at| text.is_char_boundary(*at)).unwrap_or(0)
}

fn start_values(registry: &Registry) -> String {
    let settings = registry.all().map(|setting| {
        let value = serde_json::to_string_pretty(&setting.start).unwrap_or_default().replace('\n', "\n  ");
        format!("  // {}. {}\n  \"{}\": {value}", setting.name, setting.explanation, setting.key)
    });
    format!("{{\n{}\n}}\n", settings.collect::<Vec<_>>().join(",\n\n"))
}

impl JsonPage {
    pub fn new(host: Shared) -> Self {
        let (start_text, starts) = {
            let host = host.borrow();
            (start_values(host.settings().registry()), host.options().settings_screen.starts_open)
        };
        Self { host, level: Level::Person, draft: None, caret: 0, offers: false, typed: false, starts, start_text }
    }

    /// Shows the text of this level, unless something else is not saved yet.
    pub fn show(&mut self, level: Level) -> Result<(), String> {
        if self.level != level && self.draft.is_some() {
            return Err("Save your text first, or take it back.".to_owned());
        }
        (self.level, self.caret, self.offers) = (level, 0, false);
        Ok(())
    }

    fn text<'a>(&'a self, kept: &'a str) -> &'a str {
        self.draft.as_ref().map_or(kept, |draft| &draft.text)
    }

    fn completions(&self, host: &SettingsHost, text: &str, trusted: bool) -> Vec<Completion> {
        if !self.offers {
            return Vec::new();
        }
        complete(host.settings().registry(), text, letter(text, self.caret), self.level, trusted)
    }

    fn write(&mut self, text: String) {
        let (owner, before) = match self.draft.take() {
            Some(draft) => (draft.owner, draft.before),
            None => {
                let host = self.host.borrow();
                let (Some(owner), Some((kept, _))) = (owner(&host, self.level), kept(&host, self.level)) else { return };
                (owner, kept.to_owned())
            }
        };
        self.draft = (text != before).then_some(Draft { owner, before, text });
    }

    fn take(&mut self, number: usize) {
        let taken = {
            let host = self.host.borrow();
            let Some((kept, trusted)) = kept(&host, self.level) else { return };
            let text = self.text(kept);
            let Some(taken) = self.completions(&host, text, trusted).into_iter().nth(number) else { return };
            let mut text = text.to_owned();
            text.replace_range(taken.range.clone(), &taken.insert);
            (text, taken.range.start + taken.insert.len())
        };
        (self.caret, self.offers) = (taken.1, false);
        self.write(taken.0);
    }

    fn save(&mut self, actor: Actor) -> Result<(), String> {
        let Some(Draft { owner, before, text }) = &self.draft else { return Ok(()) };
        let mut host = self.host.borrow_mut();
        match owner {
            Owner::Folder(folder) if host.folder() != Some(folder) => {
                return Err(format!("Open {} again to save this text.", plain(folder)));
            }
            Owner::Folder(_) => host.change_folder_text(before, text.clone(), by(actor))?,
            Owner::Account(target) => {
                let change = Change::Text { target: target.clone(), before: before.clone(), after: text.clone() };
                host.change(change, by(actor), Instant::now())?;
            }
        }
        drop(host);
        self.draft = None;
        Ok(())
    }
}

impl Page for JsonPage {
    fn person_left(&mut self) {
        (self.level, self.draft, self.caret) = (Level::Person, None, 0);
        (self.offers, self.typed) = (false, false);
    }

    fn blocks(&self) -> Vec<Block> {
        let mut blocks = vec![Block::Heading(Words::new("Settings as JSON", Look::Normal))];
        let host = self.host.borrow();
        let levels = levels(&host);
        if self.level != Level::Folder {
            if let Some(instead) = not_loaded(&host, MESSAGE, AGAIN) {
                blocks.extend(instead);
                return blocks;
            }
        }
        if let Some(chosen) = levels.iter().position(|level| *level == self.level) {
            let options = levels.iter().map(|level| title(*level).to_owned()).collect();
            blocks.push(Block::Choice(Choice { id: WHERE.to_owned(), name: "Which settings".to_owned(), options, chosen }));
        }
        let Some((kept, trusted)) = kept(&host, self.level) else {
            blocks.push(text("These settings are not there. Open a workspace or a folder first.", Look::Quiet));
            return blocks;
        };
        let value = self.text(kept);
        let found = marks(host.settings().registry(), value, self.level, trusted);
        let offers = self.completions(&host, value, trusted);
        let wrong = found.iter().filter(|mark| mark.weight == Weight::Wrong).count();
        let words = match (wrong, self.draft.is_some()) {
            (0, false) => Words::new("Saved.", Look::Quiet),
            (0, true) => Words::new("Not saved yet.", Look::Busy),
            (1, _) => Words::new("One mistake. It does not count until it is right.", Look::Bad),
            (wrong, _) => Words::new(format!("{wrong} mistakes. They do not count until they are right."), Look::Bad),
        };
        let other = self.draft.as_ref().map(|draft| &draft.owner).filter(|known| owner(&host, self.level).as_ref() != Some(known));
        blocks.extend(other.map(|owner| text(format!("This text is for {}.", owner.words()), Look::Busy)));
        let explained = found.iter().take(MISTAKES).map(|mark| {
            let line = value[..letter(value, mark.range.start)].matches('\n').count() + 1;
            let look = if mark.weight == Weight::Wrong { Look::Bad } else { Look::Quiet };
            text(format!("Line {line}: {}", mark.text), look)
        });
        let explained: Vec<Block> = explained.collect();
        let marks = found.into_iter().map(|mark| Mark { range: mark.range, bad: mark.weight == Weight::Wrong });
        blocks.push(Block::Area(Area {
            id: TEXT.to_owned(),
            name: title(self.level).to_owned(),
            value: value.to_owned(),
            hint: "{ }".to_owned(),
            shown: SHOWN,
            mono: true,
            marks: marks.collect(),
            offers: offers.into_iter().map(|offer| format!("{} \u{2013} {}", offer.name, offer.explanation)).collect(),
        }));
        blocks.push(Block::Message { id: MESSAGE.to_owned(), words });
        blocks.extend(explained);
        if self.draft.is_some() {
            let question = "Take back what you typed since the last save?".to_owned();
            blocks.push(Block::Buttons(vec![
                button(SAVE.to_owned(), "Save", "Save the settings".to_owned(), None),
                button(BACK.to_owned(), "Take back", "Take back what was typed".to_owned(), Some(Ask::Yes(question))),
            ]));
        }
        let always = host.options().settings_screen.starts_always;
        if !always {
            let label = if self.starts { "Hide the start values" } else { "Show the start values" };
            blocks.push(Block::Buttons(vec![button(SHOW_STARTS.to_owned(), label, label.to_owned(), None)]));
        }
        if self.starts || always {
            let words = "All settings with their start values. Copy from here what you want to change; this text itself stays as it is.";
            blocks.push(text(words, Look::Small));
            blocks.push(Block::Area(Area {
                id: STARTS.to_owned(),
                name: "Start values".to_owned(),
                value: self.start_text.clone(),
                shown: SHOWN,
                mono: true,
                ..Area::default()
            }));
        }
        blocks
    }

    fn act(&mut self, act: Act, actor: Actor) -> Result<(), String> {
        if matches!(&act, Act::Press(id) if id == SHOW_STARTS) {
            self.starts = !self.starts;
            return Ok(());
        }
        if actor == Actor::Model {
            return Err("Only a person changes settings. A model can propose a change.".to_owned());
        }
        match act {
            Act::Choose(id, number) if id == WHERE => {
                let level = levels(&self.host.borrow()).get(number).copied();
                level.map_or(Ok(()), |level| self.show(level))
            }
            Act::Type(id, text) if id == TEXT => {
                (self.offers, self.typed) = (true, true);
                self.write(text);
                Ok(())
            }
            Act::Caret(id, at) if id == TEXT => {
                self.caret = at;
                self.offers &= std::mem::take(&mut self.typed);
                Ok(())
            }
            Act::Take(id, number) if id == TEXT => {
                self.take(number);
                Ok(())
            }
            Act::Enter(id) if id == TEXT => self.save(actor),
            Act::Press(id) if id == SAVE => self.save(actor),
            Act::Press(id) if id == BACK => {
                (self.draft, self.offers) = (None, false);
                Ok(())
            }
            Act::Press(id) if id == AGAIN => {
                self.host.borrow_mut().try_again(Instant::now());
                Ok(())
            }
            _ => Ok(()),
        }
    }

    /// The settings were opened.
    fn run(&mut self, command: &'static Command, _: Option<&Value>, _: Actor) -> bool {
        let opens = command.name == "open_settings";
        if opens {
            self.starts = self.host.borrow().options().settings_screen.starts_open;
        }
        opens
    }
}
