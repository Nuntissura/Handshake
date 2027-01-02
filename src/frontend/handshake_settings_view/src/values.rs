//! A page with settings: those of a place, or those that were searched for.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use handshake_app_state_settings_host::{By, Shared};
use handshake_code_editor_highlight::Language;
use handshake_page_view::{
    Act, Actor, Block, Button, Card, Choice, Chord, Command, Context, Look, OpenTarget, Page, PartWaker, Wish, Words,
};
use handshake_settings_catalogue::{language_name, media::MEDIA_FOLDER};
use handshake_settings_registry::{Kind, Level, Place, Setting};
use handshake_settings_values::{Change, Hit, Settings};
use serde_json::Value;

use crate::found::{found, level, levels, pages};
use crate::part::KIND;
use crate::places::Places;
use crate::value::{fault_words, in_words, Editing};

/// The ids of the settings begin with it, then comes the key.
pub(crate) const VALUE: &str = "settings.value.";

/// The id of a setting on the screen. An id has no capitals: `editor.fontSize` is `settings.value.editor.font-size`.
pub(crate) fn value_id(key: &str) -> String {
    let mut id = VALUE.to_owned();
    for letter in key.chars() {
        if letter.is_ascii_uppercase() {
            id.push('-');
        }
        id.push(letter.to_ascii_lowercase());
    }
    id
}
const LEVEL: &str = "settings.for";
const LANGUAGE: &str = "settings.language";
const AGAIN: &str = "settings.load-again";
const GO: &str = "settings.go.";
/// These have a page of their own, which shows them in another way.
const OWN_PAGE: [&str; 2] = ["handshake.shortcuts", MEDIA_FOLDER];
/// So many are shown of what was found.
const MOST: usize = 60;

/// The names and labels of the languages, by label.
static LANGUAGES: LazyLock<Vec<(&'static str, &'static str)>> = LazyLock::new(|| {
    let real = Language::all().iter().filter(|language| !language.id.is_empty());
    let mut names: Vec<_> = real.map(|language| (language_name(language), language.label)).collect();
    names.sort_by_key(|(_, label)| label.to_lowercase());
    names
});

fn level_name(level: Level) -> &'static str {
    match level {
        Level::Person => "Everywhere",
        Level::Workspace => "This workspace",
        Level::Folder => "This folder",
    }
}

pub(crate) struct ValuesPage {
    host: Shared,
    places: Rc<RefCell<Places>>,
    /// None: what was searched for.
    place: Option<Place>,
    /// A page of its own at the same place. It stands under the settings.
    under: Option<Box<dyn Page>>,
    editing: BTreeMap<(Level, Option<String>, String), Editing>,
    wishes: Vec<Wish>,
}

/// The value to show and change for this level and language, when nothing is being changed.
fn value_at(settings: &Settings, setting: &Setting, level: Level, language: Option<&str>) -> Value {
    if let Some(chosen) = settings.chosen(level, setting.key, language) {
        return chosen.clone();
    }
    // A table holds only what is chosen here; the rest is listed under it.
    if setting.kind.is_added_to() {
        return Value::Object(Default::default());
    }
    let chosen = |from: Level, language: Option<&str>| {
        let down = [Level::Folder, Level::Workspace, Level::Person].into_iter().filter(|level| *level <= from);
        down.filter_map(|level| settings.chosen(level, setting.key, language)).next().cloned()
    };
    let for_language = language.and_then(|_| chosen(level, language));
    let for_all = || chosen(if language.is_some() { Level::Folder } else { level }, None);
    for_language.or_else(for_all).unwrap_or_else(|| setting.start.clone())
}

fn is_private(kind: &Kind) -> bool {
    match kind {
        Kind::Private(_) => true,
        Kind::Table(kind) | Kind::TableOf(_, kind) | Kind::List(kind) => is_private(kind),
        Kind::Record(fields) => fields.iter().any(|field| is_private(&field.kind)),
        Kind::Either(kinds) => kinds.iter().any(is_private),
        _ => false,
    }
}

