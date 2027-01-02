//! How code is written in one syntax: the settings with the profile of the syntax over them.

use std::collections::BTreeMap;

use crate::{Case, Closing, Filters, Settings, Syntax};

pub(crate) struct Look {
    pub tag_case: Case,
    pub attribute_case: Case,
    pub single_quotes: bool,
    pub one_line: bool,
    pub inline_break: usize,
    pub short_booleans: bool,
    pub closing: Closing,
    pub filters: Filters,
    names: BTreeMap<String, String>,
    prefixes: BTreeMap<String, String>,
}

impl Case {
    pub(crate) fn write(self, name: &str) -> String {
        match self {
            Self::AsTyped => name.to_owned(),
            Self::Lower => name.to_lowercase(),
            Self::Upper => name.to_uppercase(),
        }
    }
}

/// `double`: the attribute comes from two dots, and a key with `*` is for it.
fn of<'t>(table: &'t BTreeMap<String, String>, name: &str, double: bool) -> Option<&'t str> {
    let own = double.then(|| table.get(&format!("{name}*"))).flatten().filter(|value| !value.is_empty());
    own.or_else(|| table.get(name)).map(String::as_str).filter(|value| !value.is_empty())
}

impl Look {
    pub fn new(settings: &Settings, syntax: Syntax) -> Self {
        let profile = settings.profiles.get(&syntax).cloned().unwrap_or_default();
        let (names, prefixes): (&[(&str, &str)], &[(&str, &str)]) = match syntax {
            Syntax::Jsx => {
                (&[("class", "className"), ("class*", "styleName"), ("for", "htmlFor")], &[("class*", "styles")])
            }
            Syntax::Vue => (&[("class*", ":class")], &[]),
            _ => (&[], &[]),
        };
        let with = |start: &[(&str, &str)], own: BTreeMap<String, String>| {
            let start = start.iter().map(|(key, value)| ((*key).to_owned(), (*value).to_owned()));
            start.chain(own).collect()
        };
        Self {
            tag_case: profile.tag_case,
            attribute_case: profile.attribute_case,
            single_quotes: profile.single_quotes,
            one_line: profile.one_line,
            inline_break: profile.inline_break.unwrap_or(settings.inline_break),
            short_booleans: profile.short_booleans.unwrap_or(settings.short_booleans),
            closing: profile.closing.or(settings.closing).unwrap_or(syntax.closing()),
            filters: profile.filters,
            names: with(names, profile.attribute_names),
            prefixes: with(prefixes, profile.value_prefixes),
        }
    }

    pub fn attribute(&self, name: &str, double: bool) -> String {
        self.attribute_case.write(of(&self.names, name, double).unwrap_or(name))
    }

    pub fn prefix(&self, name: &str, double: bool) -> Option<&str> {
        of(&self.prefixes, name, double)
    }
}
