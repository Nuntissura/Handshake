//! The part of a note that is embedded, as lines to draw. The places come from the one parser of notes, the blocks from
//! the Markdown crate. What a note embeds itself is shown as a link, so notes that embed each other come to an end.

use std::ops::Range;

use handshake_embed_views_model::{Line, Look, Mark};
use handshake_note_parse::{front_len, Derived, Item, Node, I, K};
use handshake_rich_editor_markdown::{parse_markdown, MdBlock, MdSpan};

/// More than this is read in the note itself.
const MOST_LINES: usize = 200;

pub(crate) struct Part {
    pub lines: Vec<Line>,
    pub more: bool,
}

/// The lines of the whole note, of a heading (`Heading`, `Heading#Below it`) or of a block (`^id`). None: not in the note.
pub(crate) fn read(text: &str, part: Option<&str>) -> Option<Part> {
    let parsed = Parsed::new(text);
    let range = match part {
        None => front_len(text)..text.len(),
        Some(part) => match part.strip_prefix('^') {
            Some(id) => parsed.block(id)?,
            None => parsed.section(part)?,
        },
    };
    let mut lines = Vec::new();
    flatten(&parse_markdown(&parsed.plain(range)), 0, 0, &mut lines);
    let more = lines.len() > MOST_LINES;
    lines.truncate(MOST_LINES);
    Some(Part { lines, more })
}

struct Parsed<'a> {
    text: &'a str,
    /// Places in the whole text.
    nodes: Vec<(Range<usize>, Node)>,
    items: Vec<(Range<usize>, Item)>,
}

impl<'a> Parsed<'a> {
    fn new(text: &'a str) -> Self {
        let (mut nodes, mut items, mut from) = (Vec::new(), Vec::new(), 0);
        for seg in &Derived::full(text).segs {
            let place = |start: u32, end: u32| from + start as usize..from + end as usize;
            nodes.extend(seg.nodes.iter().map(|node| (place(node.start, node.end), node.clone())));
            items.extend(seg.items().iter().map(|item| (place(item.start, item.end), item.clone())));
            from += seg.len as usize;
        }
        Self { text, nodes, items }
    }

    fn section(&self, path: &str) -> Option<Range<usize>> {
        let headings: Vec<(usize, u8, String)> = self
            .nodes
            .iter()
            .filter_map(|(place, node)| match node.k {
                K::Heading(level) if node.depth == 0 => Some((place.start, level, words(&self.text[place.clone()]))),
                _ => None,
            })
            .collect();
        let (mut from, mut above) = (0, 0);
        let mut found = None;
        for wanted in path.split('#').map(words).filter(|wanted| !wanted.is_empty()) {
            let inside = headings[from..].iter().take_while(|(_, level, _)| *level > above);
            let at = from + inside.into_iter().position(|(_, _, heading)| *heading == wanted)?;
            (from, above, found) = (at + 1, headings[at].1, Some(at));
        }
        let at = found?;
        let (start, level, _) = headings[at];
        let end = headings[at + 1..].iter().find(|(_, next, _)| *next <= level).map_or(self.text.len(), |next| next.0);
        Some(start..end)
    }

    fn block(&self, id: &str) -> Option<Range<usize>> {
        let (mark, _) = self.items.iter().find(|(_, item)| item.k == I::BlockId && item.a.eq_ignore_ascii_case(id))?;
        let around = |wanted: fn(K) -> bool| {
            let mut found = self.nodes.iter().enumerate().filter(|(_, (place, node))| {
                wanted(node.k) && place.start <= mark.start && mark.end <= place.end
            });
            found.by_ref().last()
        };
        if let Some((_, (place, _))) = around(|kind| kind == K::Item) {
            return Some(place.clone());
        }
        let (at, (place, node)) = around(|kind| matches!(kind, K::Para | K::Heading(_)))?;
        if self.text[place.clone()].trim() != &self.text[mark.clone()] {
            return Some(place.clone());
        }
        // The id stands alone below the block that it names.
        let before = self.nodes[..at].iter().rev().find(|(_, before)| before.depth == node.depth)?;
        Some(before.0.clone())
    }

