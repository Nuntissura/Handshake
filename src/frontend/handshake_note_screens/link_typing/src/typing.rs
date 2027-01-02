use std::collections::HashSet;
use std::hash::{BuildHasher, RandomState};
use std::mem::discriminant;
use std::ops::Range;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;

use handshake_note_interface::NoteId;
use handshake_note_link_finding::{wanted, Answer, Offer, Offers, Question, Wanted, What};
use handshake_note_links::{blocks, Block, SpotFound};
use handshake_note_parse::Derived;
use handshake_text_view_session::{Actor, Assist, Change, Cursor, List, ListEntry, TextView};

use crate::entries::entry;
use crate::Source;

/// So long the next letter may take before headings and blocks are looked for.
const PAUSE: Duration = Duration::from_millis(150);

/// The note that is written in. None: the backend has not made it yet.
pub type Whose = Rc<dyn Fn() -> Option<NoteId>>;

/// The list that is shown.
struct Open {
    /// Where the line begins.
    line: usize,
    wanted: Wanted,
    offers: Offers,
    chosen: usize,
}

/// A block in another note is getting a name, and then the link to it is written.
struct Naming {
    /// Where the link comes, in the text as it is now.
    range: Range<usize>,
    wanted: Wanted,
    offers: Offers,
    offer: Offer,
    actor: Actor,
}

type Named = mpsc::Receiver<Result<String, String>>;

/// The lists for one view of a note.
pub struct LinkTyping {
    whose: Whose,
    source: Source,
    open: Option<Open>,
    /// What was asked last, with its number and where its line begins.
    asked: Option<(u64, usize, Wanted)>,
    /// The number of the newest question; a thread gives up when it has an older one.
    newest: Arc<AtomicU64>,
    answers: (mpsc::Sender<(u64, Answer)>, mpsc::Receiver<(u64, Answer)>),
    /// The text changed since the list was made.
    is_old: bool,
    naming: Option<(Naming, Named)>,
    /// Why there is no list, and the place that it is about.
    problem: Option<(usize, String)>,
}

/// What is typed at the only cursor, and where its line begins.
fn typed_at(view: &mut TextView) -> Option<(usize, Wanted)> {
    let (line, before) = view.line_before_caret();
    let is_caret = matches!(view.selections().cursors.cursors(), [one] if one.anchor == one.head);
    if !is_caret || view.is_read_only() {
        return None;
    }
    let (text, _) = view.document().text();
    let caret = line + before.len();
    let next = text.byte_to_line(caret)? + 1;
    let end = text.line_to_byte(next).unwrap_or(text.len_bytes()).max(caret);
    let after = text.byte_slice_to_string(caret..end);
    Some((line, wanted(&before, after.trim_end_matches(['\r', '\n']))?))
}

/// A name that no block of the note has.
fn fresh_name(taken: &HashSet<&str>) -> String {
    let mut names = (0u64..).map(|number| format!("{:06x}", RandomState::new().hash_one(number) & 0xff_ffff));
    names.find(|name| !taken.contains(name.as_str())).expect("the numbers do not end")
}

impl LinkTyping {
    pub fn new(whose: Whose, source: Source) -> Self {
        Self {
            whose,
            source,
            open: None,
            asked: None,
            newest: Arc::default(),
            answers: mpsc::channel(),
            is_old: false,
            naming: None,
            problem: None,
        }
    }

    /// Empty for a note that is not made yet.
    fn note(&self) -> NoteId {
        (self.whose)().unwrap_or_else(|| NoteId(String::new()))
    }

    fn close(&mut self) {
        self.newest.fetch_add(1, Ordering::Relaxed);
        (self.open, self.asked, self.problem, self.is_old) = (None, None, None, false);
    }

    /// Looks for what fits at the cursor. False: no link and no tag is typed there.
    fn ask(&mut self, view: &mut TextView, on_demand: bool) -> bool {
        let typed = typed_at(view).filter(|(_, wanted)| {
            // At the start of a line `#` alone begins a heading more often than a tag.
            on_demand || !matches!(&wanted.what, What::Tag { words } if words.is_empty() && wanted.range.start == 0)
        });
        let (Some((line, wanted)), Some(finder)) = (typed, (self.source.finder)()) else {
            self.close();
            return false;
        };
        (self.problem, self.is_old) = (None, false);
        // Until the answer is there the list stays, when it is one of the same things.
        if self.open.as_ref().is_some_and(|open| discriminant(&open.wanted.what) != discriminant(&wanted.what)) {
            self.open = None;
        }
        let number = self.newest.fetch_add(1, Ordering::Relaxed) + 1;
        let (note, newest) = (self.note(), Arc::clone(&self.newest));
        let (send, wake) = (self.answers.0.clone(), Arc::clone(&self.source.wake));
        let excluded = (self.source.choices)().excluded;
        let (text, _) = view.document().text();
        self.asked = Some((number, line, wanted.clone()));
        let work = move || {
            if !matches!(wanted.what, What::Note { .. } | What::Tag { .. } | What::Shown { .. }) {
                std::thread::sleep(PAUSE);
            }
            if newest.load(Ordering::Relaxed) != number {
                return;
            }
            let answer = finder.find(&Question { note, text: text.to_string(), line, wanted, excluded });
            // Nobody listens any more when the view was closed.
            if send.send((number, answer)).is_ok() {
                wake();
            }
        };
        if let Err(error) = std::thread::Builder::new().name("note-links".to_owned()).spawn(work) {
            self.close();
            self.problem = Some((line, format!("The list could not be made: {error}")));
        }
        true
    }

