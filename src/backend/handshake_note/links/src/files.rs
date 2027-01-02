use handshake_note_parse::{Derived, I};

use crate::link::{address_in, decoded, encoded, links, text_end, Form, Link};
use crate::names::Names;
use crate::relink::{Edit, Relink};

/// Files that have another name or place now. Each side of a pair is the name of a file in the media folder of the
/// notes, or a `file:///` address as it stands in a link; such an address can also be that of a folder.
#[derive(Clone, Debug)]
pub struct FilesMoved {
    pub names: Names,
    pub moved: Vec<(String, String)>,
}

/// Whether it is the address of a file on the disk.
pub fn is_address(target: &str) -> bool {
    target.get(..8).is_some_and(|start| start.eq_ignore_ascii_case("file:///"))
}

impl FilesMoved {
    /// What the note `id` needs so that its links mean the same files as before.
    pub fn relink(&self, id: &str, text: &str, derived: &Derived) -> Relink {
        let (mut edits, mut left): (Vec<Edit>, usize) = (Vec::new(), 0);
        let named = links(text, derived).into_iter().filter_map(|link| self.named(id, text, &link));
        for new in named.chain(self.addressed(text, derived)) {
            match new {
                Some(edit) => edits.push(edit),
                None => left += 1,
            }
        }
        edits.sort_by_key(|(range, _)| range.start);
        // A picture can stand in the text of a link. The outer one waits when both would change.
        let mut end = 0;
        edits.retain(|(range, _)| {
            let is_free = range.start >= end;
            if is_free {
                end = range.end;
            } else {
                left += 1;
            }
            is_free
        });
        Relink { edits, left }
    }

    /// A link by the name of a file. Of a path only the last part counts. `Some(None)`: it cannot be changed.
    fn named(&self, id: &str, text: &str, link: &Link) -> Option<Option<Edit>> {
        let name = last(&link.path);
        let whole = if link.has_ending { format!("{name}.md") } else { name.to_owned() };
        let is_it = |from: &str| same(from, &whole) || same(from, &format!("{name}.md"));
        let (_, to) = self.moved.iter().find(|(from, _)| !is_address(from) && is_it(from))?;
        // A note with this name is what the link means.
        if name.is_empty() || self.names.find(&link.path, id).is_some() {
            return None;
        }
        if is_address(to) {
            let shown = link.shown.as_deref().unwrap_or(name).replace('\\', "");
            let shown = shown.replace('[', "\\[").replace(']', "\\]");
            return Some(match (link.form, link.address.clone()) {
                (Form::Markdown, at) => at.map(|at| (at, safe(to))),
                (Form::Wiki, _) => {
                    let embeds = if link.embeds { "!" } else { "" };
                    Some((link.range.clone(), format!("{embeds}[{shown}]({})", safe(to))))
                }
            });
        }
        // No link can name a file with one of these.
        if to.contains(['#', '|', '[', ']']) {
            return Some(None);
        }
        let Some(at) = link.address.clone() else { return Some(None) };
        let written = &text[at.clone()];
        let path = written.find('#').map_or(written, |spot| &written[..spot]).trim_end();
        let folder = path.rfind(['/', '\\']).map_or(0, |bar| bar + 1);
        // Who left `.md` out does so again.
        let new = if link.has_ending { to.as_str() } else { to.strip_suffix(".md").unwrap_or(to) };
        let new = if link.is_encoded { encoded(new) } else { new.to_owned() };
        Some(Some((at.start + folder..at.start + path.len(), new)))
    }

    /// The links to addresses on the disk.
    fn addressed(&self, text: &str, derived: &Derived) -> Vec<Option<Edit>> {
        let (mut found, mut start) = (Vec::new(), 0);
        for segment in &derived.segs {
            for item in segment.items() {
                if !matches!(item.k, I::MdLink | I::MdImage) || !is_address(&item.a) {
                    continue;
                }
                let Some((_, to)) = self.place(&item.a) else { continue };
                let range = start + item.start as usize..start + item.end as usize;
                let address = text.get(range.clone()).and_then(|own| {
                    let end = text_end(own, if item.k == I::MdImage { 2 } else { 1 })?;
                    Some((address_in(own, end + 1)?, own))
                });
                // Otherwise the address is in a definition, or has backslashes in it.
                let edit = address.and_then(|(at, own)| {
                    let (length, _) = self.place(&own[at.clone()])?;
                    let begin = range.start + at.start;
                    let new = if is_address(to) { safe(to) } else { encoded(to) };
                    Some((begin..begin + length, new))
                });
                found.push(edit);
            }
            start += segment.len as usize;
        }
        found
    }

    /// How much of this address is one that moved, and where that is now. The longest one counts.
    fn place(&self, address: &str) -> Option<(usize, &str)> {
        let path = address.find('#').unwrap_or(address.len());
        let ends = address[..path].match_indices('/').map(|(at, _)| at).chain([path]);
        let fits = ends.collect::<Vec<_>>().into_iter().rev().find_map(|end| {
            let start = decoded(&address[..end]);
            let (_, to) = self.moved.iter().find(|(from, to)| {
                // What is in a folder cannot get the name of a single file.
                is_address(from) && (end == path || is_address(to)) && same(decoded(from).trim_end_matches('/'), &start)
            })?;
            Some((end, to.trim_end_matches('/')))
        });
        fits
    }
}

fn same(one: &str, other: &str) -> bool {
    one.to_lowercase() == other.to_lowercase()
}

fn last(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path).trim()
}

/// An address that is written already, without what would end a link.
fn safe(address: &str) -> String {
    let mut out = String::with_capacity(address.len());
    for letter in address.chars() {
        match letter {
            '%' => out.push('%'),
            _ => out.push_str(&encoded(letter.encode_utf8(&mut [0; 4]))),
        }
    }
    out
}
