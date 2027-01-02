//! The rows that follow from a text: search, links, tags and properties. Their ids come from the content and never from
//! positions, so building them again gives the same ids, and typing at the top does not touch the rows below.

use std::collections::{BTreeMap, HashMap};
use std::ops::Range;
use std::sync::Arc;

use handshake_note_links::title_key;
use handshake_note_parse::{Derived, Seg, I, K};
use surrealdb_types::SurrealValue;

use crate::log::sha;

pub(crate) const TABLES: [&str; 4] = ["note_parts", "note_links", "note_tags", "note_properties"];

#[derive(SurrealValue, Clone, Debug, PartialEq, Eq)]
#[surreal(crate = "surrealdb_types")]
pub(crate) struct Row {
    pub workspace: String,
    pub note: String,
    pub key: String,
    pub target: String,
    pub text: String,
    pub count: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Content {
    pub target: String,
    pub text: String,
    /// How often it is in the note.
    pub count: i64,
}

/// By table and key.
pub(crate) type Rows = BTreeMap<(&'static str, String), Content>;

/// What has to change in the rows of a note.
#[derive(Default, Clone)]
pub(crate) struct Difference {
    pub add: Vec<(&'static str, String, Content)>,
    pub update: Vec<(&'static str, String, Content)>,
    pub remove: Vec<(&'static str, String)>,
}

impl Difference {
    pub fn between(old: &Rows, new: &Rows) -> Self {
        let mut difference = Difference::default();
        for ((table, key), content) in new {
            match old.get(&(*table, key.clone())) {
                None => difference.add.push((table, key.clone(), content.clone())),
                Some(before) if before != content => difference.update.push((table, key.clone(), content.clone())),
                Some(_) => {}
            }
        }
        for at in old.keys().filter(|at| !new.contains_key(at)) {
            difference.remove.push(at.clone());
        }
        difference
    }

    pub fn len(&self) -> usize {
        self.add.len() + self.update.len() + self.remove.len()
    }
}

/// What the links to a note have in common, however they name it: see [`title_key`].
pub(crate) fn link_name(kind: I, target: &str) -> String {
    // Markdown links write a blank as %20; a wikilink to the same note does not.
    let target = if matches!(kind, I::MdLink | I::MdImage) { decoded(target) } else { target.to_owned() };
    let name = title_key(target.split('#').next().unwrap_or_default());
    name.strip_suffix(".md").map(str::to_owned).unwrap_or(name)
}

fn decoded(target: &str) -> String {
    let bytes = target.as_bytes();
    let (mut out, mut at) = (Vec::new(), 0);
    while at < bytes.len() {
        let code = target.get(at + 1..at + 3).and_then(|code| u8::from_str_radix(code, 16).ok());
        match code {
            Some(code) if bytes[at] == b'%' => {
                out.push(code);
                at += 3;
            }
            _ => {
                out.push(bytes[at]);
                at += 1;
            }
        }
    }
    String::from_utf8(out).unwrap_or_else(|_| target.to_owned())
}

fn short(text: &str) -> String {
    sha(text)[..24].to_owned()
}

/// Adds the links, tags and properties of one segment, or takes them away with a `sign` of -1.
fn count_segment(segment: &Seg, text: &str, rows: &mut Rows, sign: i64) {
    let mut put = |table: &'static str, key: String, target: String, text: String| {
        rows.entry((table, key)).or_insert(Content { target, text, count: 0 }).count += sign;
    };
    for item in segment.items() {
        match item.k {
            I::Wiki | I::Embed | I::MdLink | I::MdImage => {
                let kind = format!("{:?}", item.k);
                let key = short(&format!("{kind}|{}|{}", item.a, item.b));
                put("note_links", key, link_name(item.k, &item.a), kind);
            }
            I::Tag => put("note_tags", short(&item.a.to_lowercase()), item.a.to_lowercase(), String::new()),
            I::Prop => {
                if matches!(item.a.to_lowercase().as_str(), "tags" | "tag") {
                    for tag in tags(&item.b).into_iter().map(|tag| tag.to_lowercase()) {
                        put("note_tags", short(&tag), tag, String::new());
                    }
                }
                let key = short(&format!("{}|{}", item.a, item.b));
                put("note_properties", key, item.a.clone(), item.b.clone());
            }
            I::BlockId => put("note_properties", format!("^{}", item.a), format!("^{}", item.a), String::new()),
            _ => {}
        }
    }
    for node in segment.nodes.iter() {
        if let K::Heading(level) = node.k {
            let heading = &text[node.start as usize..node.end as usize];
            put("note_properties", short(&format!("h|{heading}")), format!("h{level}"), heading.to_owned());
        }
    }
}

/// The tags in the value of the property `tags`, which the parser gives as JSON.
pub(crate) fn tags(value: &str) -> Vec<String> {
    let names: Vec<String> = match serde_json::from_str(value) {
        Ok(serde_json::Value::Array(all)) => all.iter().filter_map(|tag| tag.as_str()).map(str::to_owned).collect(),
        Ok(serde_json::Value::String(all)) => all.split([',', ' ']).map(str::to_owned).collect(),
        _ => Vec::new(),
    };
    let name = |tag: String| tag.trim().trim_start_matches('#').to_owned();
    names.into_iter().map(name).filter(|tag| !tag.is_empty()).collect()
}

/// The parts that the search finds. SurrealDB 3.2.0 makes one extra synced commit for every new full-text row, so there
/// are few and their ids survive typing: a short note is one part; a longer one is cut at headings and after 32 blocks.
fn parts(derived: &Derived, text: &str) -> Vec<(String, Range<usize>)> {
    if text.is_empty() {
        return Vec::new();
    }
    if text.len() < 16_384 {
        return vec![("all".to_owned(), 0..text.len())];
    }
    let mut seen = HashMap::<String, usize>::new();
    let mut out: Vec<(String, Range<usize>)> = vec![("top.0".to_owned(), 0..0)];
    let (mut at, mut blocks, mut part, mut name) = (0, 0, 0, "top".to_owned());
    for segment in &derived.segs {
        let end = at + segment.len as usize;
        blocks += 1;
        if matches!(segment.nodes.first().map(|node| node.k), Some(K::Heading(_))) {
            let heading = short(text[at..end].trim());
            let times = seen.entry(heading.clone()).or_default();
            *times += 1;
            name = format!("{heading}.{times}");
            (blocks, part) = (1, 0);
            out.push((format!("{name}.0"), at..at));
        } else if blocks > 32 {
            part += 1;
            blocks = 1;
            out.push((format!("{name}.{part}"), at..at));
        }
        at = end;
        if let Some(last) = out.last_mut() {
            last.1.end = end;
        }
    }
    out.retain(|part| !part.1.is_empty());
    out
}

fn part(text: &str) -> Content {
    Content { target: String::new(), text: text.to_owned(), count: 1 }
}

pub(crate) fn rows(derived: &Derived, text: &str) -> Rows {
    let mut rows = Rows::new();
    for (key, range) in parts(derived, text) {
        rows.insert(("note_parts", key), part(&text[range]));
    }
    let mut at = 0;
    for segment in &derived.segs {
        let end = at + segment.len as usize;
        count_segment(segment, &text[at..end], &mut rows, 1);
        at = end;
    }
    rows
}

/// Brings `rows` from the old text to the new one by looking only at the segments that changed.
pub(crate) fn follow(rows: &mut Rows, old: (&Derived, &str), new: (&Derived, &str)) -> Difference {
    let (before, after) = (&old.0.segs, &new.0.segs);
    let front = before.iter().zip(after).take_while(|pair| Arc::ptr_eq(pair.0, pair.1)).count();
    let start: usize = before[..front].iter().map(|segment| segment.len as usize).sum();
    let back = before[front..].iter().rev().zip(after[front..].iter().rev());
    let back = back.take_while(|pair| Arc::ptr_eq(pair.0, pair.1)).count();
    let mut counts = Rows::new();
    for (segments, text, sign) in
        [(&before[front..before.len() - back], old.1, -1), (&after[front..after.len() - back], new.1, 1)]
    {
        let mut at = start;
        for segment in segments {
            let end = at + segment.len as usize;
            count_segment(segment, &text[at..end], &mut counts, sign);
            at = end;
        }
    }
    let mut difference = Difference::default();
    let old_parts: HashMap<_, _> = parts(old.0, old.1).into_iter().collect();
    let new_parts: HashMap<_, _> = parts(new.0, new.1).into_iter().collect();
    for (key, range) in &new_parts {
        let text = &new.1[range.clone()];
        if old_parts.get(key).is_some_and(|before| &old.1[before.clone()] == text) {
            continue;
        }
        let known = rows.insert(("note_parts", key.clone()), part(text)).is_some();
        let list = if known { &mut difference.update } else { &mut difference.add };
        list.push(("note_parts", key.clone(), part(text)));
    }
    for key in old_parts.into_keys().filter(|key| !new_parts.contains_key(key)) {
        rows.remove(&("note_parts", key.clone()));
        difference.remove.push(("note_parts", key));
    }
    for ((table, key), change) in counts.into_iter().filter(|(_, change)| change.count != 0) {
        let known = rows.contains_key(&(table, key.clone()));
        let content = rows.entry((table, key.clone())).or_insert(Content {
            target: change.target.clone(),
            text: change.text.clone(),
            count: 0,
        });
        content.count += change.count;
        if change.count > 0 {
            content.text = change.text;
        }
        if content.count <= 0 {
            rows.remove(&(table, key.clone()));
            difference.remove.push((table, key));
        } else if known {
            difference.update.push((table, key, content.clone()));
        } else {
            difference.add.push((table, key, content.clone()));
        }
    }
    difference
}
