//! For `handshake_code_editor_editor_config`, `explorer_rules`, `folder_search` and `text_encoding`.

use std::collections::BTreeMap;

use document_state::file_meta::Eol;
use handshake_code_editor_editor_config::Settings as OnSave;
use handshake_code_editor_explorer_rules::{Hidden, Nesting, STANDARD_NESTING};
use handshake_code_editor_folder_search::{ALWAYS_HIDDEN, HIDDEN_FROM_SEARCH};
use handshake_code_editor_highlight::Language;
use handshake_code_editor_text_encoding::Encoding;
use handshake_settings_registry::{Field, Kind, Place, Setting};
use handshake_settings_values::Settings;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::{is_pattern, language_name};

pub fn settings() -> Vec<Setting> {
    let new = |key, kind, start, name, explanation, read_by| {
        Setting::new(key, Place::FilesAndLinks, kind, start, name, explanation, read_by)
    };
    let all_on = |patterns: &[&str]| patterns.iter().map(|pattern| ((*pattern).to_owned(), json!(true))).collect::<Value>();
    const ON_SAVE: &str = "handshake_code_editor_editor_config: Settings::edits_on_save";
    vec![
        new(
            "files.trimTrailingWhitespace",
            Kind::OnOff,
            json!(false),
            "Remove spaces at the end of lines",
            "When a file is saved. An .editorconfig file counts over this.",
            ON_SAVE,
        )
        .per_language(),
        new(
            "files.insertFinalNewline",
            Kind::OnOff,
            json!(false),
            "End files with a line break",
            "When a file is saved. An .editorconfig file counts over this.",
            ON_SAVE,
        )
        .per_language(),
        new(
            "files.eol",
            Kind::Choice(&[("auto", "As Windows has it"), ("\n", "LF, as on Linux and Mac"), ("\r\n", "CRLF, as on Windows")]),
            json!("auto"),
            "Line breaks of new files",
            "An existing file keeps its own. An .editorconfig file counts over this.",
            "handshake_code_editor_editor_config: Settings::eol",
        )
        .per_language(),
        new(
            "files.encoding",
            Kind::TextThat(is_other_encoding),
            json!("windows1252"),
            "Encoding of files that are not Unicode",
            "Files in Unicode are recognised by themselves. This is for older text files.",
            "handshake_code_editor_text_encoding: decode",
        )
        .advanced()
        .other_words("code page latin ansi"),
        new(
            "files.exclude",
            Kind::table_of(
                is_pattern,
                Kind::Either(vec![
                    Kind::OnOff,
                    Kind::Record(vec![Field {
                        name: "when",
                        explanation: "Hide it only while this file is beside it. $(basename) is its name without the ending.",
                        kind: Kind::Text,
                        required: true,
                    }]),
                ]),
            ),
            all_on(ALWAYS_HIDDEN),
            "Hidden files",
            "Patterns of files and folders that the explorer does not show and a search does not look in.",
            "handshake_code_editor_explorer_rules: Hidden",
        )
        .other_words("exclude ignore"),
        new(
            "explorer.excludeGitIgnore",
            Kind::OnOff,
            json!(false),
            "Hide what Git leaves out",
            "The explorer does not show the files and folders that a .gitignore file names.",
            "handshake_code_editor_explorer: View::hide_ignored",
        )
        .other_words("gitignore exclude"),
        new(
            "explorer.compactFolders",
            Kind::OnOff,
            json!(true),
            "Short paths of folders",
            "Folders that hold nothing but one folder stand on one line in the explorer, such as src/main/java.",
            "handshake_code_editor_explorer: View::compact",
        )
        .other_words("compact folders"),
        Setting::new(
            "search.exclude",
            Place::Search,
            Kind::table_of(is_pattern, Kind::OnOff),
            all_on(HIDDEN_FROM_SEARCH),
            "Files that are not searched",
            "Patterns of files and folders that are shown but that a search passes by, besides the hidden files.",
            "handshake_code_editor_folder_search: Scope::hidden",
        )
        .other_words("excluded ignore"),
        new(
            "explorer.fileNesting.enabled",
            Kind::OnOff,
            json!(false),
            "Group files that belong together",
            "The explorer shows a file that was made from another one under that file.",
            "handshake_code_editor_explorer_rules: Nesting",
        ),
        new(
            "explorer.fileNesting.patterns",
            Kind::table_of(is_nest_name, Kind::TextThat(is_nest)),
            STANDARD_NESTING.iter().map(|(file, under)| ((*file).to_owned(), json!(under))).collect(),
            "Which files belong together",
            "The pattern of a file, each with the patterns of the files under it.",
            "handshake_code_editor_explorer_rules: Nesting",
        ),
    ]
}

