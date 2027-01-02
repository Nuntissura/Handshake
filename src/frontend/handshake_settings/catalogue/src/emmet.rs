//! For `handshake_code_editor_emmet`.

use std::collections::BTreeMap;

use handshake_code_editor_emmet::{Closing, Settings as Emmet, Syntax};
use handshake_settings_registry::{Field, Kind, Place, Setting};
use handshake_settings_values::Settings;
use serde::Deserialize;
use serde_json::json;

pub fn settings() -> Vec<Setting> {
    let start = Emmet::default();
    let new = |key, kind, start, name, explanation, read_by| {
        Setting::new(key, Place::Languages, kind, start, name, explanation, read_by).other_words("abbreviation html css")
    };
    const SETTINGS: &str = "handshake_code_editor_emmet: Settings";
    const SYNTAX: &str = "handshake_code_editor_emmet: Syntax::of_language";
    let field = |name, explanation, kind| Field { name, explanation, kind, required: false };
    vec![
        new(
            "emmet.includeLanguages",
            Kind::table(Kind::TextThat(has_emmet)),
            json!({}),
            "Emmet in more languages",
            "A language, each with the language whose abbreviations it gets, such as \"markdown\": \"html\".",
            SYNTAX,
        ),
        new(
            "emmet.excludeLanguages",
            Kind::list(Kind::Text),
            json!(["markdown"]),
            "Languages without Emmet",
            "Abbreviations do nothing in these languages.",
            SYNTAX,
        ),
        new(
            "emmet.variables",
            Kind::table(Kind::Text),
            json!(start.variables),
            "Emmet variables",
            "What ${name} stands for in an abbreviation.",
            SETTINGS,
        ),
        new(
            "emmet.preferences",
            Kind::Record(vec![
                field("css.intUnit", "The unit after a whole number.", Kind::Text),
                field("css.floatUnit", "The unit after a number with a point.", Kind::Text),
                field(
                    "css.fuzzySearchMinScore",
                    "How well a short name of a style must fit, from 0 to 1.",
                    Kind::Number { least: 0.0, most: 1.0 },
                ),
                field(
                    "output.inlineBreak",
                    "So many inline elements beside each other get lines of their own. 0: never.",
                    Kind::Whole { least: 0, most: 1000 },
                ),
                field(
                    "output.selfClosingStyle",
                    "How an element without content ends.",
                    Kind::or_nothing(Kind::Choice(&[("html", "<br>"), ("xhtml", "<br />"), ("xml", "<br/>")])),
                ),
                field("profile.allowCompactBoolean", "disabled in the place of disabled=\"disabled\".", Kind::OnOff),
            ]),
            json!({
                "css.intUnit": start.whole_unit,
                "css.floatUnit": start.float_unit,
                "css.fuzzySearchMinScore": start.least_score,
                "output.inlineBreak": start.inline_break,
                "output.selfClosingStyle": null,
                "profile.allowCompactBoolean": start.short_booleans,
            }),
            "Emmet preferences",
            "How the code that Emmet makes looks.",
            SETTINGS,
        ),
        new(
            "handshake.emmet.units",
            Kind::table(Kind::Text),
            json!(start.units),
            "Short names of units",
            "What a letter after a number stands for in a style, such as \"p\": \"%\".",
            SETTINGS,
        ),
        new(
            "handshake.emmet.singleQuotes",
            Kind::OnOff,
            json!(start.single_quotes),
            "Single quotes in Emmet",
            "Attributes get ' in the place of \".",
            SETTINGS,
        ),
    ]
}

fn has_emmet(language: &str) -> Result<(), String> {
    Syntax::of_language(language).map(drop).ok_or_else(|| format!("There are no abbreviations for \"{language}\"."))
}

#[derive(Deserialize)]
struct Preferences {
    #[serde(rename = "css.intUnit")]
    whole_unit: String,
    #[serde(rename = "css.floatUnit")]
    float_unit: String,
    #[serde(rename = "css.fuzzySearchMinScore")]
    least_score: f64,
    #[serde(rename = "output.inlineBreak")]
    inline_break: usize,
    #[serde(rename = "output.selfClosingStyle")]
    closing: Option<String>,
    #[serde(rename = "profile.allowCompactBoolean")]
    short_booleans: bool,
}

/// Making an `Emmet` of it takes a moment: keep that until the settings change.
pub fn emmet(settings: &Settings) -> Result<Emmet, String> {
    let preferences: Preferences = settings.get("emmet.preferences", None)?;
    Ok(Emmet {
        html_snippets: BTreeMap::new(),
        css_snippets: BTreeMap::new(),
        variables: settings.get("emmet.variables", None)?,
        closing: preferences.closing.as_deref().map(|closing| match closing {
            "xhtml" => Closing::Xhtml,
            "xml" => Closing::Xml,
            _ => Closing::Html,
        }),
        single_quotes: settings.get("handshake.emmet.singleQuotes", None)?,
        short_booleans: preferences.short_booleans,
        inline_break: preferences.inline_break,
        least_score: preferences.least_score,
        whole_unit: preferences.whole_unit,
        float_unit: preferences.float_unit,
        units: settings.get("handshake.emmet.units", None)?,
    })
}

/// The abbreviations of a language by its [name](crate::language_name); `None` when it has none.
pub fn syntax(settings: &Settings, language: &str) -> Result<Option<Syntax>, String> {
    let without: Vec<String> = settings.get("emmet.excludeLanguages", None)?;
    let more: BTreeMap<String, String> = settings.get("emmet.includeLanguages", None)?;
    Ok(match more.get(language) {
        Some(like) => Syntax::of_language(like),
        None if without.iter().any(|name| name == language) => None,
        None => Syntax::of_language(language),
    })
}
