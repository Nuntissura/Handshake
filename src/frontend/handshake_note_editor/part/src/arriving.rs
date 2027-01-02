//! Files that were dropped on a note or chosen for it: they are copied into Notes Media, and then the note names them.

use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, TryRecvError};

use handshake_note_interface::NoteId;
use handshake_note_media::Media;
use handshake_note_pane::{embed_loading, Actor};
use handshake_shell_part::PartWaker;

use crate::Links;

enum Step {
    /// A folder is not copied; it is a link to its place.
    Text(String),
    Copy(PathBuf),
    Fault(String),
}

struct Brought {
    text: String,
    faults: Vec<String>,
}

struct Coming<K> {
    note: K,
    /// The text of the note, and the place in it, when this began.
    before: String,
    place: usize,
    by: Actor,
    brought: Receiver<Brought>,
}

/// The files that are on their way into notes. `K` is how the holder knows a note.
pub struct Arriving<K>(Vec<Coming<K>>);

impl<K> Default for Arriving<K> {
    fn default() -> Self {
        Self(Vec::new())
    }
}

/// Files that are there now.
pub struct Arrived<K> {
    pub note: K,
    pub by: Actor,
    /// What names them in the note. Empty when none could be copied.
    pub text: String,
    /// Why others did not come, for the person.
    pub faults: Vec<String>,
    before: String,
    place: usize,
}

impl<K> Arrived<K> {
    /// Where the text goes, in the note as it is now.
    pub fn place(&self, now: &str) -> usize {
        followed(&self.before, now, self.place)
    }
}

/// The place in the text `now` that was at `place` in the text `before`.
fn followed(before: &str, now: &str, place: usize) -> usize {
    let same_front = before.bytes().zip(now.bytes()).take_while(|(one, other)| one == other).count();
    if place <= same_front {
        return place;
    }
    let rest = before.len().min(now.len()) - same_front;
    let same_end = before.bytes().rev().zip(now.bytes().rev()).take(rest).take_while(|(one, other)| one == other).count();
    let to_end = before.len() - place;
    if to_end <= same_end {
        return now.len() - to_end;
    }
    // What stood there was changed.
    (0..=same_front).rev().find(|at| now.is_char_boundary(*at)).unwrap_or(0)
}

/// How a note names a file of Notes Media: shown in the note when it can be, else a link.
fn named(name: &str) -> String {
    let sign = if embed_loading::shows_file(name) { "!" } else { "" };
    format!("{sign}[[{name}]]")
}

impl<K> Arriving<K> {
    /// Begins to copy the files, for this place in the `text` of the note. `id` is the note for its links.
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        &mut self,
        (note, id): (K, &NoteId),
        links: &mut dyn Links,
        text: &str,
        place: usize,
        paths: &[PathBuf],
        by: Actor,
        waker: &PartWaker,
    ) {
        let step = |path: &PathBuf| match path.is_dir() {
            true => links.to_file(id, path).map_or_else(
                || Step::Fault(format!("No link to {} could be made.", path.display())),
                Step::Text,
            ),
            false => Step::Copy(path.clone()),
        };
        let steps: Vec<Step> = paths.iter().map(step).collect();
        let (media, waker) = (links.media(), waker.clone());
        let (send, brought) = mpsc::channel();
        std::thread::spawn(move || {
            // The note may be closed by now.
            if send.send(bring(steps, &media)).is_ok() {
                waker.wake();
            }
        });
        self.0.push(Coming { note, before: text.to_owned(), place, by, brought });
    }

    /// The next files that are there.
    pub fn take(&mut self) -> Option<Arrived<K>> {
        for at in 0..self.0.len() {
            let brought = match self.0[at].brought.try_recv() {
                Ok(brought) => brought,
                Err(TryRecvError::Empty) => continue,
                Err(TryRecvError::Disconnected) => {
                    Brought { text: String::new(), faults: vec!["Copying the files stopped.".to_owned()] }
                }
            };
            let Coming { note, before, place, by, .. } = self.0.remove(at);
            let Brought { text, faults } = brought;
            return Some(Arrived { note, by, text, faults, before, place });
        }
        None
    }
}

fn bring(steps: Vec<Step>, media: &Media) -> Brought {
    let (mut texts, mut faults) = (Vec::new(), Vec::new());
    for step in steps {
        match step {
            Step::Text(text) => texts.push(text),
            Step::Fault(why) => faults.push(why),
            Step::Copy(file) => match media.take_in(&file) {
                Ok(name) => texts.push(named(&name)),
                Err(why) => faults.push(why),
            },
        }
    }
    Brought { text: texts.join("\n"), faults }
}