    /// The Markdown of a part without the signs that only Obsidian knows.
    fn plain(&self, range: Range<usize>) -> String {
        let mut edits: Vec<(Range<usize>, String)> = Vec::new();
        for (place, item) in &self.items {
            if place.start < range.start || place.end > range.end {
                continue;
            }
            let source = &self.text[place.clone()];
            match item.k {
                I::Comment | I::BlockId => edits.push((place.clone(), String::new())),
                I::Wiki | I::Embed => {
                    let shown = if item.b.trim().is_empty() || item.k == I::Embed { item.a.replace('#', " > ") } else { item.b.clone() };
                    edits.push((place.clone(), link(&shown, &item.a)));
                }
                I::MdImage => {
                    let words = source.trim_start_matches("![").split(']').next().unwrap_or_default();
                    let shown = if words.trim().is_empty() { crate::source::file_name(&item.a) } else { words };
                    edits.push((place.clone(), link(shown, &item.a)));
                }
                I::Highlight => {
                    edits.push((place.start..place.start + 2, String::new()));
                    edits.push((place.end - 2..place.end, String::new()));
                }
                I::Task => {
                    if let Some(at) = source.find('[') {
                        let sign = if item.a == " " { "\u{2610}" } else { "\u{2611}" };
                        let start = place.start + at;
                        edits.push((start..start + 2 + item.a.len(), sign.to_owned()));
                    }
                }
                I::Callout => {
                    if let (Some(from), Some(to)) = (source.find("[!"), source.find(']')) {
                        let sign = source[to + 1..].starts_with(['+', '-']) as usize;
                        let title = if item.b.is_empty() { capital(&item.a) } else { String::new() };
                        edits.push((place.start + from..place.start + to + 1 + sign, title));
                    }
                }
                _ => {}
            }
        }
        edits.sort_by_key(|(place, _)| (place.start, std::cmp::Reverse(place.end)));
        let (mut out, mut at) = (String::with_capacity(range.len()), range.start);
        for (place, new) in edits {
            // What lies inside something that is already replaced is gone with it.
            if place.start >= at {
                out.push_str(&self.text[at..place.start]);
                out.push_str(&new);
                at = place.end;
            }
        }
        out.push_str(&self.text[at..range.end]);
        out
    }
}

/// Headings and links to them are compared by their words alone.
fn words(text: &str) -> String {
    let letters = text.chars().map(|c| if c.is_alphanumeric() { c } else { ' ' }).collect::<String>();
    letters.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase()
}

fn capital(text: &str) -> String {
    let mut letters = text.chars();
    letters.next().map(|first| first.to_uppercase().chain(letters).collect()).unwrap_or_default()
}

fn link(shown: &str, target: &str) -> String {
    let mut out = String::from("[");
    for c in shown.chars() {
        if c.is_ascii_punctuation() {
            out.push('\\');
        }
        out.push(c);
    }
    let target: String = target.chars().filter(|c| !matches!(c, '<' | '>' | '\\' | '\n' | '\r')).collect();
    out + "](<" + &target + ">)"
}

fn flatten(blocks: &[MdBlock], depth: u8, quote: u8, out: &mut Vec<Line>) {
    for block in blocks {
        // One more than is shown tells that the note goes on.
        if out.len() > MOST_LINES {
            return;
        }
        let mut line = |look, (text, marks)| out.push(Line { look, depth, quote, sign: None, text, marks });
        match block {
            MdBlock::Heading { level, spans } => line(Look::Heading(*level), joined(spans)),
            MdBlock::Paragraph { spans } => line(Look::Text, joined(spans)),
            MdBlock::CodeBlock { code, .. } => line(Look::Code, (code.trim_end().to_owned(), Vec::new())),
            MdBlock::Rule => line(Look::Rule, Default::default()),
            MdBlock::Table { headers, rows } => {
                for (at, row) in std::iter::once(headers).chain(rows).enumerate() {
                    let (text, mut marks) = cells(row);
                    if at == 0 {
                        marks.insert(0, (0..text.len(), Mark::Bold));
                    }
                    line(Look::Text, (text, marks));
                }
            }
            MdBlock::Quote { children } => flatten(children, depth, quote.saturating_add(1), out),
            MdBlock::BulletList { items } => list(items, |_| "\u{2022}".to_owned(), depth, quote, out),
            MdBlock::OrderedList { start, items } => {
                list(items, |at| format!("{}.", start.saturating_add(at as u64)), depth, quote, out);
            }
        }
    }
}

fn list(items: &[Vec<MdBlock>], sign: impl Fn(usize) -> String, depth: u8, quote: u8, out: &mut Vec<Line>) {
    for (at, item) in items.iter().enumerate() {
        let first = out.len();
        flatten(item, depth.saturating_add(1), quote, out);
        match out.get_mut(first) {
            Some(line) if line.sign.is_none() => line.sign = Some(sign(at)),
            Some(_) => {}
            None => out.push(Line {
                look: Look::Text,
                depth: depth.saturating_add(1),
                quote,
                sign: Some(sign(at)),
                text: String::new(),
                marks: Vec::new(),
            }),
        }
    }
}

fn joined(spans: &[MdSpan]) -> (String, Vec<(Range<usize>, Mark)>) {
    let (mut text, mut marks) = (String::new(), Vec::new());
    for span in spans {
        let place = text.len()..text.len() + span.text.len();
        text.push_str(&span.text);
        let has = [
            (span.bold, Mark::Bold),
            (span.italic, Mark::Italic),
            (span.code, Mark::Code),
            (span.strikethrough, Mark::Strike),
            (span.link.is_some(), Mark::Link),
        ];
        marks.extend(has.into_iter().filter(|(has, _)| *has).map(|(_, mark)| (place.clone(), mark)));
    }
    (text, marks)
}

fn cells(row: &[Vec<MdSpan>]) -> (String, Vec<(Range<usize>, Mark)>) {
    let (mut text, mut marks) = (String::new(), Vec::new());
    for (at, cell) in row.iter().enumerate() {
        if at > 0 {
            text.push_str("  |  ");
        }
        let (words, inside) = joined(cell);
        marks.extend(inside.into_iter().map(|(place, mark)| (place.start + text.len()..place.end + text.len(), mark)));
        text.push_str(&words);
    }
    (text, marks)
}
