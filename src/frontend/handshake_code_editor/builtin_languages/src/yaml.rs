use pretty_yaml::config::{FormatOptions as Configuration, LanguageOptions, LayoutOptions};
use saphyr_parser::{Event, Parser, ScalarStyle};
use yaml_parser::SyntaxKind;

use crate::place::Lines;
use crate::{same, FormatError, FormatOptions, Problem, Severity};

pub(crate) fn format(text: &str, options: &FormatOptions) -> Result<String, FormatError> {
    if let Some(problem) = check(text).into_iter().next() {
        return Err(FormatError::Syntax(format!("{} on line {}", problem.message, problem.start.line + 1)));
    }
    let configuration = Configuration {
        layout: LayoutOptions {
            print_width: options.line_width,
            // One space is allowed but breaks lists.
            indent_width: options.tab_size.max(2),
            ..LayoutOptions::default()
        },
        language: LanguageOptions::default(),
    };
    let formatted = pretty_yaml::format_text(text, &configuration)
        .map_err(|error| FormatError::Syntax(error.message().to_owned()))?;
    same(text, formatted, |text| Some((values(text)?, comments(text)?)))
}

/// What a program reads from it. Whether a value has quotes counts: without them `"1"` is a number.
fn values(text: &str) -> Option<Vec<String>> {
    let events = Parser::new_from_str(text).map(|event| event.ok().map(|(event, _)| event));
    let describe = |event: Event<'_>| match event {
        Event::Scalar(value, style, anchor, tag) => {
            format!("{value:?} {} {anchor} {tag:?}", matches!(style, ScalarStyle::Plain))
        }
        Event::DocumentStart(_) => "document".to_owned(),
        other => format!("{other:?}"),
    };
    events.map(|event| event.map(describe)).collect()
}

fn comments(text: &str) -> Option<Vec<String>> {
    let tree = yaml_parser::parse(text).ok()?;
    let tokens = tree.descendants_with_tokens().filter_map(|element| element.into_token());
    let comments = tokens.filter(|token| token.kind() == SyntaxKind::COMMENT);
    Some(comments.map(|token| token.text().trim_end().to_owned()).collect())
}

pub(crate) fn check(text: &str) -> Vec<Problem> {
    let lines = Lines::of(text);
    let error = Parser::new_from_str(text).find_map(Result::err);
    let problem = error.map(|error| {
        let at = lines.byte_of_character(error.marker().index());
        lines.problem(at..at, Severity::Error, error.info())
    });
    problem.into_iter().collect()
}
