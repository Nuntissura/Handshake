//! Code and note references: copy one, search a symbol, show the other side.

use std::time::Instant;

use crate::observed::{observed_operation, Channel, Observed, TargetMode};

#[derive(Debug, Clone, Default)]
pub struct CrossReference {
    observed: Observed,
}

observed_operation!(CrossReference, Channel {
    effect: "mt034.code-note-cross-ref",
    context: "wp-kernel-012-mt-034-v4",
    observer: "mt034.argus-action-completion",
    label: "MT-034 cross-reference action completion",
});

impl CrossReference {
    pub fn declaration(&self, target: &str, semantic: &str, persistent: bool) -> Option<String> {
        if persistent {
            let semantic = self.observed.bound_semantic(target, semantic);
            self.observed.declare(&Self::CHANNEL, TargetMode::Persistent, semantic)
        } else {
            self.observed.declare(&Self::CHANNEL, TargetMode::Transient, semantic)
        }
    }

    pub fn begin(&mut self, now: Instant, target: String, semantic: String) {
        self.observed.begin(now, target, semantic);
    }
}

/// Whether a resolved symbol is the one a chip asked for, by entity id or by `path#name`.
pub fn symbol_matches(requested: &str, entity_id: &str, symbol_key: &str) -> bool {
    if entity_id == requested {
        return true;
    }
    let plain = |path: &str| path.replace('\\', "/").trim_start_matches("./").to_owned();
    let (Some((wanted_path, wanted_name)), Some((path, name))) =
        (requested.rsplit_once('#'), symbol_key.rsplit_once('#'))
    else {
        return false;
    };
    let path = path.split_once(':').map_or(path, |(_, path)| path);
    wanted_name == name && plain(wanted_path) == plain(path)
}
