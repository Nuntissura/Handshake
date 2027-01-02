//! The newest hash of every note, kept in a file outside the database. A log that was cut off at its end has a whole
//! chain of hashes; only this file shows that there was more. Someone who rewrites both is not noticed.

use std::collections::HashMap;
use std::io::{self, Write};
use std::path::Path;
use std::sync::{mpsc, Mutex, PoisonError};

use crate::log::Record;

pub(crate) struct Anchors {
    /// As the file was at the start, and everything since.
    known: Mutex<HashMap<String, (i64, String)>>,
    sender: mpsc::Sender<Vec<(String, i64, String)>>,
}

impl Anchors {
    pub fn open(path: &Path) -> io::Result<Self> {
        use std::os::windows::fs::OpenOptionsExt;
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
            Err(error) => return Err(error),
        };
        let mut known = HashMap::new();
        // The end of the program may have cut the last line.
        for line in text.split_inclusive('\n').filter(|line| line.ends_with('\n')) {
            if let [note, number, hash] = line.trim_end().split(' ').collect::<Vec<_>>()[..] {
                if let Ok(number) = number.parse::<i64>() {
                    known.insert(note.to_owned(), (number, hash.to_owned()));
                }
            }
        }
        if text.lines().count() > 4 * known.len() + 1000 || !(text.is_empty() || text.ends_with('\n')) {
            let fresh = path.with_extension("new");
            let mut file = std::fs::File::create(&fresh)?;
            file.write_all(lines(known.iter().map(|(note, (number, hash))| (note, *number, hash))).as_bytes())?;
            file.sync_all()?;
            std::fs::rename(&fresh, path)?;
        }
        let mut file = std::fs::OpenOptions::new().create(true).append(true).custom_flags(0x8000_0000).open(path)?;
        let (sender, receiver) = mpsc::channel::<Vec<(String, i64, String)>>();
        std::thread::Builder::new().name("note-anchors".to_owned()).spawn(move || {
            while let Ok(first) = receiver.recv() {
                let mut newest = HashMap::new();
                for (note, number, hash) in std::iter::once(first).chain(receiver.try_iter()).flatten() {
                    newest.insert(note, (number, hash));
                }
                let lines = lines(newest.iter().map(|(note, (number, hash))| (note, *number, hash)));
                if let Err(error) = file.write_all(lines.as_bytes()) {
                    tracing::error!(target: "handshake_note", %error, "the hashes outside the database cannot be kept");
                }
            }
        })?;
        Ok(Anchors { known: Mutex::new(known), sender })
    }

    pub fn put(&self, newest: Vec<(String, i64, String)>) {
        let mut known = self.known.lock().unwrap_or_else(PoisonError::into_inner);
        for (note, number, hash) in &newest {
            known.insert(note.clone(), (*number, hash.clone()));
        }
        let _ = self.sender.send(newest);
    }

    pub fn of(&self, note: &str) -> Option<(i64, String)> {
        self.known.lock().unwrap_or_else(PoisonError::into_inner).get(note).cloned()
    }
}

fn lines<'a>(newest: impl Iterator<Item = (&'a String, i64, &'a String)>) -> String {
    newest.map(|(note, number, hash)| format!("{note} {number} {hash}\n")).collect()
}

/// The first entry of a whole log that is not as it was written, and why. The anchor and `head` were read before the
/// log and `later`, the number of the last entry, after it, because the note may be written at the same time.
pub(crate) fn first_wrong(
    log: &[Record],
    anchor: Option<(i64, String)>,
    head: (i64, &str),
    later: i64,
) -> Option<(u64, String)> {
    let mut previous = "";
    for (record, number) in log.iter().zip(1..) {
        if record.number != number {
            return Some((number as u64, "This entry is missing.".to_owned()));
        }
        if record.previous != previous {
            return Some((number as u64, "This entry does not follow the one before it.".to_owned()));
        }
        if record.right_hash() != record.hash {
            return Some((number as u64, "This entry was changed after it was written.".to_owned()));
        }
        previous = &record.hash;
    }
    let end = log.len() as i64;
    let Some((seen, hash)) = anchor else {
        return Some((1, "The record of this note outside the database is missing.".to_owned()));
    };
    if seen > end || head.0 > end {
        return Some((end as u64 + 1, "Entries at the end are missing.".to_owned()));
    }
    if seen < 1 || log[seen as usize - 1].hash != hash {
        return Some((seen.max(1) as u64, "This entry is not the one that was seen here before.".to_owned()));
    }
    if head.0 < 1 || log[head.0 as usize - 1].hash != head.1 || end > later {
        return Some((head.0.max(1) as u64, "The note does not end with the entry that it names.".to_owned()));
    }
    None
}
