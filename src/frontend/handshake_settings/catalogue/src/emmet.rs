//! For `handshake_code_editor_emmet`.

use std::collections::BTreeMap;

use handshake_code_editor_emmet::{Case, Closing, Comment, Filters, Profile, Settings as Emmet, Syntax};
use handshake_settings_registry::{Field, Kind, Place, Setting};
use handshake_settings_values::Settings;
use serde::Deserialize;
use serde_json::{json, Value};

pub fn settings() -> Vec<Setting> {
    let start = Emmet::default();
    let new = |key, kind, start, name, explanation, read_by| {
        Setting::new(key, Place::Languages, kind, start, name, explanation, read_by).other_words("abbreviation html css")
    };
    const SETTINGS: &str = "handshake_code_editor_emmet: Settings";
    const PROFILE: &str = "handshake_code_editor_emmet: Profile";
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
        )
        .advanced(),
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
                field(
                    "output.reverseAttributes",
                    "What is typed comes before the attributes of a snippet, whose values count.",
                    Kind::OnOff,
                ),
                field("format.noIndentTags", "The content of these elements is not indented.", Kind::list(Kind::Text)),
                field(
                    "format.forceIndentationForTags",
                    "These elements get a line for their content also when they are empty.",
                    Kind::list(Kind::Text),
                ),
                field("bem.elementSeparator", "Between a block and its element in a class, for |bem.", Kind::Text),
                field("bem.modifierSeparator", "Before a modifier in a class, for |bem.", Kind::Text),
                field("filter.commentTrigger", "An element with one of these attributes gets the comment of |c.", Kind::list(Kind::Text)),
                field("filter.commentBefore", "The comment before the element. [#ID] is its id after a #.", Kind::Text),
                field("filter.commentAfter", "The comment after the element. [.CLASS] is its class after a dot.", Kind::Text),
                field("css.color.short", "#fff in the place of #ffffff.", Kind::OnOff),
                field("css.valueSeparator", "Between a property and its value in CSS.", Kind::Text),
                field("css.propertyEnd", "After a value in CSS.", Kind::Text),
                field("scss.valueSeparator", "Between a property and its value in SCSS.", Kind::Text),
                field("scss.propertyEnd", "After a value in SCSS.", Kind::Text),
                field("less.valueSeparator", "Between a property and its value in Less.", Kind::Text),
                field("less.propertyEnd", "After a value in Less.", Kind::Text),
                field("sass.valueSeparator", "Between a property and its value in Sass.", Kind::Text),
                field("sass.propertyEnd", "After a value in Sass.", Kind::Text),
                field("stylus.valueSeparator", "Between a property and its value in Stylus.", Kind::Text),
                field("stylus.propertyEnd", "After a value in Stylus.", Kind::Text),
            ]),
            json!({
                "css.intUnit": start.whole_unit,
                "css.floatUnit": start.float_unit,
                "css.fuzzySearchMinScore": start.least_score,
                "output.inlineBreak": start.inline_break,
                "output.selfClosingStyle": null,
                "profile.allowCompactBoolean": start.short_booleans,
                "output.reverseAttributes": start.typed_attributes_first,
                "format.noIndentTags": start.not_indented,
                "format.forceIndentationForTags": start.always_opened,
                "bem.elementSeparator": start.element_separator,
                "bem.modifierSeparator": start.modifier_separator,
                "filter.commentTrigger": start.comment.triggers,
                "filter.commentBefore": start.comment.before,
                "filter.commentAfter": start.comment.after,
                "css.color.short": start.short_colors,
                "css.valueSeparator": ": ",
                "css.propertyEnd": ";",
                "scss.valueSeparator": ": ",
                "scss.propertyEnd": ";",
                "less.valueSeparator": ": ",
                "less.propertyEnd": ";",
                "sass.valueSeparator": ": ",
                "sass.propertyEnd": "",
                "stylus.valueSeparator": " ",
                "stylus.propertyEnd": "",
            }),
            "Emmet preferences",
            "How the code that Emmet makes looks.",
            SETTINGS,
        )
        .advanced(),
        new(
            "handshake.emmet.units",
            Kind::table(Kind::Text),
            json!(start.units),
            "Short names of units",
            "What a letter after a number stands for in a style, such as \"p\": \"%\".",
            SETTINGS,
        ),
        new(
            "emmet.syntaxProfiles",
            Kind::table_of(has_profile, Kind::Either(vec![
                Kind::Choice(&[("xhtml", "An element without content ends with a slash")]),
                Kind::Record(vec![
                    field("tag_case", "The letters of a tag.", Kind::Choice(CASES)),
                    field("attr_case", "The letters of the name of an attribute.", Kind::Choice(CASES)),
                    field(
                        "attr_quotes",
                        "Around the value of an attribute.",
                        Kind::Choice(&[("double", "\""), ("single", "'")]),
                    ),
                    field("tag_nl", "Off: no line breaks.", Kind::OnOff),
                    field(
                        "inline_break",
                        "So many inline elements beside each other get lines of their own. 0: never.",
                        Kind::Whole { least: 0, most: 1000 },
                    ),
                    field(
                        "self_closing_tag",
                        "How an element without content ends.",
                        Kind::Either(vec![
                            Kind::OnOff,
                            Kind::Choice(&[("html", "<br>"), ("xhtml", "<br />"), ("xml", "<br/>")]),
                        ]),
                    ),
                    field("compact_bool", "disabled in the place of disabled=\"disabled\".", Kind::OnOff),
                    field("filters", "Filters that always work, such as \"bem, c\".", Kind::TextThat(are_filters)),
                    field(
                        "markup.attributes",
                        "Other names for attributes. \"class*\" is a class after two dots.",
                        Kind::table(Kind::Text),
                    ),
                    field(
                        "markup.valuePrefix",
                        "The object that a value is a part of, such as \"class*\": \"styles\" in JSX.",
                        Kind::table(Kind::Text),
                    ),
                ]),
            ])),
            json!({}),
            "Emmet profiles",
            "What is different in one language, such as \"html\": {\"attr_quotes\": \"single\"}.",
            PROFILE,
        )
        .advanced(),
    ]
}

