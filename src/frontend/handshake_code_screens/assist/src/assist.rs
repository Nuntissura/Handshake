//! Snippets and file paths while typing in one view.

use std::ops::Range;
use std::sync::{mpsc, Arc};

use document_state::Actor;
use handshake_code_editor_snippets::{suggest_in_string, Facts, Inserted, Layout, Library, Session, Snippet, Suggestions};

use crate::offer::{self, before_cursors, Inserts, ItemKind, Offered};
use crate::{Editor, Wake};

/// The keys that it wants to have before the editor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    Up,
    Down,
    PageUp,
    PageDown,
    Enter,
    Tab,
    ShiftTab,
    Escape,
}

/// What is listed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Offers {
    /// Something is listed while the person types, and not only when asked for.
    pub while_typing: bool,
    pub snippets: bool,
    pub paths: bool,
}

impl Default for Offers {
    fn default() -> Self {
        Self { while_typing: true, snippets: true, paths: true }
    }
}

/// File paths that are being looked up for this place in the text.
struct Asked {
    cursor: usize,
    line: usize,
    typed_from: String,
    found: mpsc::Receiver<Option<Suggestions>>,
}

pub struct Assist {
    library: Arc<Library>,
    offers: Offers,
    wake: Wake,
    offered: Option<Offered>,
    asked: Option<Asked>,
    /// The snippets being filled in, a later one inside an earlier one. Each has one place for every cursor.
    filling: Vec<Vec<Session>>,
}

/// The word around a cursor.
fn word_around(line: &str, at: usize) -> &str {
    let is_word = |ch: char| ch.is_alphanumeric() || ch == '_';
    let start = line[..at].trim_end_matches(is_word).len();
    let end = line.len() - line[at..].trim_start_matches(is_word).len();
    &line[start..end]
}

impl Assist {
    pub fn new(library: Arc<Library>, wake: Wake) -> Self {
        Self { library, offers: Offers::default(), wake, offered: None, asked: None, filling: Vec::new() }
    }

    pub fn set_library(&mut self, library: Arc<Library>) {
        self.library = library;
    }

    pub fn set_offers(&mut self, offers: Offers) {
        self.offers = offers;
    }

    /// For the list of all snippets.
    pub fn snippets(&self, editor: &dyn Editor) -> Vec<Snippet> {
        let at = editor.selections().last().map_or(0, |selection| selection.start);
        self.library.for_language(&editor.language(at)).cloned().collect()
    }

    /// The list to draw under [`Offered::at`].
    pub fn offered(&self) -> Option<&Offered> {
        self.offered.as_ref()
    }

    /// The person typed or deleted a character. Call [`edited`](Self::edited) first.
    pub fn typed(&mut self, editor: &dyn Editor) {
        if self.offers.while_typing {
            self.offer(editor, false);
        } else {
            self.close();
        }
    }

    /// The person asked what fits here, with Ctrl+Space.
    pub fn ask(&mut self, editor: &dyn Editor) {
        self.offer(editor, true);
    }

    fn offer(&mut self, editor: &dyn Editor, asked: bool) {
        self.offered = offer::snippets(editor, &self.library, asked).filter(|_| self.offers.snippets);
        self.asked = None;
        if !self.offers.paths {
            return;
        }
        let selections = editor.selections();
        let ([selection], Some(file)) = (&selections[..], editor.file()) else { return };
        let (folder, cursor) = (editor.folder(), selection.end);
        let (_, line) = editor.line(cursor);
        let text = editor.text(line.clone());
        let (send, found) = mpsc::channel();
        let (wake, looked) = (Arc::clone(&self.wake), text.clone());
        let started = std::thread::Builder::new().name("file-paths".to_owned()).spawn(move || {
            let _ = send.send(suggest_in_string(&looked, cursor - line.start, &file, folder.as_deref()));
            wake();
        });
        // Without a thread there are no paths to choose from, and typing goes on.
        if started.is_ok() {
            self.asked = Some(Asked { cursor, line: line.start, typed_from: text, found });
        }
    }

    /// Takes in the file paths that were found. Call it before every drawing.
    pub fn update(&mut self, editor: &dyn Editor) {
        let Some(asked) = self.asked.take() else { return };
        match asked.found.try_recv() {
            Ok(Some(found)) if editor.selections() == [asked.cursor..asked.cursor] => {
                let typed = asked.typed_from.get(found.replace.clone()).unwrap_or_default().to_owned();
                if let Some(paths) = offer::paths(found, asked.line, &typed) {
                    self.offered = Some(paths);
                }
            }
            Err(mpsc::TryRecvError::Empty) => self.asked = Some(asked),
            Ok(_) | Err(mpsc::TryRecvError::Disconnected) => {}
        }
    }

