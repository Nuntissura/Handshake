use markup_fmt::config::{FormatOptions as Configuration, LayoutOptions};
use markup_fmt::{format_text, FormatError as MarkupError, Language, SyntaxErrorKind};

use crate::place::Lines;
use crate::{same, FormatError, FormatOptions, Problem, Severity};

pub(crate) fn format(text: &str, options: &FormatOptions) -> Result<String, FormatError> {
    let formatted = print(text, options)?;
    same(text, formatted, |text| Some((signs(text), exact_parts(text))))
}

/// Scripts and styles inside keep their text.
fn print(text: &str, options: &FormatOptions) -> Result<String, FormatError> {
    let layout = LayoutOptions {
        print_width: options.line_width,
        use_tabs: !options.insert_spaces,
        indent_width: options.tab_size,
        ..LayoutOptions::default()
    };
    let configuration = Configuration { layout, ..Configuration::default() };
    format_text(text, Language::Html, &configuration, |code, _| Ok(code.into())).map_err(|error| {
        FormatError::Syntax(match error {
            MarkupError::Syntax(error) => match end_left_out(&error.kind) {
                Some(name) => format!("</{name}> is left out. HTML allows that, but formatting needs it"),
                None => error.to_string(),
            },
            MarkupError::External(_) => "a part of it cannot be formatted".to_owned(),
        })
    })
}

/// The element without an end, when HTML allows that for it.
fn end_left_out(error: &SyntaxErrorKind) -> Option<&str> {
    const OPTIONAL: [&str; 20] = [
        "body", "caption", "colgroup", "dd", "dt", "head", "html", "li", "optgroup", "option", "p", "rp", "rt", "tbody",
        "td", "tfoot", "th", "thead", "tr", "rtc",
    ];
    match error {
        SyntaxErrorKind::ExpectCloseTag { tag_name, .. } => {
            OPTIONAL.iter().any(|name| tag_name.eq_ignore_ascii_case(name)).then_some(tag_name.as_str())
        }
        _ => None,
    }
}

/// Without spaces, quotes, the optional slash of a tag without contents, and the case of letters.
fn signs(text: &str) -> String {
    let signs = text.replace("/>", ">");
    signs.chars().filter(|sign| !sign.is_whitespace() && !matches!(sign, '"' | '\'')).flat_map(char::to_lowercase).collect()
}

/// The parts in which spaces and letter case count: all of `pre` and `textarea`, and of scripts the text in backticks.
fn exact_parts(text: &str) -> Vec<String> {
    let lower = text.to_ascii_lowercase();
    let mut all = Vec::new();
    for name in ["pre", "textarea", "script"] {
        let (open, close) = (format!("<{name}"), format!("</{name}"));
        let mut from = 0;
        while let Some(start) = lower[from..].find(&open).map(|at| from + at + open.len()) {
            from = start;
            if !lower[start..].starts_with(|next: char| next == '>' || next.is_ascii_whitespace()) {
                continue; // Another name that begins the same.
            }
            let Some(start) = lower[start..].find('>').map(|at| start + at + 1) else { break };
            let end = lower[start..].find(&close).map_or(text.len(), |at| start + at);
            if name == "script" {
                for (place, part) in text[start..end].split('`').enumerate() {
                    let without_space = || part.split_whitespace().collect();
                    all.push(if place % 2 == 1 { part.to_owned() } else { without_space() });
                }
            } else {
                all.push(text[start..end].to_owned());
            }
            from = end;
        }
    }
    all
}

pub(crate) fn check(text: &str) -> Vec<Problem> {
    let Err(MarkupError::Syntax(error)) =
        format_text(text, Language::Html, &Configuration::default(), |code, _| Ok(code.into()))
    else {
        return Vec::new();
    };
    if end_left_out(&error.kind).is_some() {
        return Vec::new();
    }
    vec![Lines::of(text).problem(error.pos..error.pos, Severity::Error, error.kind.to_string())]
}
