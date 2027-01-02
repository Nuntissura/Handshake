//! A file of fixed size in front of the database. A change is safe as soon as it is in here; the database follows. It is
//! written through the caches of Windows, in whole blocks, so it waits for its own bytes only. That covers the end of a
//! program at any moment. Whether it covers a power failure depends on the disk, which has to obey the write-through.
//!
//! The file has two halves. One is filled while the changes of the other reach the database.

use std::collections::HashMap;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::{mpsc, Arc, Condvar, Mutex, PoisonError};

use handshake_note_sync::wire::Bytes;

use crate::log::{sha, Made};

const BLOCK: usize = 4096;
const HALF: usize = 8 << 20;
const MARK: &[u8; 8] = b"HSKNOTE1";
/// The mark, the round, the number in the round, the length and the hash of these and the body.
const HEADER: usize = 32 + 64;
/// A change that is larger is safe when the database has it.
const LARGEST: usize = 2 << 20;
const FILE_FLAG_WRITE_THROUGH: u32 = 0x8000_0000;
const FILE_FLAG_NO_BUFFERING: u32 = 0x2000_0000;

/// A change as the journal keeps it.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct Kept {
    pub note: String,
    pub made: Made,
    pub update: Bytes,
}

type Done = Box<dyn FnOnce() + Send>;

pub(crate) struct Journal {
    sender: mpsc::Sender<(Option<Kept>, Option<Done>)>,
    halves: Arc<Halves>,
}

#[derive(Default)]
struct Halves {
    state: Mutex<Waiting>,
    free: Condvar,
}

#[derive(Default)]
struct Waiting {
    /// By window and request: in which half it is, until the database has it.
    half_of: HashMap<(u64, u64), usize>,
    /// Reached the database before the journal wrote it.
    early: HashMap<(u64, u64), ()>,
    count: [usize; 2],
}

#[repr(C, align(4096))]
#[derive(Clone)]
struct Block([u8; BLOCK]);

fn header(round: u64, number: u64, body: &[u8]) -> Vec<u8> {
    let mut header = MARK.to_vec();
    for value in [round, number, body.len() as u64] {
        header.extend(value.to_le_bytes());
    }
    let hash = sha([&header[..], body].concat());
    header.extend(hash.into_bytes());
    header
}

/// Everything that is whole in the file, the older half first, and the highest round.
pub(crate) fn read(path: &Path) -> io::Result<(Vec<Kept>, u64)> {
    let mut data = Vec::new();
    match std::fs::File::open(path) {
        Ok(mut file) => file.read_to_end(&mut data)?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok((Vec::new(), 0)),
        Err(error) => return Err(error),
    };
    let mut halves: Vec<(u64, Vec<Kept>)> = data.chunks(HALF).map(read_half).collect();
    halves.sort_by_key(|half| half.0);
    let round = halves.last().map_or(0, |half| half.0);
    Ok((halves.into_iter().flat_map(|half| half.1).collect(), round))
}

fn read_half(half: &[u8]) -> (u64, Vec<Kept>) {
    let (mut at, mut round, mut number, mut out) = (0, 0, 0, Vec::new());
    while let Some(head) = half.get(at..at + HEADER).filter(|head| head.starts_with(MARK)) {
        let value = |at: usize| u64::from_le_bytes(head[at..at + 8].try_into().expect("eight bytes"));
        let (its_round, its_number, length) = (value(8), value(16), value(24) as usize);
        // What follows is older and already in the database, or it was not written to its end.
        let belongs = its_number == number && (number == 0 || its_round == round);
        let Some(body) = half[at + HEADER..].get(..length).filter(|_| belongs) else { break };
        if header(its_round, its_number, body) != head {
            break;
        }
        let Ok(kept) = serde_json::from_slice::<Vec<Kept>>(body) else { break };
        out.extend(kept);
        (round, number) = (its_round, number + 1);
        at += (HEADER + length).next_multiple_of(BLOCK);
    }
    (round, out)
}