const CASES: &[(&str, &str)] = &[("", "As it is typed"), ("lower", "small"), ("upper", "CAPITALS")];

fn has_profile(syntax: &str) -> Result<(), String> {
    Syntax::named(syntax).map(drop).ok_or_else(|| {
        format!("\"{syntax}\" has no profile. Use html, xml, xsl, jsx, vue, pug, haml, slim, css, scss, less, sass or stylus.")
    })
}

fn filters(text: &str) -> Result<Filters, String> {
    let mut filters = Filters::default();
    for name in text.split(',').map(str::trim).filter(|name| !name.is_empty()) {
        match name {
            "c" => filters.comments = true,
            "bem" => filters.bem = true,
            "t" => filters.trim = true,
            _ => return Err(format!("There is no filter \"{name}\". Use c, bem or t.")),
        }
    }
    Ok(filters)
}

fn are_filters(text: &str) -> Result<(), String> {
    filters(text).map(drop)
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
    #[serde(rename = "output.reverseAttributes")]
    typed_attributes_first: bool,
    #[serde(rename = "format.noIndentTags")]
    not_indented: Vec<String>,
    #[serde(rename = "format.forceIndentationForTags")]
    always_opened: Vec<String>,
    #[serde(rename = "bem.elementSeparator")]
    element_separator: String,
    #[serde(rename = "bem.modifierSeparator")]
    modifier_separator: String,
    #[serde(rename = "filter.commentTrigger")]
    comment_triggers: Vec<String>,
    #[serde(rename = "filter.commentBefore")]
    comment_before: String,
    #[serde(rename = "filter.commentAfter")]
    comment_after: String,
    #[serde(rename = "css.color.short")]
    short_colors: bool,
    /// `css.valueSeparator` and the like.
    #[serde(flatten)]
    styles: BTreeMap<String, Value>,
}

