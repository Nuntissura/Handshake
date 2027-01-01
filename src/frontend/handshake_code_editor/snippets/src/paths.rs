//! Completion of file paths and package names inside strings.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::path::Path;

use serde::de::IgnoredAny;
use serde::Deserialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    Folder,
    File,
    Package,
    /// A module that Node.js has itself.
    BuiltIn,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Suggestion {
    pub label: String,
    pub insert: String,
    pub kind: Kind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Suggestions {
    /// The bytes of the line that a suggestion replaces.
    pub replace: Range<usize>,
    pub items: Vec<Suggestion>,
}

const SCRIPTS: &[&str] = &["js", "jsx", "mjs", "cjs", "ts", "tsx", "mts", "cts", "vue", "svelte"];
/// Endings that an import leaves out.
const LEFT_OUT: &[&str] = &[".d.ts", ".js", ".jsx", ".ts", ".tsx"];
const NODE_MODULES: &[&str] = &[
    "assert", "async_hooks", "buffer", "child_process", "cluster", "console", "crypto", "dgram", "dns", "events", "fs",
    "fs/promises", "http", "http2", "https", "module", "net", "os", "path", "perf_hooks", "process", "querystring",
    "readline", "stream", "string_decoder", "test", "timers", "tls", "tty", "url", "util", "v8", "vm", "worker_threads",
    "zlib",
];

/// The string that is open at the end of `text`: where its content starts, and what is before its quote.
fn open_string(text: &str) -> Option<(usize, &str)> {
    let mut open: Option<(usize, char)> = None;
    let mut chars = text.char_indices();
    while let Some((at, ch)) = chars.next() {
        match open {
            Some(_) if ch == '\\' => {
                chars.next();
            }
            Some((_, quote)) if ch == quote => open = None,
            None if matches!(ch, '"' | '\'' | '`') => open = Some((at, ch)),
            _ => {}
        }
    }
    open.map(|(at, quote)| (at + quote.len_utf8(), &text[..at]))
}

/// The start of a path that has no quotes: `url(` in a style sheet, `](` in Markdown.
fn open_bracket(text: &str) -> Option<usize> {
    let start = text.rfind("url(").map(|at| at + 4).max(text.rfind("](").map(|at| at + 2))?;
    (!text[start..].contains([')', ' '])).then_some(start)
}

fn is_import(before: &str) -> bool {
    let before = before.trim_end();
    let call = before.strip_suffix('(').map(str::trim_end);
    let ends = |text: &str, word: &str| {
        text.strip_suffix(word).is_some_and(|rest| !rest.ends_with(|ch: char| ch.is_alphanumeric() || ch == '_'))
    };
    match call {
        Some(call) => ends(call, "require") || ends(call, "import"),
        None => ends(before, "from") || ends(before, "import"),
    }
}

fn entries(folder: &Path, own: Option<&Path>, typed: &str, leave_out: bool) -> Vec<Suggestion> {
    let mut items = BTreeSet::new();
    for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        // Names that start with a dot are offered once the dot is typed.
        if name.starts_with('.') && !typed.starts_with('.') || own.is_some_and(|own| own == entry.path()) {
            continue;
        }
        // Follows a link to what it names.
        let Ok(meta) = std::fs::metadata(entry.path()) else { continue };
        let kind = if meta.is_dir() { Kind::Folder } else { Kind::File };
        let ending = LEFT_OUT.iter().find(|ending| leave_out && kind == Kind::File && name.ends_with(**ending));
        let insert = name[..name.len() - ending.map_or(0, |ending| ending.len())].to_owned();
        items.insert((kind, name, insert));
    }
    items.into_iter().map(|(kind, label, insert)| Suggestion { label, insert, kind }).collect()
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct Manifest {
    dependencies: BTreeMap<String, IgnoredAny>,
    dev_dependencies: BTreeMap<String, IgnoredAny>,
    peer_dependencies: BTreeMap<String, IgnoredAny>,
    optional_dependencies: BTreeMap<String, IgnoredAny>,
}

/// The names in the nearest `package.json`, and the folder of that file. Looks no further up than `folder`.
fn packages(file: &Path, folder: Option<&Path>) -> Option<(BTreeSet<String>, std::path::PathBuf)> {
    for above in file.ancestors().skip(1) {
        if let Ok(text) = std::fs::read_to_string(above.join("package.json")) {
            let manifest: Manifest =
                jsonc_parser::parse_to_serde_value(text.trim_start_matches('\u{feff}'), &Default::default())
                    .unwrap_or_default();
            let names = [
                manifest.dependencies,
                manifest.dev_dependencies,
                manifest.peer_dependencies,
                manifest.optional_dependencies,
            ];
            return Some((names.into_iter().flat_map(BTreeMap::into_keys).collect(), above.to_owned()));
        }
        if folder == Some(above) {
            break;
        }
    }
    None
}

/// What fits at `cursor`, a byte in `line`, for a file on disk. `folder` is the opened folder, where a path with
/// a `/` in front starts. Reads folders, so it belongs on another thread. `None` outside a path.
pub fn suggest_in_string(line: &str, cursor: usize, file: &Path, folder: Option<&Path>) -> Option<Suggestions> {
    let before = line.get(..cursor)?;
    // The one that opened last counts: an apostrophe in a text is no string.
    let bracket = open_bracket(before);
    let string = open_string(before).filter(|(start, _)| bracket.is_none_or(|bracket| bracket < *start));
    let (start, import) = match string {
        Some((start, ahead)) => (start, is_import(ahead)),
        None => (bracket?, false),
    };
    let typed = &before[start..];
    // No other computers and no escapes.
    if typed.starts_with("//") || typed.contains('\\') || typed.contains("://") {
        return None;
    }
    let script = file
        .extension()
        .is_some_and(|ending| SCRIPTS.iter().any(|script| ending.eq_ignore_ascii_case(script)));
    let own_folder = file.parent()?;
    let (folders, last) = typed.rsplit_once('/').map_or(("", typed), |(folders, last)| (folders, last));
    let replace = cursor - last.len()..cursor;
    let some = |items: Vec<Suggestion>, replace| (!items.is_empty()).then_some(Suggestions { replace, items });

    if import && script && !typed.starts_with(['.', '/']) {
        let (names, above) = packages(file, folder).unwrap_or_default();
        // Behind the name of a package come its files.
        let inside = names.iter().any(|name| typed.strip_prefix(name.as_str()).is_some_and(|rest| rest.starts_with('/')));
        if inside {
            return some(entries(&above.join("node_modules").join(folders), None, last, true), replace);
        }
        let item = |label: String, kind| Suggestion { insert: label.clone(), label, kind };
        let mut items: Vec<_> = names.into_iter().map(|name| item(name, Kind::Package)).collect();
        let prefix = if typed.starts_with("node:") { "node:" } else { "" };
        items.extend(NODE_MODULES.iter().map(|name| item(format!("{prefix}{name}"), Kind::BuiltIn)));
        return some(items, start..cursor);
    }
    let from = match typed.strip_prefix('/') {
        Some(_) => folder?.join(folders.trim_start_matches('/')),
        // A word without a `/` in an ordinary string is no path.
        None if !typed.contains('/') && !typed.starts_with('.') && string.is_some() => return None,
        None => own_folder.join(folders),
    };
    some(entries(&from, Some(file), last, import && script), replace)
}
