//! Writes properties as a style sheet.

use super::read::{Property, Value};
use crate::pieces::Output;
use crate::{Settings, Syntax};

/// A number with at most `digits` digits after the dot.
fn number(value: f64, digits: usize) -> String {
    let text = format!("{value:.digits$}");
    if text.contains('.') { text.trim_end_matches('0').trim_end_matches('.').to_owned() } else { text }
}

fn color([red, green, blue]: [u8; 3], alpha: f64, short: bool) -> String {
    if alpha == 0.0 && [red, green, blue] == [0; 3] {
        "transparent".to_owned()
    } else if alpha < 1.0 {
        format!("rgba({red}, {green}, {blue}, {})", number(alpha, 8))
    } else if short && [red, green, blue].iter().all(|part| part % 17 == 0) {
        format!("#{:x}{:x}{:x}", red / 17, green / 17, blue / 17)
    } else {
        format!("#{red:02x}{green:02x}{blue:02x}")
    }
}

/// A value without a place to type in it. `short`: `#fff` in the place of `#ffffff`.
pub(super) fn plain(value: &Value, short: bool) -> String {
    match value {
        Value::Word(text) | Value::Field { name: text, .. } => text.clone(),
        Value::Number { value, unit, .. } => format!("{}{unit}", number(*value, 4)),
        Value::Color { rgb, alpha } => color(*rgb, *alpha, short),
        Value::Text { text, quote } => format!("{quote}{text}{quote}"),
        Value::Function { name, .. } => name.clone(),
    }
}

fn values(parts: &[Vec<Value>], short: bool, out: &mut Output) {
    for (at, part) in parts.iter().enumerate() {
        if at > 0 {
            out.raw(", ");
        }
        for (at, value) in part.iter().enumerate() {
            if at > 0 && !matches!(value, Value::Field { tight: true, .. }) {
                out.raw(" ");
            }
            one(value, short, out);
        }
    }
}

fn one(value: &Value, short: bool, out: &mut Output) {
    match value {
        Value::Field { index, name, .. } => out.field(*index, name),
        Value::Function { name, arguments } => {
            out.raw(&format!("{name}("));
            values(arguments, short, out);
            out.raw(")");
        }
        other => out.text(&plain(other, short)),
    }
}

/// What stands between a name and its value, and after the value.
pub(crate) fn signs(syntax: Syntax, settings: &Settings) -> (&str, &str) {
    let (between, after) = match syntax {
        Syntax::Stylus => (" ", ""),
        Syntax::Sass => (": ", ""),
        _ => (": ", ";"),
    };
    (
        settings.value_separators.get(&syntax).map_or(between, String::as_str),
        settings.property_ends.get(&syntax).map_or(after, String::as_str),
    )
}

pub(crate) fn write(properties: &[Property], syntax: Syntax, settings: &Settings) -> Output {
    let (between, after) = signs(syntax, settings);
    let one_line = settings.profiles.get(&syntax).is_some_and(|profile| profile.one_line);
    let short = settings.short_colors;
    let mut out = Output::default();
    for (at, property) in properties.iter().enumerate() {
        if at > 0 && !one_line {
            out.line(0);
        }
        let important = if property.important { "!important" } else { "" };
        match &property.name {
            Some(name) => {
                out.raw(&format!("{name}{between}"));
                if property.values.is_empty() {
                    out.field(0, "");
                }
                values(&property.values, short, &mut out);
                if property.important {
                    out.raw(" ");
                }
                out.raw(&format!("{important}{after}"));
            }
            None => {
                property.values.iter().flatten().for_each(|value| one(value, short, &mut out));
                if property.important && !property.values.is_empty() {
                    out.raw(" ");
                }
                out.raw(important);
            }
        }
    }
    out
}
