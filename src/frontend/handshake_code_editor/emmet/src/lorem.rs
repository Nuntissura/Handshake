//! Filler text: `lorem`, `lorem10`, `lorem5-10`, `loremru4`.

use std::hash::{BuildHasher, Hasher, RandomState};
use std::sync::LazyLock;

struct Language {
    /// The words that the first text starts with.
    start: Vec<String>,
    words: Vec<String>,
}

fn language(data: &str) -> Language {
    let data: serde_json::Value = serde_json::from_str(data).unwrap_or_default();
    let list = |name: &str| {
        let words = data[name].as_array().into_iter().flatten();
        words.filter_map(|word| word.as_str().map(str::to_owned)).collect()
    };
    Language { start: list("common"), words: list("words") }
}

static LATIN: LazyLock<Language> = LazyLock::new(|| language(include_str!("../tables/lorem_latin.json")));
static RUSSIAN: LazyLock<Language> = LazyLock::new(|| language(include_str!("../tables/lorem_russian.json")));
static SPANISH: LazyLock<Language> = LazyLock::new(|| language(include_str!("../tables/lorem_spanish.json")));

/// The most words of one text.
const MOST: usize = 10_000;

pub(crate) struct Words {
    language: &'static Language,
    least: usize,
    most: usize,
}

/// Numbers for a text that nobody has to guess.
struct Chance(u64);

impl Chance {
    fn new() -> Self {
        Self(RandomState::new().build_hasher().finish() | 1)
    }

    fn below(&mut self, end: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % end.max(1) as u64) as usize
    }
}

impl Words {
    /// What the name of an element asks for; `None` for another name.
    pub fn of(name: &str) -> Option<Self> {
        let rest = name.strip_prefix("lorem")?;
        let at = rest.find(|ch: char| !ch.is_ascii_lowercase()).unwrap_or(rest.len());
        let (code, numbers) = rest.split_at(at);
        let language = match code {
            "" => &*LATIN,
            "ru" => &*RUSSIAN,
            "sp" => &*SPANISH,
            _ => return None,
        };
        let (least, most) = match numbers.split_once('-') {
            _ if numbers.is_empty() => (30, 30),
            Some((least, most)) => (least.parse().ok()?, most.parse().ok()?),
            None => (numbers.parse().ok()?, numbers.parse().ok()?),
        };
        let least = usize::clamp(least, 1, MOST);
        Some(Self { language, least, most: usize::clamp(most, least, MOST) })
    }

    pub fn write(&self, is_first: bool) -> String {
        let mut chance = Chance::new();
        let count = self.least + chance.below(self.most - self.least + 1);
        let start = if is_first { &self.language.start[..] } else { &[] };
        let mut words: Vec<String> = start.iter().take(count).cloned().collect();
        let mut out: Vec<String> = Vec::with_capacity(count);
        while out.len() < count {
            let length = (words.len() + 3 + chance.below(12)).min(count - out.len());
            while words.len() < length {
                let word = &self.language.words[chance.below(self.language.words.len())];
                // No word twice in a row.
                if words.last() != Some(word) {
                    words.push(word.clone());
                }
            }
            let last = words.len() - 1;
            for (at, word) in words.iter_mut().enumerate() {
                if at == 0 {
                    let mut letters = word.chars();
                    *word = letters.next().into_iter().flat_map(char::to_uppercase).chain(letters).collect();
                }
                if at == last {
                    word.push(['.', '.', '.', '!', '?'][chance.below(5)]);
                } else if at >= 1 && !word.ends_with(',') && at + 1 < last && chance.below(7) == 0 {
                    word.push(',');
                }
            }
            out.append(&mut words);
        }
        out.join(" ")
    }
}
