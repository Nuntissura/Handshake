//! Data and text languages that Handshake formats and checks itself.
//!
//! [`format`] gives the whole new text and [`check`] the problems. Both only compute; for a large text call them away
//! from the screen. After formatting, the old and the new text are read again and compared: when more than the layout
//! would change, the answer is [`FormatError::WouldChange`] and not a damaged text.

mod css;
mod html;
mod json;
mod markdown;
mod place;
mod toml;
mod xml;
mod yaml;

use std::fmt;
use std::path::Path;

pub use place::Place;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Builtin {
    Json,
    /// JSON with comments and trailing commas.
    JsonWithComments,
    Yaml,
    Toml,
    Markdown,
    Html,
    Xml,
    Css,
    Scss,
    Less,
}

impl Builtin {
    /// `name` is the path or the address of the document; tools allow comments in some files named `.json`.
    pub fn for_document(language_id: &str, name: &str) -> Option<Self> {
        Some(match language_id {
            "json" if allows_comments(name) => Self::JsonWithComments,
            "json" => Self::Json,
            "jsonc" => Self::JsonWithComments,
            "yaml" => Self::Yaml,
            "toml" => Self::Toml,
            "markdown" => Self::Markdown,
            "html" => Self::Html,
            "xml" => Self::Xml,
            "css" => Self::Css,
            "scss" => Self::Scss,
            "less" => Self::Less,
            _ => return None,
        })
    }
}

fn allows_comments(name: &str) -> bool {
    let name = name.to_ascii_lowercase().replace('\\', "/");
    let mut parts = name.rsplit('/');
    let file = parts.next().unwrap_or_default();
    let configuration = ["tsconfig", "jsconfig"].iter().any(|known| file.starts_with(known));
    file.ends_with(".jsonc") || configuration || parts.next() == Some(".vscode")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FormatOptions {
    pub tab_size: usize,
    /// YAML is always indented with spaces, as it must be.
    pub insert_spaces: bool,
    pub line_width: usize,
}

impl Default for FormatOptions {
    fn default() -> Self {
        Self { tab_size: 2, insert_spaces: true, line_width: 100 }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FormatError {
    /// The text has an error that must be repaired first.
    Syntax(String),
    /// The result would mean something else than the text, so it is not used.
    WouldChange,
}

impl fmt::Display for FormatError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Syntax(why) => write!(f, "the text has an error: {why}"),
            Self::WouldChange => f.write_str("the text was left as it is, because formatting would change more than its layout"),
        }
    }
}

impl std::error::Error for FormatError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    Error,
    Warning,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Problem {
    pub start: Place,
    pub end: Place,
    pub severity: Severity,
    pub message: String,
}

/// The formatted text, with the line ends that most lines of `text` have.
pub fn format(builtin: Builtin, text: &str, options: &FormatOptions) -> Result<String, FormatError> {
    let (mark, body) = match text.strip_prefix('\u{feff}') {
        Some(body) => ("\u{feff}", body),
        None => ("", text),
    };
    let windows_ends = body.matches("\r\n").count();
    let windows = windows_ends * 2 > body.matches('\n').count();
    let body = body.replace("\r\n", "\n");
    if body.contains('\r') {
        return Err(FormatError::WouldChange); // The formatters do not agree on what a lone one means.
    }
    if body.trim().is_empty() {
        return Ok(text.to_owned());
    }
    let options = FormatOptions { tab_size: options.tab_size.clamp(1, 16), ..*options };
    let formatted = match builtin {
        Builtin::Json => json::format(&body, false, &options),
        Builtin::JsonWithComments => json::format(&body, true, &options),
        Builtin::Yaml => yaml::format(&body, &options),
        Builtin::Toml => toml::format(&body, &options),
        Builtin::Markdown => markdown::format(&body, &options),
        Builtin::Html => html::format(&body, &options),
        Builtin::Xml => xml::format(&body, &options),
        Builtin::Css => css::format(&body, raffia::Syntax::Css, &options),
        Builtin::Scss => css::format(&body, raffia::Syntax::Scss, &options),
        Builtin::Less => css::format(&body, raffia::Syntax::Less, &options),
    }?;
    let formatted = if windows { formatted.replace('\n', "\r\n") } else { formatted };
    Ok(format!("{mark}{formatted}"))
}

/// The problems of a text. With the path of the file, Markdown links to files that are not there are found too.
pub fn check(builtin: Builtin, text: &str, file: Option<&Path>) -> Vec<Problem> {
    match builtin {
        Builtin::Json => json::check(text, false),
        Builtin::JsonWithComments => json::check(text, true),
        Builtin::Yaml => yaml::check(text),
        Builtin::Toml => toml::check(text),
        Builtin::Markdown => markdown::check(text, file),
        Builtin::Html => html::check(text),
        Builtin::Xml => xml::check(text),
        Builtin::Css => css::check(text, raffia::Syntax::Css),
        Builtin::Scss => css::check(text, raffia::Syntax::Scss),
        Builtin::Less => css::check(text, raffia::Syntax::Less),
    }
}

/// `formatted`, when `meaning` is the same for both.
fn same<T: PartialEq>(old: &str, formatted: String, meaning: impl Fn(&str) -> Option<T>) -> Result<String, FormatError> {
    match (meaning(old), meaning(&formatted)) {
        (Some(before), Some(after)) if before == after => Ok(formatted),
        _ => Err(FormatError::WouldChange),
    }
}
