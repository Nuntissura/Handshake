//! A capture of Stage, put into the note or on the canvas that the person came from.
//!
//! One capture at a time. In a note it counts only when the note is saved and the flight recorder has the entry about
//! it. That entry keeps its id until then, and no new capture starts before.

use std::time::{Duration, Instant};

use handshake_app_state_canvas::{Board, Created};

use crate::{Capture, Content, Receipt, Refused};

const ATTEMPTS: u32 = 3;
const PAUSE: Duration = Duration::from_millis(150);

/// Where a capture goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    Note { pane: String, document: String },
    Canvas { pane: String, canvas: String },
}

impl Target {
    pub fn pane(&self) -> &str {
        match self {
            Self::Note { pane, .. } | Self::Canvas { pane, .. } => pane,
        }
    }
}

/// A capture that the backend keeps and whose bytes were checked against its checksum.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Artifact {
    pub id: String,
    pub sha256: String,
    pub manifest: String,
    pub label: String,
}

#[derive(Debug, Clone)]
pub struct Captured {
    pub artifact: Artifact,
    /// The card on the canvas, when the target is one.
    pub card: Option<(Board, Created)>,
}

/// A capture in its place.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Embedded {
    pub artifact: Artifact,
    pub target: Target,
    pub workspace: String,
    pub action: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    Embedded { artifact_id: String, sha256: String, target_pane: String },
    /// In the note, and the note is being saved.
    Persisting { artifact_id: String, sha256: String, target_pane: String },
    /// Saved, but the flight recorder has no entry about it yet.
    LedgerPending { artifact_id: String, sha256: String, target_pane: String, event_id: String, error: String },
    EndpointAbsent { probed_path: String },
    ProvenanceMissing,
    TargetGone { pane_id: String },
    Busy,
    Failed(String),
}

impl Status {
    pub fn summary(&self) -> String {
        let short = |sha: &str| sha.chars().take(12).collect::<String>();
        match self {
            Self::Embedded { artifact_id, sha256, target_pane } => {
                format!("Embedded {artifact_id} into {target_pane} (sha256 {})", short(sha256))
            }
            Self::Persisting { artifact_id, sha256, target_pane } => {
                format!("Persisting {artifact_id} into {target_pane} (sha256 {})", short(sha256))
            }
            Self::LedgerPending { artifact_id, sha256, target_pane, event_id, error } => format!(
                "Document saved with {artifact_id} in {target_pane} (sha256 {}), but EventLedger receipt {event_id} is \
                 pending: {error}. Retry reuses this exact receipt.",
                short(sha256)
            ),
            Self::EndpointAbsent { probed_path } => {
                format!("Stage embed-back endpoint not present (probed {probed_path})")
            }
            Self::ProvenanceMissing => {
                "Embed-back refused: fetched capture has no SHA-256 / manifest provenance".to_owned()
            }
            Self::TargetGone { pane_id } => format!("Embed-back target pane '{pane_id}' is no longer live"),
            Self::Busy => "Embed-back rejected: another Stage capture is already in progress".to_owned(),
            Self::Failed(reason) => format!("Embed-back failed: {reason}"),
        }
    }
}

#[derive(Debug, Clone)]
pub enum Act<R> {
    /// The person goes to Stage from here.
    From(Target),
    /// Capture what is on Stage, or send the entry that is still missing in the flight recorder.
    Embed { content: Content, action: Option<String> },
    /// Something else is on Stage now.
    Shown,
    /// The note is saved with the capture in it. This is the entry about it.
    Saved(R),
    /// The note could not be saved. The capture is still in it, and a later save counts.
    SaveFailed(String),
    /// The capture is not in the note, or not any more.
    Lost(String),
}

#[derive(Debug, Clone)]
pub enum Ask<R> {
    Capture { workspace: String, capture: Capture, canvas: Option<String> },
    TakeBack { board: Board, created: Created, artifact: Artifact, action: String },
    /// Put the capture into the note and save it: the host answers with [`Act::Saved`], [`Act::SaveFailed`] or
    /// [`Act::Lost`].
    Insert(Embedded),
    Record(R),
}

#[derive(Debug)]
pub enum Answer {
    Captured(Result<Captured, Refused>),
    TakenBack(Result<(), String>),
    /// `again` when the same recorder may still take the entry.
    Recorded(Result<(), (String, bool)>),
}

pub struct Inputs<'a> {
    pub now: Instant,
    pub workspace: &'a str,
    /// Whether the note or the canvas is still open there.
    pub is_open: &'a dyn Fn(&Target) -> bool,
}

pub struct Update<R> {
    pub ask: Option<Ask<R>>,
    /// The capture is on its canvas.
    pub on_canvas: Option<Embedded>,
    pub wake: Option<Instant>,
    pub changed: bool,
}