fn text(words: impl Into<String>, look: Look) -> Block {
    Block::Text(Words::new(words, look))
}

fn button(id: String, label: &str, name: String) -> Button {
    Button { id, label: label.to_owned(), name, ask: None, disabled: None, on: None }
}

fn path(place: Place) -> String {
    place.above().map_or(String::new(), |above| format!("{} > ", above.title())) + place.title()
}

/// Something that stands on another page.
fn link(id: &str, name: &str, explanation: &str) -> Block {
    let mut blocks = vec![text(name, Look::Strong)];
    if !explanation.is_empty() {
        blocks.push(text(explanation, Look::Normal));
    }
    blocks.push(Block::Buttons(vec![button(format!("{GO}{id}"), "Show", format!("Show {name}"))]));
    Block::Card(Card { id: format!("settings.found.{id}"), name: name.to_owned(), value: String::new(), blocks })
}

impl ValuesPage {
    pub fn new(host: Shared, places: Rc<RefCell<Places>>, place: Option<Place>, under: Option<Box<dyn Page>>) -> Self {
        Self { host, places, place, under, editing: BTreeMap::new(), wishes: Vec::new() }
    }

    fn level(&self) -> Level {
        level(&self.host.borrow(), &self.places.borrow())
    }

    fn language(&self) -> Option<String> {
        self.places.borrow().language.clone()
    }

    /// What is wrong with the settings as a whole, and where a choice counts.
    fn head(&self, blocks: &mut Vec<Block>) {
        {
            let host = self.host.borrow();
            let message = match (host.is_loaded(), host.problem()) {
                (false, None) => Some(Words::new("These are the start values. You can change them after you sign in.", Look::Quiet)),
                (false, Some(problem)) => Some(Words::new(format!("Your settings are not there: {problem}"), Look::Bad)),
                (true, Some(problem)) => Some(Words::new(format!("Not everything is kept yet: {problem}"), Look::Bad)),
                (true, None) => None,
            };
            if let Some(words) = message {
                blocks.push(Block::Message { id: "settings.state".to_owned(), words });
            }
            if host.problem().is_some() {
                blocks.push(Block::Buttons(vec![button(AGAIN.to_owned(), "Try again", "Try the settings again".to_owned())]));
            }
            if let Some(problem) = host.settings().folder_problem() {
                blocks.push(text(format!("The settings of this folder are not used: {problem}"), Look::Bad));
            }
        }
        let (levels, level) = (levels(&self.host.borrow()), self.level());
        if levels.len() > 1 {
            blocks.push(text("Where your choices count", Look::Small));
            blocks.push(Block::Choice(Choice {
                id: LEVEL.to_owned(),
                name: "Where your choices count".to_owned(),
                options: levels.iter().map(|level| level_name(*level).to_owned()).collect(),
                chosen: levels.iter().position(|at| *at == level).unwrap_or(0),
            }));
        }
    }

    fn language_choice(language: Option<&str>) -> Block {
        let options = std::iter::once("Every language").chain(LANGUAGES.iter().map(|(_, label)| *label));
        let chosen = language.and_then(|name| LANGUAGES.iter().position(|(other, _)| *other == name)).map_or(0, |at| at + 1);
        let options = options.map(str::to_owned).collect();
        Block::Choice(Choice { id: LANGUAGE.to_owned(), name: "For which language".to_owned(), options, chosen })
    }

