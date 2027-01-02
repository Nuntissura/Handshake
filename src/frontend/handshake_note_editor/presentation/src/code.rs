//! The colours of code blocks, from the same highlighter as the code editor.

use std::collections::HashMap;
use std::ops::Range;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;

use handshake_code_editor_highlight::{HighlightScope, HighlightSpan, Highlighter, Language};
use handshake_note_structure::Structure;

/// A code block: the start of its top-level block and its number there.
type Key = (usize, usize);

struct Asked {
    key: Key,
    language: &'static Language,
    code: String,
}

struct Found {
    key: Key,
    code: String,
    spans: Vec<HighlightSpan>,
}

#[derive(Default)]
struct Known {
    language: &'static str,
    /// What was asked for last.
    asked: String,
    /// The code that `spans` belong to.
    code: String,
    spans: Vec<HighlightSpan>,
}

/// Colours code on a thread of its own, so that typing never waits for it.
pub struct CodeColours {
    ask: Sender<Asked>,
    found: Receiver<Found>,
    known: HashMap<Key, Known>,
}

impl CodeColours {
    /// `ready` is called from the thread when there is something new to show.
    pub fn new(ready: Arc<dyn Fn() + Send + Sync>) -> Self {
        let (ask, asked) = channel::<Asked>();
        let (give, found) = channel();
        std::thread::spawn(move || {
            let mut by_language: HashMap<&'static str, Option<Highlighter>> = HashMap::new();
            while let Ok(Asked { key, language, code }) = asked.recv() {
                let highlighter = by_language.entry(language.id).or_insert_with(|| Highlighter::for_language(language));
                let spans = highlighter.as_mut().map(|one| one.highlight(code.as_bytes())).unwrap_or_default();
                if give.send(Found { key, code, spans }).is_err() {
                    return;
                }
                ready();
            }
        });
        Self { ask, found, known: HashMap::new() }
    }

    /// The colours of one line of a code block, as places in the note. New ones come a moment later; until then the
    /// code before the change keeps those it had.
    pub fn line(&mut self, note: &Structure, block: usize, number: usize, line: usize) -> Vec<(Range<usize>, HighlightScope)> {
        while let Ok(found) = self.found.try_recv() {
            if let Some(known) = self.known.get_mut(&found.key).filter(|known| known.asked == found.code) {
                (known.code, known.spans) = (found.code, found.spans);
            }
        }
        let Some((start, of)) = note.block_at(block).filter(|(start, _)| *start == block) else {
            return Vec::new();
        };
        let Some(language) = of.codes.get(number).and_then(|code| language(&code.language)) else {
            return Vec::new();
        };
        let (mut code, mut place) = (String::new(), None);
        for (index, range) in of.code_lines(number).enumerate() {
            let text = &note.text()[start + range.start..start + range.end];
            if index == line {
                place = Some((start + range.start, code.len()..code.len() + text.len()));
            }
            code.push_str(text);
            code.push('\n');
        }
        let Some((shown, place)) = place else { return Vec::new() };
        let known = self.known.entry((block, number)).or_default();
        if known.language != language.id {
            *known = Known { language: language.id, ..Known::default() };
        }
        let same = known.code.bytes().zip(code.bytes()).take_while(|(old, new)| old == new).count();
        if known.asked != code {
            known.asked.clone_from(&code);
            let _ = self.ask.send(Asked { key: (block, number), language, code });
        }
        let in_line = |span: &&HighlightSpan| {
            span.byte_range.start < place.end && span.byte_range.end > place.start && span.byte_range.end <= same
        };
        let spans = known.spans.iter().filter(in_line).map(|span| {
            let from = span.byte_range.start.max(place.start) - place.start;
            let to = span.byte_range.end.min(place.end) - place.start;
            (shown + from..shown + to, span.scope)
        });
        spans.collect()
    }
}

/// The language that the word after a fence names.
fn language(word: &str) -> Option<&'static Language> {
    let word = word.trim_matches(['{', '}', '.']).to_ascii_lowercase();
    if word.is_empty() {
        return None;
    }
    Language::by_id(&word).or_else(|| Language::by_extension(&word))
}