/// VS Code writes `windows1252` for what the web calls `windows-1252`.
fn encoding(name: &str) -> Option<Encoding> {
    let on_the_web = name.strip_prefix("windows").map(|number| format!("windows-{}", number.trim_start_matches('-')));
    Encoding::by_name(name).or_else(|| Encoding::by_name(&on_the_web?))
}

fn is_other_encoding(name: &str) -> Result<(), String> {
    match encoding(name) {
        None => Err(format!("Handshake does not know the encoding \"{name}\".")),
        Some(encoding) if encoding.name().starts_with("UTF-") => {
            Err("Files in Unicode are recognised by themselves. Choose the encoding for the other files.".to_owned())
        }
        Some(_) => Ok(()),
    }
}

fn is_nest_name(pattern: &str) -> Result<(), String> {
    Nesting::new([(pattern, "")]).map(drop)
}

fn is_nest(under: &str) -> Result<(), String> {
    Nesting::new([("file", under)]).map(drop)
}

/// What a save changes and how a new file ends its lines. What `own` says, from the `.editorconfig` files, counts.
pub fn on_save(settings: &Settings, language: &Language, own: OnSave) -> Result<OnSave, String> {
    let name = Some(language_name(language));
    let eol = match settings.get::<String>("files.eol", name)?.as_str() {
        "\n" => Eol::Lf,
        "\r\n" => Eol::Crlf,
        _ if cfg!(windows) => Eol::Crlf,
        _ => Eol::Lf,
    };
    Ok(OnSave {
        trim_trailing_whitespace: own.trim_trailing_whitespace.or(Some(settings.get("files.trimTrailingWhitespace", name)?)),
        insert_final_newline: own.insert_final_newline.or(Some(settings.get("files.insertFinalNewline", name)?)),
        eol: own.eol.or(Some(eol)),
        ..own
    })
}

/// For text that is not Unicode, when a file is opened, searched or compared.
pub fn other_encoding(settings: &Settings) -> Result<Encoding, String> {
    Ok(encoding(&settings.get::<String>("files.encoding", None)?).unwrap_or_default())
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Hide {
    Always(bool),
    Beside { when: String },
}

/// What the explorer hides.
pub fn hidden(settings: &Settings) -> Result<Hidden, String> {
    let rules: BTreeMap<String, Hide> = settings.get("files.exclude", None)?;
    Hidden::new(rules.iter().filter_map(|(pattern, hide)| match hide {
        Hide::Always(false) => None,
        Hide::Always(true) => Some((pattern.as_str(), None)),
        Hide::Beside { when } => Some((pattern.as_str(), Some(when.as_str()))),
    }))
}

/// Whether folders with only one folder in them stand on one line.
pub fn compact_folders(settings: &Settings) -> Result<bool, String> {
    settings.get("explorer.compactFolders", None)
}

/// Whether the explorer hides what Git leaves out.
pub fn hide_ignored(settings: &Settings) -> Result<bool, String> {
    settings.get("explorer.excludeGitIgnore", None)
}

/// What a search passes by, for `Scope::hidden`. A file that is hidden only beside another one is searched.
pub fn hidden_from_search(settings: &Settings) -> Result<Vec<String>, String> {
    let files: BTreeMap<String, Hide> = settings.get("files.exclude", None)?;
    let search: BTreeMap<String, bool> = settings.get("search.exclude", None)?;
    let files = files.into_iter().filter(|(_, hide)| matches!(hide, Hide::Always(true))).map(|(pattern, _)| pattern);
    Ok(files.chain(search.into_iter().filter(|(_, on)| *on).map(|(pattern, _)| pattern)).collect())
}

/// Which files the explorer shows under another one. Without any it shows all of them beside each other.
pub fn nesting(settings: &Settings) -> Result<Nesting, String> {
    if !settings.get::<bool>("explorer.fileNesting.enabled", None)? {
        return Ok(Nesting::default());
    }
    let patterns: BTreeMap<String, String> = settings.get("explorer.fileNesting.patterns", None)?;
    Nesting::new(patterns.iter().map(|(file, under)| (file.as_str(), under.as_str())))
}
