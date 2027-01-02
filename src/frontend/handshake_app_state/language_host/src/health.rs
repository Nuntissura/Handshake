use std::path::PathBuf;

use handshake_code_editor_language_server::{LspClient, ServerState};

/// How the help for one language is doing. The worst of its servers counts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Health {
    Looking,
    /// There is none on this computer; these would do. Empty: Handshake knows none.
    Nothing(String),
    /// A person can be asked about it again with `LanguageHost::ask_again`.
    NotTrusted { name: String, folder: PathBuf },
    /// A person can try again.
    Down { name: String, why: String },
    Starting(String),
    /// With what it is busy with.
    Running(String, Option<String>),
}

impl Health {
    pub(crate) fn of(client: &LspClient, command: &str, work: Option<String>) -> Self {
        let servers = client.status();
        let find = |wanted: fn(&ServerState) -> bool| servers.iter().find(|server| wanted(&server.state));
        if let Some(found) = find(|state| matches!(state, ServerState::NotTrusted)) {
            return Self::NotTrusted { name: found.server.name.clone(), folder: found.server.root.clone() };
        }
        for server in &servers {
            if let ServerState::Down(why) = &server.state {
                return Self::Down { name: server.server.name.clone(), why: why.clone() };
            }
        }
        match find(|state| matches!(state, ServerState::Starting)) {
            Some(found) => Self::Starting(found.server.name.clone()),
            None => Self::Running(command.to_owned(), work),
        }
    }

    /// One line for the status bar.
    pub fn sentence(&self, language: &str) -> String {
        match self {
            Self::Looking => format!("{language}: looking for a language server"),
            Self::Nothing(wanted) if wanted.is_empty() => format!("{language}: no language server"),
            Self::Nothing(wanted) => {
                format!("{language}: {wanted} is missing (Settings > Notes > Dependencies)")
            }
            Self::NotTrusted { name, .. } => format!("{language}: {name} is off, the folder is not trusted"),
            Self::Down { name, why } => format!("{language}: {name} does not run ({why})"),
            Self::Starting(name) => format!("{language}: {name} starts"),
            Self::Running(name, None) => format!("{language}: {name}"),
            Self::Running(name, Some(work)) => format!("{language}: {name}, {work}"),
        }
    }
}
