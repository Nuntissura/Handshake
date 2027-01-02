//! For `handshake_note_pane`, with the types of `handshake_note_presentation`, and for the search in notes.

use std::collections::BTreeMap;

use handshake_loom_search_query::Excluded;
use handshake_note_presentation::{CalloutType, Rgb, View};
use handshake_settings_registry::{Field, Kind, Level, Place, Setting};
use handshake_settings_values::Settings;
use serde::Deserialize;
use serde_json::json;

const VIEWS: [(&str, &str); 3] =
    [("livePreview", "Layout while typing"), ("source", "Source"), ("reading", "Reading view")];
const EXCLUDED: &str = "handshake.notes.excluded";
const ICON: &str = "\u{270E}";

pub fn settings() -> Vec<Setting> {
    let field = |name, explanation, kind, required| Field { name, explanation, kind, required };
    let callout = vec![
        field("color", "The colour, as #rrggbb.", Kind::TextThat(is_colour), true),
        field("icon", "One character before the title.", Kind::TextThat(is_icon), false),
        field("aliases", "Other names for the same type.", Kind::list(Kind::TextThat(is_callout)), false),
    ];
    vec![
        Setting::new(
            "handshake.notes.defaultView",
            Place::NoteFeatures,
            Kind::Choice(&VIEWS),
            json!("livePreview"),
            "View of a newly opened note",
            "Opened notes keep the view that they have.",
            "handshake_note_pane: NotePane::set_view",
        )
        .other_words("default view for new tabs live preview editing mode"),
        Setting::new(
            "handshake.notes.callouts",
            Place::NoteFeatures,
            Kind::table_of(is_callout, Kind::Record(callout)),
            json!({}),
            "Own types of callouts",
            "The name of each is the word in [!word]. One with the name of a type that comes with Handshake replaces it.",
            "handshake_note_pane: NotePane::set_callout_types",
        )
        .other_words("admonition box colour icon"),
        Setting::new(
            EXCLUDED,
            Place::FilesAndLinks,
            Kind::list(Kind::TextThat(is_excluded)),
            json!([]),
            "Excluded notes",
            "Search, graph and suggestions leave these out. Each is a folder or note, such as Archive or Work/Old.md, or a \
             pattern between slashes, such as /draft/.",
            "handshake_loom_search_query: Excluded::read",
        )
        .up_to(Level::Workspace)
        .other_words("excluded files ignore filters hide folder"),
    ]
}

fn is_callout(name: &str) -> Result<(), String> {
    let fits = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_');
    if name.is_empty() || !name.chars().all(fits) {
        return Err(format!("\"{name}\" has to be of small letters, digits, - and _."));
    }
    Ok(())
}

fn is_excluded(excluded: &str) -> Result<(), String> {
    if excluded.trim().is_empty() {
        return Err("Name a folder, a note or a pattern.".to_owned());
    }
    Excluded::read([excluded]).map(drop)
}

/// The list for `Excluded::read`.
pub fn excluded(settings: &Settings) -> Result<Vec<String>, String> {
    settings.get(EXCLUDED, None)
}

fn is_icon(icon: &str) -> Result<(), String> {
    // A character can be of several code points, as many symbols in colour are.
    if icon.trim().is_empty() || icon.chars().count() > 8 || icon.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("An icon is one character.".to_owned());
    }
    Ok(())
}

fn colour(text: &str) -> Option<Rgb> {
    let digits = text.strip_prefix('#').filter(|digits| digits.len() == 6 && digits.bytes().all(|c| c.is_ascii_hexdigit()))?;
    let [_, red, green, blue] = u32::from_str_radix(digits, 16).ok()?.to_be_bytes();
    Some([red, green, blue])
}

fn is_colour(text: &str) -> Result<(), String> {
    colour(text).map(drop).ok_or_else(|| format!("\"{text}\" is no colour such as #086ddd."))
}

#[derive(Deserialize)]
struct Callout {
    color: String,
    icon: Option<String>,
    #[serde(default)]
    aliases: Vec<String>,
}

/// How a newly opened note is shown, and the person's own types of callouts.
pub fn notes(settings: &Settings) -> Result<(View, Vec<CalloutType>), String> {
    let view = match settings.get::<String>("handshake.notes.defaultView", None)?.as_str() {
        "source" => View::Source,
        "reading" => View::Reading,
        _ => View::Layout,
    };
    let own: BTreeMap<String, Callout> = settings.get("handshake.notes.callouts", None)?;
    let own = own.into_iter().map(|(name, callout)| {
        let colour = colour(&callout.color).ok_or_else(|| format!("The callout {name} has no colour."))?;
        Ok(CalloutType { name, aliases: callout.aliases, colour, icon: callout.icon.unwrap_or_else(|| ICON.to_owned()) })
    });
    Ok((view, own.collect::<Result<_, String>>()?))
}