    fn card(&self, settings: &Settings, setting: &Setting, level: Level, language: Option<&str>) -> Block {
        let id = value_id(setting.key);
        let chosen = settings.chosen(level, setting.key, language).is_some();
        let mark = chosen.then(|| Words::new("Changed", Look::Good));
        let mut blocks =
            vec![Block::Line(vec![Words::new(setting.name, Look::Strong)], mark), text(setting.explanation, Look::Normal)];
        if self.place.is_none() {
            blocks.push(text(path(setting.place), Look::Small));
        }
        if let Some(danger) = setting.danger {
            blocks.push(text(danger, Look::Busy));
        }
        if level > setting.up_to {
            let whose = if setting.up_to == Level::Person { "everywhere" } else { "everywhere or for a workspace" };
            blocks.push(text(format!("This can only be chosen {whose}."), Look::Quiet));
        } else {
            self.controls(settings, setting, level, language, &id, &mut blocks);
        }
        if let Some(found) = settings.found(setting.key, language) {
            if let Some(from) = found.from.filter(|from| *from > level && !setting.kind.is_added_to()) {
                let value = if is_private(&setting.kind) { String::new() } else { format!(": {}", in_words(&found.value)) };
                blocks.push(text(format!("{} has another choice, and that one counts{value}", level_name(from)), Look::Busy));
            }
            for ignored in found.ignored {
                blocks.push(text(format!("{}: not used. {}", level_name(ignored.level), ignored.why), Look::Busy));
            }
        }
        if chosen {
            let name = format!("{}: take this choice away", setting.name);
            blocks.push(Block::Buttons(vec![button(format!("{id}.reset"), "Take this choice away", name)]));
        }
        blocks.push(text(setting.key, Look::Code));
        let value = if chosen { "changed" } else { "" }.to_owned();
        Block::Card(Card { id: format!("{id}.card"), name: setting.name.to_owned(), value, blocks })
    }

    fn controls(&self, settings: &Settings, setting: &Setting, level: Level, language: Option<&str>, id: &str, blocks: &mut Vec<Block>) {
        let start = Editing::default();
        let editing = self.editing.get(&(level, language.map(str::to_owned), setting.key.to_owned())).unwrap_or(&start);
        let value = editing.value.clone().unwrap_or_else(|| value_at(settings, setting, level, language));
        blocks.extend(editing.blocks(&setting.kind, &value, id, setting.name));
        if let Some(fault) = editing.value.as_ref().and_then(|value| setting.kind.faults(value).into_iter().next()) {
            let words = Words::new(format!("Not used yet. {}", fault_words(&fault)), Look::Bad);
            blocks.push(Block::Message { id: format!("{id}.fault"), words });
            let name = format!("{}: take back what was typed", setting.name);
            blocks.push(Block::Buttons(vec![button(format!("{id}.back"), "Take back", name)]));
        }
        if !setting.kind.is_added_to() {
            return;
        }
        // What counts besides, from the start value or another place.
        let found = settings.found(setting.key, language).map(|found| found.value).unwrap_or_default();
        let other = found.as_object().into_iter().flatten().filter(|(name, _)| value.get(name.as_str()).is_none());
        let (private, other): (_, Vec<_>) = (is_private(&setting.kind), other.collect());
        if !other.is_empty() {
            let words = "These count too, from the start value or another choice. Add the same name to change one here:";
            blocks.push(text(words, Look::Small));
        }
        for (name, value) in other {
            let words = if private { name.clone() } else { format!("{name}: {}", in_words(value)) };
            blocks.push(text(words, Look::Code));
        }
    }

