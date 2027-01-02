//! The tags of a text: their pairs, growing and shrinking a selection, and changing them.

use std::ops::Range;

/// Elements that have no end.
const VOID: &[&str] = &[
    "area", "base", "br", "col", "embed", "hr", "img", "input", "keygen", "link", "meta", "param", "source", "track",
    "wbr",
];

/// An element in a text. All ranges are bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tag {
    /// The name in the first tag. Empty in `<>` of JSX.
    pub name: Range<usize>,
    /// The whole first tag.
    pub open: Range<usize>,
    /// The whole last tag and the name in it. `None` for an element without an end.
    pub close: Option<(Range<usize>, Range<usize>)>,
    parent: Option<usize>,
}

impl Tag {
    pub fn outer(&self) -> Range<usize> {
        self.open.start..self.close.as_ref().map_or(self.open.end, |(close, _)| close.end)
    }

    /// What is between the two tags.
    pub fn inner(&self) -> Option<Range<usize>> {
        self.close.as_ref().map(|(close, _)| self.open.end..close.start)
    }
}

/// A change of a text: these bytes become this.
pub type Edit = (Range<usize>, String);

/// The elements of a text, in the order of their starts.
#[derive(Debug, Clone, Default)]
pub struct Tags(Vec<Tag>);

fn find(text: &str, from: usize, end: &str) -> usize {
    text[from..].find(end).map_or(text.len(), |at| from + at + end.len())
}

/// The end of a tag that starts before `at`: after its `>`. Quotes and the `{}` of JSX are passed over. `None` when
/// it does not end.
fn tag_end(text: &str, mut at: usize, jsx: bool) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut depth = 0_usize;
    while let Some(byte) = bytes.get(at) {
        match byte {
            b'"' | b'\'' | b'`' if *byte != b'`' || depth > 0 => {
                at += 1 + text[at + 1..].find(*byte as char)?;
            }
            b'{' if jsx => depth += 1,
            b'}' if jsx => depth = depth.saturating_sub(1),
            b'>' if depth == 0 => return Some(at + 1),
            b'<' if depth == 0 => return None,
            _ => {}
        }
        at += 1;
    }
    None
}

impl Tags {
    /// Reads the elements. `jsx` is for code with tags in it: names count with their capitals and every element ends.
    pub fn of(text: &str, jsx: bool) -> Self {
        let mut tags: Vec<Tag> = Vec::new();
        let mut open: Vec<usize> = Vec::new();
        let same = |a: &str, b: &str| if jsx { a == b } else { a.eq_ignore_ascii_case(b) };
        let mut at = 0;
        while let Some(start) = text[at..].find('<').map(|found| at + found) {
            let rest = &text[start + 1..];
            if rest.starts_with("!--") {
                at = find(text, start, "-->");
                continue;
            }
            if rest.starts_with("![CDATA[") {
                at = find(text, start, "]]>");
                continue;
            }
            if rest.starts_with(['!', '?']) {
                at = find(text, start, ">");
                continue;
            }
            let is_end = rest.starts_with('/');
            let from = start + 1 + usize::from(is_end);
            let letter = |ch: char| ch.is_alphanumeric() || matches!(ch, '-' | '_' | ':' | '.');
            let length = text[from..].find(|ch| !letter(ch)).unwrap_or(text.len() - from);
            let name = from..from + length;
            // In code `a < b` and `Vec<T>` are no tags, and `<>` is one.
            let before = text[..start].chars().next_back();
            let is_name = text[name.clone()].starts_with(char::is_alphabetic) || (jsx && text[name.end..].starts_with('>'));
            let is_code = jsx && !is_end && before.is_some_and(|ch| ch.is_alphanumeric() || ch == '_');
            let end = if is_name && !is_code { tag_end(text, name.end, jsx) } else { None };
            let Some(end) = end else {
                at = start + 1;
                continue;
            };
            at = end;
            let whole = start..end;
            if is_end {
                let pair = open.iter().rposition(|index| same(&text[tags[*index].name.clone()], &text[name.clone()]));
                if let Some(pair) = pair {
                    tags[open[pair]].close = Some((whole, name));
                    open.truncate(pair);
                }
                continue;
            }
            let word = text[name.clone()].to_ascii_lowercase();
            let is_whole = text[..end - 1].ends_with('/') || (!jsx && VOID.contains(&word.as_str()));
            tags.push(Tag { name, open: whole, close: None, parent: open.last().copied() });
            if is_whole {
                continue;
            }
            open.push(tags.len() - 1);
            if !jsx && matches!(word.as_str(), "script" | "style" | "textarea" | "title") {
                // What is in these is text up to their own end.
                let close = format!("</{word}");
                let end = text.as_bytes()[end..].windows(close.len());
                let found = end.clone().position(|part| part.eq_ignore_ascii_case(close.as_bytes()));
                at = found.map_or(text.len(), |found| at + found);
            }
        }
        // The elements after one that never ends do not stand in it.
        for index in 0..tags.len() {
            let mut parent = tags[index].parent;
            while let Some(above) = parent.filter(|above| tags[*above].close.is_none()) {
                parent = tags[above].parent;
            }
            tags[index].parent = parent;
        }
        Self(tags)
    }

