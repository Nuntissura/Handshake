use std::ops::Range;

use jsonschema::error::{TypeKind, ValidationErrorKind as Kind};
use jsonschema::ValidationError;

use crate::read::{below, read, Document};
use crate::{Language, Schema};

/// One thing that does not fit the schema.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    /// In bytes of the text.
    pub range: Range<usize>,
    pub message: String,
}

/// More helps nobody: then it is the wrong schema.
const MOST: usize = 200;

impl Schema {
    /// What in `text` does not fit. Nothing when the text itself has an error.
    pub fn check(&self, language: Language, text: &str) -> Vec<Finding> {
        let documents = read(language, text).unwrap_or_default();
        let mut findings = Vec::new();
        for document in &documents {
            // Nobody has written anything yet.
            if document.value.is_null() {
                continue;
            }
            for error in self.validator.iter_errors(&document.value) {
                report(&error, document, &mut findings);
                if findings.len() >= MOST {
                    return findings;
                }
            }
        }
        findings
    }
}

fn report(error: &ValidationError<'_>, document: &Document, findings: &mut Vec<Finding>) {
    let pointer = error.instance_path().as_str();
    let inside = |outer: &String| pointer.strip_prefix(outer.as_str()).is_some_and(|rest| rest.is_empty() || rest.starts_with('/'));
    if document.unknown.iter().any(inside) {
        return;
    }
    let mut say = |range: Option<Range<usize>>, message: String| {
        let finding = range.map(|range| Finding { range, message });
        findings.extend(finding.filter(|finding| !findings.contains(finding)));
    };
    let spot = document.spots.get(pointer);
    match error.kind() {
        Kind::AdditionalProperties { unexpected } | Kind::UnevaluatedProperties { unexpected } => {
            for name in unexpected {
                let spot = document.spots.get(&below(pointer, name)).and_then(|spot| spot.name.clone());
                say(spot, format!("\"{name}\" may not stand here"));
            }
        }
        Kind::Required { property } => {
            // Under the name of the object, or its first letter: not all of it is wrong.
            let range = spot.map(|spot| spot.name.clone().unwrap_or(spot.value.start..spot.value.start + 1));
            say(range, format!("{property} is missing"));
        }
        Kind::AnyOf { context } | Kind::OneOfNotValid { context } => match nearest(pointer, context) {
            Some(errors) => errors.iter().for_each(|error| report(error, document, findings)),
            None => say(spot.map(|spot| spot.value.clone()), none_fits(context)),
        },
        Kind::OneOfMultipleValid { .. } => {
            say(spot.map(|spot| spot.value.clone()), "this fits several forms, but only one may fit".to_owned());
        }
        Kind::PropertyNames { .. } => say(spot.map(|spot| spot.value.clone()), "a name in here is not allowed".to_owned()),
        _ => say(spot.map(|spot| spot.value.clone()), error.masked().to_string()),
    }
}

/// The errors of the form that was most likely meant: one that fits at the top, with the fewest errors inside.
/// Nothing when already the kind of value fits none.
fn nearest<'a>(pointer: &str, forms: &'a [Vec<ValidationError<'static>>]) -> Option<&'a Vec<ValidationError<'static>>> {
    let wrong_kind = |error: &ValidationError<'_>| {
        let kind = matches!(error.kind(), Kind::Type { .. } | Kind::Constant { .. } | Kind::Enum { .. } | Kind::FalseSchema);
        kind && error.instance_path().as_str() == pointer
    };
    // A field such as `"type": "a"` says which form is meant.
    let other_form = |error: &&ValidationError<'_>| matches!(error.kind(), Kind::Constant { .. } | Kind::Enum { .. });
    let possible = forms.iter().filter(|errors| !errors.iter().any(wrong_kind));
    possible.min_by_key(|errors| (errors.iter().filter(other_form).count(), errors.len()))
}

fn none_fits(forms: &[Vec<ValidationError<'static>>]) -> String {
    let mut expected: Vec<String> = Vec::new();
    for error in forms.iter().flatten() {
        let one = match error.kind() {
            Kind::Type { kind: TypeKind::Single(kind) } => vec![kind.to_string()],
            Kind::Type { kind: TypeKind::Multiple(kinds) } => kinds.iter().map(|kind| kind.to_string()).collect(),
            Kind::Constant { expected_value } => vec![expected_value.to_string()],
            Kind::Enum { options } => options.as_array().into_iter().flatten().map(ToString::to_string).collect(),
            _ => Vec::new(),
        };
        for one in one {
            if !expected.contains(&one) {
                expected.push(one);
            }
        }
    }
    match expected.len() {
        0 => "this fits none of the allowed forms".to_owned(),
        1..=12 => format!("this should be {}", expected.join(" or ")),
        _ => format!("this should be {} or another of {} values", expected[..12].join(" or "), expected.len()),
    }
}
