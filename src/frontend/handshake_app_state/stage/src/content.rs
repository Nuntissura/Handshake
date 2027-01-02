//! What can be on Stage.

use handshake_app_state_atelier_item::AtelierRef;
use serde_json::Value;

/// The backend takes no larger capture.
pub const MAX_BYTES: usize = 16 * 1024;

#[derive(Debug, Clone, PartialEq)]
pub struct Document {
    pub id: String,
    /// Empty when the note has no name.
    pub title: String,
    /// `None` when only the id is known.
    pub content: Option<Value>,
}

impl Document {
    pub fn name(&self) -> &str {
        Some(self.title.as_str()).filter(|title| !title.trim().is_empty()).unwrap_or(&self.id)
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub enum Content {
    #[default]
    Empty,
    Document(Document),
    /// The text and where it is from.
    Selection(String, String),
    AtelierItem(AtelierRef),
}

impl Content {
    /// One line, with the beginning of a long text.
    pub fn summary(&self) -> String {
        self.described(80)
    }

    pub fn whole_text(&self) -> String {
        self.described(usize::MAX)
    }

    fn described(&self, limit: usize) -> String {
        match self {
            Self::Empty => "(nothing routed to Stage)".to_owned(),
            Self::Document(document) => format!("Document: {}", document.name()),
            Self::Selection(text, source) => {
                format!("Selection from {source}: \"{}\"", text.chars().take(limit).collect::<String>())
            }
            Self::AtelierItem(item) => format!("{} item: {}", item.item_kind.badge(), item.display_label()),
        }
    }

    /// The thing as an undo notice names it.
    pub fn notice_name(&self) -> String {
        match self {
            Self::Empty => "nothing".to_owned(),
            Self::Document(document) if document.title.trim().is_empty() => format!("document {}", document.id),
            Self::Document(document) => format!("the document \"{}\"", document.title),
            Self::Selection(text, _) => {
                let beginning: String = text.chars().take(40).collect();
                let more = if text.chars().nth(40).is_some() { "..." } else { "" };
                format!("the text \"{beginning}{more}\"")
            }
            Self::AtelierItem(item) => format!("\"{}\"", item.display_label()),
        }
    }

    pub fn is_some(&self) -> bool {
        !matches!(self, Self::Empty)
    }

    /// The name of the kind in the flight recorder.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Empty => "empty",
            Self::Document(_) => "document",
            Self::Selection(..) => "selection",
            Self::AtelierItem(_) => "atelier_item",
        }
    }

    pub fn capture(&self, action: Option<&str>) -> Result<Capture, Refused> {
        let action = action
            .filter(|action| !action.trim().is_empty() && action.len() <= 200)
            .ok_or_else(|| Refused::Other("send the content to Stage again; it came without the id of an action".to_owned()))?;
        let json = |value: Result<Vec<u8>, serde_json::Error>| value.map_err(|error| Refused::Other(error.to_string()));
        let (kind, content_type, bytes, source) = match self {
            Self::Empty => return Err(Refused::Other("there is nothing on Stage".to_owned())),
            Self::Document(document) => {
                let (content_type, bytes) = match &document.content {
                    Some(content) => ("application/json", json(serde_json::to_vec(content))?),
                    None => ("text/plain; charset=utf-8", document.id.clone().into_bytes()),
                };
                ("document", content_type, bytes, format!("note://{}", document.id))
            }
            Self::Selection(text, source) => {
                let kind = if source.starts_with("node://") { "canvas_node" } else { "selection" };
                (kind, "text/plain; charset=utf-8", text.clone().into_bytes(), source.clone())
            }
            Self::AtelierItem(item) => {
                ("atelier_item", "application/json", json(serde_json::to_vec(item))?, format!("atelier://{}", item.item_id))
            }
        };
        match bytes.len() {
            0 => Err(Refused::Other("there is nothing on Stage".to_owned())),
            size if size > MAX_BYTES => {
                Err(Refused::Other(format!("the content is {size} bytes; a capture holds at most {MAX_BYTES}")))
            }
            _ => Ok(Capture { action: action.to_owned(), kind, label: self.summary(), content_type, bytes, source }),
        }
    }
}

/// The exact bytes to keep, for one action. The same action with the same bytes gives the same capture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Capture {
    pub action: String,
    pub kind: &'static str,
    pub label: String,
    pub content_type: &'static str,
    pub bytes: Vec<u8>,
    pub source: String,
}

/// Why there is no capture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refused {
    /// The backend does not know this route.
    NoRoute(String),
    /// The capture came without the checksum or the record that prove what it is.
    NoProof,
    Other(String),
}
