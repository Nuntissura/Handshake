use std::cmp::Reverse;

use handshake_settings_registry::{Item, Level, Place, Setting};

use crate::Settings;

/// Something that the search field finds.
#[derive(Clone, Copy, Debug)]
pub enum Hit<'a> {
    Page(Place),
    Setting(&'a Setting),
    Item(&'a Item),
}

/// The words of a text in small letters. `editor.tabSize` has the words editor, tab and size.
fn words(text: &str) -> Vec<String> {
    let mut words = vec![String::new()];
    let mut was_small = false;
    for letter in text.chars() {
        if !letter.is_alphanumeric() || (letter.is_uppercase() && was_small) {
            words.push(String::new());
        }
        was_small = letter.is_lowercase();
        if let Some(word) = words.last_mut().filter(|_| letter.is_alphanumeric()) {
            word.extend(letter.to_lowercase());
        }
    }
    words.retain(|word| !word.is_empty());
    words
}

/// How well the texts fit; each text counts more than the next. `None` when a word is in none of them.
fn fit(wanted: &[String], texts: &[&str]) -> Option<usize> {
    let texts: Vec<Vec<String>> = texts.iter().map(|text| words(text)).collect();
    let mut points = 0;
    for wanted in wanted {
        let best = texts.iter().enumerate().flat_map(|(at, words)| {
            let weight = 2 * (texts.len() - at);
            words.iter().filter(|word| word.starts_with(wanted.as_str())).map(move |word| weight + usize::from(word == wanted))
        });
        points += best.max()?;
    }
    Some(points)
}

/// Whether every typed word starts a word of these texts. Without words: no.
pub fn names(typed: &str, texts: &[&str]) -> bool {
    let wanted = words(typed);
    !wanted.is_empty() && fit(&wanted, texts).is_some()
}

/// Words of a question that say nothing about a setting.
const SMALL: [&str; 44] = [
    "a", "an", "and", "are", "as", "at", "be", "can", "change", "could", "do", "does", "for", "how", "i", "if", "in", "is", "it",
    "its", "make", "me", "my", "not", "of", "on", "or", "set", "should", "so", "stop", "that", "the", "them", "there", "this", "to",
    "want", "what", "when", "where", "which", "with", "you",
];

/// Without the ending that a word gets in a sentence: `saving`, `saved` and `saves` all begin as `save` does.
fn stem(word: &str) -> String {
    let without = ["ing", "ed", "es", "s", "e"].into_iter().find_map(|ending| word.strip_suffix(ending));
    without.filter(|stem| stem.chars().count() >= 3).unwrap_or(word).to_owned()
}

impl Settings {
    /// The pages, settings and items in which every typed word starts a word, the best first. A whole key finds that
    /// setting alone. Without words everything comes in the order of the screen. With `changed_at` only settings that
    /// were changed there.
    pub fn search(&self, typed: &str, changed_at: Option<Level>) -> Vec<Hit<'_>> {
        let registry = self.registry();
        if let Some(setting) = registry.get(typed.trim()).filter(|_| changed_at.is_none()) {
            return vec![Hit::Setting(setting)];
        }
        let wanted = words(typed);
        let page = |place: Place| place.above().map_or(String::new(), |above| above.title().to_owned()) + " " + place.title();
        let changed = changed_at.map(|level| self.changed(level));
        let mut found: Vec<(Reverse<usize>, Place, Hit<'_>)> = Vec::new();
        if changed.is_none() && !wanted.is_empty() {
            for place in registry.places() {
                if let Some(points) = fit(&wanted, &[place.title(), "", "", "", place.id()]) {
                    found.push((Reverse(points + 1), place, Hit::Page(place)));
                }
            }
        }
        for setting in changed.unwrap_or_else(|| registry.all().collect()) {
            let choices = setting.kind.words();
            let page = page(setting.place);
            let texts = [setting.name, setting.key, setting.other_words, setting.explanation, &page, &choices];
            if let Some(points) = fit(&wanted, &texts) {
                found.push((Reverse(points), setting.place, Hit::Setting(setting)));
            }
        }
        if changed_at.is_none() {
            for item in registry.items() {
                let page = page(item.place);
                if let Some(points) = fit(&wanted, &[&item.name, &item.id, "", &item.explanation, &page, ""]) {
                    found.push((Reverse(points), item.place, Hit::Item(item)));
                }
            }
        }
        // Equal ones stay in the order in which they were registered.
        found.sort_by_key(|(points, place, _)| (*points, *place));
        found.into_iter().map(|(.., hit)| hit).collect()
    }

    /// The settings for a question in plain words, such as "how do I make the letters bigger", the best first. They have
    /// at least half of the words that say something.
    pub fn search_sentence(&self, typed: &str, changed_at: Option<Level>) -> Vec<Hit<'_>> {
        let mut wanted = words(typed);
        wanted.retain(|word| !SMALL.contains(&word.as_str()));
        let wanted: Vec<[String; 1]> = wanted.iter().map(|word| [stem(word)]).collect();
        let all = changed_at.map_or_else(|| self.registry().all().collect(), |level| self.changed(level));
        let mut found: Vec<(Reverse<(usize, usize)>, &Setting)> = Vec::new();
        for setting in all {
            let choices = setting.kind.words();
            let texts = [setting.name, setting.key, setting.other_words, setting.explanation, setting.place.title(), &choices];
            let points: Vec<usize> = wanted.iter().filter_map(|word| fit(word, &texts)).collect();
            if !points.is_empty() && 2 * points.len() >= wanted.len() {
                found.push((Reverse((points.len(), points.iter().sum())), setting));
            }
        }
        found.sort_by_key(|(points, _)| *points);
        found.into_iter().map(|(_, setting)| Hit::Setting(setting)).collect()
    }
}
