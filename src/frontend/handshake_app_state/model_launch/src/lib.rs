//! Creating the job of a model session in the folder of a workspace. That the job exists does not say that the model
//! runs.

mod status;

pub use status::Status;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Provider {
    Local,
    Cloud,
}

impl Provider {
    pub const ALL: [Self; 2] = [Self::Local, Self::Cloud];

    /// The word in the request.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Cloud => "cloud",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Local => "Local",
            Self::Cloud => "Cloud",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Form {
    /// The workspace that was open when the form was opened; another one may be open by now.
    pub workspace: String,
    pub provider: Provider,
    pub folder: String,
    pub model: String,
    pub wrapper: String,
}

impl Form {
    fn new(workspace: String, folder: String) -> Self {
        Self { workspace, provider: Provider::Local, folder, model: String::new(), wrapper: "repo-folder-wrapper-v1".to_owned() }
    }

    /// What still has to be filled in, one thing at a time.
    pub fn missing(&self) -> Option<&'static str> {
        if self.folder.trim().is_empty() {
            Some("Fill in the workspace folder.")
        } else if self.model.trim().is_empty() {
            Some("Fill in the model.")
        } else if self.wrapper.trim().is_empty() {
            Some("Fill in the wrapper. The usual one is repo-folder-wrapper-v1.")
        } else {
            None
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Act {
    Open { workspace: String, folder: String },
    /// The workspace has no folder that can be used, so there is nothing to launch in.
    NoFolder { reason: String },
    /// The person chose another folder for the workspace; `Err` when it could not be read back.
    FolderChosen { workspace: String, folder: Result<String, String> },
    /// `session` is the new id under which the session can be found again.
    Launch { session: String },
    Close,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ask {
    pub session: String,
    pub form: Form,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Job {
    pub id: String,
    pub workflow: Option<String>,
    pub state: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answer {
    pub session: String,
    pub result: Result<Job, String>,
}

#[derive(Debug, Default)]
pub struct ModelLaunch {
    pub form: Option<Form>,
    status: Option<Status>,
    sending: Option<String>,
}

impl ModelLaunch {
    pub fn is_sending(&self) -> bool {
        self.sending.is_some()
    }

    pub fn can_launch(&self) -> bool {
        !self.is_sending() && self.form.as_ref().is_some_and(|form| form.missing().is_none())
    }

    /// What is now true about the launch, as a record that a model can search; nothing before the first use.
    pub fn record(&self) -> Option<String> {
        match self.status.as_ref()? {
            Status::Filling if self.can_launch() => Some("Model session: ready to issue POST /jobs".to_owned()),
            status => Some(status.to_string()),
        }
    }

    /// The same in plain words.
    pub fn plain(&self) -> Option<String> {
        Some(self.status.as_ref()?.plain(self.form.as_ref(), self.is_sending()))
    }

    pub fn update(&mut self, acts: Vec<Act>, answers: Vec<Answer>) -> Option<Ask> {
        for Answer { session, result } in answers {
            if self.sending.as_ref() != Some(&session) {
                continue;
            }
            self.sending = None;
            self.status = Some(match result {
                Ok(job) => Status::Created { session, job },
                Err(reason) => Status::Unconfirmed { session, reason },
            });
        }
        let mut ask = None;
        for act in acts {
            match act {
                Act::Open { workspace, folder } => {
                    self.form.get_or_insert_with(|| Form::new(workspace, folder));
                    self.status.get_or_insert(Status::Filling);
                }
                Act::NoFolder { reason } => self.status = Some(Status::NoFolder { reason }),
                Act::FolderChosen { workspace, folder } => {
                    self.status = Some(match folder {
                        Ok(folder) => Status::FolderSet { workspace, folder },
                        Err(reason) => Status::NoFolder { reason },
                    });
                }
                Act::Launch { session } if self.can_launch() => {
                    self.sending = Some(session.clone());
                    self.status = Some(Status::Sending { session: session.clone() });
                    ask = self.form.clone().map(|form| Ask { session, form });
                }
                Act::Launch { .. } => {}
                Act::Close => self.form = None,
            }
        }
        ask
    }
}
