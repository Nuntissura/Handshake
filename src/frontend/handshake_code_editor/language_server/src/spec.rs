//! Which servers to run, and for which folder.

use std::ffi::OsString;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};

use handshake_code_editor_builtin_languages::Builtin;
use handshake_code_editor_helper_catalogue::{language, servers_for, Found, RootMarker};
use handshake_dependencies::Places;
use serde_json::Value;

use crate::schemas::has_schemas;

/// A language server to run.
#[derive(Debug, Clone, PartialEq)]
pub struct ServerSpec {
    /// A short name for the person.
    pub name: String,
    /// Absolute path.
    pub program: PathBuf,
    pub args: Vec<OsString>,
    /// In which each project gets a folder, for `{work}` at the start of an argument.
    pub work: PathBuf,
    pub env: Vec<(OsString, OsString)>,
    /// What marks the folder it works for; each such folder gets its own server.
    pub root: &'static [RootMarker],
    pub initialization_options: Value,
    /// By section, for when the server asks.
    pub settings: Value,
}

impl ServerSpec {
    pub fn of(found: &Found) -> Self {
        Self {
            name: found.helper.name.to_owned(),
            program: found.program.clone(),
            args: found.args.clone(),
            work: found.work.clone(),
            env: vec![("PATH".into(), found.path.clone())],
            root: found.helper.root,
            initialization_options: found.helper.initialization_options(),
            settings: found.helper.settings(),
        }
    }

    /// The arguments for the project folder `root`.
    pub(crate) fn args_for(&self, root: &Path) -> Vec<OsString> {
        let mut name = DefaultHasher::new();
        root.hash(&mut name);
        // Only a folder for work: with another name after an update it is made anew.
        let work = self.work.join(format!("{:016x}", name.finish()));
        let filled = self.args.iter().map(|arg| match arg.to_str().and_then(|arg| arg.strip_prefix("{work}/")) {
            Some(below) => work.join(below).into(),
            None => arg.clone(),
        });
        filled.collect()
    }
}

/// What serves one language. Empty: nothing does.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LspServerConfig {
    /// What to show as the source.
    pub command: String,
    pub servers: Vec<ServerSpec>,
    /// Handshake checks and formats this language itself.
    pub builtin: bool,
    /// It is checked by its schema and gets suggestions from it.
    pub by_schema: bool,
    /// Where schemas stay that were fetched. Without it they are fetched anew each time.
    pub schemas: Option<PathBuf>,
}

impl LspServerConfig {
    /// What is installed for a language.
    pub fn for_language(language_id: &str, places: &Places) -> Self {
        let found = servers_for(language_id, places);
        let own = Builtin::for_document(language_id, "");
        let (builtin, by_schema) = (own.is_some(), own.and_then(has_schemas).is_some());
        let mut sources: Vec<&str> = found.iter().map(|found| found.helper.name).collect();
        if builtin {
            sources.push("Handshake");
        }
        let schemas = places.folder.as_ref().map(|folder| folder.join(handshake_dependencies::SCHEMAS));
        Self { command: sources.join(", "), servers: found.iter().map(ServerSpec::of).collect(), builtin, by_schema, schemas }
    }

    pub fn is_configured(&self) -> bool {
        self.builtin || !self.servers.is_empty()
    }
}

/// What there is for a language on this computer.
#[derive(Debug, Clone, PartialEq)]
pub enum LspServerDiscovery {
    Found(LspServerConfig),
    Absent {
        language_id: String,
        /// The servers that would serve it, or empty when we know none.
        probed_command: String,
    },
}

impl LspServerDiscovery {
    pub fn is_found(&self) -> bool {
        matches!(self, Self::Found(_))
    }
}

/// Looks in the usual places. To leave out the open folders use [`LspServerConfig::for_language`].
pub fn discover_lsp_server(language_id: &str) -> LspServerDiscovery {
    let config = LspServerConfig::for_language(language_id, &Places::of_this_computer(Vec::new()));
    if config.is_configured() {
        return LspServerDiscovery::Found(config);
    }
    let known = language(language_id).map_or(&[][..], |language| language.servers);
    let known: Vec<String> = known.iter().map(|group| group.join(" or ")).collect();
    LspServerDiscovery::Absent { language_id: language_id.to_owned(), probed_command: known.join(", ") }
}

/// The folder that a server for `file` works for: the nearest one with the most important marker, not above the
/// repository.
pub(crate) fn project_root(file: &Path, markers: &[RootMarker]) -> PathBuf {
    let Some(folder) = file.parent() else {
        return file.to_path_buf();
    };
    let repository = folder.ancestors().position(|folder| folder.join(".git").exists());
    let folders: Vec<&Path> = folder.ancestors().take(repository.map_or(usize::MAX, |at| at + 1)).collect();
    let marked = |marker: &RootMarker| {
        folders.iter().copied().find(|folder| {
            let file = folder.join(marker.file);
            match marker.containing {
                None => file.exists(),
                Some(text) => std::fs::read_to_string(file).is_ok_and(|content| content.contains(text)),
            }
        })
    };
    let repository = repository.and(folders.last().copied());
    markers.iter().find_map(marked).or(repository).unwrap_or(folder).to_path_buf()
}
