use taplo::dom::error::Error;
use taplo::formatter::Options;
use taplo::parser::parse;
use taplo::syntax::SyntaxKind;

use crate::place::Lines;
use crate::{same, FormatError, FormatOptions, Problem, Severity};

pub(crate) fn format(text: &str, options: &FormatOptions) -> Result<String, FormatError> {
    if let Some(error) = parse(text).errors.first() {
        return Err(FormatError::Syntax(error.message.clone()));
    }
    let indent = if options.insert_spaces { " ".repeat(options.tab_size) } else { "\t".to_owned() };
    let options = Options { column_width: options.line_width, indent_string: indent, ..Options::default() };
    same(text, taplo::formatter::format(text, options), tokens)
}

/// Everything but space and commas, as written.
fn tokens(text: &str) -> Option<Vec<String>> {
    let parsed = parse(text);
    if !parsed.errors.is_empty() {
        return None;
    }
    let tokens = parsed.into_syntax().descendants_with_tokens().filter_map(|element| element.into_token());
    let layout = [SyntaxKind::WHITESPACE, SyntaxKind::NEWLINE, SyntaxKind::COMMA];
    Some(tokens.filter(|token| !layout.contains(&token.kind())).map(|token| token.text().trim_end().to_owned()).collect())
}

pub(crate) fn check(text: &str) -> Vec<Problem> {
    let lines = Lines::of(text);
    let parsed = parse(text);
    if !parsed.errors.is_empty() {
        let problem = |error: &taplo::parser::Error| {
            let range = usize::from(error.range.start())..usize::from(error.range.end());
            lines.problem(range, Severity::Error, error.message.clone())
        };
        return parsed.errors.iter().map(problem).collect();
    }
    let dom = parsed.into_dom();
    let Err(errors) = dom.validate() else { return Vec::new() };
    let problem = |error: Error| {
        let range = match &error {
            Error::ConflictingKeys { key, .. } => key.text_ranges().next(),
            Error::ExpectedTable { required_by, .. } | Error::ExpectedArrayOfTables { required_by, .. } => {
                required_by.text_ranges().next()
            }
            Error::UnexpectedSyntax { syntax } | Error::InvalidEscapeSequence { string: syntax } => {
                Some(syntax.text_range())
            }
            Error::Query(_) => None,
        };
        let message = match &error {
            Error::ConflictingKeys { key, .. } => format!("\"{}\" is already defined", key.value()),
            Error::UnexpectedSyntax { .. } => "this was not expected here".to_owned(),
            other => other.to_string(),
        };
        let range = range.map_or(0..0, |range| usize::from(range.start())..usize::from(range.end()));
        lines.problem(range, Severity::Error, message)
    };
    errors.map(problem).collect()
}
