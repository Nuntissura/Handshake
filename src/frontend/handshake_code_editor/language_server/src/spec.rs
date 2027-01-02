//! Which servers to run, and for which folder.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use handshake_code_editor_builtin_languages::Builtin;
use handshake_code_editor_helper_catalogue::{language, servers_for, Found, RootMarker};
use handshake_dependencies::Places;
use serde_json::Value;

/// A language server to run.
#[derive(Debug, Clone, PartialEq)]
pub struct ServerSpec {
    /// A short name for the person.
    pub name: String,
    /// Absolute path.
    pub program: PathBuf,
    pub args: Vec<OsString>,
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
            env: vec![("PATH".into(), found.path.clone())],
            root: found.helper.root,
            initialization_options: found.helper.initialization_options(),
            settings: found.helper.settings(),
        }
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
}

impl LspServerConfig {
    /// What is installed for a language.
    pub fn for_language(language_id: &str, places: &Places) -> Self {
        let found = servers_for(language_id, places);
        let builtin = Builtin::for_document(language_id, "").is_some();
        let mut sources: Vec<&str> = found.iter().map(|found| found.helper.name).collect();
        if builtin {
            sources.push("Handshake");
        }
        Self { command: sources.join(", "), servers: found.iter().map(ServerSpec::of).collect(), builtin }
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
