//! Giving a note or a block another title.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Block,
    Document,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub kind: Kind,
    pub id: String,
    /// The backend refuses when it was changed after this.
    pub expected_updated_at: Option<String>,
}

impl Target {
    pub fn key(&self) -> String {
        let kind = match self.kind {
            Kind::Block => "loom-block",
            Kind::Document => "rich-document",
        };
        format!("{kind}:{}", self.id)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Act {
    Open { target: Target, title: String },
    Confirm,
    Cancel,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ask {
    pub number: u64,
    pub target: Target,
    pub title: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answer {
    pub number: u64,
    pub key: String,
    pub result: Result<(), String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Form {
    pub target: Target,
    pub title: String,
    pub error: Option<String>,
    sending: Option<u64>,
}

impl Form {
    pub fn is_sending(&self) -> bool {
        self.sending.is_some()
    }
}

#[derive(Debug, Default)]
pub struct Update {
    pub ask: Option<Ask>,
    /// An answer came, so the titles that are shown have to be read again. Also after a failure, because another title
    /// may be the reason, and after the form was closed, because that does not stop what was sent.
    pub reload: bool,
}

#[derive(Debug, Default)]
pub struct Rename {
    pub form: Option<Form>,
    count: u64,
}

impl Rename {
    pub fn update(&mut self, acts: Vec<Act>, answers: &[Answer]) -> Update {
        let mut update = Update { ask: None, reload: !answers.is_empty() };
        for answer in answers {
            let Some(form) = self.form.as_mut().filter(|form| form.sending == Some(answer.number)) else { continue };
            match &answer.result {
                Ok(()) => self.form = None,
                Err(error) => {
                    form.sending = None;
                    form.error = Some(error.clone());
                }
            }
        }
        for act in acts {
            match act {
                Act::Open { target, title } => self.form = Some(Form { target, title, error: None, sending: None }),
                Act::Cancel => self.form = None,
                Act::Confirm => update.ask = self.confirm().or(update.ask),
            }
        }
        update
    }

    fn confirm(&mut self) -> Option<Ask> {
        let form = self.form.as_mut().filter(|form| form.sending.is_none())?;
        let title = form.title.trim().to_owned();
        if title.is_empty() {
            form.error = Some("Title cannot be empty".to_owned());
            return None;
        }
        self.count += 1;
        form.error = None;
        form.sending = Some(self.count);
        Some(Ask { number: self.count, target: form.target.clone(), title })
    }
}
