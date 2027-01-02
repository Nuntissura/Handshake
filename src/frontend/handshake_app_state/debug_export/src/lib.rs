//! The debug file a person hands over. It can only hold what the types here allow: the health page, which takes over
//! allowed fields only, and settings that are a switch, a number or a fixed word.

use std::collections::BTreeMap;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::Path;

use handshake_app_state_health::Page;
use serde::Serialize;

/// What is never in the file, as the file and the screen say it.
pub const LEFT_OUT: &[&str] = &[
    "Passwords, keys, tokens and sign-in details",
    "The text of notes, code, messages and prompts",
    "Names of notes, files, folders, workspaces, accounts and computers",
    "What was typed, copied or run in a terminal",
    "The details of events; only their time, kind and actor are in the file",
    "Settings that hold a text of your own, your own shortcuts included",
];

/// A setting. There is no kind for a text of a person.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(untagged)]
pub enum Setting {
    Switch(bool),
    Number(f64),
    Word(&'static str),
}

/// The program itself. The values are fixed when it is built.
#[derive(Clone, Copy, Debug, Serialize)]
pub struct App {
    pub version: &'static str,
    pub build: &'static str,
    pub system: &'static str,
    pub processor: &'static str,
}

impl App {
    pub fn new(version: &'static str, build: &'static str) -> Self {
        Self { version, build, system: std::env::consts::OS, processor: std::env::consts::ARCH }
    }
}

#[derive(Debug, Serialize)]
struct Contents<'a> {
    format: &'static str,
    made_at_unix_seconds: u64,
    app: App,
    health: &'a Page,
    settings: &'a BTreeMap<&'static str, Setting>,
    left_out: &'a [String],
}

/// A debug file before it is written. The person can read [`DebugFile::text`] first: it is all that will be in it.
#[derive(Debug)]
pub struct DebugFile {
    text: String,
    left_out: Vec<String>,
}

#[derive(Debug)]
pub enum NotWritten {
    /// A model asked. Only a person gives the file away.
    ByModel,
    Disk(io::Error),
}

impl fmt::Display for NotWritten {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self::Disk(error) = self else { return f.write_str("Only a person can save the debug file.") };
        f.write_str(match error.kind() {
            io::ErrorKind::PermissionDenied => "Handshake may not write there. Choose another folder.",
            io::ErrorKind::NotFound => "This folder is not there any more. Choose another one.",
            io::ErrorKind::StorageFull => "The disk is full.",
            _ => "The file could not be written. Choose another folder.",
        })
    }
}

impl DebugFile {
    pub fn new(app: App, health: &Page, settings: &BTreeMap<&'static str, Setting>, unix_seconds: u64) -> Self {
        let mut left_out: Vec<String> = LEFT_OUT.iter().map(|text| (*text).to_owned()).collect();
        left_out.push(match &health.log {
            Some(log) => format!(
                "The text of {} messages in the log, and {} lines that could not be read",
                log.messages_left_out, log.not_read
            ),
            None => "The log, because it could not be read".to_owned(),
        });
        match &health.recent {
            Some(recent) if recent.not_shown == 0 => {}
            Some(recent) => left_out.push(format!("{} events that could not be read", recent.not_shown)),
            None => left_out.push("Recent events, because they could not be read".to_owned()),
        }
        let contents = Contents {
            format: "handshake-debug@1",
            made_at_unix_seconds: unix_seconds,
            app,
            health,
            settings,
            left_out: &left_out,
        };
        let text = serde_json::to_string_pretty(&contents).expect("fixed fields can be written as JSON");
        Self { text, left_out }
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    /// For the screen, before and after saving.
    pub fn left_out(&self) -> &[String] {
        &self.left_out
    }

    /// Writes the file where the person chose, in place of a file there: the save window asked about that. A failure
    /// leaves the old file as it was.
    pub fn save(&self, place: &Path, by_model: bool) -> Result<(), NotWritten> {
        if by_model {
            return Err(NotWritten::ByModel);
        }
        let mut name = place.file_name().unwrap_or_default().to_owned();
        name.push(format!(".{}.part", std::process::id()));
        let part = place.with_file_name(name);
        let mut file = OpenOptions::new().write(true).create_new(true).open(&part).map_err(NotWritten::Disk)?;
        let written = file.write_all(self.text.as_bytes()).and_then(|()| file.sync_all());
        drop(file);
        written.and_then(|()| fs::rename(&part, place)).map_err(|error| {
            let _ = fs::remove_file(&part);
            NotWritten::Disk(error)
        })
    }
}