impl Journal {
    /// Begins after everything in the file has reached the database.
    pub fn start(path: &Path, round: u64) -> io::Result<Self> {
        use std::os::windows::fs::OpenOptionsExt;
        if std::fs::metadata(path).map_or(0, |file| file.len()) != 2 * HALF as u64 {
            let mut file = std::fs::File::create(path)?;
            file.write_all(&vec![0; 2 * HALF])?;
            file.sync_all()?;
        }
        let file = std::fs::OpenOptions::new()
            .write(true)
            .custom_flags(FILE_FLAG_WRITE_THROUGH | FILE_FLAG_NO_BUFFERING)
            .open(path)?;
        let (sender, receiver) = mpsc::channel();
        let halves = Arc::new(Halves::default());
        let writer = Writer { file, half: 0, round: round + 1, number: 0, at: 0, halves: halves.clone() };
        std::thread::Builder::new().name("note-journal".to_owned()).spawn(move || writer.run(receiver))?;
        Ok(Journal { sender, halves })
    }

    pub fn fits(update: &[u8]) -> bool {
        update.len() <= LARGEST
    }

    pub fn keep(&self, kept: Kept) {
        // Without a writer nobody is told that something is safe.
        let _ = self.sender.send((Some(kept), None));
    }

    /// Calls back when everything that was given before is safe. It never does after a write that failed.
    pub fn when_safe(&self, done: Done) {
        let _ = self.sender.send((None, Some(done)));
    }

    /// The database has these requests.
    pub fn reached(&self, requests: impl Iterator<Item = (u64, u64)>) {
        let mut state = self.halves.state.lock().unwrap_or_else(PoisonError::into_inner);
        for request in requests {
            match state.half_of.remove(&request) {
                Some(half) => state.count[half] -= 1,
                None => {
                    state.early.insert(request, ());
                }
            }
        }
        self.halves.free.notify_all();
    }
}

struct Writer {
    file: std::fs::File,
    half: usize,
    round: u64,
    number: u64,
    at: usize,
    halves: Arc<Halves>,
}

impl Writer {
    fn run(mut self, receiver: mpsc::Receiver<(Option<Kept>, Option<Done>)>) {
        while let Ok(first) = receiver.recv() {
            let (mut kept, mut done, mut size) = (Vec::new(), Vec::new(), 0);
            let mut next = Some(first);
            while let Some((change, call)) = next {
                size += change.as_ref().map_or(0, |change| change.update.0.len());
                kept.extend(change);
                done.extend(call);
                next = if size < LARGEST { receiver.try_recv().ok() } else { None };
            }
            if !kept.is_empty() {
                if let Err(error) = self.write(&kept) {
                    tracing::error!(target: "handshake_note", %error, "the journal of the notes cannot be written");
                    return;
                }
            }
            for call in done {
                call();
            }
        }
    }

    fn write(&mut self, kept: &[Kept]) -> io::Result<()> {
        let body = serde_json::to_vec(kept)?;
        let blocks = (HEADER + body.len()).div_ceil(BLOCK);
        let size = blocks * BLOCK;
        if size > HALF {
            return Err(io::Error::other("one group is larger than half of the journal"));
        }
        if self.at + size > HALF {
            self.half ^= 1;
            (self.round, self.number, self.at) = (self.round + 1, 0, 0);
            let mut state = self.halves.state.lock().unwrap_or_else(PoisonError::into_inner);
            while state.count[self.half] > 0 {
                state = self.halves.free.wait(state).unwrap_or_else(PoisonError::into_inner);
            }
        }
        {
            let mut state = self.halves.state.lock().unwrap_or_else(PoisonError::into_inner);
            for change in kept {
                let request = (change.made.window, change.made.request);
                if state.early.remove(&request).is_none() {
                    state.half_of.insert(request, self.half);
                    state.count[self.half] += 1;
                }
            }
        }
        let mut buffer = vec![Block([0; BLOCK]); blocks];
        // SAFETY: `Block` is plain bytes without padding, and the buffer has `size` of them.
        let bytes = unsafe { std::slice::from_raw_parts_mut(buffer.as_mut_ptr().cast::<u8>(), size) };
        bytes[..HEADER].copy_from_slice(&header(self.round, self.number, &body));
        bytes[HEADER..HEADER + body.len()].copy_from_slice(&body);
        self.file.seek(SeekFrom::Start((self.half * HALF + self.at) as u64))?;
        self.file.write_all(bytes)?;
        self.at += size;
        self.number += 1;
        Ok(())
    }
}
