//! The problems a language server reports for one document.

use handshake_code_editor_panels_model::{same_lsp_document_uri, select_diagnostics};
use handshake_lsp_wire::protocol::PublishedDiagnostics;
use tokio::sync::broadcast::error::TryRecvError;
use tokio::sync::broadcast::Receiver;

/// Every editor has its own subscription, also when editors share one server.
#[derive(Default)]
pub struct DiagnosticsFeed {
    receiver: Option<Receiver<PublishedDiagnostics>>,
    /// The document and version of the last accepted report.
    accepted: Option<(String, i64)>,
}

impl DiagnosticsFeed {
    pub fn new(receiver: Receiver<PublishedDiagnostics>) -> Self {
        Self {
            receiver: Some(receiver),
            accepted: None,
        }
    }

    /// Another document: the version of the last report says nothing about it.
    pub fn forget_version(&mut self) {
        self.accepted = None;
    }

    /// The newest report for `uri` since the last call. A report for an older text is dropped.
    pub fn take_latest(
        &mut self,
        uri: &str,
        revision: u64,
        subscribe: impl FnOnce() -> Receiver<PublishedDiagnostics>,
    ) -> Option<PublishedDiagnostics> {
        let receiver = self.receiver.get_or_insert_with(subscribe);
        let prior = self
            .accepted
            .as_ref()
            .filter(|(accepted, _)| same_lsp_document_uri(uri, accepted))
            .map(|(_, version)| *version);
        let mut latest = None;
        loop {
            match receiver.try_recv() {
                Ok(report) if same_lsp_document_uri(uri, &report.uri) => {
                    select_diagnostics(&mut latest, report, revision as i64, prior, |report| {
                        report.version
                    })
                }
                Ok(_) | Err(TryRecvError::Lagged(_)) => {}
                Err(TryRecvError::Empty | TryRecvError::Closed) => break,
            }
        }
        if let Some(version) = latest.as_ref().and_then(|report| report.version) {
            self.accepted = Some((uri.to_owned(), version));
        }
        latest
    }
}
