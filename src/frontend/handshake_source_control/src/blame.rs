//! Who changed a line, for the editor and the status bar.

use handshake_git::{Blame, BlameCommit};

/// The blame of one file. Ask it again with the text of the editor after an edit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlameView {
    blame: Blame,
}

impl BlameView {
    pub fn new(mut blame: Blame) -> Self {
        blame.parts.sort_by_key(|part| part.first);
        Self { blame }
    }

    /// The commit of a line, counted from 1.
    pub fn line(&self, line: u32) -> Option<&BlameCommit> {
        let parts = &self.blame.parts;
        let part = parts[..parts.partition_point(|part| part.first <= line)].last()?;
        (line - part.first < part.count).then(|| self.blame.commits.get(part.commit))?
    }

    /// Whether the commit of a line is another one than that of the line before it. The side column names a commit
    /// only there.
    pub fn starts(&self, line: u32) -> bool {
        let id = |line: u32| self.line(line).map(|commit| &commit.id);
        line <= 1 || id(line) != id(line - 1)
    }

    /// For behind the line and in the status bar, for example `Ann, 3 days ago: Repair the door`.
    pub fn text(&self, line: u32, now: i64) -> Option<String> {
        let commit = self.line(line)?;
        Some(match commit.id {
            Some(_) => format!("{}, {}: {}", commit.author, ago(commit.time, now), commit.subject),
            None => "Not committed yet".to_owned(),
        })
    }

    /// 0 for the oldest commit of the file and 1 for the newest, for the color beside a line.
    pub fn age(&self, commit: &BlameCommit) -> f32 {
        let times = || self.blame.commits.iter().filter(|commit| commit.id.is_some()).map(|commit| commit.time);
        match (times().min(), times().max()) {
            (Some(old), Some(new)) if new > old && commit.id.is_some() => {
                (commit.time - old) as f32 / (new - old) as f32
            }
            _ => 1.0,
        }
    }
}

/// Both times in seconds since 1970.
pub fn ago(time: i64, now: i64) -> String {
    const MINUTE: i64 = 60;
    const HOUR: i64 = 60 * MINUTE;
    const DAY: i64 = 24 * HOUR;
    let past = now - time;
    let units = [(365 * DAY, "year"), (30 * DAY, "month"), (7 * DAY, "week"), (DAY, "day"), (HOUR, "hour"), (MINUTE, "minute")];
    for (length, word) in units {
        match past / length {
            ..=0 => {}
            1 => return format!("1 {word} ago"),
            count => return format!("{count} {word}s ago"),
        }
    }
    "just now".to_owned()
}