    pub fn close(&mut self) {
        self.offered = None;
        self.asked = None;
    }

    /// The text changed, but not by [`Editor::edit`]: `range` became `length` bytes. Of a change in several places this
    /// is called from the last place to the first.
    pub fn edited(&mut self, range: Range<usize>, length: usize) {
        for sessions in &mut self.filling {
            sessions.retain_mut(|session| {
                let own = session.range();
                if range.end < own.start {
                    session.shifted(range.clone(), length);
                    true
                } else {
                    range.start > own.end || session.edited(range.clone(), length)
                }
            });
        }
        self.filling.retain(|sessions| !sessions.is_empty());
    }

    /// The person went to another place without typing.
    pub fn moved(&mut self, editor: &dyn Editor) {
        self.close();
        let selections = editor.selections();
        let holds = |sessions: &Vec<Session>| {
            selections.iter().all(|selection| {
                sessions.iter().map(Session::range).any(|own| own.start <= selection.start && selection.end <= own.end)
            })
        };
        let inside = self.filling.iter().take_while(|sessions| holds(sessions)).count();
        self.filling.truncate(inside);
    }

    /// Lists texts that can come in the place of `range`, such as the words that were meant.
    pub fn propose(&mut self, range: Range<usize>, texts: &[String]) {
        self.asked = None;
        self.offered = offer::values(texts, vec![range]);
    }

    /// A snippet is being filled in.
    pub fn is_filling(&self) -> bool {
        !self.filling.is_empty()
    }

    /// The person clicked a row of the list.
    pub fn choose(&mut self, row: usize, editor: &mut dyn Editor, by: Actor) -> Result<(), String> {
        let Some(offered) = self.offered.take() else { return Ok(()) };
        self.asked = None;
        let Some(item) = offered.items.get(row) else { return Ok(()) };
        match &item.inserts {
            Inserts::Snippet(snippet) => self.put(snippet, offered.replace, editor, by),
            Inserts::Text(text) => {
                let edits = offered.replace.into_iter().map(|range| (range, text.clone())).collect();
                let cursors = self.change(edits, editor, by)?;
                editor.select(cursors.into_iter().map(|range| range.end..range.end).collect());
                if item.kind == ItemKind::Folder {
                    self.offer(editor, false);
                }
                Ok(())
            }
        }
    }

    /// Puts a snippet at every cursor, in the place of what is selected.
    pub fn insert(&mut self, snippet: &Snippet, editor: &mut dyn Editor, by: Actor) -> Result<(), String> {
        self.close();
        let selections = editor.selections();
        self.put(snippet, selections, editor, by)
    }

    /// Runs the text of a snippet that a language server suggested, in the place of `replace` around the last cursor. At
    /// the other cursors the same letters are replaced, where they stand there too.
    pub fn suggested(
        &mut self,
        body: &str,
        replace: Range<usize>,
        editor: &mut dyn Editor,
        by: Actor,
    ) -> Result<(), String> {
        self.close();
        let selections = editor.selections();
        let Some(last) = selections.last().cloned() else { return Ok(()) };
        let typed = editor.text(replace.start.min(last.start)..last.start);
        let mut places = before_cursors(editor, &selections, &typed);
        if let Some(place) = places.last_mut() {
            *place = replace;
        }
        let snippet = Snippet { body: body.to_owned(), ..Snippet::default() };
        self.put(&snippet, places, editor, by)
    }

    /// Changes the text, and gives where the new texts are.
    fn change(
        &mut self,
        edits: Vec<(Range<usize>, String)>,
        editor: &mut dyn Editor,
        by: Actor,
    ) -> Result<Vec<Range<usize>>, String> {
        let places: Vec<(Range<usize>, usize)> =
            edits.iter().map(|(range, new)| (range.clone(), new.len())).collect();
        editor.edit(edits, by)?;
        for (range, length) in places.iter().rev() {
            self.edited(range.clone(), *length);
        }
        let (mut added, mut removed) = (0, 0);
        Ok(places
            .into_iter()
            .map(|(range, length)| {
                let start = range.start + added - removed;
                added += length;
                removed += range.len();
                start..start + length
            })
            .collect())
    }

