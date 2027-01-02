use std::ops::Range;

use fancy_regex::RegexBuilder as FullBuilder;
use regex::RegexBuilder;

/// So many places of one word in one text; more are not marked.
const MOST_PLACES: usize = 1000;
/// A pattern that tries more ways than this in one text finds nothing there, so that no pattern stops the search.
const MOST_STEPS: usize = 200_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Word,
    Phrase,
    Pattern,
}

#[derive(Clone, Debug)]
pub(crate) struct Term {
    pub text: String,
    pub kind: Kind,
    pub match_case: bool,
    finder: Finder,
}

#[derive(Clone, Debug)]
enum Finder {
    Fast(regex::Regex),
    /// For patterns that look ahead or back, as JavaScript has them.
    Full(Box<fancy_regex::Regex>),
}

impl Term {
    pub fn new(text: String, kind: Kind, match_case: bool) -> Result<Self, String> {
        let pattern = if kind == Kind::Pattern { text.clone() } else { regex::escape(&text) };
        let fast = RegexBuilder::new(&pattern).case_insensitive(!match_case).build();
        let finder = match fast {
            Ok(fast) => Finder::Fast(fast),
            Err(_) => {
                let full = FullBuilder::new(&pattern).case_insensitive(!match_case).backtrack_limit(MOST_STEPS).build();
                let full = full.map_err(|error| format!("The pattern /{text}/ cannot be read: {error}"))?;
                Finder::Full(Box::new(full))
            }
        };
        Ok(Self { text, kind, match_case, finder })
    }

    pub fn is_in(&self, text: &str) -> bool {
        match &self.finder {
            Finder::Fast(finder) => finder.is_match(text),
            Finder::Full(finder) => finder.is_match(text).unwrap_or(false),
        }
    }

    /// Adds every place, moved by `offset`. False when there is none.
    pub fn places(&self, text: &str, offset: usize, places: &mut Vec<Range<usize>>) -> bool {
        let mut found = false;
        let mut add = |place: Range<usize>| {
            found = true;
            // A pattern can fit between two letters; there is nothing to mark there.
            if !place.is_empty() {
                places.push(place.start + offset..place.end + offset);
            }
        };
        match &self.finder {
            Finder::Fast(finder) => finder.find_iter(text).take(MOST_PLACES).for_each(|place| add(place.range())),
            Finder::Full(finder) => {
                finder.find_iter(text).take(MOST_PLACES).map_while(Result::ok).for_each(|place| add(place.range()));
            }
        }
        found
    }

    /// The whole text and not only a part of it.
    pub fn is(&self, text: &str) -> bool {
        match self.kind {
            Kind::Pattern => self.is_in(text),
            _ if self.match_case => self.text == text,
            _ => self.text.to_lowercase() == text.to_lowercase(),
        }
    }

    /// As a tag: also the tags below it, and never a part of a name.
    pub fn is_tag(&self, tag: &str) -> bool {
        if self.kind == Kind::Pattern {
            return self.is_in(&format!("#{tag}"));
        }
        let (wanted, tag) = (self.text.trim_start_matches('#').to_lowercase(), tag.to_lowercase());
        let wanted = wanted.trim_end_matches('/');
        wanted.is_empty() || tag.strip_prefix(wanted).is_some_and(|below| below.is_empty() || below.starts_with('/'))
    }
}
