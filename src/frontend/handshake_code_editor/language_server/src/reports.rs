//! The problems of every document, from all its servers together.

use std::collections::HashMap;

use std::sync::Mutex;

use handshake_lsp_wire::protocol::{published_diagnostics_from_lsp, PublishedDiagnostics};
use lsp_types::{Diagnostic, PublishDiagnosticsParams, Range, Url};
use tokio::sync::broadcast;

use crate::connection::lock;

/// Who reported: a server by its number, and whether it was asked or told by itself. Each replaces only its own report.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct Source {
    pub server: u64,
    pub asked: bool,
}

pub(crate) struct Reports {
    all: Mutex<HashMap<Url, Vec<(Source, Vec<Diagnostic>)>>>,
    published: broadcast::Sender<PublishedDiagnostics>,
}

impl Default for Reports {
    fn default() -> Self {
        Self { all: Mutex::default(), published: broadcast::channel(1024).0 }
    }
}

impl Reports {
    pub(crate) fn subscribe(&self) -> broadcast::Receiver<PublishedDiagnostics> {
        self.published.subscribe()
    }

    /// Replaces what `source` said about `uri` and publishes everything that is now known about it.
    pub(crate) fn replace(&self, uri: Url, source: Source, version: Option<i64>, diagnostics: Vec<Diagnostic>) {
        let mut all = lock(&self.all);
        let sets = all.entry(uri.clone()).or_default();
        let known = sets.len();
        sets.retain(|(other, _)| *other != source);
        if diagnostics.is_empty() && known == sets.len() && known > 0 {
            return; // Nothing before and nothing now: the others have already been published.
        }
        if !diagnostics.is_empty() {
            sets.push((source, diagnostics));
            sets.sort_by_key(|(source, _)| *source);
        }
        self.publish(&uri, version, sets);
        if sets.is_empty() {
            all.remove(&uri);
        }
    }

    /// Forgets what an ended server said.
    pub(crate) fn forget(&self, server: u64) {
        let mut all = lock(&self.all);
        for (uri, sets) in all.iter_mut() {
            let known = sets.len();
            sets.retain(|(source, _)| source.server != server);
            if sets.len() < known {
                self.publish(uri, None, sets);
            }
        }
        all.retain(|_, sets| !sets.is_empty());
    }

    fn publish(&self, uri: &Url, version: Option<i64>, sets: &[(Source, Vec<Diagnostic>)]) {
        let mut diagnostics: Vec<Diagnostic> = Vec::new();
        for diagnostic in sets.iter().flat_map(|(_, diagnostics)| diagnostics) {
            // Two servers often report the same syntax error.
            if !diagnostics.iter().any(|known| known.range == diagnostic.range && known.message == diagnostic.message) {
                diagnostics.push(diagnostic.clone());
            }
        }
        let report = PublishDiagnosticsParams { uri: uri.clone(), diagnostics, version: None };
        // No subscriber is no error.
        let _ = self.published.send(PublishedDiagnostics { version, ..published_diagnostics_from_lsp(report) });
    }

    pub(crate) fn of_document(&self, uri: &Url) -> Vec<Diagnostic> {
        let all = lock(&self.all);
        all.get(uri).into_iter().flatten().flat_map(|(_, diagnostics)| diagnostics.clone()).collect()
    }

    /// What one server said about a part of a document, exactly as it said it: it finds its quick fixes by that.
    pub(crate) fn of_server(&self, uri: &Url, server: u64, range: Range) -> Vec<Diagnostic> {
        let all = lock(&self.all);
        let sets = all.get(uri).into_iter().flatten().filter(|(source, _)| source.server == server);
        let touches = |diagnostic: &&Diagnostic| {
            diagnostic.range.start <= range.end && range.start <= diagnostic.range.end
        };
        sets.flat_map(|(_, diagnostics)| diagnostics.iter().filter(touches).cloned()).collect()
    }
}
