//! Notes load bookkeeping and save decisions. The host owns the authenticated client,
//! document owner, admission tokens, managers and all document contents.

use std::collections::HashMap;

/// (pane id, document id). Two panes may display the same document.
pub type View = (String, String);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadFailure {
    pub generation: u64,
    pub document_id: String,
    pub message: String,
}

#[derive(Debug, Clone, Default)]
pub struct Load {
    pub workspace_id: String,
    pub loading_generation: Option<u64>,
    pub completed_generation: Option<u64>,
    pub loaded_version: Option<u64>,
    pub failure: Option<LoadFailure>,
    finishing_generation: Option<u64>,
}

impl Load {
    fn occupied(&self) -> bool {
        self.loaded_version.is_some() || self.loading_generation.is_some() || self.failure.is_some()
    }
}

#[derive(Default)]
pub struct Notes {
    workspace: String,
    generation: u64,
    loads: HashMap<View, Load>,
    last_attempt: Option<u64>,
}

pub struct Visible<'a> {
    pub view: &'a View,
    pub restoring: bool,
    pub ready: bool,
}

/// Host clears mismatched save, draft and properties contexts before returning this.
pub struct Preparation {
    frame: u64,
    more_visible: bool,
    view: View,
    workspace: String,
    generation: u64,
}

impl Preparation {
    pub fn view(&self) -> &View {
        &self.view
    }
}

/// Correlation data only. Keep the actual owner token alongside the delivery.
pub struct Request {
    view: View,
    workspace: String,
    generation: u64,
    direct: bool,
}

impl Request {
    pub fn view(&self) -> &View {
        &self.view
    }

    pub fn workspace(&self) -> &str {
        &self.workspace
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }
}

/// Read these from the original owner token. The host must still submit that token
/// to the owner, which checks its private request, context and view incarnation.
pub struct TokenIdentity<'a> {
    pub pane: &'a str,
    pub document: &'a str,
    pub generation: u64,
}

pub struct Installation(Request);

pub struct Completion(Request);

impl Completion {
    pub fn view(&self) -> &View {
        self.0.view()
    }
}

pub struct Rejection {
    request: Request,
    message: String,
}

impl Installation {
    /// Runtime loss, parsing failure or manager binding rejection.
    pub fn reject(self, message: String) -> Rejection {
        Rejection { request: self.0, message }
    }
}

impl Rejection {
    pub fn message(&self) -> &str {
        &self.message
    }
}