    fn put(
        &mut self,
        snippet: &Snippet,
        places: Vec<Range<usize>>,
        editor: &mut dyn Editor,
        by: Actor,
    ) -> Result<(), String> {
        let (file, folder) = (editor.file(), editor.folder());
        let ((step, line_break), clipboard) = (editor.layout(), editor.clipboard());
        let selections = editor.selections();
        let written = places.iter().enumerate().map(|(index, place)| {
            let (number, line) = editor.line(place.start);
            let text = editor.text(line.clone());
            let inward = &text[..place.start - line.start];
            let (line_comment, block_comment) = editor.comment_signs(place.start);
            let selected = selections.get(index).map_or_else(String::new, |own| editor.text(own.clone()));
            let facts = Facts {
                file: file.as_deref(),
                folder: folder.as_deref(),
                selected: &selected,
                line: &text,
                word: word_around(&text, (place.end - line.start).min(text.len())),
                line_index: number,
                cursor_index: index,
                clipboard: clipboard.as_deref(),
                line_comment: &line_comment,
                block_comment: block_comment.as_ref().map(|(start, end)| (start.as_str(), end.as_str())),
            };
            let indent = &inward[..inward.len() - inward.trim_start().len()];
            snippet.insert(&facts, Layout { indent, step: &step, line_break: &line_break })
        });
        let written: Vec<Inserted> = written.collect();
        let edits = places.into_iter().zip(written.iter().map(|inserted| inserted.text.clone())).collect();
        let new = self.change(edits, editor, by)?;
        let sessions: Vec<Session> =
            written.iter().zip(&new).filter_map(|(inserted, at)| Session::start(inserted, at.start)).collect();
        if sessions.is_empty() {
            // The only stop is where the cursor ends.
            let end = |(inserted, at): (&Inserted, &Range<usize>)| {
                let stop = inserted.stops.last().and_then(|stop| stop.places.first());
                stop.map_or(at.end..at.end, |place| at.start + place.range.start..at.start + place.range.end)
            };
            editor.select(written.iter().zip(&new).map(end).collect());
        } else {
            self.filling.push(sessions);
            self.show_stop(editor);
        }
        Ok(())
    }

    /// Selects the stop to fill in, and lists its values when it has them.
    fn show_stop(&mut self, editor: &mut dyn Editor) {
        let Some(sessions) = self.filling.last() else { return };
        let stops = sessions.iter().flat_map(|session| &session.current().places);
        let mut places: Vec<Range<usize>> = stops.map(|place| place.range.clone()).collect();
        places.sort_by_key(|range| range.start);
        let choices = sessions[0].current().choices.clone();
        // Nothing is left to fill in after the last stop.
        if sessions[0].at_end() {
            self.filling.pop();
        }
        editor.select(places.clone());
        self.offered = offer::values(&choices, places);
    }

    /// Goes to the next stop or the one before.
    fn go(&mut self, forward: bool, editor: &mut dyn Editor, by: Actor) -> Result<(), String> {
        self.close();
        let Some(sessions) = self.filling.last() else { return Ok(()) };
        let mut edits: Vec<_> =
            sessions.iter().flat_map(|session| session.transforms(|range| editor.text(range))).collect();
        if !edits.is_empty() {
            edits.sort_by_key(|(range, _)| range.start);
            self.change(edits, editor, by)?;
        }
        let Some(sessions) = self.filling.last_mut() else { return Ok(()) };
        // Each was made of the same snippet, so all have the same stops.
        let gone = sessions.iter_mut().fold(false, |gone, session| session.go(forward) || gone);
        if gone {
            self.show_stop(editor);
        }
        Ok(())
    }

    /// Whether it took the key. Ask it before the editor does anything with it.
    pub fn key(&mut self, key: Key, editor: &mut dyn Editor, by: Actor) -> Result<bool, String> {
        if let Some(offered) = &mut self.offered {
            match key {
                Key::Up => offered.step(-1),
                Key::Down => offered.step(1),
                Key::PageUp => offered.step(-10),
                Key::PageDown => offered.step(10),
                Key::Escape => self.close(),
                Key::Enter | Key::Tab => {
                    let row = offered.selected;
                    self.choose(row, editor, by)?;
                }
                Key::ShiftTab => {
                    self.close();
                    return self.key(key, editor, by);
                }
            }
            return Ok(true);
        }
        if self.filling.is_empty() {
            return Ok(false);
        }
        match key {
            Key::Tab | Key::ShiftTab => self.go(key == Key::Tab, editor, by)?,
            Key::Escape => self.filling.clear(),
            _ => return Ok(false),
        }
        Ok(true)
    }
}