    pub fn all(&self) -> &[Tag] {
        &self.0
    }

    fn index_around(&self, range: &Range<usize>) -> Option<usize> {
        let holds = |tag: &Tag| {
            let outer = tag.outer();
            outer.start <= range.start && range.end <= outer.end
        };
        // The last one that starts before it is the innermost.
        self.0.iter().rposition(holds)
    }

    /// The innermost element around a range.
    pub fn around(&self, range: &Range<usize>) -> Option<&Tag> {
        self.index_around(range).map(|index| &self.0[index])
    }

    /// From a place in one tag to the other tag of the pair, and from a place in an element to its first tag.
    pub fn matching(&self, at: usize) -> Option<usize> {
        let tag = self.around(&(at..at))?;
        let (close, close_name) = tag.close.as_ref()?;
        let in_open = tag.open.start <= at && at < tag.open.end;
        Some(if in_open { close_name.start } else if at < close.start { tag.open.start } else { tag.name.start })
    }

    /// The next larger selection: what is in the element around it, then the element itself.
    pub fn grow(&self, selection: &Range<usize>) -> Option<Range<usize>> {
        let larger = |range: &Range<usize>| {
            range.start <= selection.start && selection.end <= range.end && range.len() > selection.len()
        };
        let mut index = self.index_around(selection);
        while let Some(at) = index {
            let tag = &self.0[at];
            if let Some(range) = tag.inner().into_iter().chain([tag.outer()]).find(larger) {
                return Some(range);
            }
            index = tag.parent;
        }
        None
    }

    /// The next smaller selection: what is in the element, then the first element in that.
    pub fn shrink(&self, selection: &Range<usize>) -> Option<Range<usize>> {
        let index = self.index_around(selection)?;
        let tag = &self.0[index];
        let inner = tag.inner().filter(|inner| !inner.is_empty());
        if inner.as_ref() == Some(selection) {
            let child = self.0.iter().find(|child| child.parent == Some(index))?;
            return Some(child.outer());
        }
        if *selection == tag.outer() { inner } else { inner.or_else(|| Some(tag.outer())) }
    }

    /// Gives the element around a place another name.
    pub fn rename(&self, at: usize, name: &str) -> Vec<Edit> {
        let Some(tag) = self.around(&(at..at)) else { return Vec::new() };
        let places = [Some(&tag.name), tag.close.as_ref().map(|(_, name)| name)];
        places.into_iter().flatten().map(|range| (range.clone(), name.to_owned())).collect()
    }

    /// Takes the tags of the element around a place away and leaves what is in it. Lines that only had a tag go, and
    /// the content moves to the left.
    pub fn remove(&self, text: &str, at: usize) -> Vec<Edit> {
        let Some(tag) = self.around(&(at..at)) else { return Vec::new() };
        let Some((close, _)) = &tag.close else { return vec![(tag.open.clone(), String::new())] };
        let line_start = |at: usize| text[..at].rfind('\n').map_or(0, |at| at + 1);
        let line_end = |at: usize| text[at..].find('\n').map_or(text.len(), |end| at + end + 1);
        let alone = |range: &Range<usize>| {
            let (start, end) = (line_start(range.start), line_end(range.end));
            let is_alone = text[start..range.start].trim().is_empty() && text[range.end..end].trim().is_empty();
            is_alone.then_some(start..end)
        };
        let (Some(open), Some(last)) = (alone(&tag.open), alone(close)) else {
            return vec![(tag.open.clone(), String::new()), (close.clone(), String::new())];
        };
        if last.start < open.end {
            return vec![(tag.open.clone(), String::new()), (close.clone(), String::new())];
        }
        let space = |line: &str| line.len() - line.trim_start_matches([' ', '\t']).len();
        let outer = space(&text[open.clone()]);
        let lines = || text[open.end..last.start].split_inclusive('\n');
        let least = lines().filter(|line| !line.trim().is_empty()).map(space).min().unwrap_or(outer);
        let mut edits = vec![(open.clone(), String::new())];
        let mut at = open.end;
        for line in lines() {
            let extra = least.saturating_sub(outer).min(space(line));
            if extra > 0 {
                edits.push((at..at + extra, String::new()));
            }
            at += line.len();
        }
        edits.push((last, String::new()));
        edits
    }

    /// `<a></a>` and `<a/>` become each other. What is in the element goes.
    pub fn split_or_join(&self, text: &str, at: usize) -> Option<Edit> {
        let tag = self.around(&(at..at))?;
        let open = &text[tag.open.clone()];
        if tag.close.is_some() {
            return Some((tag.open.end - 1..tag.outer().end, "/>".to_owned()));
        }
        let start = open.strip_suffix("/>")?.trim_end().len();
        let name = &text[tag.name.clone()];
        Some((tag.open.start + start..tag.open.end, format!("></{name}>")))
    }
}
