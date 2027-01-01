//! File names with a line number and web addresses in the text of a terminal.
//!
//! Finding is only reading text. Whether a file exists is asked when a person points at it; see [`FileLink::resolve`].

use std::ops::Range;
use std::path::{Component, Path, PathBuf, Prefix};
use std::sync::OnceLock;

use regex::{Captures, Regex};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileLink {
    /// As the program wrote it.
    pub path: String,
    /// Both count from 1.
    pub line: Option<u32>,
    pub column: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    Web(String),
    File(FileLink),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Link {
    /// The bytes of the text it covers.
    pub range: Range<usize>,
    pub target: Target,
}

struct Patterns {
    web: Regex,
    files: [Regex; 3],
}

fn patterns() -> &'static Patterns {
    static PATTERNS: OnceLock<Patterns> = OnceLock::new();
    PATTERNS.get_or_init(|| {
        let new = |pattern: &str| Regex::new(pattern).expect("the pattern is fixed");
        Patterns {
            web: new(r#"(?i)\b(?:https?|file)://[^\s<>"'`|\\^{}\x00-\x1f]+"#),
            files: [
                // Python: File "name", line 3. MSVC and others: "name", line 3, column 4.
                new(r#"["'](?P<path>[^"'\r\n]+)["'],? (?:on )?line (?P<line>\d+)(?:,? col(?:umn)? (?P<column>\d+))?"#),
                // name(3,4): of the .NET and TypeScript compilers.
                new(r#"(?P<path>(?:[A-Za-z]:)?[^\s:;,"'`<>|*?()\[\]]+) ?\((?P<line>\d+)(?:, ?(?P<column>\d+))?\)"#),
                // name:3:4, name#L3, and a name alone.
                new(concat!(
                    r#"(?P<path>(?:[A-Za-z]:[\\/])?[^\s:;,"'`<>|*?()\[\]]+)"#,
                    r"(?::(?P<line>\d+)(?:[:.](?P<column>\d+))?|#L?(?P<line2>\d+))?"
                )),
            ],
        }
    })
}

/// All links in a line of text, from left to right. Names without a line number are in it too when they look like a
/// path; most words that only might be a file turn out not to exist when they are resolved.
pub fn find(text: &str) -> Vec<Link> {
    let patterns = patterns();
    let mut links: Vec<Link> = Vec::new();
    for hit in patterns.web.find_iter(text) {
        let address = trim_address(hit.as_str());
        let range = hit.start()..hit.start() + address.len();
        if let Some(target) = address_target(address) {
            links.push(Link { range, target });
        }
    }
    for pattern in &patterns.files {
        for hit in pattern.captures_iter(text) {
            if let Some(link) = file(&hit).filter(|link| links.iter().all(|other| apart(&other.range, &link.range))) {
                links.push(link);
            }
        }
    }
    links.sort_by_key(|link| link.range.start);
    links
}

/// The link that covers this byte of the text.
pub fn at(text: &str, byte: usize) -> Option<Link> {
    find(text).into_iter().find(|link| link.range.contains(&byte))
}

/// What an address that a program gave to its text leads to. Only the web and files; anything else is not opened.
pub fn address_target(address: &str) -> Option<Target> {
    let lower = address.get(..8).unwrap_or(address).to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        let host = address[address.find("//")? + 2..].split(['/', '?', '#']).next()?;
        return (!host.is_empty()).then(|| Target::Web(address.to_owned()));
    }
    if !lower.starts_with("file://") {
        return None;
    }
    let rest = &address["file://".len()..];
    let (path, place) = rest.split_once('#').unwrap_or((rest, ""));
    // The computer may be named, but only its own files are opened.
    let path = percent_encoding::percent_decode_str(&path[path.find('/')?..]).decode_utf8().ok()?;
    let drive = path.as_bytes().get(2) == Some(&b':');
    let line = place.trim_start_matches('L').parse().ok();
    Some(Target::File(FileLink { path: path[usize::from(drive)..].to_owned(), line, column: None }))
}

/// Without the punctuation of the sentence around it.
fn trim_address(mut address: &str) -> &str {
    loop {
        let shorter = address.trim_end_matches(['.', ',', ';', ':', '!', '?']);
        let unpaired = |open: char, close: char| {
            shorter.ends_with(close) && shorter.matches(close).count() > shorter.matches(open).count()
        };
        let shorter = if unpaired('(', ')') || unpaired('[', ']') { &shorter[..shorter.len() - 1] } else { shorter };
        if shorter.len() == address.len() {
            return address;
        }
        address = shorter;
    }
}

fn apart(one: &Range<usize>, other: &Range<usize>) -> bool {
    one.end <= other.start || other.end <= one.start
}

fn file(hit: &Captures<'_>) -> Option<Link> {
    let (whole, path) = (hit.get(0)?, hit.name("path")?);
    let number = |name| hit.name(name).and_then(|digits| digits.as_str().parse().ok());
    let line = number("line").or_else(|| number("line2"));
    let mut name = path.as_str();
    let mut end = whole.end();
    if line.is_none() {
        name = name.trim_end_matches('.');
        end = path.start() + name.len();
        // A word alone is a name only with a folder or an ending.
        let ending = Path::new(name).extension().is_some_and(|ending| !ending.is_empty());
        if !(name.contains(['/', '\\']) || ending) {
            return None;
        }
    }
    if !name.contains(|ch: char| ch.is_alphanumeric()) || name.parse::<f64>().is_ok() {
        return None;
    }
    let target = Target::File(FileLink { path: name.to_owned(), line, column: number("column") });
    Some(Link { range: path.start()..end, target })
}

impl FileLink {
    /// The file this means: an absolute name, or one in the first of `folders` that has it.
    ///
    /// Names of other computers (`\\computer\share`) are never looked up, because Windows would sign the person in
    /// there just for asking. Unless the folder itself is there.
    pub fn resolve(&self, folders: &[PathBuf]) -> Option<PathBuf> {
        let path = PathBuf::from(windows_name(&self.path)?);
        let found = |path: PathBuf| path.is_file().then_some(path);
        if path.is_absolute() {
            return local(&path).then_some(path).and_then(found);
        }
        // `/name` and `C:name` depend on where this app runs.
        if path.components().next().is_some_and(|first| matches!(first, Component::Prefix(_) | Component::RootDir)) {
            return None;
        }
        // Git puts a/ and b/ before the names in a difference.
        let plain = path.strip_prefix("a").or_else(|_| path.strip_prefix("b")).ok().map(Path::to_path_buf);
        [Some(path), plain]
            .into_iter()
            .flatten()
            .find_map(|path| folders.iter().find_map(|folder| found(folder.join(&path))))
    }
}

fn local(path: &Path) -> bool {
    match path.components().next() {
        Some(Component::Prefix(prefix)) => matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)),
        _ => !cfg!(windows),
    }
}

/// `/c/folder` of Git Bash and `/mnt/c/folder` of WSL, as Windows names them. `~` is the person's folder.
fn windows_name(path: &str) -> Option<String> {
    if let Some(rest) = path.strip_prefix('~').filter(|rest| rest.is_empty() || rest.starts_with(['/', '\\'])) {
        let home = std::env::var(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).ok()?;
        return Some(format!("{home}{rest}"));
    }
    if !cfg!(windows) {
        return Some(path.to_owned());
    }
    let inside = path.strip_prefix("/mnt/").or_else(|| path.strip_prefix('/'));
    if let Some((drive, rest)) = inside.and_then(|inside| inside.split_once('/')) {
        if drive.len() == 1 && drive.as_bytes()[0].is_ascii_alphabetic() {
            return Some(format!("{drive}:\\{}", rest.replace('/', "\\")));
        }
    }
    Some(path.to_owned())
}