    fn take_answers(&mut self) {
        while let Ok((number, answer)) = self.answers.1.try_recv() {
            let Some((_, line, wanted)) = self.asked.take_if(|asked| asked.0 == number) else { continue };
            self.open = None;
            match answer {
                Ok(Some(offers)) if !offers.all.is_empty() => {
                    self.open = Some(Open { line, wanted, offers, chosen: 0 });
                }
                Ok(_) => {}
                Err(why) => self.problem = Some((line + wanted.range.start, why)),
            }
        }
    }

    /// Writes the link to the block that has its name now.
    fn take_name(&mut self, view: &mut TextView) {
        let named = match self.naming.as_ref().map(|(_, named)| named.try_recv()) {
            None | Some(Err(mpsc::TryRecvError::Empty)) => return,
            Some(Err(mpsc::TryRecvError::Disconnected)) => Err("The block got no name.".to_owned()),
            Some(Ok(named)) => named,
        };
        let Some((Naming { range, wanted, offers, offer, actor }, _)) = self.naming.take() else { return };
        let style = (self.source.choices)().style;
        let written = named.and_then(|name| {
            let text = offers.text(&offer, &self.note(), &wanted, Some(&name), style);
            text.ok_or_else(|| "The note is not there any more.".to_owned())
        });
        let text = match written {
            Ok(text) => text,
            Err(why) => {
                self.problem = Some((range.start, why));
                return;
            }
        };
        let (now, revision) = view.document().text();
        if range.end > now.len_bytes() || !now.byte_slice_to_string(range.clone()).starts_with("[[") {
            return;
        }
        if (range.start..=range.end).contains(&view.caret()) {
            view.replace(range, &text, actor);
        } else if view.document().change(actor, "Link to Block", revision, &[(range.clone(), text)]).is_err() {
            self.problem = Some((range.start, "The text changed, so the link was not written.".to_owned()));
        }
    }

    fn choose(&mut self, entry: usize, view: &mut TextView, actor: Actor) {
        let open = self.open.take();
        self.close();
        let (Some(Open { wanted: old, offers, .. }), Some((line, wanted))) = (open, typed_at(view)) else { return };
        let is_same = discriminant(&old.what) == discriminant(&wanted.what);
        let Some(offer) = offers.all.get(entry).filter(|_| is_same).cloned() else { return };
        let range = line + wanted.range.start..line + wanted.range.end;
        let made = Naming { range, wanted, offers, offer, actor };
        match &made.offer {
            Offer::Block(spot) if spot.name.is_none() && spot.note == self.note() => {
                self.link_own_block(spot.clone(), made, view);
            }
            Offer::Block(spot) if spot.name.is_none() => self.name_block(spot.clone(), made),
            offer => {
                let style = (self.source.choices)().style;
                match made.offers.text(offer, &self.note(), &made.wanted, None, style) {
                    Some(text) => _ = view.replace(made.range, &text, actor),
                    None => self.problem = Some((made.range.start, "The note is not there any more.".to_owned())),
                }
            }
        }
    }

    /// Gives a block of this note a name and writes the link to it, in one undo step.
    fn link_own_block(&mut self, spot: SpotFound, made: Naming, view: &mut TextView) {
        let Naming { range, wanted, offers, offer, actor } = made;
        let (text, revision) = view.document().text();
        let text = text.to_string();
        let all = blocks(&text, &Derived::full(&text));
        let taken: HashSet<&str> = all.iter().filter_map(|block| Some(block.name.as_ref()?.0.as_str())).collect();
        let is_it = |block: &&Block| block.name.is_none() && text[block.range.clone()].trim_end() == spot.text;
        let block = all.iter().filter(is_it).min_by_key(|block| block.range.start.abs_diff(spot.range.start));
        let name = fresh_name(&taken);
        let link = offers.text(&offer, &self.note(), &wanted, Some(&name), (self.source.choices)().style);
        let (Some(block), Some(link)) = (block, link) else {
            self.problem = Some((range.start, "This block is not there any more.".to_owned()));
            return;
        };
        let (at, sign) = block.name_it(&text, &name);
        let is_before = at <= range.start;
        let caret = range.start + link.len() + if is_before { sign.len() } else { 0 };
        let (link, sign) = ((range, link), (at..at, sign));
        let edits = if is_before { [sign, link] } else { [link, sign] };
        if view.document().change(actor, "Link to Block", revision, &edits).is_ok() {
            view.set_selections(vec![Cursor::caret(caret)]);
        }
    }

