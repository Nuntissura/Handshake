//! Spell checking of text, comments and strings in Dutch and English, without a screen toolkit. It only tells
//! where the unknown words are; the text itself never holds a mark.

mod words;

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::sync::LazyLock;

use spellbook::Dictionary;

use crate::words::{pieces, words, Word};

/// Words in software that are in no word list. Our own list.
static SOFTWARE: LazyLock<HashSet<&str>> = LazyLock::new(|| include_str!("../words/software.txt").lines().collect());

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Language {
    Dutch,
    EnglishUs,
    EnglishUk,
}

impl Language {
    pub const ALL: [Self; 3] = [Self::Dutch, Self::EnglishUs, Self::EnglishUk];

    /// For a setting.
    pub fn code(self) -> &'static str {
        match self {
            Self::Dutch => "nl",
            Self::EnglishUs => "en-US",
            Self::EnglishUk => "en-GB",
        }
    }

    /// The licence of the word list. The product has to show it with its other licences.
    pub fn licence(self) -> &'static str {
        match self {
            Self::Dutch => include_str!("../words/nl_NL.license.txt"),
            Self::EnglishUs => include_str!("../words/en_US.license.txt"),
            Self::EnglishUk => include_str!("../words/en_GB.license.txt"),
        }
    }

    fn lists(self) -> (&'static str, &'static str) {
        match self {
            Self::Dutch => (include_str!("../words/nl_NL.aff"), include_str!("../words/nl_NL.dic")),
            Self::EnglishUs => (include_str!("../words/en_US.aff"), include_str!("../words/en_US.dic")),
            Self::EnglishUk => (include_str!("../words/en_GB.aff"), include_str!("../words/en_GB.dic")),
        }
    }
}

/// The words that the person added. The host keeps them with the account.
pub trait OwnWords {
    /// Asked with the word as it is written and with small letters.
    fn contains(&self, word: &str) -> bool;
}

/// The word lists of the chosen languages. A word is right when one of them has it.
pub struct Speller {
    dictionaries: Vec<Dictionary>,
}

fn capitalised(word: &str) -> String {
    let mut chars = word.chars();
    chars.next().map_or_else(String::new, |first| first.to_uppercase().collect::<String>() + chars.as_str())
}

impl Speller {
    /// Reads the word lists, which takes a moment, so that belongs on another thread.
    pub fn load(languages: &[Language]) -> Result<Self, String> {
        let read = |language: &Language| {
            let (rules, words) = language.lists();
            Dictionary::new(rules, words)
                .map_err(|error| format!("The word list for {} cannot be read: {error}", language.code()))
        };
        Ok(Self { dictionaries: languages.iter().map(read).collect::<Result<_, _>>()? })
    }

    fn knows(&self, word: &str, own: &dyn OwnWords) -> bool {
        let small = word.to_lowercase();
        if SOFTWARE.contains(small.as_str()) || own.contains(word) || own.contains(&small) {
            return true;
        }
        // Names are also right without a capital, as they are written in code.
        let name = capitalised(&small);
        self.dictionaries.iter().any(|words| words.check(word) || words.check(&small) || words.check(&name))
    }

    /// The unknown words in these parts of the text, as bytes of the whole text. The parts are the comments and
    /// strings of code, or the paragraphs of a text. Words of fewer than four letters, words with digits, words
    /// in capitals, addresses and the letter after a backslash are passed by.
    pub fn check(&self, text: &str, parts: &[Range<usize>], own: &dyn OwnWords) -> Vec<Range<usize>> {
        let mut seen: HashMap<&str, bool> = HashMap::new();
        let mut unknown = Vec::new();
        for part in parts {
            let Some(inside) = text.get(part.clone()) else { continue };
            for Word { at, word } in words(inside) {
                let mut known = |word| *seen.entry(word).or_insert_with(|| self.knows(word, own));
                if known(word) || word.strip_suffix("'s").or(word.strip_suffix("\u{2019}s")).is_some_and(&mut known) {
                    continue;
                }
                // `getUserName` is three words.
                for Word { at: inner, word } in pieces(word) {
                    if !known(word) {
                        let start = part.start + at + inner;
                        unknown.push(start..start + word.len());
                    }
                }
            }
        }
        unknown
    }

    /// Words that may have been meant, the best ones first. Takes some time, so it is for one word at a time.
    pub fn suggest(&self, word: &str, limit: usize) -> Vec<String> {
        let lists: Vec<Vec<String>> = self
            .dictionaries
            .iter()
            .map(|words| {
                let mut found = Vec::new();
                words.suggest(word, &mut found);
                found
            })
            .collect();
        // The first of each language, then the second of each, and so on.
        let longest = lists.iter().map(Vec::len).max().unwrap_or(0);
        let mut best: Vec<String> = Vec::new();
        for found in (0..longest).flat_map(|place| lists.iter().filter_map(move |list| list.get(place))) {
            if best.len() == limit {
                break;
            }
            if !best.contains(found) {
                best.push(found.clone());
            }
        }
        best
    }
}
