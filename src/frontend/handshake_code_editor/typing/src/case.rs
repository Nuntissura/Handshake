//! Changing the case of letters and the way words are put together in a name.

use handshake_code_editor_selection::lines::word_around;

use crate::apply::Change;
use crate::{Place, Typing};

#[derive(Clone, Copy)]
pub(crate) enum Case {
    Upper,
    Lower,
    Title,
    Snake,
    Camel,
    Pascal,
    Kebab,
}

fn capital(word: &str) -> String {
    let mut characters = word.chars();
    match characters.next() {
        Some(first) => first
            .to_uppercase()
            .chain(characters.flat_map(char::to_lowercase))
            .collect(),
        None => String::new(),
    }
}

/// The words of a name: `parseHTTPBody`, `parse_http_body` and `parse-http-body` have three.
fn words(name: &str) -> Vec<String> {
    let characters: Vec<char> = name.chars().collect();
    let mut words = vec![String::new()];
    for (index, &character) in characters.iter().enumerate() {
        if character == '_' || character == '-' {
            words.push(String::new());
            continue;
        }
        let before = index.checked_sub(1).map(|index| characters[index]);
        let next_is_small = characters
            .get(index + 1)
            .is_some_and(|next| next.is_lowercase());
        let starts_word = character.is_uppercase()
            && before.is_some_and(|before| {
                before.is_lowercase()
                    || before.is_numeric()
                    || (before.is_uppercase() && next_is_small)
            });
        if starts_word {
            words.push(String::new());
        }
        if let Some(word) = words.last_mut() {
            word.push(character);
        }
    }
    words.retain(|word| !word.is_empty());
    words
}

/// Each name in `text` with its words joined anew. Everything between names stays, and so do the signs at the
/// start and the end of a name.
fn each_name(text: &str, join: impl Fn(Vec<String>) -> String) -> String {
    let in_name =
        |character: char| character.is_alphanumeric() || character == '_' || character == '-';
    let mut result = String::new();
    let mut rest = text;
    while !rest.is_empty() {
        let name_end = rest.find(|c| !in_name(c)).unwrap_or(rest.len());
        let (name, behind) = rest.split_at(name_end);
        let core = name.trim_matches(['_', '-']);
        if core.is_empty() {
            result.push_str(name);
        } else {
            let lead = name.len() - name.trim_start_matches(['_', '-']).len();
            result.push_str(&name[..lead]);
            result.push_str(&join(words(core)));
            result.push_str(&name[lead + core.len()..]);
        }
        let gap = behind.find(in_name).unwrap_or(behind.len());
        result.push_str(&behind[..gap]);
        rest = &behind[gap..];
    }
    result
}

fn converted(text: &str, case: Case) -> String {
    let small = |words: Vec<String>, between: &str| {
        let words: Vec<String> = words.iter().map(|word| word.to_lowercase()).collect();
        words.join(between)
    };
    match case {
        Case::Upper => text.to_uppercase(),
        Case::Lower => text.to_lowercase(),
        Case::Title => {
            let mut result = String::new();
            for part in text.split_inclusive(|c: char| !c.is_alphanumeric() && c != '\'') {
                result.push_str(&capital(part));
            }
            result
        }
        Case::Snake => each_name(text, |words| small(words, "_")),
        Case::Kebab => each_name(text, |words| small(words, "-")),
        Case::Pascal => each_name(text, |words| {
            words.iter().map(|word| capital(word)).collect()
        }),
        Case::Camel => each_name(text, |words| {
            let mut words = words.into_iter();
            let first = words.next().unwrap_or_default().to_lowercase();
            first + &words.map(|word| capital(&word)).collect::<String>()
        }),
    }
}

impl Typing {
    /// The selections, or the word at each bare caret.
    pub(crate) fn change_case(&mut self, case: Case, place: &mut Place) -> usize {
        let cursors = place.selections.cursors.cursors();
        let changes = cursors
            .iter()
            .map(|cursor| {
                let bare = !cursor.is_selection();
                let range = if bare {
                    word_around(cursor.head, place.buffer)
                } else {
                    cursor.range()
                };
                let text = converted(&place.buffer.byte_slice_to_string(range.clone()), case);
                let (anchor, head) = match (bare, cursor.head >= cursor.anchor) {
                    (true, _) => {
                        let at_end = cursor.head == range.end;
                        let inside = if at_end {
                            text.len()
                        } else {
                            cursor.head - range.start
                        };
                        (inside, inside)
                    }
                    (_, true) => (0, text.len()),
                    (_, false) => (text.len(), 0),
                };
                Change {
                    range,
                    text,
                    anchor,
                    head,
                }
            })
            .collect();
        self.change_all(changes, place)
    }
}
