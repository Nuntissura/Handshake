//! Stage: what was sent to it, and the capture of it that goes back into a note or a canvas.

mod content;
mod embed;
mod record;

pub use content::{Capture, Content, Document, Refused, MAX_BYTES};
pub use embed::{Act, Answer, Artifact, Ask, Captured, Embed, Embedded, Inputs, Status, Target, Update};
pub use record::{Receipt, Record};

/// What Stage shows. Undo of sending puts the whole of it back.
#[derive(Debug, Clone)]
pub struct Stage<R> {
    pub content: Content,
    /// The action that brought the content. The capture of it carries the same id.
    pub action: Option<String>,
    pub error: Option<String>,
    /// What could not be sent because something else was on its way. The person may send it again.
    pub again: Option<R>,
}

impl<R> Default for Stage<R> {
    fn default() -> Self {
        Self { content: Content::Empty, action: None, error: None, again: None }
    }
}

impl<R> Stage<R> {
    pub fn show(&mut self, content: Content, action: Option<String>) {
        self.content = content;
        self.action = action;
        // Another one that was refused meanwhile stays, with its reason.
        if self.again.is_none() {
            self.error = None;
        }
    }

    pub fn fail(&mut self, error: impl Into<String>) {
        *self = Self { error: Some(error.into()), ..Self::default() };
    }

    pub fn refuse(&mut self, route: R) {
        self.fail("Route to Stage is busy; the request was retained. Use Retry Route to Stage.");
        self.again = Some(route);
    }

    pub fn summary(&self) -> String {
        self.error.clone().unwrap_or_else(|| self.content.summary())
    }
}
