//! The search bar without its screen.

use std::rc::Rc;
use std::time::{Duration, Instant};

use handpick::{parse_query, QueryPurpose};
use handshake_code_editor_quick_open::{List, Lists, HELP};
use handshake_search_source::{Actor, DeliveryStatus, Found, Goal, Item, Look, Query, ResultCategory, Row, Source, Waker, Words};
use unicode_normalization::UnicodeNormalization;

use crate::results::{Chosen, Results};
use crate::writing::{Note, Writing};

const FILES: &str = "files";
const COMMANDS: &str = "commands";
const SETTINGS: &str = "settings";
const NOTES: &str = "notes";
const TAGGED: &str = "tagged";
/// The command that opens the chosen result to the side.
pub const BESIDE: &str = "explorer_open_to_side";
/// So long nobody types before nothing found becomes a note.
const PAUSE: Duration = Duration::from_millis(180);

/// What a change of the text leads to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Turn {
    Search,
    /// The bar became this quick note, which begins with this text; the bar itself is empty now.
    Note(Note, String),
}

/// What the window has to do after something was chosen.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Done {
    /// The card closes before the goals are carried out: what is chosen belongs where the person was before.
    pub closes: bool,
    pub goals: Vec<Goal>,
}

/// How the line under the bar is meant.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum State {
    #[default]
    Quiet,
    Busy,
    Bad,
}

/// Where to look for what is typed.
struct Wanted {
    list: String,
    text: String,
    /// Plain text: every source that has something for that is asked, and it can become a note.
    is_plain: bool,
}

impl Wanted {
    fn nothing() -> Self {
        Self { list: String::new(), text: String::new(), is_plain: false }
    }

    fn query<'t>(&'t self, list: &'t str) -> Query<'t> {
        Query { list, text: &self.text }
    }

    fn purpose(&self) -> QueryPurpose {
        if self.is_plain { QueryPurpose::SearchWrite } else { QueryPurpose::Commands }
    }
}

pub struct SearchBar {
    sources: Vec<Box<dyn Source>>,
    lists: Lists,
    results: Results,
    writing: Writing,
    wanted: Wanted,
    /// The number of the chosen row. Asked of Handpick after each change.
    chosen: Option<usize>,
    say: (String, State),
    /// When the text changed, until it was looked at whether it is a note.
    typed_at: Option<Instant>,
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
        (QueryPurpose::Commands, _) => COMMANDS,
        (QueryPurpose::Settings, _) => SETTINGS,
        (_, None | Some("file")) => FILES,
        (_, Some("note")) => NOTES,
        (_, Some(kind)) => return Err(format!("The search bar does not find anything of the type {kind} yet.")),
    };
    if let Some(tag) = &parsed.tag {
        let text = [std::slice::from_ref(tag), &parsed.words].concat().join(" ");
        return Ok(Wanted { list: TAGGED.to_owned(), text, is_plain: false });
    }
    let filter = [("in", &parsed.area), ("is", &parsed.task)].into_iter().find(|(_, value)| value.is_some());
    if let Some((name, _)) = filter {
        return Err(format!("The search bar cannot filter with {name}: yet."));
    }
    if let Some(unknown) = parsed.unsupported.first() {
        return Err(format!("{unknown} is not a filter of the search bar."));
    }
    let is_plain = parsed.purpose == QueryPurpose::SearchWrite && parsed.result_type.is_none();
    Ok(Wanted { list: list.to_owned(), text: parsed.words.join(" "), is_plain })
}

impl SearchBar {
    /// Of two sources with the same list the last one counts.
    ///
    /// # Errors
    ///
    /// A mistake in the code of Handshake, not of the person.
    pub fn new(sources: Vec<Box<dyn Source>>) -> Result<Self, String> {
        let lists = Lists::standard(|id| sources.iter().any(|source| source.lists().contains(&id)));
        let wanted = Wanted { list: FILES.to_owned(), is_plain: true, ..Wanted::nothing() };
        let (results, writing) = (Results::new()?, Writing::new()?);
        Ok(Self { sources, lists, results, writing, wanted, chosen: None, say: Default::default(), typed_at: None })
    }

    /// Call it once, before the first search. The waker asks for [`SearchBar::update`] from any thread.
    pub fn started(&mut self, waker: &Waker) {
        for source in &mut self.sources {
            source.started(Waker::clone(waker));
        }
    }

