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
}
