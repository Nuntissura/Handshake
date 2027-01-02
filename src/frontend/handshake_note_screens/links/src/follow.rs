//! Where a link leads: a note, a place in it, a file or a web address.

use std::path::Path;
use std::rc::Rc;
use std::sync::mpsc;

use handshake_note_interface::{AllNotes, Arrange, NoteId};
use handshake_note_link_typing::LinkTyping;
use handshake_note_links::{find_heading, write, links, Heading, Link, LinkedNotes, Spot, SpotKind, Spots};
use handshake_note_parse::Derived;
use handshake_note_part::{naming, Followed, LinkKind, Links, Media};
use handshake_note_place::{read_target, target};
use handshake_shell_part::OpenTarget;
use handshake_text_view_session::Assist;
use url::Url;

use crate::desk::{why, Desk, Led, Notes};

/// More than a note has.
const ALL: usize = 1 << 30;

pub(crate) struct Following {
    desk: Desk,
    /// Until the names of the notes are read.
    reads: Option<mpsc::Receiver<()>>,
}

impl Following {
    pub fn new(desk: Desk) -> Self {
        Self { desk, reads: None }
    }

    /// Reads the names of the notes for the next time. It happens on another thread.
    fn read_names(&mut self, notes: Notes) {
        if self.reads.as_ref().is_some_and(|reads| matches!(reads.try_recv(), Err(mpsc::TryRecvError::Empty))) {
            return;
        }
        let (done, reads) = mpsc::channel();
        let read = move || {
            // What goes wrong is said where the names are needed.
            let _ = notes.finder.names();
        };
        if self.desk.work(&done, read).is_ok() {
            self.reads = Some(reads);
        }
    }
}

impl Links for Following {
    fn assist(&self, note: &NoteId) -> Box<dyn Assist> {
        let note = note.clone();
        Box::new(LinkTyping::new(Rc::new(move || Some(note.clone())), self.desk.source()))
    }

    fn follow(&mut self, note: &NoteId, link: Followed) -> Option<OpenTarget> {
        let address = link.target.trim();
        let address = if address.starts_with("www.") { format!("https://{address}") } else { address.to_owned() };
        if let Some(url) = Url::parse(&address).ok().filter(|_| link.kind != LinkKind::Wiki) {
            match url.scheme() {
                "http" | "https" | "mailto" => {
                    if let Err(why) = open_outside(&url) {
                        (self.desk.given().say)(why);
                    }
                    return None;
                }
                "file" => match url.to_file_path() {
                    Ok(path) => return Some(OpenTarget::File { path, line: None, column: None }),
                    Err(()) => {
                        (self.desk.given().say)(format!("{address} is no file on this computer."));
                        return None;
                    }
                },
                _ => {}
            }
        }
        match self.desk.notes() {
            Some(notes) => {
                let (note, media) = (note.clone(), self.desk.media());
                self.desk.lead(move || lead(&notes, &media, &note, &address, link.kind));
            }
            None => (self.desk.given().say)("Sign in and open a workspace to follow this link.".to_owned()),
        }
        None
    }

    fn to_file(&mut self, _note: &NoteId, path: &Path) -> Option<String> {
        if let Some(name) = self.desk.media().name_of(path) {
            return Some(naming(&name));
        }
        let name = path.file_name()?.to_string_lossy().replace('\\', "\\\\").replace('[', "\\[").replace(']', "\\]");
        let address = Url::from_file_path(path).ok()?.to_string().replace('(', "%28").replace(')', "%29");
        Some(format!("[{name}]({address})"))
    }

    fn to_target(&mut self, note: &NoteId, target: &OpenTarget) -> Option<String> {
        if let OpenTarget::File { path, .. } = target {
            return self.to_file(note, path);
        }
        let (to, place) = read_target(target)?;
        let spot = place.and_then(|place| self.desk.heading_at(to, &place));
        let notes = self.desk.notes()?;
        let style = (self.desk.given().choices)().style;
        let text = notes.finder.known_names().and_then(|names| write(&names, &note.0, to, spot.as_ref(), None, style));
        if text.is_none() {
            self.read_names(notes);
        }
        text
    }