#[derive(Debug)]
enum Phase<R> {
    Ready,
    /// With the number of the target, which changes when the person goes elsewhere.
    Capturing { target: Target, number: u64, workspace: String, action: String },
    TakingBack { pane: String },
    Saving { embedded: Embedded, number: u64 },
    Recording { embedded: Embedded, number: u64, receipt: R, attempt: u32, next: Option<Instant> },
    /// The recorder did not take the entry. The person can try again.
    Unrecorded { embedded: Embedded, number: u64, receipt: R, error: String },
}

#[derive(Debug)]
pub struct Embed<R> {
    target: Option<Target>,
    number: u64,
    workspace: String,
    phase: Phase<R>,
    status: Option<Status>,
}

impl<R> Default for Embed<R> {
    fn default() -> Self {
        Self { target: None, number: 0, workspace: String::new(), phase: Phase::Ready, status: None }
    }
}

impl<R: Receipt> Embed<R> {
    pub fn status(&self) -> Option<Status> {
        match &self.phase {
            Phase::Unrecorded { embedded, receipt, error, .. } if embedded.workspace == self.workspace => {
                Some(Status::LedgerPending {
                    artifact_id: embedded.artifact.id.clone(),
                    sha256: embedded.artifact.sha256.clone(),
                    target_pane: embedded.target.pane().to_owned(),
                    event_id: receipt.id().to_owned(),
                    error: error.clone(),
                })
            }
            _ => self.status.clone(),
        }
    }

    /// The note that is being saved with a capture in it.
    pub fn saving(&self) -> Option<&Embedded> {
        match &self.phase {
            Phase::Saving { embedded, .. } => Some(embedded),
            _ => None,
        }
    }

    pub fn is_unrecorded(&self) -> bool {
        matches!(self.phase, Phase::Unrecorded { .. })
    }

    pub fn update(&mut self, acts: Vec<Act<R>>, answer: Option<Answer>, inputs: &Inputs<'_>) -> Update<R> {
        let mut update = Update { ask: None, on_canvas: None, wake: None, changed: !acts.is_empty() || answer.is_some() };
        if self.workspace != inputs.workspace {
            self.workspace = inputs.workspace.to_owned();
            self.leave();
        }
        if self.target.as_ref().is_some_and(|target| !(inputs.is_open)(target)) {
            self.leave();
        }
        if let Some(answer) = answer {
            self.answered(answer, inputs, &mut update);
        }
        for act in acts {
            self.act(act, inputs, &mut update);
        }
        if let Phase::Recording { receipt, next, .. } = &mut self.phase {
            match *next {
                Some(at) if at <= inputs.now => {
                    *next = None;
                    update.ask = Some(Ask::Record(receipt.clone()));
                }
                at => update.wake = at,
            }
        }
        update
    }

    fn leave(&mut self) {
        if self.target.take().is_some() {
            self.number += 1;
        }
    }

    fn is_current(&self, number: u64, workspace: &str) -> bool {
        self.number == number && self.target.is_some() && self.workspace == workspace
    }

    fn act(&mut self, act: Act<R>, inputs: &Inputs<'_>, update: &mut Update<R>) {
        match act {
            Act::From(target) => {
                if self.target.as_ref() != Some(&target) {
                    self.target = Some(target);
                    self.number += 1;
                }
            }
            Act::Shown => self.status = None,
            Act::Embed { content, action } => self.embed(&content, action.as_deref(), inputs.now, update),
            Act::Saved(receipt) => {
                if let Phase::Saving { embedded, number } = std::mem::replace(&mut self.phase, Phase::Ready) {
                    self.phase = Phase::Recording { embedded, number, receipt, attempt: 1, next: Some(inputs.now) };
                }
            }
            Act::SaveFailed(reason) => {
                if matches!(self.phase, Phase::Saving { .. }) {
                    self.status = Some(Status::Failed(reason));
                }
            }
            Act::Lost(reason) => {
                if matches!(self.phase, Phase::Saving { .. }) {
                    self.phase = Phase::Ready;
                    self.status = Some(Status::Failed(reason));
                }
            }
        }
    }

