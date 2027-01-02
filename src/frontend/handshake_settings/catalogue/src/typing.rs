//! For `handshake_code_editor_typing` and the formatting of `handshake_code_editor_builtin_languages`.

use std::collections::BTreeMap;

use handshake_code_editor_builtin_languages::FormatOptions;
use handshake_code_editor_highlight::Language;
use handshake_code_editor_typing::{AutoClose, AutoIndent, AutoSurround, Chosen, TypingSettings};
use handshake_settings_registry::{Field, Kind, Place, Setting};
use handshake_settings_values::Settings;
use serde_json::{json, Map, Value};

use crate::{is_language, language_name, language_named};

const CLOSE: &[(&str, &str)] = &[
    ("always", "Always"),
    ("languageDefined", "In front of white space, the end of the line and what closes"),
    ("beforeWhitespace", "Only in front of white space"),
    ("never", "Never"),
];

pub fn settings() -> Vec<Setting> {
    let new = |key, kind, start, name, explanation| {
        Setting::new(key, Place::Editor, kind, start, name, explanation, "handshake_code_editor_typing: Chosen").per_language()
    };
    let mut all = vec![
        new("editor.tabSize", Kind::Whole { least: 1, most: 32 }, json!(4), "Tab size", "How many spaces wide a tab is.")
            .other_words("indent indentation visual width"),
        new("editor.insertSpaces", Kind::OnOff, json!(true), "Insert spaces", "The Tab key puts in spaces, not a tab.")
            .other_words("indent using tabs"),
        new(
            "editor.detectIndentation",
            Kind::OnOff,
            json!(true),
            "Detect indentation",
            "A file that is already indented keeps its own tab size and its own choice between tabs and spaces.",
        ),
        new(
            "editor.autoIndent",
            Kind::Choice(&[
                ("none", "A new line starts at the left"),
                ("keep", "A new line starts where the one above it starts"),
                ("full", "New, moved and pasted lines follow the code"),
            ]),
            json!("full"),
            "Automatic indent",
            "How new, moved and pasted lines are indented.",
        )
        .other_words("smart lists"),
        new(
            "editor.autoClosingBrackets",
            Kind::Choice(CLOSE),
            json!("languageDefined"),
            "Close brackets",
            "Typing an opening bracket puts in the closing one too.",
        )
        .other_words("auto pair"),
        new(
            "editor.autoClosingQuotes",
            Kind::Choice(CLOSE),
            json!("languageDefined"),
            "Close quotes",
            "Typing an opening quote puts in the closing one too.",
        )
        .other_words("auto pair"),
        new(
            "editor.autoSurround",
            Kind::Choice(&[
                ("languageDefined", "Quotes and brackets"),
                ("quotes", "Only quotes"),
                ("brackets", "Only brackets"),
                ("never", "Nothing"),
            ]),
            json!("languageDefined"),
            "Surround the selection",
            "What is put around selected text when you type it.",
        ),
        new(
            "editor.linkedEditing",
            Kind::OnOff,
            json!(true),
            "Rename both tags",
            "Changing the name of a tag changes the one at its other end too.",
        ),
        new("html.autoClosingTags", Kind::OnOff, json!(true), "Close tags", "Typing <b> puts in </b> too."),
    ];
    let same = |setting: &Setting| Field {
        name: setting.key,
        explanation: setting.explanation,
        kind: setting.kind.clone(),
        required: false,
    };
    let for_files = Kind::table_of(is_typing_pattern, Kind::Record(all.iter().map(same).collect()));
    all.extend([
        Setting::new(
            "handshake.typing.files",
            Place::Editor,
            for_files,
            json!({}),
            "Typing by file name",
            "Patterns of file names, such as *.inc or docs/**/*.md, each with its own settings for indent and typing. They \
             count over those of the language.",
            "handshake_code_editor_typing: TypingSettings::chosen",
        )
        .advanced()
        .other_words("glob pattern tab size indent override"),
        Setting::new(
            "files.associations",
            Place::Languages,
            Kind::table(Kind::TextThat(is_language)),
            json!({}),
            "Language by file name",
            "Patterns of file names, such as *.inc, each with the language that those files have.",
            "handshake_code_editor_typing: TypingSettings::language_for",
        ),
        Setting::new(
            "handshake.format.lineWidth",
            Place::Languages,
            Kind::Whole { least: 20, most: 1000 },
            json!(FormatOptions::default().line_width),
            "Line width of formatting",
            "Formatting breaks longer lines where the language allows it.",
            "handshake_code_editor_builtin_languages: FormatOptions",
        )
        .per_language(),
    ]);
    all
}

