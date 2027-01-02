//! Patterns of file names as a person types them: `*.rs, src, ./docs/*.{md,txt}`.

use globset::{GlobBuilder, GlobSet, GlobSetBuilder};

/// A path has to match one of them. A pattern that matches a folder also matches all that is in it. On Windows
/// capitals do not count.
#[derive(Debug, Clone, Default)]
pub struct Patterns(GlobSet);

fn build(globs: impl IntoIterator<Item = String>) -> Result<Patterns, String> {
    let mut set = GlobSetBuilder::new();
    for glob in globs {
        for glob in [format!("{glob}/**"), glob] {
            let built = GlobBuilder::new(&glob)
                .literal_separator(true)
                .case_insensitive(cfg!(windows))
                .build()
                .map_err(|error| format!("This pattern of files is not valid: {error}"))?;
            set.add(built);
        }
    }
    set.build().map(Patterns).map_err(|error| error.to_string())
}

impl Patterns {
    /// Patterns with commas between them, where `src` and `*.rs` count at any depth and `./src` only in the
    /// folder itself.
    pub fn typed(text: &str) -> Result<Self, String> {
        build(split(text).into_iter().map(|part| {
            let part = part.replace('\\', "/");
            if let Some(here) = part.strip_prefix("./").or_else(|| part.strip_prefix('/')) {
                let here = here.trim_end_matches('/');
                // `./` alone is the whole folder.
                return if here.is_empty() { "**" } else { here }.to_owned();
            }
            let part = part.trim_end_matches('/');
            // `.rs` means the files that end so.
            let star = if part.starts_with('.') { "*" } else { "" };
            let deep = if part.starts_with("**") { "" } else { "**/" };
            format!("{deep}{star}{part}")
        }))
    }

    /// Whole patterns of the settings, such as `**/*.js`.
    pub fn whole(globs: impl IntoIterator<Item = impl AsRef<str>>) -> Result<Self, String> {
        build(globs.into_iter().map(|glob| glob.as_ref().to_owned()))
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// `name` is a path inside the folder.
    pub fn matches(&self, name: impl AsRef<std::path::Path>) -> bool {
        self.0.is_match(name)
    }
}

/// The typed pattern that stands for just this file or folder. `name` is its path inside the folder.
pub fn pattern_for(name: &str) -> String {
    let mut pattern = "./".to_owned();
    for ch in name.replace('\\', "/").chars() {
        match ch {
            '[' | ']' | '{' | '}' | ',' | '*' | '?' => pattern.extend(['[', ch, ']']),
            _ => pattern.push(ch),
        }
    }
    pattern
}

/// Splits at the commas that are not inside `{}` or `[]`.
fn split(patterns: &str) -> Vec<&str> {
    let (mut parts, mut depth, mut start) = (Vec::new(), 0_usize, 0);
    // Where the letters of an open `[` start. The first of them can be a `]`.
    let mut class = None;
    for (at, ch) in patterns.char_indices() {
        if let Some(from) = class {
            if ch == ']' && at > from {
                class = None;
            }
            continue;
        }
        match ch {
            '[' if patterns[at + 1..].chars().skip(1).any(|ch| ch == ']') => class = Some(at + 1),
            '{' => depth += 1,
            '}' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                parts.push(&patterns[start..at]);
                start = at + 1;
            }
            _ => {}
        }
    }
    parts.push(&patterns[start..]);
    parts.into_iter().map(str::trim).filter(|part| !part.is_empty()).collect()
}
