//! Source discovery for the desktop focus audit.
use std::fs;
use std::path::{Path, PathBuf};

pub fn frontend() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

pub fn rust_files(folder: &Path, files: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(folder).expect("a readable folder") {
        let path = entry.expect("a readable entry").path();
        if path.is_dir() {
            if path.file_name().is_some_and(|name| name != "target") {
                rust_files(&path, files);
            }
        } else if path.extension().is_some_and(|extension| extension == "rs") {
            files.push(path);
        }
    }
}

// Rust permits whitespace and comments around path separators and call delimiters.
pub fn compact_calls(code: &str) -> String {
    let mut compact = String::new();
    let mut space = false;
    for c in code.chars() {
        if c.is_whitespace() {
            space = true;
            continue;
        }
        if space && !matches!(c, ':' | '(' | ')') && !compact.ends_with([':', '(']) {
            compact.push(' ');
        }
        compact.push(c);
        space = false;
    }
    compact
}
