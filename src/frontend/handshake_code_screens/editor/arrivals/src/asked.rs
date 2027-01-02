//! What a command line or a link asks for.

use std::path::{Component, Path, PathBuf, Prefix};

use serde::{Deserialize, Serialize};

const LINK: &str = "handshake:";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Arrival {
    pub path: PathBuf,
    pub line: Option<u32>,
    pub column: Option<u32>,
}

/// The files of a command line. What begins with two dashes is an option of the program.
pub(crate) fn of_arguments(arguments: &[String]) -> Vec<Arrival> {
    let mut all = Vec::new();
    let mut rest = arguments.iter();
    while let Some(argument) = rest.next() {
        if argument == "--diag-ring" {
            rest.next();
        } else if argument == "--goto" {
            all.extend(rest.next().and_then(|place| at_place(place)));
        } else if argument.get(..LINK.len()).is_some_and(|start| start.eq_ignore_ascii_case(LINK)) {
            all.extend(of_link(&argument[LINK.len()..]));
        } else if !argument.starts_with("--") {
            // Windows gives the name as it is, also one with a colon and a number after it.
            all.extend(std::path::absolute(argument).ok().map(|path| Arrival { path, line: None, column: None }));
        }
    }
    all
}

/// `C:/name.rs:12:5`: up to two numbers at the end are the line and the column.
fn at_place(place: &str) -> Option<Arrival> {
    let number = |text: &str| -> Option<(String, u32)> {
        let (before, number) = text.rsplit_once(':')?;
        Some((before.to_owned(), number.parse().ok()?))
    };
    let (name, line, column) = match number(place) {
        None => (place.to_owned(), None, None),
        Some((before, last)) => match number(&before) {
            Some((name, line)) => (name, Some(line), Some(last)),
            None => (before, Some(last), None),
        },
    };
    Some(Arrival { path: std::path::absolute(name).ok()?, line, column })
}

/// Any web page can give Windows a link, so it reaches only files on a disk of this computer: a path of another computer
/// would send it the name and the proof of who is signed in to Windows. A folder would take the place of the open ones, so
/// only a command line can give one.
fn of_link(link: &str) -> Option<Arrival> {
    let place = decoded(link.strip_prefix("//file/")?)?;
    let arrival = at_place(&place)?;
    (is_on_disk(Path::new(&place)) && is_on_disk(&arrival.path) && !arrival.path.is_dir()).then_some(arrival)
}

fn is_on_disk(path: &Path) -> bool {
    let mut parts = path.components();
    let disk = matches!(parts.next(), Some(Component::Prefix(prefix)) if matches!(prefix.kind(), Prefix::Disk(_)));
    disk && parts.next() == Some(Component::RootDir)
}

/// Without the `%20` of links. `None`: it is no text.
fn decoded(link: &str) -> Option<String> {
    let mut bytes = Vec::with_capacity(link.len());
    let mut rest = link.bytes();
    while let Some(byte) = rest.next() {
        if byte == b'%' {
            let digit = |byte: Option<u8>| char::from(byte?).to_digit(16);
            let (high, low) = (digit(rest.next())?, digit(rest.next())?);
            bytes.push(u8::try_from(high * 16 + low).ok()?);
        } else {
            bytes.push(byte);
        }
    }
    String::from_utf8(bytes).ok().filter(|text| !text.contains('\0'))
}