pub enum Event<'a> {
    Workspace(&'a str),
    /// Invalidate outstanding loads even when the workspace stays the same.
    Rebind,
    /// The host has closed the last tab for this exact pane and document.
    Retire(&'a View),
    /// Replace the load for an injected delivery without scheduling a GET.
    InjectQueuedForTest(View),
    /// After clearing the pending reference and capturing any ready draft context.
    Reopen(&'a View),
    /// Drain deliveries in FIFO order before offering the visible views. A snapshot
    /// leaves the host queue untouched and never schedules a request.
    Visible { views: &'a [Visible<'a>], snapshot: bool },
    Prepared { preparation: Preparation, runtime_bound: bool },
    /// A synchronous installation already has a body. It does not schedule a GET.
    Direct(&'a View),
    BeginFailed { request: Request, message: String },
    Delivery {
        request: Request,
        active_workspace: &'a str,
        token: TokenIdentity<'a>,
        returned_id: Result<&'a str, String>,
    },
    /// Only inside the owner's admitted failure or rejected initialization callback.
    FailureAdmitted(Rejection),
    /// Only after owner installation and mark_view_ready. Use the canonical gate's
    /// known server version, not the version from the incoming response.
    Installed {
        installation: Installation,
        known_server_version: u64,
    },
    ReferenceFinished(Completion),
}

pub enum Effect {
    None,
    /// Clear references, code bindings, pending block saves, new notes and queued
    /// deliveries, then bind the document store to the new workspace.
    WorkspaceChanged,
    /// Mark this exact view loading and remove only its queued deliveries.
    /// Offer the refreshed visible views after invalidation.
    Reload(View),
    /// An eligible view was deferred by the one-attempt frame limit.
    NextVisible,
    Prepare(Preparation),
    /// Update matching graph navigation, bind the owner and start one authenticated GET.
    Begin { request: Request, more_visible: bool },
    BeginDirect(Request),
    QueuedForTest(Request),
    /// Fail a matching pending graph open without starting an owner request.
    NoRuntime { view: View, failure: LoadFailure, more_visible: bool },
    /// Submit the original owner token for failure admission or installation.
    AdmitFailure(Rejection),
    TryInstall(Installation),
    /// Resolve any pending reference immediately, then return this ticket.
    FinishReference(Completion),
    Damage(Damage),
}

impl Effect {
    /// Coalesce into one fresh Visible pass next frame, before starting I/O
    /// or handling a failure. Never wait for the first pane to deliver.
    pub fn needs_next_visible(&self) -> bool {
        matches!(self,
            Self::NextVisible
            | Self::Begin { more_visible: true, .. }
            | Self::NoRuntime { more_visible: true, .. }
        )
    }
}

pub enum Damage {
    Failed,
    Ready,
}

impl Notes {
    pub fn load(&self, view: &View) -> Option<&Load> {
        self.loads.get(view)
    }

    pub fn failure_for_document(&self, document_id: &str) -> Option<&LoadFailure> {
        self.loads.iter().find_map(|((_, id), load)| {
            (id == document_id).then_some(load.failure.as_ref()).flatten()
        })
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    fn eligible(&self, view: &View) -> bool {
        !self.loads.get(view).is_some_and(Load::occupied)
    }

    fn current(&self, request: &Request) -> bool {
        if self.workspace != request.workspace {
            return false;
        }
        if request.direct {
            return self.generation == request.generation;
        }
        self.loads.get(&request.view).is_some_and(|load| {
            load.workspace_id == request.workspace
                && load.loading_generation == Some(request.generation)
        })
    }

    fn begin(&mut self, view: View, direct: bool) -> Request {
        self.generation = self.generation.wrapping_add(1);
        if !direct {
            self.loads.insert(view.clone(), Load {
                workspace_id: self.workspace.clone(),
                loading_generation: Some(self.generation),
                ..Load::default()
            });
        }
        Request { view, workspace: self.workspace.clone(), generation: self.generation, direct }
    }

    /// Supply the monotonic frame number as now. Offer views on visibility changes,
    /// explicit retries, load completions and a requested next visible pass.
    #[must_use]
    pub fn update(&mut self, now: u64, event: Event<'_>) -> Effect {
        match event {
            Event::Workspace(workspace) => {
                if self.workspace == workspace {
                    return Effect::None;
                }
                self.workspace = workspace.to_owned();
                self.generation = self.generation.wrapping_add(1);
                self.loads.clear();
                Effect::WorkspaceChanged
            }
            Event::Rebind => {
                self.generation = self.generation.wrapping_add(1);
                self.loads.clear();
                Effect::None
            }
            Event::Retire(view) => {
                self.loads.remove(view);
                Effect::None
            }
            Event::InjectQueuedForTest(view) => Effect::QueuedForTest(self.begin(view, false)),
            Event::Reopen(view) => {
                self.generation = self.generation.wrapping_add(1);
                self.loads.remove(view);
                Effect::Reload(view.clone())
            }
            Event::Visible { views, snapshot } => {
                if snapshot {
                    return Effect::None;
                }
                let mut eligible = views.iter().filter(|v| {
                    !v.restoring && !v.ready && self.eligible(v.view)
                });
                let Some(candidate) = eligible.next() else {
                    return Effect::None;
                };
                if self.last_attempt == Some(now) {
                    return Effect::NextVisible;
                }
                Effect::Prepare(Preparation {
                    frame: now,
                    more_visible: eligible.any(|other| other.view != candidate.view),
                    view: candidate.view.clone(),
                    workspace: self.workspace.clone(),
                    generation: self.generation,
                })
            }
            Event::Prepared { preparation, runtime_bound } => {
                let Preparation { frame, more_visible, view, workspace, generation } = preparation;
                if frame != now || workspace != self.workspace || generation != self.generation
                    || self.last_attempt == Some(now) || !self.eligible(&view)
                {
                    return Effect::None;
                }
                self.last_attempt = Some(now);
                if !runtime_bound {
                    let failure = LoadFailure {
                        generation,
                        document_id: view.1.clone(),
                        message: "Notes document load blocked: no runtime handle is bound.".to_owned(),
                    };
                    let load = self.loads.entry(view.clone()).or_default();
                    load.completed_generation = None;
                    load.loaded_version = None;
                    load.failure = Some(failure.clone());
                    return Effect::NoRuntime { view, failure, more_visible };
                }
                Effect::Begin { request: self.begin(view, false), more_visible }
            }
            Event::Direct(view) => Effect::BeginDirect(self.begin(view.clone(), true)),
            Event::BeginFailed { request, message } => {
                if request.direct || !self.current(&request) {
                    return Effect::None;
                }
                self.fail(Rejection { request, message })
            }
            Event::Delivery { request, active_workspace, token, returned_id } => {
                if !self.current(&request) || request.workspace != active_workspace
                    || request.generation != token.generation || request.view.0 != token.pane
                    || request.view.1 != token.document
                {
                    return Effect::None;
                }
                let message = match returned_id {
                    Ok(id) if id == request.view.1 => return Effect::TryInstall(Installation(request)),
                    Ok(id) => format!(
                        "Notes document load rejected: requested {}, backend returned {id}.",
                        request.view.1,
                    ),
                    Err(message) => message,
                };
                Effect::AdmitFailure(Rejection { request, message })
            }
            Event::FailureAdmitted(rejection) => {
                if !self.current(&rejection.request) {
                    return Effect::None;
                }
                self.fail(rejection)
            }
            Event::Installed { installation, known_server_version } => {
                let request = installation.0;
                if !self.current(&request) {
                    return Effect::None;
                }
                let load = self.loads.entry(request.view.clone()).or_default();
                load.workspace_id = request.workspace.clone();
                load.loaded_version = Some(known_server_version);
                load.loading_generation = None;
                load.failure = None;
                load.finishing_generation = Some(request.generation);
                Effect::FinishReference(Completion(request))
            }
            Event::ReferenceFinished(Completion(request)) => {
                let Some(load) = self.loads.get_mut(&request.view) else {
                    return Effect::None;
                };
                if load.workspace_id != request.workspace
                    || load.finishing_generation != Some(request.generation)
                {
                    return Effect::None;
                }
                load.finishing_generation = None;
                if !request.direct {
                    load.completed_generation = Some(request.generation);
                }
                Effect::Damage(Damage::Ready)
            }
        }
    }

    fn fail(&mut self, rejection: Rejection) -> Effect {
        let Rejection { request, message } = rejection;
        let failure = LoadFailure {
            generation: request.generation,
            document_id: request.view.1.clone(),
            message,
        };
        self.loads.insert(request.view, Load {
            workspace_id: request.workspace,
            failure: Some(failure),
            ..Load::default()
        });
        Effect::Damage(Damage::Failed)
    }
}

/// Save decisions are evaluated against the current owner. No manager or content
/// is cached here, and a request is never evidence of a committed save.
pub enum SaveRoute<'a> {
    FirstSave(Option<&'a View>),
    Publish { view: &'a View, version_hint: Option<u64> },
}

impl Notes {
    /// Consult other mounted states lazily, in host order (save before properties).
    pub fn save_route<'a>(
        &self,
        view: Option<&'a View>,
        is_new: impl FnOnce(&str) -> bool,
        mounted_version: impl FnOnce(&str) -> Option<u64>,
    ) -> SaveRoute<'a> {
        let Some(stored) = view.filter(|key| !is_new(&key.1)) else {
            return SaveRoute::FirstSave(view);
        };
        let version_hint = self.loads.iter().find_map(|((_, id), load)| {
            (id == &stored.1).then_some(load.loaded_version).flatten()
        }).or_else(|| mounted_version(&stored.1));
        SaveRoute::Publish { view: stored, version_hint }
    }
}

pub enum SaveAction {
    NotLoaded,
    /// Snapshot canonical content and install both managers under the owner's
    /// save gate. Request only after successful installation and mount dispatch.
    InstallThenRequest(u64),
    Request,
}

pub struct SavePlan {
    /// Apply this before acting on the version check, including NotLoaded.
    pub clear_managers: bool,
    pub action: SaveAction,
}

/// Call under the canonical state lock after publishing the chosen view. The host
/// reads the manager version before it clears a mismatched manager pair.
pub fn save_plan(
    document: &str,
    version_hint: Option<u64>,
    save: Option<(&str, u64)>,
    draft_document: Option<&str>,
) -> SavePlan {
    let version = save.map(|(_, version)| version).or(version_hint);
    let clear_managers = save.is_some_and(|(id, _)| id != document)
        || draft_document.is_some_and(|id| id != document);
    let action = match version {
        None => SaveAction::NotLoaded,
        Some(version) if clear_managers || save.is_none() => SaveAction::InstallThenRequest(version),
        Some(_) => SaveAction::Request,
    };
    SavePlan { clear_managers, action }
}

/// Borrowed inputs from the live SaveManager. Missing server content is the
/// host's JSON null, distinct from a missing conflict.
pub enum ConflictInput<'a, T> {
    Conflict { server: Option<&'a T>, local: &'a T },
    ConfirmKeepYours { server: Option<&'a T>, local: &'a T },
    OtherOrAbsent,
}

pub enum DiffEffect<'a, T> {
    Clear,
    Open { server: &'a T, local: &'a T },
}

pub fn conflict_diff<'a, T>(input: ConflictInput<'a, T>, null: &'a T) -> DiffEffect<'a, T> {
    match input {
        ConflictInput::Conflict { server, local }
        | ConflictInput::ConfirmKeepYours { server, local } => DiffEffect::Open {
            server: server.unwrap_or(null),
            local,
        },
        ConflictInput::OtherOrAbsent => DiffEffect::Clear,
    }
}