    /// The commands that [`SearchBar::run`] knows.
    pub fn commands(&self) -> Vec<&'static str> {
        self.sources.iter().flat_map(|source| source.commands()).map(|(command, _)| *command).collect()
    }

    pub fn typed(&self) -> &str {
        self.results.typed()
    }

    fn list(&self) -> Option<&List> {
        self.lists.all().iter().find(|list| list.id == self.wanted.list)
    }

    /// For the empty bar.
    pub fn hint(&self) -> &str {
        if self.note().is_some() {
            return "Search";
        }
        match self.list() {
            Some(list) if !list.prefix.is_empty() => &list.hint,
            _ => "Search, or write a note",
        }
    }

    /// What the results are.
    pub fn title(&self) -> &str {
        self.list().filter(|_| !self.wanted.is_plain).map_or("Results", |list| &list.title)
    }

    pub fn rows(&self) -> &Rc<Vec<Row>> {
        &self.results.rows
    }

    pub fn chosen(&self) -> Option<usize> {
        self.chosen
    }

    /// For the person, under the bar.
    pub fn say(&self) -> (&str, State) {
        (&self.say.0, self.say.1)
    }

    /// The quick note that is open.
    pub fn note(&self) -> Option<Note> {
        self.writing.open()
    }

    /// The pinned quick notes, the oldest first.
    pub fn pins(&self) -> &[Note] {
        self.writing.pins()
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
                Ok(Wanted { list: list.id.clone(), text: text.to_owned(), ..Wanted::nothing() })
            }
            _ => read(&typed),
        }
    }

    fn helped(&self, text: &str) -> Found {
        let fits = |line: &str| text.split_whitespace().all(|word| line.contains(&word.to_lowercase()));
        let lists = self.lists.all().iter().filter(|list| !list.prefix.is_empty() && list.id != HELP);
        let fitting = lists.filter(|list| fits(&format!("{} {}", list.prefix, list.title).to_lowercase()));
        let row = |list: &List| {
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

    /// The lists in which to look: several for plain text.
    fn lists_for(&self, wanted: &Wanted) -> Vec<String> {
        if !wanted.is_plain || wanted.text.is_empty() {
            return vec![wanted.list.clone()];
        }
        let mut lists: Vec<String> = Vec::new();
        for list in self.sources.iter().filter_map(|source| source.plain()) {
            if !lists.iter().any(|known| known == list) {
                lists.push(list.to_owned());
            }
        }
        if lists.is_empty() { vec![wanted.list.clone()] } else { lists }
    }

    fn find(&mut self, keep_choice: bool) -> Result<(), String> {
        let (wanted, problem) = match self.wanted() {
            Ok(wanted) => (wanted, None),
            Err(why) => (Wanted::nothing(), Some(why)),
        };
        let nothing = |status, say| Found { items: Vec::new(), category: ResultCategory::Actions, status, say };
        let found: Vec<(String, Found)> = match problem {
            Some(why) => vec![(HELP.to_owned(), nothing(DeliveryStatus::Failed, why))],
            None if wanted.list == HELP => vec![(HELP.to_owned(), self.helped(&wanted.text))],
            None => {
                let mut found = Vec::new();
                for list in self.lists_for(&wanted) {
                    let of_list = match self.source(&list) {
                        Some(source) => source.find(wanted.query(&list)),
                        None => nothing(DeliveryStatus::Failed, "This is not in the window yet.".to_owned()),
                    };
                    found.push((list, of_list));
                }
                found
            }
        };
        self.wanted = wanted;
        // The first that is not ready, or else the first, says why there is nothing.
        let looked = |found: &Found| matches!(found.status, DeliveryStatus::Complete | DeliveryStatus::StaleIndex);
        let speaks = found.iter().find(|(_, found)| !looked(found)).or(found.first());
        let mut say = speaks.map(|(_, found)| found.say.clone()).unwrap_or_default();
        let missing = found.iter().filter(|(_, found)| found.status == DeliveryStatus::StaleIndex && !found.say.is_empty());
        let missing: String = missing.map(|(_, found)| found.say.clone() + " ").collect();
        if self.wanted.is_plain && found.len() > 1 && found.iter().all(|(_, found)| looked(found)) {
            say = format!("{missing}Nothing is found. Go on writing for a quick note.");
        }
        let has_more = found.len() == 1 && self.source(&self.wanted.list.clone()).is_some_and(|source| source.goes_beside(&found[0].0));
        let (status, first) = self.results.take(found, keep_choice)?;
        self.chosen = self.results.chosen();
        let state = match status {
            DeliveryStatus::Failed | DeliveryStatus::Offline => State::Bad,
            DeliveryStatus::Pending | DeliveryStatus::Partial => State::Busy,
            DeliveryStatus::Complete | DeliveryStatus::StaleIndex => State::Quiet,
        };
        self.say = if self.results.rows.is_empty() || state == State::Bad {
            (say, state)
        } else {
            let many = if self.results.are_cut { "There are more. Type more of the name to see them. " } else { "" };
            let beside = if has_more || self.wanted.is_plain { "Ctrl+Enter opens a file to the side." } else { "" };
            (format!("{missing}{many}{beside}"), State::Quiet)
        };
        if self.note().is_none() && self.typed_at.is_some() {
            self.writing.found(status, first)?;
        }
        Ok(())
    }

    /// The text in the bar becomes the beginning of the note.
    fn turn(&mut self, is_note: bool) -> Result<Turn, String> {
        let Some(note) = self.note().filter(|_| is_note) else { return Ok(Turn::Search) };
        let text = self.results.typed().to_owned();
        self.typed_at = None;
        self.results.set_typed(String::new())?;
        self.find(false)?;
        Ok(Turn::Note(note, text))
    }

    /// The person changed the text in the bar. While a quick note is open this only searches.
    ///
    /// # Errors
    ///
    /// What the person has to know.
    pub fn set_typed(&mut self, text: String, now: Instant) -> Result<Turn, String> {
        self.results.set_typed(text)?;
        if self.note().is_some() {
            return self.find(false).map(|()| Turn::Search);
        }
        let purpose = self.wanted().map_or(QueryPurpose::Commands, |wanted| wanted.purpose());
        self.writing.typed(purpose)?;
        self.typed_at = Some(now);
        self.find(false)?;
        let text = self.results.typed().to_owned();
        let is_long = self.writing.is_long(&text)?;
        self.turn(is_long)
    }

    /// The text does not fit in the bar.
    ///
    /// # Errors
    ///
    /// What the person has to know.
    pub fn overflows(&mut self) -> Result<Turn, String> {
        if self.note().is_some() || self.typed_at.is_none() {
            return Ok(Turn::Search);
        }
        let text = self.results.typed().to_owned();
        let is_note = self.writing.overflows(&text)?;
        self.turn(is_note)
    }

    /// Enter was pressed while there is nothing to choose: the text becomes the first line of a note, unless a list is
    /// still being searched.
    ///
    /// # Errors
    ///
    /// What the person has to know.
    pub fn line_ends(&mut self) -> Result<Turn, String> {
        if !self.wanted.is_plain || !self.results.rows.is_empty() || self.say.1 == State::Busy {
            return Ok(Turn::Search);
        }
        Ok(match self.overflows()? {
            Turn::Note(note, text) => Turn::Note(note, text + "\n"),
            Turn::Search => Turn::Search,
        })
    }

    /// Takes in what the sources found since, and turns into a note when they all found nothing. Call it before each
    /// drawing, but not while an input method composes.
    ///
    /// # Errors
    ///
    /// What the person has to know.
    pub fn update(&mut self, now: Instant) -> Result<Turn, String> {
        let mut is_other = false;
        for list in self.lists_for(&self.wanted) {
            is_other |= self.source(&list).is_some_and(|source| source.changed(&list));
        }
        if is_other {
            self.find(true)?;
        }
        if self.note().is_some() || self.typed_at.is_none_or(|at| now < at + PAUSE) {
            return Ok(Turn::Search);
        }
        let text = self.results.typed().to_owned();
        let is_note = self.writing.is_note(&text)?;
        if text.trim().is_empty() {
            self.typed_at = None;
        }
        self.turn(is_note)
    }

    /// When [`SearchBar::update`] has to be called although nothing happens.
    pub fn again(&self, now: Instant) -> Option<Duration> {
        let at = self.typed_at.filter(|_| self.note().is_none())?;
        (at + PAUSE).checked_duration_since(now).filter(|after| !after.is_zero())
    }

    /// Empties the bar, and searches nothing any more.
    fn clear(&mut self) -> Result<(), String> {
        if self.note().is_none() {
            self.writing.close(false)?;
        }
        self.typed_at = None;
        self.results.set_typed(String::new())?;
        self.find(false)
    }

    /// Opens the bar at the list of this command. `None`: it is not one of [`SearchBar::commands`].
    ///
    /// # Errors
    ///
    /// What the person has to know.
    pub fn run(&mut self, command: &str) -> Option<Result<(), String>> {
        let found = self.sources.iter().flat_map(|source| source.commands()).find(|(name, _)| *name == command);
        let (_, list) = found.copied()?;
        let prefix = self.lists.all().iter().find(|known| known.id == list).map(|known| known.prefix.clone());
        let before = self.source(list).map(|source| source.opened(list)).unwrap_or_default();
        let text = prefix.unwrap_or_default() + &before;
        Some(self.clear().and_then(|()| self.results.set_typed(text)).and_then(|()| self.find(false)))
    }

    /// The bar was pressed: names that are kept from before are read again.
    ///
    /// # Errors
    ///
    /// What the person has to know.
    pub fn opened(&mut self) -> Result<(), String> {
        if !self.results.typed().is_empty() {
            return Ok(());
        }
        if let Some(source) = self.source(FILES) {
            source.opened(FILES);
        }
        self.find(false)
    }

    /// Nothing is typed, and there is nothing to offer.
    pub fn is_empty(&self) -> bool {
        self.results.typed().is_empty() && self.results.rows.is_empty()
    }

    /// Hands over when another part shows this list.
    ///
    /// # Errors
    ///
    /// What the person has to know.
    pub fn elsewhere(&mut self) -> Result<Done, String> {
        let list = self.wanted.list.clone();
        let Some(command) = self.source(&list).and_then(|source| source.elsewhere(&list)) else { return Ok(Done::default()) };
        self.clear()?;
        Ok(Done { closes: true, goals: vec![Goal::Command(command)] })
    }

    /// # Errors
    ///
    /// What the person has to know.
    pub fn choose(&mut self, row: usize) -> Result<(), String> {
        let done = self.results.choose(row);
        self.chosen = self.results.chosen();
        done
    }

    /// Whether the chosen result can be opened to the side.
    pub fn goes_beside(&mut self) -> bool {
        let chosen = self.chosen.and_then(|row| self.results.at(row));
        chosen.is_some_and(|Chosen { list, .. }| self.source(&list).is_some_and(|source| source.goes_beside(&list)))
    }

    /// This result was chosen. What has to be done comes also when something went wrong.
    pub fn pick(&mut self, row: usize, beside: bool, by: Actor) -> (Done, Result<(), String>) {
        let Some(Chosen { list, key }) = self.results.at(row) else { return (Done::default(), Ok(())) };
        if list == HELP {
            let done = self.results.complete(&key).and_then(|()| self.find(false)).and_then(|()| self.elsewhere());
            return match done {
                Ok(done) => (done, Ok(())),
                Err(why) => (Done::default(), Err(why)),
            };
        }
        let mut goals = Vec::new();
        let wanted = std::mem::replace(&mut self.wanted, Wanted::nothing());
        let done = self.source(&list).map_or(Ok(()), |source| match beside {
            true => source.pick_beside(&key, wanted.query(&list), by, &mut goals),
            false => source.pick(&key, wanted.query(&list), by, &mut goals),
        });
        self.wanted = wanted;
        if let Some(at) = goals.iter().position(|goal| matches!(goal, Goal::Type(_))) {
            let Goal::Type(text) = goals.remove(at) else { return (Done::default(), Ok(())) };
            let goes_on = self.clear().and_then(|()| self.results.set_typed(text)).and_then(|()| self.find(false));
            return (Done { closes: false, goals }, done.and(goes_on));
        }
        let done = done.and(self.clear());
        (Done { closes: true, goals }, done)
    }

    /// The button behind this result was pressed.
    ///
    /// # Errors
    ///
    /// What the person has to know.
    pub fn press(&mut self, row: usize, by: Actor) -> Result<(), String> {
        let Some(Chosen { list, key }) = self.results.at(row) else { return Ok(()) };
        let done = self.source(&list).map_or(Ok(()), |source| source.press(&key, by));
        done.and(self.find(true))
    }

    /// Closes the card. `keeps`: the quick note that is open has text, and is pinned. Without one the bar is emptied.
    ///
    /// # Errors
    ///
    /// What the person has to know; then the note is still open.
    pub fn close(&mut self, keeps: bool) -> Result<(), String> {
        if self.note().is_some() {
            self.writing.close(keeps)?;
        }
        self.clear()
    }

    /// The pin of this note was pressed: opens the note, after [`SearchBar::close`].
    ///
    /// # Errors
    ///
    /// What the person has to know.
    pub fn open_pin(&mut self, note: Note) -> Result<(), String> {
        self.clear()?;
        self.writing.open_pin(note)
    }

    /// A quick note from before a restart is a pin again. `None`: the person is typing or has a note open, so later.
    ///
    /// # Errors
    ///
    /// What the person has to know.
    pub fn bring_back(&mut self) -> Result<Option<Note>, String> {
        if self.note().is_some() || !self.results.typed().is_empty() {
            return Ok(None);
        }
        self.clear()?;
        self.writing.bring_back().map(Some)
    }

    /// Nothing of the person who left may stay. The texts of the notes go with whoever shows them.
    ///
    /// # Errors
    ///
    /// What the person has to know.
    pub fn person_left(&mut self) -> Result<(), String> {
        for source in &mut self.sources {
            source.person_left();
        }
        self.writing = Writing::new()?;
        self.clear()
    }
}