    fn settings_blocks(&self, blocks: &mut Vec<Block>) {
        let (level, language) = (self.level(), self.language());
        let language = language.as_deref();
        let host = self.host.borrow();
        let settings = host.settings();
        let places = self.places.borrow();
        let mut hidden = 0;
        let hits: Vec<Hit<'_>> = match self.place {
            Some(place) => {
                let here = settings.registry().all().filter(|setting| setting.place == place && !OWN_PAGE.contains(&setting.key));
                let all: Vec<_> = here.collect();
                let screen = host.options().settings_screen;
                let is_changed = |key| settings.found(key, None).is_some_and(|found| found.from.is_some());
                let shown = all.iter().filter(|setting| screen.advanced || !setting.advanced || is_changed(setting.key));
                let shown: Vec<_> = shown.map(|setting| Hit::Setting(setting)).collect();
                hidden = all.len() - shown.len();
                shown
            }
            None => found(&host, &places),
        };
        let per_language = hits.iter().any(|hit| matches!(hit, Hit::Setting(setting) if setting.per_language));
        if per_language || (language.is_some() && !hits.is_empty()) {
            blocks.push(text("For which language", Look::Small));
            blocks.push(Self::language_choice(language));
        }
        let fits = |hit: &&Hit<'_>| !matches!(hit, Hit::Setting(setting) if language.is_some() && !setting.per_language);
        let shown: Vec<_> = hits.iter().filter(fits).collect();
        let pages = if self.place.is_none() { pages(&places) } else { Vec::new() };
        blocks.extend(pages.iter().map(|at| link(places.ids[*at], places.names[*at].0, "")));
        let is_linked = |place: Place| pages.iter().any(|at| places.ids[*at] == place.id());
        if self.place.is_none() && shown.is_empty() && pages.is_empty() {
            let words = Words::new("Nothing was found.", Look::Quiet);
            blocks.push(Block::Message { id: "settings.nothing-found".to_owned(), words });
        } else if shown.is_empty() && !hits.is_empty() && pages.is_empty() {
            blocks.push(text("Nothing here can differ for a language.", Look::Quiet));
        }
        for hit in shown.iter().take(MOST) {
            if matches!(hit, Hit::Setting(setting) if OWN_PAGE.contains(&setting.key) && is_linked(setting.place)) {
                continue;
            }
            blocks.push(match hit {
                Hit::Setting(setting) if !OWN_PAGE.contains(&setting.key) => self.card(settings, setting, level, language),
                Hit::Setting(setting) => link(setting.place.id(), setting.name, setting.explanation),
                Hit::Page(place) => link(place.id(), &path(*place), ""),
                Hit::Item(item) => link(&format!("{}.{}", item.place.id(), item.id), &item.name, &item.explanation),
            });
        }
        if hidden > 0 {
            let words = format!("{hidden} for special cases are not shown. Search for @tag:advanced to see them.");
            blocks.push(text(words, Look::Quiet));
        }
        if shown.len() > MOST {
            blocks.push(text(format!("{} more. Type more words to find them.", shown.len() - MOST), Look::Quiet));
        }
    }

    /// Something was done to the block `id` of a setting.
    fn change(&mut self, id: &str, act: &Act, by: Actor) -> Result<(), String> {
        if by == Actor::Model {
            return Err("Only a person can change settings. A model can propose a change.".to_owned());
        }
        let (level, language) = (self.level(), self.language());
        let found = {
            let host = self.host.borrow();
            let settings = host.settings();
            // Keys have dots too, so it is the longest key that the id begins with.
            let begins = |key: &str| id.strip_prefix(&value_id(key)).is_some_and(|rest| rest.is_empty() || rest.starts_with('.'));
            let setting = settings.registry().all().filter(|setting| begins(setting.key)).max_by_key(|setting| setting.key.len());
            setting.map(|setting| (setting.clone(), value_at(settings, setting, level, language.as_deref())))
        };
        let Some((setting, value)) = found else { return Ok(()) };
        let key = setting.key;
        let own = value_id(key);
        let rest = &id[own.len()..];
        let place = (level, language.clone(), key.to_owned());
        if matches!(rest, ".back" | ".reset") {
            self.editing.remove(&place);
            return if rest == ".reset" { self.keep(level, key, language, None) } else { Ok(()) };
        }
        let editing = self.editing.entry(place).or_default();
        let value = editing.value.clone().unwrap_or(value);
        let Some(new) = editing.change(&setting.kind, &value, &own, rest, act)? else { return Ok(()) };
        if !setting.kind.faults(&new).is_empty() {
            editing.value = Some(new);
            return Ok(());
        }
        editing.value = None;
        self.keep(level, key, language, Some(new))
    }

    fn keep(&self, level: Level, key: &str, language: Option<String>, value: Option<Value>) -> Result<(), String> {
        let mut host = self.host.borrow_mut();
        if level == Level::Folder {
            return host.change_in_folder(key, language.as_deref(), value.as_ref(), By::Person);
        }
        let target = host.settings().target(level).ok_or("No workspace is open.")?;
        let key = key.to_owned();
        let change = match value {
            Some(value) => Change::Set { target, key, language, value },
            None => Change::Reset { target, key, language },
        };
        host.change(change, By::Person, Instant::now())
    }
}

