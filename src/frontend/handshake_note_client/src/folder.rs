//! A folder of notes on disk, in and out, byte for byte. What cannot become a note is named and never changed.

use std::path::{Path, PathBuf};

use handshake_note_interface::{Acted, AllNotes, Left, NoteError, NoteInfo};
use handshake_note_sync::wire::NewNote;

use crate::NoteClient;

/// Text in one message to the backend.
const AT_ONCE: usize = 8 << 20;
/// A note of this size does not fit in one message.
const LARGEST: u64 = 32 << 20;

/// The place of a folder of notes on disk, when its name can be one there.
fn on_disk(to: &Path, folder: &str) -> Option<PathBuf> {
    let parts = folder.split('/').filter(|part| !part.is_empty());
    parts.into_iter().try_fold(to.to_owned(), |at, part| {
        (part != ".." && !part.contains(['\\', ':'])).then(|| at.join(part))
    })
}

fn failed(path: &Path, error: std::io::Error) -> NoteError {
    NoteError::Unavailable(format!("{}: {error}", path.display()))
}

pub(crate) fn take_in(client: &NoteClient, from: &Path) -> Result<Acted, NoteError> {
    let mut acted = Acted { action: String::new(), notes: 0, places: 0, left: Vec::new(), made: Vec::new() };
    let mut files = Vec::new();
    find(from, "", &mut files, &mut acted.left).map_err(|error| failed(from, error))?;
    let (mut group, mut size) = (Vec::new(), 0);
    for (path, folder, title) in files {
        let name = if folder.is_empty() { format!("{title}.md") } else { format!("{folder}/{title}.md") };
        let large = std::fs::metadata(&path).is_ok_and(|file| file.len() > LARGEST);
        let text = match if large { Err("The file is too large for a note.".to_owned()) } else { read(&path) } {
            Ok(text) => text,
            Err(reason) => {
                acted.left.push(Left { name, reason });
                continue;
            }
        };
        size += text.len();
        group.push(NewNote { folder, title, text });
        if size > AT_ONCE || group.len() >= 500 {
            send(client, std::mem::take(&mut group), &mut acted)?;
            size = 0;
        }
    }
    if !group.is_empty() {
        send(client, group, &mut acted)?;
    }
    Ok(acted)
}

fn read(path: &Path) -> Result<String, String> {
    let bytes = std::fs::read(path).map_err(|error| error.to_string())?;
    String::from_utf8(bytes).map_err(|_| "The file is not UTF-8 text.".to_owned())
}

fn send(client: &NoteClient, notes: Vec<NewNote>, acted: &mut Acted) -> Result<(), NoteError> {
    let made = client.make(notes, &client.me(), "Taken in from a folder")?;
    acted.notes += made.notes.len();
    acted.made.extend(made.notes);
    acted.left.extend(made.left);
    Ok(())
}

/// All `.md` files, with their folder and title. Hidden folders hold the settings of other programs.
fn find(
    at: &Path,
    folder: &str,
    files: &mut Vec<(PathBuf, String, String)>,
    left: &mut Vec<Left>,
) -> std::io::Result<()> {
    let mut entries = std::fs::read_dir(at)?.collect::<Result<Vec<_>, _>>()?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let Ok(name) = entry.file_name().into_string() else {
            let name = entry.path().display().to_string();
            left.push(Left { name, reason: "The name is not Unicode.".to_owned() });
            continue;
        };
        let inside = if folder.is_empty() { name.clone() } else { format!("{folder}/{name}") };
        let kind = entry.file_type()?;
        if name.starts_with('.') {
            left.push(Left { name: inside, reason: "It is hidden.".to_owned() });
        } else if kind.is_dir() {
            find(&entry.path(), &inside, files, left)?;
        } else if let Some(title) = name.strip_suffix(".md").filter(|_| kind.is_file()) {
            files.push((entry.path(), folder.to_owned(), title.to_owned()));
        } else {
            left.push(Left { name: inside, reason: "It is not a note.".to_owned() });
        }
    }
    Ok(())
}

pub(crate) fn give_out(client: &NoteClient, to: &Path) -> Result<Acted, NoteError> {
    std::fs::create_dir_all(to).map_err(|error| failed(to, error))?;
    if std::fs::read_dir(to).map_err(|error| failed(to, error))?.next().is_some() {
        return Err(NoteError::Unavailable("The folder is not empty.".to_owned()));
    }
    let mut acted = Acted { action: String::new(), notes: 0, places: 0, left: Vec::new(), made: Vec::new() };
    for NoteInfo { id, title, folder, .. } in client.list()? {
        let name = format!("{title}.md");
        // Nothing may be written outside the folder that the person chose.
        let Some(at) = on_disk(to, &folder).filter(|_| !name.contains(['\\', '/', ':'])) else {
            acted.left.push(Left { name: title, reason: "The name cannot be that of a file.".to_owned() });
            continue;
        };
        let text: String = client.get(&format!("/{}/text", id.0))?;
        std::fs::create_dir_all(&at).map_err(|error| failed(&at, error))?;
        let path = at.join(name);
        let file = std::fs::OpenOptions::new().write(true).create_new(true).open(&path);
        let written = file.and_then(|mut file| std::io::Write::write_all(&mut file, text.as_bytes()));
        written.map_err(|error| failed(&path, error))?;
        acted.notes += 1;
    }
    // Also the folders without a note.
    for at in client.folders()?.iter().filter_map(|folder| on_disk(to, folder)) {
        std::fs::create_dir_all(&at).map_err(|error| failed(&at, error))?;
    }
    Ok(acted)
}
