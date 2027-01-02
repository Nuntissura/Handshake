//! Finds the property and the keywords that a short name stands for.

use std::collections::BTreeMap;

use super::read::{read, Property, Value};
use crate::Settings;

/// Where in a style sheet the abbreviation stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Place<'a> {
    /// Anywhere: all snippets count.
    Any,
    /// Outside a rule, where no property can stand.
    Section,
    /// In a rule, where a property starts.
    Property,
    /// The value of this property.
    ValueOf(&'a str),
}

const KEYWORDS: &[&str] = &["auto", "inherit", "unset", "none"];
const UNITLESS: &[&str] =
    &["z-index", "line-height", "opacity", "font-weight", "zoom", "flex", "flex-grow", "flex-shrink"];

#[derive(Debug, Clone)]
enum Kind {
    /// Code with fields.
    Code(String),
    Property {
        name: String,
        /// The values to choose from, each with the parts between its commas.
        values: Vec<Vec<Vec<Value>>>,
        keywords: Vec<(String, Value)>,
        /// The more specific properties, such as `border-top` for `border`.
        below: Vec<usize>,
    },
}

#[derive(Debug, Clone)]
struct Snippet {
    key: String,
    kind: Kind,
}

/// The snippets of style sheets, in the order of their keys.
#[derive(Debug, Clone, Default)]
pub(crate) struct Snippets(Vec<Snippet>);

/// `name: value` with the values to choose from; `None` for other code.
fn property(text: &str) -> Option<(&str, &str)> {
    let end = text.find(|ch: char| !(ch.is_ascii_lowercase() || ch == '-')).unwrap_or(text.len());
    let (name, rest) = text.split_at(end);
    if name.is_empty() || rest.is_empty() {
        return (!name.is_empty()).then_some((name, ""));
    }
    let value = rest.trim_start().strip_prefix(':')?.trim_start().trim_end_matches(';');
    (!value.is_empty() && !value.contains(['\n', '\r', ';'])).then_some((name, value))
}

fn keywords(values: &[Vec<Vec<Value>>]) -> Vec<(String, Value)> {
    let mut out: Vec<(String, Value)> = Vec::new();
    for value in values.iter().flatten().flatten() {
        let (name, value) = match value {
            Value::Word(word) => (word.clone(), value.clone()),
            Value::Function { name, .. } => (name.clone(), value.clone()),
            Value::Field { name, .. } if !name.trim().is_empty() => {
                (name.trim().to_owned(), Value::Word(name.trim().to_owned()))
            }
            _ => continue,
        };
        match out.iter_mut().find(|(other, _)| *other == name) {
            Some(other) => other.1 = value,
            None => out.push((name, value)),
        }
    }
    out
}

impl Snippets {
    pub fn new(texts: &BTreeMap<String, String>) -> Self {
        let mut all: Vec<Snippet> = texts
            .iter()
            .map(|(key, text)| {
                let kind = property(text).and_then(|(name, text)| {
                    let choices = text.split('|').filter(|choice| !choice.trim().is_empty());
                    let values = choices.map(|choice| Some(read(choice, true).ok()?.pop()?.values));
                    let values = values.collect::<Option<Vec<_>>>()?;
                    Some(Kind::Property { name: name.to_owned(), keywords: keywords(&values), values, below: Vec::new() })
                });
                Snippet { key: key.clone(), kind: kind.unwrap_or_else(|| Kind::Code(text.clone())) }
            })
            .collect();
        // In the order of the keys a more specific property follows the one that it belongs to.
        let mut open: Vec<(usize, String)> = Vec::new();
        for at in 0..all.len() {
            let Kind::Property { name, .. } = &all[at].kind else { continue };
            let name = name.clone();
            while let Some((above, prefix)) = open.last() {
                if name.strip_prefix(prefix.as_str()).is_some_and(|rest| rest.starts_with('-')) {
                    if let Kind::Property { below, .. } = &mut all[*above].kind {
                        below.push(at);
                    }
                    break;
                }
                open.pop();
            }
            open.push((at, name));
        }
        Self(all)
    }

    /// Whether a property that the snippets know starts like this.
    pub fn starts_property(&self, text: &str) -> bool {
        self.0.iter().any(|snippet| matches!(&snippet.kind, Kind::Property { name, .. } if name.starts_with(text)))
    }
}

