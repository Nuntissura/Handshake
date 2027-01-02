use std::ops::Range;

use handshake_note_parse::{Derived, I};
use serde::{Deserialize, Serialize};

use crate::names::Names;
use crate::spots::clean;

/// How a link is written.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Form {
    /// `[[Note]]`
    #[default]
    Wiki,
    /// `[text](Note.md)`
    Markdown,
}

/// How a link names the folder of its note.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Paths {
    /// Only as much of it as is needed.
    #[default]
    Shortest,
    /// From the folder of the note that has the link.
    Relative,
    /// From the top.
    Absolute,
}

/// How new links are written.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Style {
    pub form: Form,
    pub paths: Paths,
}

/// The place in a note that a link means, behind the `#`.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Spot {
    /// A heading; before it those that it stands under, as far as the link names them.
    Heading(Vec<String>),
    /// The name of a block, without the `^`.
    Block(String),
    /// For a file that is no note, such as `page=3`.
    Other(String),
}

impl Spot {
    fn read(text: &str, is_note: bool) -> Option<Self> {
        let text = text.trim();
        if text.is_empty() {
            None
        } else if let Some(name) = text.strip_prefix('^') {
            Some(Self::Block(name.to_owned()))
        } else if !is_note {
            Some(Self::Other(text.to_owned()))
        } else {
            let parts = text.split('#').map(str::trim).filter(|part| !part.is_empty());
            Some(Self::Heading(parts.map(str::to_owned).collect()))
        }
    }

    /// As it stands behind the `#`.
    pub fn text(&self) -> String {
        match self {
            Self::Heading(parts) => parts.iter().map(|part| clean(part)).collect::<Vec<_>>().join("#"),
            Self::Block(name) => format!("^{name}"),
            Self::Other(text) => text.clone(),
        }
    }
}

/// A link to something in the workspace; web addresses are none.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Link {
    pub form: Form,
    /// The note is shown in the place of the link.
    pub embeds: bool,
    /// The whole link in the text.
    pub range: Range<usize>,
    /// As written, decoded, without `.md`. Empty: the note itself.
    pub path: String,
    pub spot: Option<Spot>,
    /// The text that is shown for it, when the link gives one.
    pub shown: Option<String>,
    /// Path and spot in the text. `None`: they stand in a definition elsewhere in the note.
    pub address: Option<Range<usize>>,
    pub(crate) has_ending: bool,
    /// Blanks are written as `%20`.
    pub(crate) is_encoded: bool,
}

impl Link {
    /// The address for another path or spot, written as this link writes it.
    pub(crate) fn address_for(&self, path: &str, spot: Option<&Spot>) -> String {
        let ending = if self.has_ending && !path.is_empty() { ".md" } else { "" };
        let spot = spot.map(|spot| format!("#{}", spot.text())).unwrap_or_default();
        let address = format!("{path}{ending}{spot}");
        if self.is_encoded { encoded(&address) } else { address }
    }
}

/// All links in the text of a note, in order.
pub fn links(text: &str, derived: &Derived) -> Vec<Link> {
    let (mut found, mut start) = (Vec::new(), 0);
    for segment in &derived.segs {
        for item in segment.items() {
            let range = start + item.start as usize..start + item.end as usize;
            let Some(own) = text.get(range.clone()) else { continue };
            let link = match item.k {
                I::Wiki | I::Embed => wiki(own, range, item.k == I::Embed, &item.b),
                I::MdLink | I::MdImage => markdown(own, range, item.k == I::MdImage, &item.a),
                _ => None,
            };
            found.extend(link);
        }
        start += segment.len as usize;
    }
    found.sort_by_key(|link| link.range.start);
    found
}

fn wiki(own: &str, range: Range<usize>, embeds: bool, shown: &str) -> Option<Link> {
    let open = own.find("[[")? + 2;
    let inner = own.get(open..own.rfind("]]")?)?;
    let bar = inner.find('|');
    // In a table the bar has a backslash before it.
    let address = inner[..bar.unwrap_or(inner.len())].trim_end_matches('\\');
    let at = open + address.len() - address.trim_start().len();
    let address = address.trim();
    let (path, has_ending, spot) = read(address);
    Some(Link {
        form: Form::Wiki,
        embeds,
        address: Some(range.start + at..range.start + at + address.len()),
        range,
        path,
        spot,
        shown: bar.map(|_| shown.to_owned()),
        has_ending,
        is_encoded: false,
    })
}

fn markdown(own: &str, range: Range<usize>, embeds: bool, target: &str) -> Option<Link> {
    if has_scheme(target) || target.starts_with("//") || target.is_empty() {
        return None;
    }
    let from = if embeds { 2 } else { 1 };
    let end = text_end(own, from);
    let target = decoded(target);
    let (path, has_ending, spot) = read(&target);
    // One with a backslash in it is left as it is.
    let address = end.and_then(|end| address_in(own, end + 1)).filter(|at| decoded(&own[at.clone()]) == target);
    Some(Link {
        form: Form::Markdown,
        embeds,
        is_encoded: !address.as_ref().is_some_and(|at| own[..at.start].ends_with('<')),
        address: address.map(|at| range.start + at.start..range.start + at.end),
        range,
        path,
        spot,
        shown: end.map(|end| own[from..end].to_owned()),
        has_ending,
    })
}

