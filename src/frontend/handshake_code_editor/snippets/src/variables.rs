//! The values of `$TM_FILENAME`, `$CURRENT_YEAR` and the other variables of VS Code.

use std::path::Path;

use chrono::{DateTime, Local};

/// What the variables need to know about the place where the snippet is inserted.
#[derive(Debug, Clone, Default)]
pub struct Facts<'a> {
    /// The file on disk; `None` for a new one.
    pub file: Option<&'a Path>,
    /// The opened folder.
    pub folder: Option<&'a Path>,
    pub selected: &'a str,
    pub line: &'a str,
    pub word: &'a str,
    /// Counted from 0.
    pub line_index: usize,
    /// Which of several cursors this is, counted from 0.
    pub cursor_index: usize,
    pub clipboard: Option<&'a str>,
    /// The comment signs of the language.
    pub line_comment: &'a str,
    pub block_comment: Option<(&'a str, &'a str)>,
}

fn shown(path: Option<&Path>) -> Option<String> {
    let text = path?.to_string_lossy();
    let text = match text.strip_prefix(r"\\?\UNC\") {
        Some(share) => format!(r"\\{share}"),
        None => text.strip_prefix(r"\\?\").unwrap_or(&text).to_owned(),
    };
    (!text.is_empty()).then_some(text)
}

fn last(path: Option<&Path>) -> Option<String> {
    Some(path?.file_name()?.to_string_lossy().into_owned())
}

/// `None` for a name that is no variable; `Some(None)` for a variable without a value here.
pub(crate) fn value(name: &str, facts: &Facts<'_>, now: &DateTime<Local>) -> Option<Option<String>> {
    let time = |format: &str| Some(now.format(format).to_string());
    let some = |text: &str| (!text.is_empty()).then(|| text.to_owned());
    let random = || uuid::Uuid::new_v4().as_u128();
    Some(match name {
        "TM_SELECTED_TEXT" | "SELECTION" => some(facts.selected),
        "TM_CURRENT_LINE" => some(facts.line),
        "TM_CURRENT_WORD" => some(facts.word),
        "TM_LINE_INDEX" => Some(facts.line_index.to_string()),
        "TM_LINE_NUMBER" => Some((facts.line_index + 1).to_string()),
        "TM_FILENAME" => last(facts.file),
        "TM_FILENAME_BASE" => facts.file.and_then(Path::file_stem).map(|stem| stem.to_string_lossy().into_owned()),
        "TM_DIRECTORY" => shown(facts.file.and_then(Path::parent)),
        "TM_DIRECTORY_BASE" => last(facts.file.and_then(Path::parent)),
        "TM_FILEPATH" => shown(facts.file),
        "RELATIVE_FILEPATH" => {
            let inside = facts.file.zip(facts.folder).and_then(|(file, folder)| file.strip_prefix(folder).ok());
            shown(inside.or(facts.file))
        }
        "WORKSPACE_NAME" => last(facts.folder),
        "WORKSPACE_FOLDER" => shown(facts.folder),
        "CURSOR_INDEX" => Some(facts.cursor_index.to_string()),
        "CURSOR_NUMBER" => Some((facts.cursor_index + 1).to_string()),
        "CLIPBOARD" => facts.clipboard.and_then(some),
        "LINE_COMMENT" => some(facts.line_comment),
        "BLOCK_COMMENT_START" => facts.block_comment.and_then(|(start, _)| some(start)),
        "BLOCK_COMMENT_END" => facts.block_comment.and_then(|(_, end)| some(end)),
        "CURRENT_YEAR" => time("%Y"),
        "CURRENT_YEAR_SHORT" => time("%y"),
        "CURRENT_MONTH" => time("%m"),
        "CURRENT_MONTH_NAME" => time("%B"),
        "CURRENT_MONTH_NAME_SHORT" => time("%b"),
        "CURRENT_DATE" => time("%d"),
        "CURRENT_DAY_NAME" => time("%A"),
        "CURRENT_DAY_NAME_SHORT" => time("%a"),
        "CURRENT_HOUR" => time("%H"),
        "CURRENT_MINUTE" => time("%M"),
        "CURRENT_SECOND" => time("%S"),
        "CURRENT_MILLISECOND" => time("%3f"),
        "CURRENT_SECONDS_UNIX" => time("%s"),
        "CURRENT_TIMEZONE_OFFSET" => time("%:z"),
        "RANDOM" => Some(format!("{:06}", random() % 1_000_000)),
        "RANDOM_HEX" => Some(format!("{:06x}", random() & 0xFF_FFFF)),
        "UUID" => Some(uuid::Uuid::new_v4().to_string()),
        _ => return None,
    })
}