    fn name_block(&mut self, spot: SpotFound, made: Naming) {
        let Some(finder) = (self.source.finder)() else { return };
        let (send, named) = mpsc::channel();
        let wake = Arc::clone(&self.source.wake);
        let work = move || {
            if send.send(finder.name_block(&spot)).is_ok() {
                wake();
            }
        };
        match std::thread::Builder::new().name("note-block".to_owned()).spawn(work) {
            Ok(_) => self.naming = Some((made, named)),
            Err(error) => self.problem = Some((made.range.start, format!("The block got no name: {error}"))),
        }
    }

    /// `#`, `^` or `|` was typed behind a part of a name: the name that is chosen in the list takes its place.
    fn complete(&mut self, sign: &str, view: &mut TextView, actor: Actor) {
        // While a newer list is on its way this one is not for what was typed.
        let Some(open) = self.open.as_ref().filter(|_| self.asked.is_none()) else { return };
        let goes_on = match &open.wanted.what {
            What::Note { words } => !words.is_empty(),
            What::Heading { .. } | What::AnyHeading { .. } | What::Block { .. } | What::AnyBlock { .. } => sign == "|",
            What::Shown { .. } | What::Tag { .. } => false,
        };
        let offer = open.offers.all.get(open.chosen).filter(|_| goes_on);
        let Some(address) = offer.and_then(|offer| open.offers.open_text(offer, &self.note())) else { return };
        let escape = if open.wanted.in_table && sign == "|" { "\\" } else { "" };
        let start = open.wanted.range.start;
        let (line, before) = view.line_before_caret();
        if before.get(start..).is_some_and(|typed| typed.starts_with("[[") && typed.ends_with(sign)) {
            view.replace(line + start..line + before.len(), &format!("{address}{escape}{sign}"), actor);
        }
    }

    fn step(&mut self, by: isize) {
        if let Some(open) = &mut self.open {
            let many = open.offers.all.len();
            // One step goes around, a page does not.
            open.chosen = if by.abs() == 1 {
                (open.chosen + many).saturating_add_signed(by) % many
            } else {
                open.chosen.saturating_add_signed(by).min(many - 1)
            };
        }
    }
}

impl Assist for LinkTyping {
    fn frame(&mut self, view: &mut TextView) {
        self.take_name(view);
        if self.is_old && (self.open.is_some() || self.asked.is_some()) {
            self.ask(view, false);
        }
        self.take_answers();
    }

    fn context(&self) -> Vec<&'static str> {
        self.open.iter().map(|_| "suggestWidgetVisible").collect()
    }

    fn run(&mut self, command: &str, view: &mut TextView, actor: Actor) -> bool {
        if command == "trigger_completion" {
            return self.ask(view, true);
        }
        let Some(chosen) = self.open.as_ref().map(|open| open.chosen) else { return false };
        match command {
            "previous_completion" => self.step(-1),
            "next_completion" => self.step(1),
            "move_cursor_page_up" => self.step(-10),
            "move_cursor_page_down" => self.step(10),
            "accept_completion" => self.choose(chosen, view, actor),
            "dismiss_completion" => self.close(),
            _ => return false,
        }
        true
    }

    fn changed(&mut self, change: &Change, _view: &mut TextView) {
        self.is_old = true;
        if let Some((naming, _)) = &mut self.naming {
            for edit in change.edits.iter() {
                naming.range = edit.moved(&naming.range);
            }
        }
    }

    fn typed(&mut self, text: &str, view: &mut TextView, actor: Actor) {
        // A model gets no list: it writes what it means.
        if actor != Actor::Person {
            return self.close();
        }
        if matches!(text, "#" | "^" | "|") {
            self.complete(text, view, actor);
        }
        self.ask(view, false);
    }

    fn moved(&mut self, _view: &mut TextView, _focused: bool) {
        self.close();
    }

    fn list(&self) -> Option<List> {
        if let Some((at, why)) = &self.problem {
            let entries = vec![ListEntry { text: why.clone(), ..ListEntry::default() }];
            return Some(List { at: *at, entries, ..List::default() });
        }
        let open = self.open.as_ref()?;
        let note = self.note();
        let entries = open.offers.all.iter().map(|offer| entry(&open.offers, offer, &note, &open.wanted)).collect();
        Some(List { at: open.line + open.wanted.range.start, entries, chosen: open.chosen, ..List::default() })
    }

    fn pick(&mut self, entry: usize, view: &mut TextView, actor: Actor) {
        self.choose(entry, view, actor);
    }
}
