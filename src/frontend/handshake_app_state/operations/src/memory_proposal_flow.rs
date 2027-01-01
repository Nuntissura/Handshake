//! Proposing a selection to memory: select all, open the dialog, choose a class, confirm.

use std::time::Instant;

use crate::observed::{observed_operation, Channel, Observed, TargetMode};

pub const SELECT_ALL_TARGET: &str = "menu.edit.select-all";
pub const PALETTE_ROW_TARGET: &str = "command-palette.option.hs-fems-palette-propose-to-memory";

/// The state that ends one step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Expectation {
    SelectAll {
        pane_id: String,
        document_id: String,
        document_len: usize,
        document_content_hash: String,
        prior_selection: String,
    },
    OpenDialog {
        prior_operation_id: String,
    },
    SelectClass {
        class_wire: String,
    },
    Confirm {
        operation_id: String,
    },
}

/// The shared selection, as a model reads it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SelectionState {
    pub pane_id: Option<String>,
    pub surface: Option<String>,
    pub start: Option<usize>,
    pub end: Option<usize>,
    pub text_len: Option<usize>,
    pub content_hash: Option<String>,
}

impl SelectionState {
    pub fn value(&self) -> String {
        let text = |value: &Option<String>| value.clone().unwrap_or_else(|| "none".to_owned());
        let number = |value: Option<usize>| value.map_or_else(|| "none".to_owned(), |value| value.to_string());
        format!(
            "pane_id={};surface={};start={};end={};len={};content_hash={}",
            text(&self.pane_id),
            text(&self.surface),
            number(self.start),
            number(self.end),
            number(self.text_len),
            text(&self.content_hash),
        )
    }
}

/// One field of a `key=value;key=value` status line.
pub fn structured_field<'a>(value: &'a str, key: &str) -> Option<&'a str> {
    value.split(';').find_map(|part| part.strip_prefix(key)?.strip_prefix('='))
}

#[derive(Debug, Clone, Default)]
pub struct MemoryProposalFlow {
    observed: Observed,
    expectation: Option<Expectation>,
}

observed_operation!(MemoryProposalFlow, Channel {
    effect: "mt064.fems-proposal-flow",
    context: "wp-kernel-012-mt-064-v5",
    observer: "mt064.fems-proposal-flow-completion",
    label: "MT-064 FEMS proposal flow completion",
});

impl MemoryProposalFlow {
    pub fn expectation(&self) -> Option<&Expectation> {
        self.expectation.as_ref()
    }

    pub fn declaration(&self, target: &str, semantic: &str, persistent: bool) -> Option<String> {
        let mode = if persistent { TargetMode::Persistent } else { TargetMode::Transient };
        self.observed.declare(&Self::CHANNEL, mode, self.observed.bound_semantic(target, semantic))
    }

    pub fn begin(&mut self, now: Instant, target: String, semantic: String, expectation: Expectation) {
        if self.observed.begin(now, target, semantic) {
            self.expectation = Some(expectation);
        }
    }
}
