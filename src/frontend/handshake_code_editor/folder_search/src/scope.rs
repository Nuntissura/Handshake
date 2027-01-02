//! Which files of a folder are looked at.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use handshake_code_editor_file_patterns::Patterns;
use handshake_code_editor_text_encoding::Encoding;
use ignore::{WalkBuilder, WalkParallel};

use crate::choices::Walk;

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
    /// Only these files and folders, for a search in the open or the changed files or in one folder.
    pub only: Option<Vec<PathBuf>>,
    /// How a text file that is not Unicode is read.
    pub other_encoding: Encoding,
    pub walk: Walk,
    /// The search ends after this many places. `None`: after [`MAX_PLACES`](crate::MAX_PLACES).
    pub most: Option<usize>,
}

struct Globs {
    root: PathBuf,
    include: Patterns,
    exclude: Patterns,
    hidden: Patterns,
}

impl Globs {
    /// Not left out by a pattern. A folder that is left out is not entered.
    fn open(&self, path: &Path) -> bool {
        let Ok(name) = path.strip_prefix(&self.root) else { return true };
        name.as_os_str().is_empty()
            || !(self.hidden.matches(name) || self.exclude.matches(name))
    }

    fn wanted(&self, path: &Path) -> bool {
        self.include.is_empty() || path.strip_prefix(&self.root).is_ok_and(|name| self.include.matches(name))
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
        let hidden: &[String] = if scope.also_hidden { &[] } else { &scope.hidden };
        let globs = Arc::new(Globs {
            root: scope.root.clone(),
            include: Patterns::typed(&scope.include)?,
            exclude: Patterns::typed(&scope.exclude)?,
            hidden: Patterns::whole(hidden)?,
        });
        let mut walk = match &scope.only {
            Some(only) => {
                // A file in a folder that is also named is searched once.
                let inside = |path: &PathBuf| only.iter().any(|other| other != path && path.starts_with(other));
                let mut only: Vec<_> = only.iter().filter(|path| !inside(path)).collect();
                only.sort_unstable();
                only.dedup();
                WalkBuilder::from_iter(only)
            }
            None => WalkBuilder::new(&scope.root),
        };
        let rules = &scope.walk;
        let follow = rules.ignore_files && !scope.also_hidden;
        // Names that start with a dot are searched.
        walk.hidden(false)
            .parents(follow && rules.ignore_files_above)
            .require_git(false)
            .git_global(follow && rules.global_ignore_file)
            .follow_links(rules.linked_folders)
            .threads(rules.threads)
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
        !entry.path_is_symlink() && entry.file_type().is_some_and(|kind| kind.is_file()) && self.globs.wanted(entry.path())
    }

    /// The path inside the folder, with `/`.
    pub fn name(&self, path: &Path) -> String {
        path.strip_prefix(&self.globs.root).unwrap_or(path).to_string_lossy().replace('\\', "/")
    }
}