    fn embed(&mut self, content: &Content, action: Option<&str>, now: Instant, update: &mut Update<R>) {
        self.phase = match std::mem::replace(&mut self.phase, Phase::Ready) {
            Phase::Ready => match self.begin(content, action) {
                Ok((phase, ask)) => {
                    self.status = None;
                    update.ask = Some(ask);
                    phase
                }
                Err(reason) => {
                    self.status = Some(Status::Failed(reason));
                    Phase::Ready
                }
            },
            Phase::Unrecorded { embedded, number, receipt, .. } if embedded.workspace == self.workspace => {
                self.status = None;
                Phase::Recording { embedded, number, receipt, attempt: 1, next: Some(now) }
            }
            Phase::Unrecorded { embedded, number, receipt, error } => {
                self.status = Some(Status::Failed(format!(
                    "the entry for the flight recorder about an earlier capture belongs to workspace '{}'; switch back \
                     before retrying",
                    embedded.workspace
                )));
                Phase::Unrecorded { embedded, number, receipt, error }
            }
            busy => {
                self.status = Some(Status::Busy);
                busy
            }
        };
    }

    fn begin(&self, content: &Content, action: Option<&str>) -> Result<(Phase<R>, Ask<R>), String> {
        let target = self
            .target
            .clone()
            .ok_or("Stage embed-back requires a live retained note or Canvas target")?;
        let capture = content.capture(action).map_err(|refused| match refused {
            Refused::Other(reason) => reason,
            other => format!("{other:?}"),
        })?;
        let canvas = match &target {
            Target::Canvas { canvas, .. } => Some(canvas.clone()),
            Target::Note { .. } => None,
        };
        let (workspace, action) = (self.workspace.clone(), capture.action.clone());
        let phase = Phase::Capturing { target, number: self.number, workspace: workspace.clone(), action };
        Ok((phase, Ask::Capture { workspace, capture, canvas }))
    }

    fn answered(&mut self, answer: Answer, inputs: &Inputs<'_>, update: &mut Update<R>) {
        self.phase = match (std::mem::replace(&mut self.phase, Phase::Ready), answer) {
            (Phase::Capturing { target, number, workspace, action }, Answer::Captured(captured)) => {
                let there = self.is_current(number, &workspace);
                self.captured(captured, target, there, workspace, action, update)
            }
            (Phase::TakingBack { pane }, Answer::TakenBack(taken)) => {
                self.status = Some(match taken {
                    Ok(()) => Status::TargetGone { pane_id: pane },
                    Err(error) => Status::Failed(format!(
                        "Stage target changed and stale Canvas placement cleanup failed: {error}"
                    )),
                });
                Phase::Ready
            }
            (Phase::Recording { embedded, number, receipt, attempt, next: None }, Answer::Recorded(recorded)) => {
                match recorded {
                    Ok(()) => {
                        if self.is_current(number, &embedded.workspace) {
                            self.status = Some(placed(&embedded));
                        }
                        Phase::Ready
                    }
                    Err((_, true)) if attempt < ATTEMPTS => {
                        let next = Some(inputs.now + PAUSE * attempt);
                        Phase::Recording { embedded, number, receipt, attempt: attempt + 1, next }
                    }
                    Err((error, _)) => Phase::Unrecorded { embedded, number, receipt, error },
                }
            }
            (phase, _) => phase,
        };
    }

    fn captured(
        &mut self,
        captured: Result<Captured, Refused>,
        target: Target,
        there: bool,
        workspace: String,
        action: String,
        update: &mut Update<R>,
    ) -> Phase<R> {
        if !there {
            let pane = target.pane().to_owned();
            if let Ok(Captured { artifact, card: Some((board, created)) }) = captured {
                if created.by_request {
                    update.ask = Some(Ask::TakeBack { board, created, artifact, action });
                    return Phase::TakingBack { pane };
                }
            }
            self.status = Some(Status::TargetGone { pane_id: pane });
            return Phase::Ready;
        }
        let Captured { artifact, .. } = match captured {
            Ok(captured) => captured,
            Err(refused) => {
                self.status = Some(match refused {
                    Refused::NoRoute(probed_path) => Status::EndpointAbsent { probed_path },
                    Refused::NoProof => Status::ProvenanceMissing,
                    Refused::Other(reason) => Status::Failed(reason),
                });
                return Phase::Ready;
            }
        };
        let embedded = Embedded { artifact, target, workspace, action };
        match embedded.target {
            Target::Canvas { .. } => {
                self.status = Some(placed(&embedded));
                update.on_canvas = Some(embedded);
                Phase::Ready
            }
            Target::Note { .. } => {
                self.status = Some(Status::Persisting {
                    artifact_id: embedded.artifact.id.clone(),
                    sha256: embedded.artifact.sha256.clone(),
                    target_pane: embedded.target.pane().to_owned(),
                });
                update.ask = Some(Ask::Insert(embedded.clone()));
                Phase::Saving { embedded, number: self.number }
            }
        }
    }
}

fn placed(embedded: &Embedded) -> Status {
    Status::Embedded {
        artifact_id: embedded.artifact.id.clone(),
        sha256: embedded.artifact.sha256.clone(),
        target_pane: embedded.target.pane().to_owned(),
    }
}
