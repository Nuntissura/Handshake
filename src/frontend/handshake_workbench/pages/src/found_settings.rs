//! The settings and the plug-ins in the search bar. A chosen one is shown on its page of the settings.

use handshake_app_state_settings_host::Shared;
use handshake_search_source::{Actor, DeliveryStatus, Found, Goal, Item, Look, Query, ResultCategory, Row, Source, Words};
use handshake_settings_registry::Place;
use handshake_settings_values::Hit;

const SETTINGS: &str = "settings";
const PLUG_INS: &str = "plug-ins";
/// Typed alone they show all plug-ins, and with other words they say nothing.
const NAMES: [&str; 6] = ["plug-in", "plug-ins", "plugin", "plugins", "extension", "extensions"];
/// More than a person looks at.
const MOST: usize = 200;

pub(crate) struct SettingSource(pub Shared);

/// The language servers, debuggers and other programs that Handshake adds when they are wanted.
pub(crate) struct PlugInSource(pub Shared);

fn is_plug_in(hit: &Hit<'_>) -> bool {
    matches!(hit, Hit::Item(item) if item.place == Place::Dependencies)
}

/// The id that the part with the settings opens, and how it looks.
fn item(hit: &Hit<'_>) -> Item {
    let (key, name, place) = match hit {
        Hit::Page(place) => (place.id().to_owned(), place.title(), place.above()),
        Hit::Setting(setting) => (format!("settings.value.{}", setting.key), setting.name, Some(setting.place)),
        Hit::Item(item) => (item.id.clone(), item.name.as_str(), Some(item.place)),
    };
    let what = if is_plug_in(hit) { "   Plug-in" } else { "" };
    let place = place.map_or_else(|| "   Settings".to_owned(), |place| format!("   Settings, {}", place.title()));
    Item { key, row: Row { words: vec![Words::new(name, Look::Normal), Words::new(format!("{what}{place}"), Look::Quiet)], ..Row::default() } }
}

impl Source for SettingSource {
    fn lists(&self) -> &[&'static str] {
        &[SETTINGS]
    }

    fn plain(&self) -> Option<&'static str> {
        Some(SETTINGS)
    }

    fn find(&mut self, query: Query<'_>) -> Found {
        let host = self.0.borrow();
        let hits = host.settings().search(query.text, None);
        Found {
            items: hits.iter().filter(|hit| !is_plug_in(hit)).take(MOST).map(item).collect(),
            category: ResultCategory::Actions,
            status: DeliveryStatus::Complete,
            say: "No setting has these words.".to_owned(),
        }
    }

    fn pick(&mut self, key: &str, _query: Query<'_>, _by: Actor, goals: &mut Vec<Goal>) -> Result<(), String> {
        goals.push(Goal::Record { kind: SETTINGS.to_owned(), id: key.to_owned() });
        Ok(())
    }
}

impl Source for PlugInSource {
    fn lists(&self) -> &[&'static str] {
        &[PLUG_INS]
    }

    fn plain(&self) -> Option<&'static str> {
        Some(PLUG_INS)
    }

    fn find(&mut self, query: Query<'_>) -> Found {
        let words = query.text.split_whitespace().filter(|word| !NAMES.contains(&word.to_lowercase().as_str()));
        let words: Vec<_> = words.collect();
        let host = self.0.borrow();
        let hits = host.settings().search(&words.join(" "), None);
        Found {
            items: hits.iter().filter(|hit| is_plug_in(hit)).take(MOST).map(item).collect(),
            category: ResultCategory::Actions,
            status: DeliveryStatus::Complete,
            say: "No plug-in has these words.".to_owned(),
        }
    }

    fn pick(&mut self, key: &str, _query: Query<'_>, _by: Actor, goals: &mut Vec<Goal>) -> Result<(), String> {
        goals.push(Goal::Record { kind: SETTINGS.to_owned(), id: key.to_owned() });
        Ok(())
    }
}
