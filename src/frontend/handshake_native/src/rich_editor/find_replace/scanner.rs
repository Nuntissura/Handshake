//! Host find-scanner API backed by the canonical document model.

pub use crate::rich_editor::document_model::find_scan::{
    scan, FindMatch, FindQuery, FindScanResult, MatchKind, MAX_MATCHES, REGEX_SIZE_LIMIT,
};
