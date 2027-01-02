use std::ops::Range;

/// What is being typed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum What {
    /// `[[words`
    Note { words: String },
    /// `[[note#words`; without a name in this note itself.
    Heading { note: String, words: String },
    /// `[[note#^words` or `[[note^words`
    Block { note: String, words: String },
    /// `[[##words`: in all notes.
    AnyHeading { words: String },
    /// `[[^^words`
    AnyBlock { words: String },
    /// `[[address|shown`
    Shown { address: String },
    /// `#words`
    Tag { words: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Wanted {
    pub what: What,
    /// What a choice replaces, in bytes of the line.
    pub range: Range<usize>,
    /// The text that the link shows, when it has one already.
    pub shown: Option<String>,
    /// In a table `|` begins a new cell, so a link writes it as `\|`.
    pub in_table: bool,
}

/// What is typed at the cursor, from the line before and after it. `None`: neither a link nor a tag.
pub fn wanted(before: &str, after: &str) -> Option<Wanted> {
    let in_table = before.trim_start().starts_with('|');
    link(before, after, in_table).or_else(|| tag(before, after, in_table))
}

fn link(before: &str, after: &str, in_table: bool) -> Option<Wanted> {
    let start = before.rfind("[[")?;
    let inner = &before[start + 2..];
    if inner.contains("]]") {
        return None;
    }
    // The cursor can stand in a link that is there already; then the whole link is replaced.
    let close = after.find("]]").filter(|close| !after[..*close].contains("[["));
    let rest = close.map_or("", |close| &after[..close]);
    let range = start..before.len() + close.map_or(0, |close| close + 2);
    let (what, shown) = match inner.split_once('|') {
        Some((address, shown)) => {
            let address = address.trim_end_matches('\\').trim().to_owned();
            (What::Shown { address }, Some(format!("{shown}{rest}")))
        }
        None => (place(inner), rest.split_once('|').map(|(_, shown)| shown.to_owned())),
    };
    Some(Wanted { what, range, shown, in_table })
}

fn place(inner: &str) -> What {
    let words = |text: &str| text.trim().to_owned();
    if let Some(rest) = inner.strip_prefix("##") {
        What::AnyHeading { words: words(rest) }
    } else if let Some(rest) = inner.strip_prefix("^^") {
        What::AnyBlock { words: words(rest) }
    } else if let Some(at) = inner.find(['#', '^']) {
        let (note, rest) = (words(&inner[..at]), &inner[at..]);
        match rest.strip_prefix("#^").or_else(|| rest.strip_prefix('^')) {
            Some(rest) => What::Block { note, words: words(rest) },
            None => What::Heading { note, words: words(rest[1..].rsplit('#').next().unwrap_or_default()) },
        }
    } else {
        What::Note { words: words(inner) }
    }
}

fn tag(before: &str, after: &str, in_table: bool) -> Option<Wanted> {
    let in_tag = |letter: char| letter.is_alphanumeric() || matches!(letter, '_' | '-' | '/');
    let start = before.trim_end_matches(in_tag).strip_suffix('#')?.len();
    if before[..start].chars().next_back().is_some_and(|letter| !letter.is_whitespace() && !"([{,;".contains(letter)) {
        return None;
    }
    let rest = after.len() - after.trim_start_matches(in_tag).len();
    let words = before[start + 1..].to_owned();
    Some(Wanted { what: What::Tag { words }, range: start..before.len() + rest, shown: None, in_table })
}
