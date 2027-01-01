use malva::config::{FormatOptions as Configuration, LayoutOptions};
use raffia::ast::Stylesheet;
use raffia::{ParserBuilder, Syntax};

use crate::place::Lines;
use crate::{same, FormatError, FormatOptions, Problem, Severity};

pub(crate) fn format(text: &str, syntax: Syntax, options: &FormatOptions) -> Result<String, FormatError> {
    let layout = LayoutOptions {
        print_width: options.line_width,
        use_tabs: !options.insert_spaces,
        indent_width: options.tab_size,
        ..LayoutOptions::default()
    };
    let configuration = Configuration { layout, ..Configuration::default() };
    let formatted =
        malva::format_text(text, syntax, &configuration).map_err(|error| FormatError::Syntax(error.to_string()))?;
    same(text, formatted, |text| Some((signs(text), strings(text))))
}

/// Without spaces, the last semicolon of a block, which is optional, the kind of quotes, and the case of letters.
fn signs(text: &str) -> String {
    let signs = text.chars().filter(|sign| !sign.is_whitespace() && *sign != ';');
    signs.map(|sign| if sign == '\'' { '"' } else { sign }).flat_map(char::to_lowercase).collect()
}

/// The texts in quotes, in which spaces count.
fn strings(text: &str) -> Vec<String> {
    let mut all = Vec::new();
    let mut signs = text.chars().peekable();
    while let Some(sign) = signs.next() {
        if sign == '/' && signs.peek() == Some(&'*') {
            let mut last = ' ';
            for sign in signs.by_ref().skip(1) {
                if last == '*' && sign == '/' {
                    break;
                }
                last = sign;
            }
        } else if sign == '"' || sign == '\'' {
            let mut string = String::new();
            while let Some(next) = signs.next().filter(|next| *next != sign) {
                string.push(next);
                if next == '\\' {
                    string.extend(signs.next());
                }
            }
            all.push(string);
        }
    }
    all
}

pub(crate) fn check(text: &str, syntax: Syntax) -> Vec<Problem> {
    let lines = Lines::of(text);
    let problem = |error: &raffia::error::Error| {
        lines.problem(error.span.start..error.span.end, Severity::Error, error.kind.to_string())
    };
    let mut parser = ParserBuilder::new(text).syntax(syntax).build();
    match parser.parse::<Stylesheet>() {
        Ok(_) => parser.recoverable_errors().iter().map(problem).collect(),
        Err(error) => vec![problem(&error)],
    }
}
