//! References to work packets and microtasks: `locus://wp/WP-1`, `wp/WP-1` after `[[locus:`, or only `WP-1`.

use serde_json::Value;

/// The kind of such a link in a note.
pub const LOCUS_REF_KIND: &str = "locus";
pub const LOCUS_URI_SCHEME: &str = "locus://";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LocusRefKind {
    WorkPacket,
    Microtask,
}

impl LocusRefKind {
    /// As it is written in a reference.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::WorkPacket => "wp",
            Self::Microtask => "mt",
        }
    }

    /// As the flight recorder names it.
    pub fn target_kind(self) -> &'static str {
        match self {
            Self::WorkPacket => "work_packet",
            Self::Microtask => "microtask",
        }
    }

    fn read(text: &str) -> Option<Self> {
        [Self::WorkPacket, Self::Microtask].into_iter().find(|kind| text.trim().eq_ignore_ascii_case(kind.as_str()))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct LocusRef {
    pub kind: LocusRefKind,
    /// As it was written: capitals count when the record is opened.
    pub id: String,
}

impl LocusRef {
    pub fn to_uri(&self) -> String {
        format!("{LOCUS_URI_SCHEME}{}/{}", self.kind.as_str(), self.id)
    }

    /// Equal for references to the same record, whatever their capitals and spaces. Notes are searched for it.
    pub fn key(&self) -> String {
        let id = self.id.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase();
        format!("{LOCUS_URI_SCHEME}{}/{id}", self.kind.as_str())
    }

    /// Whether the content of a note has a link to this record. The same words as plain text do not count.
    pub fn is_linked_in(&self, content: &Value) -> bool {
        let attribute = |name: &str| content.get("attrs")?.get(name)?.as_str();
        let here = content.get("type").and_then(Value::as_str) == Some("hsLink")
            && attribute("refKind") == Some(LOCUS_REF_KIND)
            && attribute("refValue").and_then(parse_locus_ref).is_some_and(|found| found.key() == self.key());
        here || content
            .get("content")
            .and_then(Value::as_array)
            .is_some_and(|children| children.iter().any(|child| self.is_linked_in(child)))
    }
}

pub fn parse_locus_ref(raw: &str) -> Option<LocusRef> {
    let raw = raw.trim();
    let (text, is_uri) = match raw.strip_prefix(LOCUS_URI_SCHEME) {
        Some(rest) => (rest, true),
        None => (raw, false),
    };
    if let Some((kind, id)) = text.split_once('/') {
        if let (Some(kind), false) = (LocusRefKind::read(kind), id.trim().is_empty()) {
            return Some(LocusRef { kind, id: id.trim().to_owned() });
        }
    }
    if is_uri {
        return None;
    }
    let kind = match raw.get(..3)?.to_ascii_uppercase().as_str() {
        "WP-" => LocusRefKind::WorkPacket,
        "MT-" => LocusRefKind::Microtask,
        _ => return None,
    };
    Some(LocusRef { kind, id: raw.to_owned() })
}
