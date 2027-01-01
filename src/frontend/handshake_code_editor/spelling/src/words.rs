//! The words in a text that are worth checking.

/// Shorter words are mostly names and abbreviations in code.
const SHORTEST: usize = 4;

pub(crate) struct Word<'a> {
    /// The byte where it starts.
    pub at: usize,
    pub word: &'a str,
}

fn is_apostrophe(ch: char) -> bool {
    matches!(ch, '\'' | '\u{2019}')
}

/// A letter, or an accent that is written as a character of its own.
fn is_letter(ch: char) -> bool {
    ch.is_alphabetic() || ('\u{300}'..='\u{36f}').contains(&ch)
}

fn worth_checking(word: &str) -> bool {
    word.chars().count() >= SHORTEST && word.chars().any(char::is_lowercase)
}

/// The words between spaces that are no address.
fn chunks(text: &str) -> impl Iterator<Item = Word<'_>> {
    text.split(char::is_whitespace)
        .map(|word| Word { at: word.as_ptr() as usize - text.as_ptr() as usize, word })
        .filter(|chunk| !chunk.word.is_empty())
        .filter(|chunk| !(chunk.word.contains("://") || chunk.word.contains('@') || chunk.word.contains("www.")))
}

pub(crate) fn words(text: &str) -> Vec<Word<'_>> {
    let mut words = Vec::new();
    for chunk in chunks(text) {
        let mut chars = chunk.word.char_indices().peekable();
        while let Some((start, first)) = chars.next() {
            if first == '\\' {
                chars.next();
                continue;
            }
            if !first.is_alphanumeric() {
                continue;
            }
            let (mut end, mut has_digit) = (start + first.len_utf8(), first.is_numeric());
            while let Some((at, ch)) = chars.next_if(|(_, ch)| is_letter(*ch) || ch.is_numeric() || is_apostrophe(*ch)) {
                has_digit |= ch.is_numeric();
                end = at + ch.len_utf8();
            }
            let word = chunk.word[start..end].trim_end_matches(is_apostrophe);
            if !has_digit && worth_checking(word) {
                words.push(Word { at: chunk.at + start, word });
            }
        }
    }
    words
}

/// The parts of a name with capitals inside it: `getHTMLPage` is `get`, `HTML` and `Page`. Gives those worth
/// checking.
pub(crate) fn pieces(word: &str) -> Vec<Word<'_>> {
    let chars: Vec<(usize, char)> = word.char_indices().collect();
    let mut starts = vec![0];
    for at in 1..chars.len() {
        let (before, ch) = (chars[at - 1].1, chars[at].1);
        let ends_capitals = before.is_uppercase() && chars.get(at + 1).is_some_and(|(_, after)| after.is_lowercase());
        if ch.is_uppercase() && (before.is_lowercase() || ends_capitals) {
            starts.push(chars[at].0);
        }
    }
    starts.push(word.len());
    starts
        .windows(2)
        .map(|piece| Word { at: piece[0], word: &word[piece[0]..piece[1]] })
        .filter(|piece| worth_checking(piece.word))
        .collect()
}
