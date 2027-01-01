//! The changed lines of one file, and taking only some of them.

use std::{
    fs,
    path::{Path, PathBuf},
};

use crate::{
    lines::{changed_blocks, join, split, take_over, undo, Block, Piece, Selection},
    names,
    repository::MAX_TEXT,
    run::{How, READING, WRITING},
    Done, Error, ErrorKind, FileChange, Hunk, HunkLine, LineEnd, Repository, Side, TextState,
};

/// Unchanged lines that are shown around changed ones.
const AROUND: usize = 3;

struct Entry {
    mode: String,
    id: String,
}

/// Both texts of a file as Git compares them, and as the file is in the folder.
struct Pair {
    path: String,
    state: TextState,
    /// Of `base`, or else of `new`.
    mode: Option<String>,
    base: Option<String>,
    new: Option<String>,
    base_text: Vec<u8>,
    new_text: Vec<u8>,
    /// Lines in the folder end with a carriage return that Git takes away.
    crlf: bool,
}

impl Pair {
    fn lines(&self) -> (Vec<&[u8]>, Vec<&[u8]>) {
        (split(&self.base_text), split(&self.new_text))
    }

    /// The blocks, when the texts are still those that `lines` were chosen in.
    fn check(&self, base: &str, new: &str, lines: &Selection) -> Result<Vec<Block>, Error> {
        if self.state != TextState::Text {
            return Err(Error::new(ErrorKind::Refused, format!("Single lines of {} cannot be taken. Take the whole file.", self.path)));
        }
        if self.base.as_deref().unwrap_or_default() != base || self.new.as_deref().unwrap_or_default() != new {
            return Err(Error::new(ErrorKind::Changed, format!("{} changed meanwhile. Choose the lines again.", self.path)));
        }
        let (old, now) = self.lines();
        let blocks = changed_blocks(&old, &now);
        if lines.is_empty() || !lines.fits(&blocks) {
            return Err(Error::new(ErrorKind::Invalid, "Choose lines that changed."));
        }
        Ok(blocks)
    }

    fn put_together(&self, pieces: &[Piece]) -> Vec<u8> {
        let (old, new) = self.lines();
        join(pieces.iter().map(|piece| match *piece {
            Piece::Old(line) => old[line],
            Piece::New(line) => new[line],
        }), b"\n")
    }
}

impl Repository {
    /// The place of a file in the folder, when no link leads out of the repository on the way.
    pub(crate) fn file_in_folder(&self, path: &str) -> Result<PathBuf, Error> {
        let file = self.root.join(path);
        let parent = file.parent().unwrap_or(&self.root);
        if let Ok(parent) = parent.canonicalize() {
            if !self.root.canonicalize().is_ok_and(|root| parent.starts_with(root)) {
                return Err(Error::new(ErrorKind::Refused, format!("{path} is behind a link to another folder.")));
            }
        }
        Ok(file)
    }

    fn staged_entry(&self, path: &str) -> Result<Option<Entry>, Error> {
        let text = self.ask_text(&["ls-files", "--stage", "-z", "--", path])?;
        for entry in text.split('\0') {
            let Some((facts, name)) = entry.split_once('\t') else { continue };
            let [mode, id, stage] = facts.split(' ').collect::<Vec<_>>()[..] else { continue };
            if name == path {
                if stage != "0" {
                    return Err(Error::new(ErrorKind::Refused, format!("{path} is in conflict. Resolve it first.")));
                }
                return Ok(Some(Entry { mode: mode.to_owned(), id: id.to_owned() }));
            }
        }
        Ok(None)
    }

    fn committed_entry(&self, path: &str) -> Result<Option<Entry>, Error> {
        if self.head()?.is_none() {
            return Ok(None);
        }
        let text = self.ask_text(&["ls-tree", "-z", "HEAD", "--", path])?;
        Ok(text.split('\0').find_map(|entry| {
            let (facts, name) = entry.split_once('\t')?;
            let [mode, _, id] = facts.split(' ').collect::<Vec<_>>()[..] else { return None };
            (name == path).then(|| Entry { mode: mode.to_owned(), id: id.to_owned() })
        }))
    }

