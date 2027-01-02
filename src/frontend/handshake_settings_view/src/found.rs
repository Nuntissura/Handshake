//! What the field for searching finds.

use handshake_app_state_settings_host::SettingsHost;
use handshake_settings_registry::{Level, Place};
use handshake_settings_values::{names, Hit};

use crate::places::Places;

/// Typed before the words, it leaves only the settings for special cases.
const ADVANCED: &str = "@tag:advanced";

/// The levels at which something can be chosen now.
pub(crate) fn levels(host: &SettingsHost) -> Vec<Level> {
    let mut levels = vec![Level::Person];
    if host.settings().target(Level::Workspace).is_some() {
        levels.push(Level::Workspace);
    }
    if host.folder_text().is_some() {
        levels.push(Level::Folder);
    }
    levels
}

/// For whom the person chooses now.
pub(crate) fn level(host: &SettingsHost, places: &Places) -> Level {
    levels(host).into_iter().find(|level| *level == places.level).unwrap_or(Level::Person)
}

/// The numbers of the pages in the list whose name fits the typed words.
pub(crate) fn pages(places: &Places) -> Vec<usize> {
    if places.only_changed {
        return Vec::new();
    }
    let fits = |at: &usize| {
        let (title, level) = places.names[*at];
        let above = places.names[..*at].iter().rfind(|(_, other)| *other < level).map_or("", |(title, _)| title);
        names(&places.typed, &[title, places.ids[*at], above])
    };
    (0..places.names.len()).filter(fits).collect()
}

/// The settings and their items that fit the typed words, the best first.
pub(crate) fn found<'a>(host: &'a SettingsHost, places: &Places) -> Vec<Hit<'a>> {
    let (settings, changed_at) = (host.settings(), places.only_changed.then(|| level(host, places)));
    if let Some(words) = places.typed.trim().strip_prefix(ADVANCED) {
        let mut hits = settings.search(words, changed_at);
        hits.retain(|hit| matches!(hit, Hit::Setting(setting) if setting.advanced));
        return hits;
    }
    let mut hits = settings.search(&places.typed, changed_at);
    hits.retain(|hit| !matches!(hit, Hit::Page(_)));
    if hits.is_empty() && pages(places).is_empty() && !places.typed.trim().is_empty() && host.options().settings_screen.questions {
        return settings.search_sentence(&places.typed, changed_at);
    }
    hits
}

pub(crate) fn place_of(hit: &Hit<'_>) -> Place {
    match hit {
        Hit::Page(place) => *place,
        Hit::Setting(setting) => setting.place,
        Hit::Item(item) => item.place,
    }
}
