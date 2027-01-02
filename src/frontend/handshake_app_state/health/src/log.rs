//! The last lines of the backend's log, which writes one JSON object for each line.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

use serde::Serialize;
use serde_json::Value;

/// Where the log stands in the data folder.
pub const LOG_FILE: &str = "logs/handshake_core.log";
/// Only this much from the end is read, whatever the size of the log.
const TAIL: u64 = 256 * 1024;

/// Messages that are fixed texts in the code of Handshake. Any other message can hold a name or a text of a person.
const MESSAGES: &[&str] = &[
    "db check error",
    "db migration version check error",
    "failed to create log directory",
    "failed to install Ctrl-C handler",
    "flight_recorder_db_error",
    "handshake_core failed to start",
    "handshake_core runtime failed",
    "loom_search_entry_not_readable",
    "native login refresh failed, retaining session guards",
    "scoped model access initialization failed; no activation ACK published",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Level {
    Error,
    Warning,
    Info,
    Detail,
}

/// Where and when the program said something. The place in the code stands for the message.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct LogLine {
    pub time: String,
    pub level: Level,
    /// The part of the program.
    pub part: String,
    /// File and line in the code, when the log has them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub place: Option<String>,
    /// The message, when it is one of the fixed texts of Handshake.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<&'static str>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Log {
    /// The newest line last.
    pub lines: Vec<LogLine>,
    /// Messages in those lines that were left out.
    pub messages_left_out: usize,
    /// Lines that could not be read as the log writes them.
    pub not_read: usize,
}

/// The last lines of the log in this data folder, at most `most`. Reads the disk: not on the drawing thread.
pub fn read_log(data_folder: &Path, most: usize) -> io::Result<Log> {
    let mut file = File::open(data_folder.join(LOG_FILE))?;
    let start = file.metadata()?.len().saturating_sub(TAIL);
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::new();
    file.take(TAIL).read_to_end(&mut bytes)?;
    let text = String::from_utf8_lossy(&bytes);
    // The first line can be half a line.
    let whole = if start > 0 { text.split_once('\n').map_or("", |(_, rest)| rest) } else { &text };
    Ok(Log::read(whole, most))
}

impl Log {
    pub fn read(text: &str, most: usize) -> Self {
        let mut log = Self::default();
        let lines: Vec<&str> = text.lines().filter(|line| !line.trim().is_empty()).collect();
        for line in &lines[lines.len().saturating_sub(most)..] {
            match serde_json::from_str(line).ok().as_ref().and_then(LogLine::read) {
                Some(line) => {
                    log.messages_left_out += usize::from(line.message.is_none());
                    log.lines.push(line);
                }
                None => log.not_read += 1,
            }
        }
        log
    }
}

impl LogLine {
    fn read(line: &Value) -> Option<Self> {
        let field = |name: &str| line.get(name).and_then(Value::as_str);
        let message = line.pointer("/fields/message").and_then(Value::as_str);
        Some(Self {
            time: time(field("timestamp")?)?,
            level: match field("level")? {
                "ERROR" => Level::Error,
                "WARN" => Level::Warning,
                "INFO" => Level::Info,
                "DEBUG" | "TRACE" => Level::Detail,
                _ => return None,
            },
            part: code_name(field("target")?)?,
            place: field("filename").and_then(|file| place(file, line.get("line_number")?.as_u64()?)),
            message: MESSAGES.iter().find(|known| message == Some(**known)).copied(),
        })
    }
}

/// The name of the code file and the line. The folder before it can hold the name of a person.
fn place(file: &str, line: u64) -> Option<String> {
    let name = file.rsplit(['/', '\\']).next()?.strip_suffix(".rs")?;
    Some(format!("{}.rs:{line}", code_name(name)?))
}

/// A time as both the log and the events write it: 2027-01-02T00:45:56.123Z.
pub(crate) fn time(text: &str) -> Option<String> {
    let fits = (19..=40).contains(&text.len())
        && text.as_bytes()[4] == b'-'
        && text.bytes().all(|byte| byte.is_ascii_digit() || b"-:.TZ+".contains(&byte));
    fits.then(|| text.to_owned())
}

/// A name in the code. The logging writes it from the program, never from data.
fn code_name(text: &str) -> Option<String> {
    let fits =
        (1..=80).contains(&text.len()) && text.chars().all(|c| c.is_ascii_alphanumeric() || "_:.-".contains(c));
    fits.then(|| text.to_owned())
}