    fn media(&self) -> Media {
        self.desk.media()
    }
}

/// With the program that the person chose in Windows. Not through a shell, so nothing in the address is run.
fn open_outside(url: &Url) -> Result<(), String> {
    let started = std::process::Command::new("rundll32.exe").args(["url.dll,FileProtocolHandler", url.as_str()]).spawn();
    started.map(drop).map_err(|problem| format!("The browser did not open: {problem}"))
}

/// The address read by the same rules as in the text of a note.
fn read(address: &str, kind: LinkKind) -> Option<Link> {
    let text = match kind {
        LinkKind::Markdown => format!("[x](<{}>)", address.trim_start_matches('<').trim_end_matches('>')),
        LinkKind::Wiki | LinkKind::Embed => format!("[[{address}]]"),
    };
    links(&text, &Derived::full(&text)).pop()
}

/// A note cannot be meant by such a name, but a picture or another file.
fn is_file_name(name: &str) -> bool {
    let ending = name.rsplit_once('.').map(|(_, ending)| ending).unwrap_or_default();
    (2..=5).contains(&ending.len()) && ending.starts_with(|one: char| one.is_ascii_alphabetic())
        && ending.chars().all(|one| one.is_ascii_alphanumeric())
}

fn lead(notes: &Notes, media: &Media, from: &NoteId, address: &str, kind: LinkKind) -> Led {
    let link = read(address, kind).ok_or_else(|| format!("{address} is no link to a note."))?;
    let names = notes.finder.names()?;
    let Some((found, _)) = names.find(&link.path, &from.0) else {
        // The path of a link has no `.md`.
        let file = media.find(&link.path).or_else(|| media.find(&format!("{}.md", link.path)));
        return match file {
            Some(path) => Ok(OpenTarget::File { path, line: None, column: None }),
            None => make(notes, &link.path),
        };
    };
    let id = NoteId(found.id.clone());
    let Some(spot) = link.spot else { return Ok(target(&id.0, None)) };
    let ask = |kind| {
        let wanted = Spots { kind, note: Some(id.clone()), words: String::new(), limit: ALL };
        notes.client.spots(&wanted).map_err(why)
    };
    let place = match &spot {
        Spot::Heading(parts) => {
            let as_heading = |spot: handshake_note_links::SpotFound| Heading {
                level: spot.level,
                text: spot.text,
                text_at: spot.range.clone(),
                range: spot.range,
            };
            let headings: Vec<Heading> = ask(SpotKind::Heading)?.into_iter().map(as_heading).collect();
            find_heading(&headings, parts).and_then(|found| Some(headings[*found.last()?].range.start))
        }
        Spot::Block(name) => {
            let has_it = |own: &Option<String>| own.as_ref().is_some_and(|own| own.eq_ignore_ascii_case(name));
            ask(SpotKind::Block)?.into_iter().find(|block| has_it(&block.name)).map(|block| block.range.start)
        }
        Spot::Other(_) => None,
    };
    // Without the place the note still opens.
    Ok(target(&id.0, place.map(|at| at..at).as_ref()))
}

/// A link to a note that is not there yet makes it, as in Obsidian.
fn make(notes: &Notes, path: &str) -> Led {
    let path = path.trim_start_matches('/');
    let (folder, title) = path.rsplit_once('/').unwrap_or(("", path));
    if title.is_empty() || is_file_name(title) || folder.split('/').any(|part| matches!(part, "." | "..")) {
        return Err(format!("There is no note {path} in this workspace."));
    }
    let new = Arrange::New { folder: folder.to_owned(), title: title.to_owned(), text: String::new() };
    let made = notes.client.arrange(&new).map_err(why)?.made;
    made.first().map(|note| target(&note.0, None)).ok_or_else(|| format!("The note {path} was not made."))
}