/// How well what is typed fits a name, from 0 to 1. The first letters must be the same, and the others must come in
/// order; the nearer to the start the better, and best right after a `-`. `open`: letters at the end may be left.
fn score(typed: &str, name: &str, open: bool) -> f64 {
    let (typed, name): (Vec<char>, Vec<char>) =
        (typed.to_lowercase().chars().collect(), name.to_lowercase().chars().collect());
    if typed == name {
        return 1.0;
    }
    if typed.is_empty() || typed.first() != name.first() || (!open && typed.len() > name.len()) {
        return 0.0;
    }
    let (least, most) = (typed.len().min(name.len()), typed.len().max(name.len()));
    let (mut points, mut fitting, mut at) = (most, 1, 1);
    for (place, letter) in typed.iter().enumerate().skip(1) {
        let Some(steps) = name.iter().skip(at).position(|other| other == letter) else {
            if open {
                break;
            }
            return 0.0;
        };
        at += steps;
        let after_dash = steps > 0 && name[at - 1] == '-';
        points += most - if after_dash { place } else { at };
        fitting += 1;
    }
    let sum = |count: usize| (count * (count + 1) / 2) as f64;
    points as f64 * (fitting as f64 / most as f64) / (sum(most) - sum(most - least))
}

fn best<'t, T>(typed: &str, all: impl Iterator<Item = (&'t str, T)>, least: f64, open: bool) -> Option<T> {
    let (mut found, mut highest) = (None, 0.0);
    for (name, item) in all {
        let score = score(typed, name, open);
        if score >= 1.0 {
            return Some(item);
        }
        if score > 0.0 && score >= highest {
            (found, highest) = (Some(item), score);
        }
    }
    found.filter(|_| highest >= least)
}

/// The end of what is typed that the key does not have: `ib` of `dib` with the key `d`.
fn unmatched<'t>(typed: &'t str, key: &str) -> &'t str {
    let mut rest = key;
    for (at, letter) in typed.char_indices() {
        match rest.find(letter) {
            Some(found) => rest = &rest[found + letter.len_utf8()..],
            None => return &typed[at..],
        }
    }
    ""
}

pub(crate) struct Resolver<'a> {
    pub snippets: &'a Snippets,
    pub settings: &'a Settings,
    pub place: Place<'a>,
}