    fn stored(&self, entry: Option<&Entry>) -> Result<(TextState, Vec<u8>), Error> {
        let Some(entry) = entry else { return Ok((TextState::Text, Vec::new())) };
        if !matches!(entry.mode.as_str(), "100644" | "100755") {
            // A link or a submodule.
            return Ok((TextState::Binary, Vec::new()));
        }
        let size = self.ask_line(&["cat-file", "-s", &entry.id])?.and_then(|size| size.parse().ok());
        if size.unwrap_or(usize::MAX) > MAX_TEXT {
            return Ok((TextState::TooLarge, Vec::new()));
        }
        let text = self.ask(&["cat-file", "blob", &entry.id])?;
        Ok((if is_binary(&text) { TextState::Binary } else { TextState::Text }, text))
    }

    /// The id that Git gives to `text`; with `path` after the filters for that file.
    fn id_of(&self, text: &[u8], path: Option<&str>) -> Result<String, Error> {
        let mut args = vec!["hash-object", "--stdin"];
        args.extend(path.map(|_| "--path"));
        args.extend(path);
        let output = self.git(How { input: Some(text), ..READING }, &args)?;
        if !output.worked() {
            return Err(output.failure());
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
    }

    fn pair(&self, path: &str, side: Side) -> Result<Pair, Error> {
        let path = names::inside(path)?;
        let staged = self.staged_entry(&path)?;
        let (base, new) = match side {
            Side::Staged => (self.committed_entry(&path)?, staged),
            Side::Unstaged => (staged, None),
        };
        let (base_state, base_text) = self.stored(base.as_ref())?;
        let mut pair = Pair {
            state: base_state,
            mode: base.as_ref().or(new.as_ref()).map(|entry| entry.mode.clone()),
            base: base.map(|entry| entry.id),
            new: None,
            base_text,
            new_text: Vec::new(),
            crlf: false,
            path,
        };
        let new_state = match side {
            Side::Staged => {
                let (state, text) = self.stored(new.as_ref())?;
                pair.new = new.map(|entry| entry.id);
                pair.new_text = text;
                state
            }
            Side::Unstaged => self.add_folder_text(&mut pair)?,
        };
        if pair.state == TextState::Text {
            pair.state = new_state;
        }
        Ok(pair)
    }

    /// Git compares what it would store, so the text is taken as it is after the line ends are changed. Nothing is
    /// written into the repository for it.
    fn add_folder_text(&self, pair: &mut Pair) -> Result<TextState, Error> {
        let file = self.file_in_folder(&pair.path)?;
        let Ok(facts) = fs::symlink_metadata(&file) else {
            return if pair.base.is_some() {
                Ok(TextState::Text)
            } else {
                Err(Error::new(ErrorKind::Invalid, format!("There is no file {}.", pair.path)))
            };
        };
        if !facts.is_file() {
            return Ok(TextState::Binary);
        }
        if facts.len() > MAX_TEXT as u64 {
            return Ok(TextState::TooLarge);
        }
        let text = fs::read(&file).map_err(|error| disk(&pair.path, &error))?;
        let id = self.id_of(&text, Some(&pair.path))?;
        pair.new = Some(id.clone());
        if is_binary(&text) {
            return Ok(TextState::Binary);
        }
        if self.id_of(&text, None)? == id {
            pair.new_text = text;
            return Ok(TextState::Text);
        }
        let short: Vec<u8> = without_carriage_returns(&text);
        if self.id_of(&short, None)? == id {
            pair.new_text = short;
            pair.crlf = true;
            return Ok(TextState::Text);
        }
        Ok(TextState::Filtered)
    }

    pub(crate) fn file_change(&self, path: &str, side: Side) -> Result<FileChange, Error> {
        let pair = self.pair(path, side)?;
        let hunks = if pair.state == TextState::Text {
            let (old, new) = pair.lines();
            hunks(&old, &new)
        } else {
            Vec::new()
        };
        Ok(FileChange {
            side,
            state: pair.state,
            base: pair.base.unwrap_or_default(),
            new: pair.new.unwrap_or_default(),
            path: pair.path,
            hunks,
        })
    }

    pub(crate) fn stage_lines(&self, path: &str, base: &str, new: &str, lines: &Selection) -> Result<Done, Error> {
        let pair = self.pair(path, Side::Unstaged)?;
        let blocks = pair.check(base, new, lines)?;
        let pieces = take_over(&blocks, pair.lines().1.len(), lines);
        let gone = pair.new.is_none() && pieces.is_empty();
        self.put_in_index(&pair, &pieces, gone)?;
        Ok(Done { told: format!("Staged lines of {}.", pair.path), ..Done::default() })
    }

    pub(crate) fn unstage_lines(&self, path: &str, base: &str, new: &str, lines: &Selection) -> Result<Done, Error> {
        let pair = self.pair(path, Side::Staged)?;
        let blocks = pair.check(base, new, lines)?;
        let pieces = undo(&blocks, pair.lines().1.len(), lines);
        let gone = pair.base.is_none() && pieces.is_empty();
        self.put_in_index(&pair, &pieces, gone)?;
        Ok(Done { told: format!("Unstaged lines of {}.", pair.path), ..Done::default() })
    }

    fn put_in_index(&self, pair: &Pair, pieces: &[Piece], gone: bool) -> Result<(), Error> {
        if gone {
            return self.write(&["update-index", "--force-remove", "--", &pair.path]);
        }
        let text = pair.put_together(pieces);
        let output = self.git(How { input: Some(&text), ..WRITING }, &["hash-object", "-w", "--stdin"])?;
        if !output.worked() {
            return Err(output.failure());
        }
        let id = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        let mode = pair.mode.as_deref().unwrap_or("100644");
        self.write(&["update-index", "--add", "--cacheinfo", &format!("{mode},{id},{}", pair.path)])
    }

    /// The added lines that would be lost, with their numbers.
    pub(crate) fn lines_to_discard(&self, path: &str, base: &str, new: &str, lines: &Selection) -> Result<Vec<(u32, String)>, Error> {
        let pair = self.pair(path, Side::Unstaged)?;
        pair.check(base, new, lines)?;
        if pair.new.is_none() {
            return Err(Error::new(ErrorKind::Refused, "The file was deleted. Put the whole file back instead."));
        }
        let now = pair.lines().1;
        Ok(lines.added.iter().map(|line| (*line, shown(now[*line as usize - 1]).0)).collect())
    }

    pub(crate) fn discard_lines(&self, path: &str, base: &str, new: &str, lines: &Selection) -> Result<Done, Error> {
        let pair = self.pair(path, Side::Unstaged)?;
        let blocks = pair.check(base, new, lines)?;
        let pieces = undo(&blocks, pair.lines().1.len(), lines);
        let file = self.file_in_folder(&pair.path)?;
        let text = if pair.crlf {
            // Lines that stay are taken from the file itself, also when its line ends are mixed.
            let there = fs::read(&file).map_err(|error| disk(&pair.path, &error))?;
            if without_carriage_returns(&there) != pair.new_text {
                return Err(Error::new(ErrorKind::Changed, format!("{} changed meanwhile. Choose the lines again.", pair.path)));
            }
            let there = split(&there);
            let old = pair.lines().0;
            let old: Vec<Vec<u8>> = old.iter().map(|line| with_carriage_return(line)).collect();
            join(pieces.iter().map(|piece| match *piece {
                Piece::Old(line) => old[line].as_slice(),
                Piece::New(line) => there[line],
            }), b"\r\n")
        } else {
            pair.put_together(&pieces)
        };
        replace_file(&file, &text).map_err(|error| disk(&pair.path, &error))?;
        Ok(Done { told: format!("Undid lines of {}.", pair.path), ..Done::default() })
    }
}

pub(crate) fn disk(path: &str, error: &std::io::Error) -> Error {
    Error::new(ErrorKind::Failed, format!("{path} cannot be read or written: {error}"))
}

/// Write beside the file first, so that a crash leaves the old or the new text and never half of one.
pub(crate) fn replace_file(file: &Path, text: &[u8]) -> std::io::Result<()> {
    let name = file.file_name().unwrap_or_default().to_string_lossy();
    let beside = file.with_file_name(format!(".{name}.{}.new", std::process::id()));
    let written = (|| {
        let mut new = fs::File::create_new(&beside)?;
        std::io::Write::write_all(&mut new, text)?;
        new.sync_all()?;
        drop(new);
        if let Ok(facts) = fs::metadata(file) {
            fs::set_permissions(&beside, facts.permissions())?;
        }
        fs::rename(&beside, file)
    })();
    // When another program has the same name in use, its file is not ours to remove.
    if written.as_ref().is_err_and(|error| error.kind() != std::io::ErrorKind::AlreadyExists) {
        let _ = fs::remove_file(&beside);
    }
    written
}

/// Git's own rule.
pub(crate) fn is_binary(text: &[u8]) -> bool {
    text.iter().take(8000).any(|byte| *byte == 0)
}

fn without_carriage_returns(text: &[u8]) -> Vec<u8> {
    let mut short = Vec::with_capacity(text.len());
    for (at, byte) in text.iter().enumerate() {
        if *byte != b'\r' || text.get(at + 1) != Some(&b'\n') {
            short.push(*byte);
        }
    }
    short
}

fn with_carriage_return(line: &[u8]) -> Vec<u8> {
    match line.strip_suffix(b"\n") {
        Some(text) if !text.ends_with(b"\r") => [text, b"\r\n"].concat(),
        _ => line.to_vec(),
    }
}

fn shown(line: &[u8]) -> (String, LineEnd) {
    let (text, end) = if let Some(text) = line.strip_suffix(b"\r\n") {
        (text, LineEnd::Crlf)
    } else if let Some(text) = line.strip_suffix(b"\n") {
        (text, LineEnd::Lf)
    } else {
        (line, LineEnd::None)
    };
    (String::from_utf8_lossy(text).into_owned(), end)
}

fn hunks(old: &[&[u8]], new: &[&[u8]]) -> Vec<Hunk> {
    let mut hunks: Vec<Hunk> = Vec::new();
    // The first new line that is not in a hunk yet, and the old line beside it.
    let (mut at_old, mut at_new) = (0, 0);
    let blocks = changed_blocks(old, new);
    for (place, block) in blocks.iter().enumerate() {
        let before = block.new.start - at_new;
        let joined = place > 0 && before <= AROUND;
        let skip = if joined { 0 } else { before.saturating_sub(AROUND) };
        if !joined {
            hunks.push(Hunk { lines: Vec::new() });
        }
        let Some(hunk) = hunks.last_mut() else { continue };
        let mut add = |from_old: Option<usize>, from_new: Option<usize>| {
            let line = from_new.map(|line| new[line]).or(from_old.map(|line| old[line])).unwrap_or_default();
            let (text, end) = shown(line);
            let number = |line: Option<usize>| line.map(|line| line as u32 + 1);
            hunk.lines.push(HunkLine { old: number(from_old), new: number(from_new), text, end });
        };
        (skip..before).for_each(|step| add(Some(at_old + step), Some(at_new + step)));
        block.old.clone().for_each(|line| add(Some(line), None));
        block.new.clone().for_each(|line| add(None, Some(line)));
        (at_old, at_new) = (block.old.end, block.new.end);
        let next = blocks.get(place + 1).map_or(new.len(), |next| next.new.start);
        let after = (next - at_new).min(AROUND);
        (0..after).for_each(|step| add(Some(at_old + step), Some(at_new + step)));
        at_old += after;
        at_new += after;
    }
    hunks
}
