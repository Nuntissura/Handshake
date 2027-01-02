//! The page of the search bar.

use std::rc::Rc;

use handpick::{parse_query, DeliveryStatus, QueryPurpose, ResultCategory};
use handshake_code_editor_quick_open::{Lists, HELP};
use handshake_page_view::{Act, Actor, Block, Button, Command, Context, Field, List as Rows, Look, Page, PartWaker, Row, Wish, Words};
use serde_json::Value;
use unicode_normalization::UnicodeNormalization;

use crate::results::Results;
use crate::source::{Found, Item, Query, Source};
use crate::SEARCH;

const TYPED: &str = "search-bar.typed";
const STATUS: &str = "search-bar.status";
const LIST: &str = "search-bar.results";
const BUTTON: &str = "search-bar.button-";
const FILES: &str = "files";
const COMMANDS: &str = "commands";
const BESIDE: &str = "explorer_open_to_side";

/// Where to look for what is typed.
struct Wanted {
    list: String,
    text: String,
    settings_only: bool,
}

impl Wanted {
    fn query(&self) -> Query<'_> {
        Query { list: &self.list, text: &self.text, settings_only: self.settings_only }
    }
}

pub struct SearchBar {
    sources: Vec<Box<dyn Source>>,
    lists: Lists,
    runs: Vec<&'static str>,
    results: Results,
    wanted: Wanted,
    /// The number of the chosen row. Asked of Handpick after each change.
    chosen: Option<usize>,
    say: Words,
    wishes: Vec<Wish>,
}

/// What Handpick reads in the text, where the first letters do not choose a list.
///
/// # Errors
///
/// What the person has to know: nothing in the window fills this filter.
fn read(typed: &str) -> Result<Wanted, String> {
    let parsed = parse_query(typed).map_err(|_| "This is too long to look for.".to_owned())?;
    let kind = parsed.result_type.as_deref();
    let list = match (parsed.purpose, kind) {
        (QueryPurpose::Commands | QueryPurpose::Settings, _) => COMMANDS,
        (_, None | Some("file")) => FILES,
        (_, Some(kind)) => return Err(format!("The search bar does not find anything of the type {kind} yet.")),
    };
    let filter = [("tag", &parsed.tag), ("in", &parsed.area), ("is", &parsed.task)].into_iter().find(|(_, value)| value.is_some());
    if let Some((name, _)) = filter {
        return Err(format!("The search bar cannot filter with {name}: yet."));
    }
    if let Some(unknown) = parsed.unsupported.first() {
        return Err(format!("{unknown} is not a filter of the search bar."));
    }
    let settings_only = parsed.purpose == QueryPurpose::Settings;
    Ok(Wanted { list: list.to_owned(), text: parsed.words.join(" "), settings_only })
}

impl SearchBar {
    /// # Errors
    ///
    /// A mistake in the code of Handshake, not of the person.
    pub fn new(sources: Vec<Box<dyn Source>>) -> Result<Self, String> {
        let lists = Lists::standard(|id| sources.iter().any(|source| source.lists().contains(&id)));
        let runs = sources.iter().flat_map(|source| source.commands()).map(|(command, _)| *command).chain([BESIDE]).collect();
        let wanted = Wanted { list: FILES.to_owned(), text: String::new(), settings_only: false };
        let say = Words::new("", Look::Quiet);
        Ok(Self { sources, lists, runs, results: Results::new()?, wanted, chosen: None, say, wishes: Vec::new() })
    }

    fn source(&mut self, list: &str) -> Option<&mut Box<dyn Source>> {
        self.sources.iter_mut().rev().find(|source| source.lists().contains(&list))
    }

    fn wanted(&self) -> Result<Wanted, String> {
        // Handpick asks for the composed form of letters with accents.
        let typed: String = self.results.typed().nfc().collect();
        match self.lists.read(&typed) {
            // The text after > is read by Handpick as well.
            Some((list, text)) if !list.prefix.is_empty() && list.id != COMMANDS => {
                Ok(Wanted { list: list.id.clone(), text: text.to_owned(), settings_only: false })
            }
            _ => read(&typed),
        }
    }

