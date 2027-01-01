use std::collections::HashSet;
use std::path::Path;

use dprint_plugin_json::configuration::{ConfigurationBuilder, TrailingCommaKind};
use dprint_plugin_json::{format_text, FormatMemory};
use jsonc_parser::ast::Value;
use jsonc_parser::common::Ranged;
use jsonc_parser::tokens::Token;
use jsonc_parser::{parse_to_ast, CollectOptions, CommentCollectionStrategy, ParseOptions};

use crate::place::Lines;
use crate::{same, FormatError, FormatOptions, Problem, Severity};

fn rules(comments: bool) -> ParseOptions {
    ParseOptions {
        allow_comments: comments,
        allow_trailing_commas: comments,
        allow_loose_object_property_names: false,
        allow_missing_commas: false,
        allow_single_quoted_strings: false,
        allow_hexadecimal_numbers: false,
        allow_unary_plus_numbers: false,
        allow_bare_decimal_point_numbers: false,
        allow_non_finite_numbers: false,
        allow_extended_string_escapes: false,
    }
}

pub(crate) fn format(text: &str, comments: bool, options: &FormatOptions) -> Result<String, FormatError> {
    if let Err(error) = parse_to_ast(text, &CollectOptions::default(), &rules(comments)) {
        return Err(FormatError::Syntax(error.to_string()));
    }
    let configuration = ConfigurationBuilder::new()
        .line_width(options.line_width as u32)
        .use_tabs(!options.insert_spaces)
        .indent_width(options.tab_size as u8)
        .comment_line_force_space_after_slashes(false)
        .package_json_apply_conventions(false)
        .trailing_commas(if comments { TrailingCommaKind::Maintain } else { TrailingCommaKind::Never })
        .build();
    let name = Path::new(if comments { "text.jsonc" } else { "text.json" });
    let formatted = format_text(name, text, &configuration, &FormatMemory::new())
        .map_err(|error| FormatError::Syntax(error.message()))?
        .unwrap_or_else(|| text.to_owned());
    same(text, formatted, |text| tokens(text, comments))
}

/// Everything but the commas, as written.
fn tokens(text: &str, comments: bool) -> Option<Vec<String>> {
    let collect = CollectOptions { comments: CommentCollectionStrategy::AsTokens, tokens: true };
    let tokens = parse_to_ast(text, &collect, &rules(comments)).ok()?.tokens?;
    let tokens = tokens.into_iter().filter(|token| token.token != Token::Comma);
    Some(tokens.map(|token| text[token.range.start..token.range.end].trim_end().to_owned()).collect())
}

pub(crate) fn check(text: &str, comments: bool) -> Vec<Problem> {
    let lines = Lines::of(text);
    match parse_to_ast(text, &CollectOptions::default(), &rules(comments)) {
        Ok(parsed) => {
            let mut problems = Vec::new();
            parsed.value.iter().for_each(|value| find_doubles(value, &lines, &mut problems));
            problems
        }
        Err(error) => {
            let range = error.range();
            vec![lines.problem(range.start..range.end, Severity::Error, error.kind().to_string())]
        }
    }
}

/// Of two equal names in an object most programs silently use only the last.
fn find_doubles(value: &Value<'_>, lines: &Lines<'_>, problems: &mut Vec<Problem>) {
    match value {
        Value::Object(object) => {
            let mut names = HashSet::new();
            for property in &object.properties {
                let name = property.name.as_str();
                if !names.insert(name) {
                    let range = property.name.range();
                    let message = format!("\"{name}\" is already in this object");
                    problems.push(lines.problem(range.start..range.end, Severity::Warning, message));
                }
                find_doubles(&property.value, lines, problems);
            }
        }
        Value::Array(array) => array.elements.iter().for_each(|value| find_doubles(value, lines, problems)),
        _ => {}
    }
}
