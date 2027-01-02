//! The settings that `.editorconfig` files give a file on disk. Notes are no files and have none.

use std::ops::Range;
use std::path::Path;

use document_state::file_meta::{Eol, IndentKind, IndentStyle};
use ec4rs::property::{Charset, EndOfLine, FinalNewline, IndentSize, IndentStyle as Style, MaxLineLen, TabWidth, TrimTrailingWs};

/// `None` where the files say nothing; the editor then keeps its own setting.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Settings {
    pub indent: Option<IndentStyle>,
    /// The columns of a tab character.
    pub tab_width: Option<usize>,
    /// Only what an `.editorconfig` says: a save gives an existing file these line ends.
    pub eol: Option<Eol>,
    /// The choice of the person, for a new file where `eol` is `None`. An existing file keeps its own.
    pub eol_of_new: Option<Eol>,
    /// The name in the file, such as `utf-8` or `utf-8-bom`. For a new file; an existing one keeps its own.
    pub charset: Option<String>,
    pub trim_trailing_whitespace: Option<bool>,
    pub insert_final_newline: Option<bool>,
    /// The place of the ruler.
    pub max_line_length: Option<usize>,
}

/// A change of the text before it is written: these bytes become this text.
pub type Edit = (Range<usize>, String);

/// A larger number in a file is a mistake.
const MAX_INDENT: usize = 32;

/// Reads the `.editorconfig` files in the folder of `file` and above it. The file itself need not exist yet.
pub fn settings_for(file: &Path) -> Result<Settings, String> {
    let mut read = ec4rs::properties_of(file).map_err(|error| format!("The .editorconfig cannot be used: {error}"))?;
    read.use_fallbacks();
    let columns = |columns: usize| (1..=MAX_INDENT).contains(&columns).then_some(columns);
    let tab_width = match read.get::<TabWidth>() {
        Ok(TabWidth::Value(width)) => columns(width),
        _ => None,
    };
    let size = match read.get::<IndentSize>() {
        Ok(IndentSize::Value(size)) => columns(size),
        Ok(IndentSize::UseTabWidth) => tab_width,
        _ => None,
    };
    let indent = match read.get::<Style>() {
        Ok(Style::Tabs) => tab_width.or(size).map(|size| IndentStyle { kind: IndentKind::Tabs, size }),
        Ok(Style::Spaces) => size.map(|size| IndentStyle { kind: IndentKind::Spaces, size }),
        Err(_) => None,
    };
    Ok(Settings {
        indent,
        tab_width,
        eol: match read.get::<EndOfLine>() {
            Ok(EndOfLine::Lf) => Some(Eol::Lf),
            Ok(EndOfLine::CrLf) => Some(Eol::Crlf),
            // The editor has no files with only carriage returns.
            _ => None,
        },
        eol_of_new: None,
        charset: read.get::<Charset>().ok().map(|charset| charset.to_string()),
        trim_trailing_whitespace: read.get::<TrimTrailingWs>().ok().map(|TrimTrailingWs::Value(trim)| trim),
        insert_final_newline: read.get::<FinalNewline>().ok().map(|FinalNewline::Value(insert)| insert),
        max_line_length: match read.get::<MaxLineLen>() {
            Ok(MaxLineLen::Value(length)) => Some(length),
            _ => None,
        },
    })
}

impl Settings {
    /// What a save changes in the text, from the start to the end. `typing_at` are the cursors during an
    /// automatic save, whose lines keep their spaces; it is empty when the person saves.
    pub fn edits_on_save(&self, text: &str, typing_at: &[usize]) -> Vec<Edit> {
        let mut edits = Vec::new();
        if self.trim_trailing_whitespace == Some(true) {
            let mut start = 0;
            for line in text.split_inclusive('\n') {
                let own = line.trim_end_matches(['\n', '\r']);
                let end = start + own.len();
                let kept = start + own.trim_end_matches([' ', '\t']).len();
                if kept < end && !typing_at.iter().any(|at| (start..=end).contains(at)) {
                    edits.push((kept..end, String::new()));
                }
                start += line.len();
            }
        }
        // Without its spaces the last line is empty, so the text already ends with a line break or is empty.
        let emptied = edits.last().is_some_and(|(range, _)| {
            range.end == text.len() && (range.start == 0 || text[..range.start].ends_with('\n'))
        });
        if self.insert_final_newline == Some(true) && !text.is_empty() && !text.ends_with('\n') && !emptied {
            let eol = self.eol.unwrap_or_else(|| Eol::detect(text));
            let line_break = if eol == Eol::Crlf { "\r\n" } else { "\n" }.to_owned();
            match edits.last_mut().filter(|(range, _)| range.end == text.len()) {
                Some((_, new)) => *new = line_break,
                None => edits.push((text.len()..text.len(), line_break)),
            }
        }
        edits
    }
}