impl Preferences {
    /// The texts of the style languages whose names end like this.
    fn styles(&self, end: &str) -> BTreeMap<Syntax, String> {
        let one = |(name, text): (&String, &Value)| {
            Some((Syntax::named(name.strip_suffix(end)?)?, text.as_str()?.to_owned()))
        };
        self.styles.iter().filter_map(one).collect()
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum OwnProfile {
    /// Only `xhtml` passes the check.
    Name(String),
    Own(Box<Own>),
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Own {
    tag_case: String,
    attr_case: String,
    attr_quotes: String,
    tag_nl: Option<bool>,
    inline_break: Option<usize>,
    self_closing_tag: Value,
    compact_bool: Option<bool>,
    filters: String,
    #[serde(rename = "markup.attributes")]
    attributes: BTreeMap<String, String>,
    #[serde(rename = "markup.valuePrefix")]
    prefixes: BTreeMap<String, String>,
}

fn case(name: &str) -> Case {
    match name {
        "lower" => Case::Lower,
        "upper" => Case::Upper,
        _ => Case::AsTyped,
    }
}

fn closing(name: &str) -> Closing {
    match name {
        "xhtml" => Closing::Xhtml,
        "xml" => Closing::Xml,
        _ => Closing::Html,
    }
}

fn profile(own: OwnProfile) -> Result<Profile, String> {
    let own = match own {
        OwnProfile::Name(name) => return Ok(Profile { closing: Some(closing(&name)), ..Profile::default() }),
        OwnProfile::Own(own) => own,
    };
    Ok(Profile {
        tag_case: case(&own.tag_case),
        attribute_case: case(&own.attr_case),
        single_quotes: own.attr_quotes == "single",
        one_line: own.tag_nl == Some(false),
        inline_break: own.inline_break,
        short_booleans: own.compact_bool,
        closing: match &own.self_closing_tag {
            Value::Bool(closes) => Some(if *closes { Closing::Xml } else { Closing::Html }),
            Value::String(name) => Some(closing(name)),
            _ => None,
        },
        filters: filters(&own.filters)?,
        attribute_names: own.attributes,
        value_prefixes: own.prefixes,
    })
}

/// Making an `Emmet` of it takes a moment: keep that until the settings change.
pub fn emmet(settings: &Settings) -> Result<Emmet, String> {
    let preferences: Preferences = settings.get("emmet.preferences", None)?;
    let own: BTreeMap<String, OwnProfile> = settings.get("emmet.syntaxProfiles", None)?;
    let mut profiles = BTreeMap::new();
    for (name, own) in own {
        if let Some(syntax) = Syntax::named(&name) {
            profiles.insert(syntax, profile(own)?);
        }
    }
    Ok(Emmet {
        html_snippets: BTreeMap::new(),
        css_snippets: BTreeMap::new(),
        variables: settings.get("emmet.variables", None)?,
        value_separators: preferences.styles(".valueSeparator"),
        property_ends: preferences.styles(".propertyEnd"),
        closing: preferences.closing.as_deref().map(closing),
        short_booleans: preferences.short_booleans,
        inline_break: preferences.inline_break,
        least_score: preferences.least_score,
        whole_unit: preferences.whole_unit,
        float_unit: preferences.float_unit,
        units: settings.get("handshake.emmet.units", None)?,
        typed_attributes_first: preferences.typed_attributes_first,
        not_indented: preferences.not_indented,
        always_opened: preferences.always_opened,
        element_separator: preferences.element_separator,
        modifier_separator: preferences.modifier_separator,
        comment: Comment {
            triggers: preferences.comment_triggers,
            before: preferences.comment_before,
            after: preferences.comment_after,
        },
        short_colors: preferences.short_colors,
        profiles,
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