/// The path without `.md`, whether it had that, and the spot.
fn read(address: &str) -> (String, bool, Option<Spot>) {
    let (path, spot) = address.split_once('#').unwrap_or((address, ""));
    let path = path.trim();
    let cut = path.len().saturating_sub(3);
    let has_ending = path.get(cut..).is_some_and(|end| end.eq_ignore_ascii_case(".md"));
    let path = if has_ending { &path[..cut] } else { path };
    let file = path.rsplit('/').next().unwrap_or(path);
    let is_note = has_ending || !spot.contains('=') || !file.contains('.');
    (path.to_owned(), has_ending, Spot::read(spot, is_note))
}

/// Whether it begins with something like `https:`.
fn has_scheme(target: &str) -> bool {
    let Some((scheme, _)) = target.split_once(':') else { return false };
    scheme.starts_with(|first: char| first.is_ascii_alphabetic())
        && scheme.chars().all(|one| one.is_ascii_alphanumeric() || "+.-".contains(one))
}

/// Where the `]` is that closes the text that begins at `from`.
pub(crate) fn text_end(own: &str, from: usize) -> Option<usize> {
    let (mut depth, mut escaped) = (0, false);
    for (at, character) in own.char_indices().skip_while(|(at, _)| *at < from) {
        match character {
            _ if escaped => escaped = false,
            '\\' => escaped = true,
            '[' => depth += 1,
            ']' if depth == 0 => return Some(at),
            ']' => depth -= 1,
            _ => {}
        }
    }
    None
}

/// The address in the round brackets that begin at `open`, without `<` and `>`.
pub(crate) fn address_in(own: &str, open: usize) -> Option<Range<usize>> {
    let inside = own.get(open..)?.strip_prefix('(')?;
    let start = own.len() - inside.trim_start().len();
    if own[start..].starts_with('<') {
        return Some(start + 1..start + own[start..].find('>')?);
    }
    let mut depth = 0;
    for (at, character) in own[start..].char_indices() {
        match character {
            '(' => depth += 1,
            ')' if depth > 0 => depth -= 1,
            ')' => return Some(start..start + at),
            _ if character.is_whitespace() => return Some(start..start + at),
            _ => {}
        }
    }
    None
}

pub(crate) fn decoded(target: &str) -> String {
    let bytes = target.as_bytes();
    let (mut out, mut at) = (Vec::with_capacity(bytes.len()), 0);
    while at < bytes.len() {
        let code = target.get(at + 1..at + 3).filter(|code| code.bytes().all(|one| one.is_ascii_hexdigit()));
        match code.and_then(|code| u8::from_str_radix(code, 16).ok()) {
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

pub(crate) fn encoded(address: &str) -> String {
    let mut out = String::with_capacity(address.len());
    for letter in address.chars() {
        if letter.is_ascii_control() || " ()<>%\"\\".contains(letter) {
            out.push_str(&format!("%{:02X}", letter as u32));
        } else {
            out.push(letter);
        }
    }
    out
}

/// A new link in the note `from` to the note `to`, both by their id. `shown` is the text to show; without it, or when it
/// is what the link shows by itself, a wiki link has none. `None`: there is no such note.
pub fn write(names: &Names, from: &str, to: &str, spot: Option<&Spot>, shown: Option<&str>, style: Style) -> Option<String> {
    let title = &names.get(to)?.title;
    let path = match style.paths {
        _ if from == to && spot.is_some() => String::new(),
        Paths::Shortest => names.shortest(to, from)?,
        Paths::Relative => names.relative(to, from)?,
        Paths::Absolute => names.get(to)?.path(),
    };
    let behind = spot.map(|spot| format!("#{}", spot.text())).unwrap_or_default();
    let shown = shown.map(|shown| shown.trim().replace(['\n', '\r'], " ")).filter(|shown| !shown.is_empty());
    Some(match style.form {
        Form::Wiki => {
            let shown = shown.filter(|shown| *shown != format!("{path}{behind}"));
            // Two brackets would end the link.
            let shown = shown.map(|shown| format!("|{}", shown.replace("]]", "] ]"))).unwrap_or_default();
            format!("[[{path}{behind}{shown}]]")
        }
        Form::Markdown => {
            let ending = if path.is_empty() { "" } else { ".md" };
            let shown = shown.unwrap_or_else(|| match spot {
                Some(Spot::Heading(parts)) => parts.last().unwrap_or(title).clone(),
                _ => title.clone(),
            });
            let shown = shown.replace('\\', "\\\\").replace('[', "\\[").replace(']', "\\]");
            format!("[{shown}]({})", encoded(&format!("{path}{ending}{behind}")))
        }
    })
}