impl Resolver<'_> {
    pub fn all(&self, properties: Vec<Property>) -> Vec<Property> {
        let all = properties.into_iter().map(|property| self.property(property));
        // Outside a rule only code that is known can stand.
        all.filter(|property| self.place != Place::Section || property.known).collect()
    }

    fn property(&self, mut property: Property) -> Property {
        let least = self.settings.least_score;
        if !self.gradient(&mut property) {
            if let Place::ValueOf(name) = self.place {
                let own = self.snippets.0.iter().find(
                    |snippet| matches!(&snippet.kind, Kind::Property { name: own, .. } if own == name),
                );
                self.keywords(&mut property, own, least);
            } else if let Some(typed) = property.name.clone() {
                let fits = self.snippets.0.iter().filter(|snippet| match self.place {
                    Place::Section => matches!(snippet.kind, Kind::Code(_)),
                    Place::Property => matches!(snippet.kind, Kind::Property { .. }),
                    _ => true,
                });
                let found = best(&typed, fits.map(|snippet| (snippet.key.as_str(), snippet)), least, true);
                if let Some(snippet) = found {
                    property.known = true;
                    self.apply(&mut property, &typed, snippet);
                }
            }
        }
        if let (Some(_), _) | (_, Place::ValueOf(_)) = (&property.name, self.place) {
            self.units(&mut property);
        }
        property
    }

    /// `lg(...)` is a linear gradient.
    fn gradient(&self, property: &mut Property) -> bool {
        let arguments = match &mut property.values[..] {
            [value] => match &mut value[..] {
                [Value::Function { name, arguments }] if name == "lg" => Some(std::mem::take(arguments)),
                _ => None,
            },
            _ => None,
        };
        if arguments.is_none() && property.name.as_deref() != Some("lg") {
            return false;
        }
        let arguments =
            arguments.unwrap_or_else(|| vec![vec![Value::Field { index: 0, name: String::new(), tight: false }]]);
        if !matches!(self.place, Place::ValueOf(_)) {
            property.name = Some("background-image".to_owned());
        }
        property.values = vec![vec![Value::Function { name: "linear-gradient".to_owned(), arguments }]];
        true
    }

    fn apply(&self, property: &mut Property, typed: &str, snippet: &Snippet) {
        let (name, values) = match &snippet.kind {
            Kind::Code(text) => return fill(property, text),
            Kind::Property { name, values, .. } => (name, values),
        };
        // `dib` is `d` with the value `ib`. When that is no value of it, the snippet is not the one that is meant.
        let rest = unmatched(typed, &snippet.key);
        if !rest.is_empty() {
            let keyword = if property.values.is_empty() { self.keyword(rest, Some(snippet), 0.0) } else { None };
            let Some(keyword) = keyword else { return };
            property.values.push(vec![keyword]);
        }
        property.name = Some(name.clone());
        if !property.values.is_empty() {
            self.keywords(property, Some(snippet), 0.0);
        } else if let Some(first) = values.first() {
            // A value that stands for several is selected, so that another can be typed over it.
            let choose = values.len() > 1 && !first.iter().any(|value| has_field(value));
            let mut index = 1;
            property.values =
                if choose { first.iter().map(|value| as_fields(value, self.settings.short_colors, &mut index)).collect() } else { first.clone() };
        }
    }

    /// Replaces short names of values by the keywords of the property.
    fn keywords(&self, property: &mut Property, snippet: Option<&Snippet>, least: f64) {
        for value in property.values.iter_mut().flatten() {
            match value {
                Value::Word(word) => {
                    if let Some(keyword) = self.keyword(word, snippet, least) {
                        *value = keyword;
                    }
                }
                Value::Function { name, arguments } => {
                    if let Some(Value::Function { name: full, arguments: more }) = self.keyword(name, snippet, least) {
                        *name = full;
                        arguments.extend(more.into_iter().skip(arguments.len()));
                    }
                }
                _ => {}
            }
        }
    }

    fn keyword(&self, typed: &str, snippet: Option<&Snippet>, least: f64) -> Option<Value> {
        let own = |snippet: &Snippet| match &snippet.kind {
            Kind::Property { keywords, .. } => {
                best(typed, keywords.iter().map(|(name, value)| (name.as_str(), value)), least, false).cloned()
            }
            Kind::Code(_) => None,
        };
        let below = |snippet: &Snippet| match &snippet.kind {
            Kind::Property { below, .. } => below.iter().find_map(|at| own(&self.snippets.0[*at])),
            Kind::Code(_) => None,
        };
        snippet.and_then(|snippet| own(snippet).or_else(|| below(snippet))).or_else(|| {
            let word = best(typed, KEYWORDS.iter().map(|word| (*word, *word)), least, false)?;
            Some(Value::Word(word.to_owned()))
        })
    }

    fn units(&self, property: &mut Property) {
        let unitless = property.name.as_deref().is_some_and(|name| UNITLESS.contains(&name));
        for value in property.values.iter_mut().flatten() {
            let Value::Number { value, unit, is_float } = value else { continue };
            if !unit.is_empty() {
                if let Some(full) = self.settings.units.get(unit) {
                    unit.clone_from(full);
                }
            } else if *value != 0.0 && !unitless {
                unit.clone_from(if *is_float { &self.settings.float_unit } else { &self.settings.whole_unit });
            }
        }
    }
}

fn has_field(values: &[Value]) -> bool {
    values.iter().any(|value| match value {
        Value::Field { .. } => true,
        Value::Function { arguments, .. } => arguments.iter().any(|argument| has_field(argument)),
        _ => false,
    })
}

/// Every word of a value as a field.
fn as_fields(values: &[Value], short: bool, index: &mut u32) -> Vec<Value> {
    let one = |value: &Value| match value {
        Value::Function { name, arguments } => Value::Function {
            name: name.clone(),
            arguments: arguments.iter().map(|argument| as_fields(argument, short, index)).collect(),
        },
        other => {
            let own = *index;
            *index += 1;
            Value::Field { index: own, name: super::write::plain(other, short), tight: false }
        }
    };
    values.iter().map(one).collect()
}

/// Code with its fields, or what was typed in the place of them.
fn fill(property: &mut Property, text: &str) {
    let mut typed = std::mem::take(&mut property.values).into_iter().flatten();
    let (mut out, mut rest) = (Vec::new(), text);
    while let Some(at) = rest.find("${") {
        let Some(length) = rest[at..].find('}') else { break };
        out.push(Value::Word(rest[..at].to_owned()));
        let (index, name) = rest[at + 2..at + length].split_once(':').unwrap_or((&rest[at + 2..at + length], ""));
        out.push(typed.next().unwrap_or_else(|| Value::Field {
            index: index.parse().unwrap_or(0),
            name: name.to_owned(),
            tight: true,
        }));
        rest = &rest[at + length + 1..];
    }
    out.push(Value::Word(rest.to_owned()));
    property.name = None;
    property.values = vec![out];
}