fn is_typing_pattern(pattern: &str) -> Result<(), String> {
    let why = || format!("\"{pattern}\" is no pattern of file names.");
    TypingSettings::is_pattern(pattern).then_some(()).ok_or_else(why)
}

fn close(name: &str) -> AutoClose {
    match name {
        "always" => AutoClose::Always,
        "beforeWhitespace" => AutoClose::BeforeSpace,
        "never" => AutoClose::Never,
        _ => AutoClose::Usual,
    }
}

/// `get` gives what was chosen at one place, if anything.
fn chosen(get: impl Fn(&str) -> Result<Option<Value>, String>) -> Result<Chosen, String> {
    let text = |key| Ok::<_, String>(get(key)?.and_then(|value| value.as_str().map(str::to_owned)));
    let on = |key| Ok::<_, String>(get(key)?.and_then(|value| value.as_bool()));
    Ok(Chosen {
        tab_size: get("editor.tabSize")?.and_then(|value| value.as_u64()).and_then(|size| usize::try_from(size).ok()),
        insert_spaces: on("editor.insertSpaces")?,
        detect_indent: on("editor.detectIndentation")?,
        close_brackets: text("editor.autoClosingBrackets")?.as_deref().map(close),
        close_quotes: text("editor.autoClosingQuotes")?.as_deref().map(close),
        surround: text("editor.autoSurround")?.as_deref().map(|name| match name {
            "quotes" => AutoSurround::Quotes,
            "brackets" => AutoSurround::Brackets,
            "never" => AutoSurround::Never,
            _ => AutoSurround::Usual,
        }),
        indent: text("editor.autoIndent")?.as_deref().map(|name| match name {
            "none" => AutoIndent::None,
            "keep" => AutoIndent::Keep,
            _ => AutoIndent::Full,
        }),
        close_tags: on("html.autoClosingTags")?,
        rename_tags: on("editor.linkedEditing")?,
    })
}

/// How typing behaves, for every language. Ask it again only after a change of the settings.
pub fn typing(settings: &Settings) -> Result<TypingSettings, String> {
    let at = |language: Option<&str>| chosen(|key| settings.get(key, language).map(Some));
    let mut languages = BTreeMap::new();
    for name in settings.languages() {
        if let Some(language) = language_named(name) {
            languages.insert(language.id.to_owned(), at(Some(name))?);
        }
    }
    let associations: BTreeMap<String, String> = settings.get("files.associations", None)?;
    let associations = associations.into_iter().filter_map(|(pattern, name)| Some((pattern, language_named(&name)?.id.to_owned())));
    let files: BTreeMap<String, Map<String, Value>> = settings.get("handshake.typing.files", None)?;
    let files = files.into_iter().map(|(pattern, own)| Ok::<_, String>((pattern, chosen(|key| Ok(own.get(key).cloned()))?)));
    Ok(TypingSettings {
        everywhere: at(None)?,
        languages,
        files: files.collect::<Result<_, _>>()?,
        associations: associations.collect(),
    })
}

/// How a document is formatted. The indent is that of the document itself, `line_width` what its `.editorconfig` asks.
pub fn format(
    settings: &Settings,
    language: &Language,
    tab_size: usize,
    insert_spaces: bool,
    line_width: Option<usize>,
) -> Result<FormatOptions, String> {
    let line_width = match line_width {
        Some(line_width) => line_width,
        None => settings.get("handshake.format.lineWidth", Some(language_name(language)))?,
    };
    Ok(FormatOptions { tab_size, insert_spaces, line_width })
}
