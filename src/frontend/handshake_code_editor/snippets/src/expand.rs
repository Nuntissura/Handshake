//! The text that a snippet inserts, with the places to fill in.

use std::collections::HashMap;
use std::ops::Range;

use chrono::{DateTime, Local};

use crate::parse::Part;
use crate::transform::Transform;
use crate::variables::{value, Facts};

/// Stops that repeat each other could write without end; a snippet ends after this many places.
const MAX_PLACES: usize = 10_000;

/// The form of the text around the snippet.
#[derive(Debug, Clone, Copy)]
pub struct Layout<'a> {
    /// The white space at the start of the line.
    pub indent: &'a str,
    /// One step of indentation, in place of a tab in the snippet.
    pub step: &'a str,
    pub line_break: &'a str,
}

/// One place of a stop.
#[derive(Debug, Clone)]
pub struct StopPlace {
    /// Bytes in the inserted text, or in the document for a [`Session`](crate::Session).
    pub range: Range<usize>,
    /// Applied to the text of this place when the person goes to another stop.
    pub transform: Option<Transform>,
    /// Counters at the start and the end, which tell what lies before, after, around and inside this place.
    pub(crate) order: (usize, usize),
}

/// The places with one number. They are filled in together, with a cursor in each.
#[derive(Debug, Clone)]
pub struct Stop {
    pub number: u32,
    pub places: Vec<StopPlace>,
    /// The values to choose from; empty when anything can be typed.
    pub choices: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct Inserted {
    pub text: String,
    /// In the order of visiting; the last one is where the cursor ends.
    pub stops: Vec<Stop>,
}

struct Writer<'a> {
    facts: &'a Facts<'a>,
    layout: Layout<'a>,
    now: DateTime<Local>,
    /// What each number holds by default, for the places that do not say it themselves.
    defaults: HashMap<u32, (&'a [Part], &'a [String])>,
    /// The numbers being written, so that a stop that holds itself ends.
    open: Vec<u32>,
    out: String,
    stops: Vec<Stop>,
    clock: usize,
}

fn collect<'a>(parts: &'a [Part], defaults: &mut HashMap<u32, (&'a [Part], &'a [String])>) {
    for part in parts {
        match part {
            Part::Text(_) => {}
            Part::Stop { number, default, choices, .. } => {
                if !default.is_empty() || !choices.is_empty() {
                    defaults.entry(*number).or_insert((default, choices));
                }
                collect(default, defaults);
            }
            Part::Variable { default, .. } => collect(default, defaults),
        }
    }
}

impl<'a> Writer<'a> {
    fn text(&mut self, text: &str) {
        for (index, line) in text.split('\n').enumerate() {
            let mut line = line.strip_suffix('\r').unwrap_or(line);
            if index > 0 {
                self.out.push_str(self.layout.line_break);
                self.out.push_str(self.layout.indent);
            }
            // A tab is a step of indentation at the start of a line and a tab elsewhere.
            let own = self.out.rfind('\n').map_or(0, |at| at + 1);
            if self.out[own..].chars().all(char::is_whitespace) {
                while let Some(rest) = line.strip_prefix('\t') {
                    self.out.push_str(self.layout.step);
                    line = rest;
                }
            }
            self.out.push_str(line);
        }
    }

    /// A value from outside. Its further lines go as far in as the line on which it starts.
    fn value(&mut self, value: &str) {
        let own = self.out.rfind('\n').map_or(0, |at| at + 1);
        let line = &self.out[own..];
        let mut inward = line[..line.len() - line.trim_start().len()].to_owned();
        if own == 0 {
            inward.insert_str(0, self.layout.indent);
        }
        for (index, line) in value.split('\n').enumerate() {
            let line = line.strip_suffix('\r').unwrap_or(line);
            if index == 0 {
                self.out.push_str(line);
                continue;
            }
            self.out.push_str(self.layout.line_break);
            let line = line.strip_prefix(self.layout.indent).unwrap_or(line);
            if !line.is_empty() {
                self.out.push_str(&inward);
                self.out.push_str(line);
            }
        }
    }

    fn tick(&mut self) -> usize {
        self.clock += 1;
        self.clock
    }

    fn stop(&mut self, number: u32, transform: Option<Transform>, write: impl FnOnce(&mut Self)) {
        let (start, first) = (self.out.len(), self.tick());
        write(self);
        let place = StopPlace { range: start..self.out.len(), transform, order: (first, self.tick()) };
        match self.stops.iter_mut().find(|stop| stop.number == number) {
            Some(stop) => stop.places.push(place),
            None => {
                let choices = self.defaults.get(&number).map_or_else(Vec::new, |(_, choices)| choices.to_vec());
                self.stops.push(Stop { number, places: vec![place], choices });
            }
        }
    }

    fn parts(&mut self, parts: &'a [Part]) {
        for part in parts {
            if self.clock > 2 * MAX_PLACES {
                return;
            }
            match part {
                Part::Text(text) => self.text(text),
                Part::Stop { number, transform, .. } => {
                    let (default, choices) = self.defaults.get(number).copied().unwrap_or_default();
                    let inside = !self.open.contains(number);
                    self.stop(*number, transform.clone(), |writer| {
                        if inside {
                            writer.open.push(*number);
                            match choices.first() {
                                Some(first) => writer.text(first),
                                None => writer.parts(default),
                            }
                            writer.open.pop();
                        }
                    });
                }
                Part::Variable { name, default, transform } => match value(name, self.facts, &self.now) {
                    Some(Some(value)) => match transform {
                        Some(transform) => self.value(&transform.apply(&value)),
                        None => self.value(&value),
                    },
                    Some(None) => match transform {
                        Some(transform) => self.value(&transform.apply("")),
                        None => self.parts(default),
                    },
                    // A name that is no variable is a place to fill in, with the name in it.
                    None => {
                        let number = self.free_number();
                        self.stop(number, None, |writer| {
                            if default.is_empty() { writer.text(name) } else { writer.parts(default) }
                        });
                    }
                },
            }
        }
    }

    /// Unknown variables come after the numbered stops.
    fn free_number(&self) -> u32 {
        const AFTER_ALL: u32 = 1 << 31;
        self.stops.iter().map(|stop| stop.number.saturating_add(1)).max().unwrap_or(0).max(AFTER_ALL)
    }
}

pub(crate) fn expand(parts: &[Part], facts: &Facts<'_>, layout: Layout<'_>) -> Inserted {
    let mut defaults = HashMap::new();
    collect(parts, &mut defaults);
    let mut writer = Writer {
        facts,
        layout,
        now: Local::now(),
        defaults,
        open: Vec::new(),
        out: String::new(),
        stops: Vec::new(),
        clock: 0,
    };
    writer.parts(parts);
    if writer.stops.iter().all(|stop| stop.number != 0) {
        writer.stop(0, None, |_| {});
    }
    let (text, mut stops) = (writer.out, writer.stops);
    stops.sort_by_key(|stop| (stop.number == 0, stop.number));
    Inserted { text, stops }
}