impl Page for ValuesPage {
    fn started(&mut self, waker: PartWaker) {
        if let Some(page) = &mut self.under {
            page.started(waker);
        }
    }

    fn blocks(&self) -> Vec<Block> {
        let mut settings = Vec::new();
        self.settings_blocks(&mut settings);
        let mut blocks = Vec::new();
        if !settings.is_empty() {
            let title = self.place.map_or("Found in the settings", Place::title);
            blocks.push(Block::Heading(Words::new(title, Look::Normal)));
            self.head(&mut blocks);
            blocks.append(&mut settings);
        } else if let Some(place) = self.place {
            // No settings of its own: the pages under it.
            let host = self.host.borrow();
            let under = host.settings().registry().places().into_iter().filter(|other| other.above() == Some(place));
            let buttons = under.map(|other| button(format!("{GO}{}", other.id()), other.title(), format!("Show {}", other.title())));
            let buttons: Vec<_> = buttons.collect();
            if !buttons.is_empty() {
                blocks.push(Block::Heading(Words::new(place.title(), Look::Normal)));
                blocks.push(Block::Buttons(buttons));
            }
        }
        if let Some(page) = &self.under {
            blocks.extend(page.blocks());
        }
        blocks
    }

    fn act(&mut self, act: Act, by: Actor) -> Result<(), String> {
        let id = match &act {
            Act::Press(id) | Act::Type(id, _) | Act::Switch(id, _) | Act::Choose(id, _) => id.as_str(),
            _ => "",
        };
        if id.starts_with(VALUE) {
            return self.change(&id.to_owned(), &act, by);
        }
        if let Some(id) = id.strip_prefix(GO) {
            self.wishes.push(Wish::Open(OpenTarget::Record { kind: KIND.to_owned(), id: id.to_owned() }));
            return Ok(());
        }
        match (id, &act) {
            (LEVEL, Act::Choose(_, at)) => {
                let levels = levels(&self.host.borrow());
                if let Some(level) = levels.get(*at) {
                    self.places.borrow_mut().level = *level;
                }
            }
            (LANGUAGE, Act::Choose(_, at)) => {
                let name = at.checked_sub(1).and_then(|at| LANGUAGES.get(at)).map(|(name, _)| (*name).to_owned());
                self.places.borrow_mut().language = name;
            }
            (AGAIN, _) => self.host.borrow_mut().try_again(Instant::now()),
            _ => {
                if let Some(page) = &mut self.under {
                    return page.act(act, by);
                }
            }
        }
        Ok(())
    }

    fn person_left(&mut self) {
        self.editing.clear();
        self.wishes.clear();
        if let Some(page) = &mut self.under {
            page.person_left();
        }
    }

    fn update(&mut self) {
        if let Some(page) = &mut self.under {
            page.update();
        }
    }

    fn again(&self) -> Option<Duration> {
        self.under.as_ref().and_then(|page| page.again())
    }

    fn wishes(&mut self) -> Vec<Wish> {
        let mut wishes = std::mem::take(&mut self.wishes);
        wishes.extend(self.under.iter_mut().flat_map(|page| page.wishes()));
        wishes
    }

    fn runs(&self) -> &[&'static str] {
        self.under.as_ref().map_or(&[], |page| page.runs())
    }

    fn key_context(&self) -> Context {
        self.under.as_ref().map(|page| page.key_context()).unwrap_or_default()
    }

    fn run(&mut self, command: &'static Command, args: Option<&Value>, by: Actor) -> bool {
        self.under.as_mut().is_some_and(|page| page.run(command, args, by))
    }

    fn records(&self) -> bool {
        self.under.as_ref().is_some_and(|page| page.records())
    }

    fn key(&mut self, chord: Chord, by: Actor) -> Result<(), String> {
        self.under.as_mut().map_or(Ok(()), |page| page.key(chord, by))
    }
}