    fn helped(&self, text: &str) -> Found {
        let fits = |line: &str| text.split_whitespace().all(|word| line.contains(&word.to_lowercase()));
        let lists = self.lists.all().iter().filter(|list| !list.prefix.is_empty() && list.id != HELP);
        let fitting = lists.filter(|list| fits(&format!("{} {}", list.prefix, list.title).to_lowercase()));
        let row = |list: &crate::List| {
            let words = vec![Words::new(&list.prefix, Look::Code), Words::new(format!("   {}", list.title), Look::Normal)];
            Item { key: list.prefix.clone(), row: Row { words, ..Row::default() } }
        };
        Found {
            items: fitting.map(row).collect(),
            category: ResultCategory::Actions,
            status: DeliveryStatus::Complete,
            say: "Nothing begins with this.".to_owned(),
        }
    }

    fn find(&mut self, keep_choice: bool) -> Result<(), String> {
        let (wanted, problem) = match self.wanted() {
            Ok(wanted) => (wanted, None),
            Err(why) => (Wanted { list: String::new(), text: String::new(), settings_only: false }, Some(why)),
        };
        self.wanted = wanted;
        let (list, text) = (self.wanted.list.clone(), self.wanted.text.clone());
        let query = Query { list: &list, text: &text, settings_only: self.wanted.settings_only };
        let nothing = |status, say| Found { items: Vec::new(), category: ResultCategory::Actions, status, say };
        let mut found = match problem {
            Some(why) => nothing(DeliveryStatus::Failed, why),
            None if list == HELP => self.helped(&text),
            None => match self.source(&list) {
                Some(source) => source.find(query),
                None => nothing(DeliveryStatus::Failed, "This is not in the window yet.".to_owned()),
            },
        };
        for (at, item) in found.items.iter_mut().enumerate() {
            if let Some(button) = &mut item.row.button {
                button.id = format!("{BUTTON}{at}");
            }
        }
        let look = match found.status {
            DeliveryStatus::Failed | DeliveryStatus::Offline => Look::Bad,
            DeliveryStatus::Pending | DeliveryStatus::Partial => Look::Busy,
            DeliveryStatus::Complete | DeliveryStatus::StaleIndex => Look::Quiet,
        };
        let (say, name) = (std::mem::take(&mut found.say), if list.is_empty() { HELP } else { &list });
        let taken = self.results.take(name, found, keep_choice);
        self.chosen = self.results.chosen();
        self.say = if !self.results.rows.is_empty() && look != Look::Bad {
            let many = if self.results.are_cut { "There are more. Type more of the name to see them. " } else { "" };
            let goes_beside = self.source(&list).is_some_and(|source| source.goes_beside(&list));
            let many = format!("{many}{}", if goes_beside { "Ctrl+Enter opens to the side." } else { "" });
            Words::new(many, Look::Quiet)
        } else {
            Words::new(say, look)
        };
        taken
    }

    /// Opens the bar at this list.
    fn open_at(&mut self, list: &str) -> Result<(), String> {
        let prefix = self.lists.all().iter().find(|known| known.id == list).map(|known| known.prefix.clone());
        let before = self.source(list).map(|source| source.opened(list)).unwrap_or_default();
        self.wishes.extend([Wish::Show(SEARCH), Wish::Focus(TYPED.to_owned())]);
        self.results.set_typed(prefix.unwrap_or_default() + &before)?;
        self.find(false)
    }

    /// Hands over when another part shows this list.
    fn leave_for(&mut self) -> Result<(), String> {
        let list = self.wanted.list.clone();
        let Some(command) = self.source(&list).and_then(|source| source.elsewhere(&list)) else { return Ok(()) };
        self.wishes.extend([Wish::Hide, Wish::Run(command)]);
        self.results.set_typed(String::new())?;
        self.find(false)
    }

    fn pick(&mut self, row: usize, beside: bool, by: Actor) -> Result<(), String> {
        let Some(key) = self.results.key(row).map(str::to_owned) else { return Ok(()) };
        if self.wanted.list == HELP {
            self.results.complete(&key)?;
            self.wishes.push(Wish::Focus(TYPED.to_owned()));
            self.find(false)?;
            return self.leave_for();
        }
        let wanted = Wanted { list: self.wanted.list.clone(), text: self.wanted.text.clone(), ..self.wanted };
        // What is chosen belongs where the person was before the bar.
        let mut wishes = vec![Wish::Hide];
        let done = self.source(&wanted.list).map_or(Ok(()), |source| match beside {
            true => source.pick_beside(&key, wanted.query(), by, &mut wishes),
            false => source.pick(&key, wanted.query(), by, &mut wishes),
        });
        self.wishes.append(&mut wishes);
        done
    }
}

