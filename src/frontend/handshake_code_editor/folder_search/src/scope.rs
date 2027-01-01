//! Which files of a folder are looked at.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use ignore::{WalkBuilder, WalkParallel};

/// Files that VS Code never shows (`files.exclude`).
pub const ALWAYS_HIDDEN: &[&str] = &["**/.git", "**/.svn", "**/.hg", "**/.DS_Store", "**/Thumbs.db"];
/// Files that VS Code shows but does not search (`search.exclude`).
pub const HIDDEN_FROM_SEARCH: &[&str] = &["**/node_modules", "**/bower_components", "**/*.code-search"];

/// What is searched. `include` and `exclude` are typed by the person: patterns with commas between them, where
/// `src` and `*.rs` count at any depth and `./src` only in the folder itself.
#[derive(Debug, Clone, Default)]
pub struct Scope {
    pub root: PathBuf,
    pub include: String,
    pub exclude: String,
    /// Patterns of the settings, such as [`ALWAYS_HIDDEN`] and [`HIDDEN_FROM_SEARCH`].
    pub hidden: Vec<String>,
    /// Also the files that `.gitignore`, `.ignore` and `hidden` leave out.
    pub also_hidden: bool,
    /// Only these files, for a search in the open or the changed files.
    pub only: Option<Vec<PathBuf>>,
}

/// Splits at the commas that are not inside `{}`.
fn split(patterns: &str) -> Vec<&str> {
    let (mut parts, mut depth, mut start) = (Vec::new(), 0_usize, 0);
    for (at, ch) in patterns.char_indices() {
        match ch {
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

fn add(set: &mut GlobSetBuilder, glob: &str) -> Result<(), String> {
    for glob in [glob.to_owned(), format!("{glob}/**")] {
        let built = GlobBuilder::new(&glob)
            .literal_separator(true)
            .case_insensitive(cfg!(windows))
            .build()
            .map_err(|error| format!("This pattern of files is not valid: {error}"))?;
        set.add(built);
    }
    Ok(())
}

fn typed(patterns: &str) -> Result<Option<GlobSet>, String> {
    let mut set = GlobSetBuilder::new();
    let mut any = false;
    for part in split(patterns) {
        let part = part.replace('\\', "/");
        let glob = match part.strip_prefix("./").or_else(|| part.strip_prefix('/')) {
            Some(here) => here.trim_end_matches('/').to_owned(),
            None => {
                let part = part.trim_end_matches('/');
                // `.rs` means the files that end so.
                let star = if part.starts_with('.') { "*" } else { "" };
                let deep = if part.starts_with("**") { "" } else { "**/" };
                format!("{deep}{star}{part}")
            }
        };
        // `./` alone is the whole folder.
        add(&mut set, if glob.is_empty() { "**" } else { &glob })?;
        any = true;
    }
    if !any {
        return Ok(None);
    }
    set.build().map(Some).map_err(|error| error.to_string())
}

struct Globs {
    root: PathBuf,
    include: Option<GlobSet>,
    exclude: Option<GlobSet>,
    hidden: GlobSet,
}

impl Globs {
    /// Not left out by a pattern. A folder that is left out is not entered.
    fn open(&self, path: &Path) -> bool {
        let Ok(name) = path.strip_prefix(&self.root) else { return true };
        name.as_os_str().is_empty()
            || !(self.hidden.is_match(name) || self.exclude.as_ref().is_some_and(|set| set.is_match(name)))
    }

    fn wanted(&self, path: &Path) -> bool {
        let Some(include) = &self.include else { return true };
        path.strip_prefix(&self.root).is_ok_and(|name| include.is_match(name))
    }
}

/// The files of a scope, ready to be walked.
pub(crate) struct Files {
    globs: Arc<Globs>,
    walk: WalkBuilder,
}

impl Files {
    pub fn of(scope: &Scope) -> Result<Self, String> {
        if !scope.root.is_dir() {
            return Err(format!("The folder {} is not there.", handshake_code_editor_files::plain(&scope.root)));
        }
        let mut hidden = GlobSetBuilder::new();
        if !scope.also_hidden {
            for glob in &scope.hidden {
                add(&mut hidden, glob)?;
            }
        }
        let globs = Arc::new(Globs {
            root: scope.root.clone(),
            include: typed(&scope.include)?,
            exclude: typed(&scope.exclude)?,
            hidden: hidden.build().map_err(|error| error.to_string())?,
        });
        let mut walk = match &scope.only {
            Some(files) => WalkBuilder::from_iter(files),
            None => WalkBuilder::new(&scope.root),
        };
        let follow = !scope.also_hidden;
        // Names that start with a dot are searched. Rule files above the folder do not count, as in VS Code.
        walk.hidden(false)
            .parents(false)
            .require_git(false)
            .git_global(false)
            .ignore(follow)
            .git_ignore(follow)
            .git_exclude(follow);
        let open = Arc::clone(&globs);
        walk.filter_entry(move |entry| open.open(entry.path()));
        Ok(Self { globs, walk })
    }

    pub fn walk(&self) -> WalkParallel {
        self.walk.build_parallel()
    }

    pub fn wanted(&self, entry: &ignore::DirEntry) -> bool {
        // Links are not followed.
        entry.file_type().is_some_and(|kind| kind.is_file()) && self.globs.wanted(entry.path())
    }

    /// The path inside the folder, with `/`.
    pub fn name(&self, path: &Path) -> String {
        path.strip_prefix(&self.globs.root).unwrap_or(path).to_string_lossy().replace('\\', "/")
    }
}