impl Page for SearchBar {
    fn started(&mut self, waker: PartWaker) {
        for source in &mut self.sources {
            source.started(waker.clone());
        }
    }

    fn blocks(&self) -> Vec<Block> {
        let rows = Rc::clone(&self.results.rows);
        let list = self.lists.all().iter().find(|list| list.id == self.wanted.list);
        let hint = list.map_or("", |list| list.hint.as_str());
        vec![
            Block::Field(Field {
                id: TYPED.to_owned(),
                name: "Search".to_owned(),
                value: self.results.typed().to_owned(),
                hint: hint.to_owned(),
                error: None,
            }),
            Block::Message { id: STATUS.to_owned(), words: self.say.clone() },
            Block::List(Rows {
                id: LIST.to_owned(),
                name: list.map_or("Results", |list| list.title.as_str()).to_owned(),
                rows: rows.len(),
                selected: self.chosen,
                shown: 0,
                field: Some(TYPED.to_owned()),
                row: Rc::new(move |row| rows.get(row).cloned().unwrap_or_default()),
            }),
        ]
    }

    fn act(&mut self, act: Act, by: Actor) -> Result<(), String> {
        match act {
            Act::Type(id, text) if id == TYPED => {
                self.results.set_typed(text)?;
                self.find(false)?;
                self.leave_for()
            }
            Act::Move(id, row) if id == LIST => {
                let done = self.results.choose(row);
                self.chosen = self.results.chosen();
                done
            }
            Act::Pick(id, row) if id == LIST => self.pick(row, false, by),
            Act::Press(id) => {
                let row = id.strip_prefix(BUTTON).and_then(|row| row.parse().ok());
                let Some(key) = row.and_then(|row| self.results.key(row)).map(str::to_owned) else { return Ok(()) };
                let list = self.wanted.list.clone();
                let done = self.source(&list).map_or(Ok(()), |source| source.press(&key, by));
                done.and(self.find(true))
            }
            _ => Ok(()),
        }
    }

    fn update(&mut self) {
        let list = self.wanted.list.clone();
        if self.source(&list).is_some_and(|source| source.changed(&list)) {
            if let Err(why) = self.find(true) {
                self.say = Words::new(why, Look::Bad);
            }
        }
    }

    fn person_left(&mut self) {
        for source in &mut self.sources {
            source.person_left();
        }
        self.wishes.clear();
        if let Err(why) = self.results.set_typed(String::new()).and_then(|()| self.find(false)) {
            self.say = Words::new(why, Look::Bad);
        }
    }

    fn runs(&self) -> &[&'static str] {
        &self.runs
    }

    fn key_context(&self) -> Context {
        let mut context = Context::default();
        context.set("searchBarFocus", handshake_shell_part::shortcuts::Value::Yes);
        context
    }

    fn run(&mut self, command: &'static Command, _args: Option<&Value>, by: Actor) -> bool {
        if command.name == BESIDE {
            let list = self.wanted.list.clone();
            let goes = self.source(&list).is_some_and(|source| source.goes_beside(&list));
            let Some(row) = self.chosen.filter(|_| goes) else { return false };
            if let Err(why) = self.pick(row, true, by) {
                self.say = Words::new(why, Look::Bad);
            }
            return true;
        }
        let list = self.sources.iter().flat_map(|source| source.commands()).find(|(name, _)| *name == command.name);
        let Some((_, list)) = list.copied() else { return false };
        if let Err(why) = self.open_at(list) {
            self.say = Words::new(why, Look::Bad);
        }
        true
    }

    fn wishes(&mut self) -> Vec<Wish> {
        std::mem::take(&mut self.wishes)
    }
}

/// A button behind a result. Its id is given by the bar.
pub fn button(label: &str, name: String, on: Option<bool>) -> Button {
    Button { id: String::new(), label: label.to_owned(), name, ask: None, disabled: None, on }
}
