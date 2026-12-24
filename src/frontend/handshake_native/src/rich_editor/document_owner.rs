use std::convert::Infallible;
use std::sync::{Arc, Mutex, Weak};

use handshake_rich_document_model::edit_state::{DocumentEditState, EditCommit, EditError};
use handshake_rich_document_model::history::UndoManager;
use handshake_rich_document_model::node::{BlockNode, Child};
use handshake_rich_editor_document_state::{DocumentSaveVersions, LoadEligibility, LoadRefusal};
pub use handshake_rich_editor_document_state::{DocumentIdentity, EditorSaveContext};
use serde_json::Value;
use thiserror::Error;
use uuid::Uuid;

use crate::local_account::AuthenticatedContext;
use crate::rich_editor::renderer::rich_editor_widget::RichEditorState;

/// A stored document may hold no block at all, and then the caret has no place and typed text is lost.
/// Every document that is installed for editing goes through here and gets one empty paragraph.
pub fn editable_document(mut document: BlockNode) -> BlockNode {
    if document.children.is_empty() {
        document.children.push(Child::Block(BlockNode::paragraph("")));
    }
    document
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum DocumentOwnerError {
    #[error("document owner is retired or its account session is inactive")]
    Unavailable,
    #[error("document owner context or edit revision changed")]
    StaleContext,
    #[error("document owner counter exhausted")]
    CounterExhausted,
    #[error("loaded document version is older than the known server version")]
    OlderServerVersion,
    #[error("document identity differs from the owner's bound document")]
    WrongDocument,
    #[error("initial load would replace unsaved document edits")]
    UnsavedChanges,
    #[error("document initialization was rejected")]
    InitializationRejected,
}

#[derive(Debug)]
pub enum DocumentOwnerEditError<E> {
    Owner(DocumentOwnerError),
    Mutation(E),
}

pub struct DocumentSaveSnapshot {
    content_json: Value,
    context: EditorSaveContext,
    document_identity: DocumentIdentity,
}

pub struct DocumentEditCandidate {
    owner: Arc<Mutex<OwnerState>>,
    context: EditorSaveContext,
    document: BlockNode,
    history: UndoManager,
    mutation_identity: Arc<()>,
}

impl DocumentEditCandidate {
    pub fn context(&self) -> EditorSaveContext { self.context }
    pub fn parts_mut(&mut self) -> (&mut BlockNode, &mut UndoManager) {
        (&mut self.document, &mut self.history)
    }
}

impl DocumentSaveSnapshot {
    pub fn content_json(&self) -> &Value {
        &self.content_json
    }

    pub fn context(&self) -> EditorSaveContext {
        self.context
    }

    pub fn document_identity(&self) -> &DocumentIdentity {
        &self.document_identity
    }

    pub fn into_parts(self) -> (Value, EditorSaveContext) {
        (self.content_json, self.context)
    }
}

pub struct RichDocumentLoadToken {
    owner: Arc<Mutex<OwnerState>>,
    context: EditorSaveContext,
    request_id: u64,
    document_id: String,
    pane_id: String,
    view_incarnation: Uuid,
    dispatch_generation: u64,
    observed_server_floor: u64,
}

impl RichDocumentLoadToken {
    pub fn document_id(&self) -> &str { &self.document_id }
    pub fn pane_id(&self) -> &str { &self.pane_id }
    pub fn view_incarnation(&self) -> Uuid { self.view_incarnation }
    pub fn dispatch_generation(&self) -> u64 { self.dispatch_generation }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DocumentLoadDisposition {
    Initialized,
    AlreadyLoaded,
}

#[derive(Clone)]
pub struct DocumentEditOwner {
    inner: Arc<Mutex<OwnerState>>,
    /// Names the undo history of this document, the same in every view of it.
    undo_key: Arc<str>,
    undo_view: UndoView,
}

/// The view an undo step of a document is applied through: it gets the caret.
pub(crate) type UndoView = Arc<Mutex<Weak<Mutex<RichEditorState>>>>;

#[derive(Clone)]
struct OwnerBinding {
    workspace_id: String,
    /// Empty while the document is new: it has a workspace and an account, and gets its id once.
    document_id: String,
    endpoint: String,
    runtime_id: Option<tokio::runtime::Id>,
    authentication: Option<Arc<AuthenticatedContext>>,
}

#[derive(Clone)]
struct OwnerState {
    edits: DocumentEditState,
    incarnation: Uuid,
    generation: u64,
    retired: bool,
    binding: Option<OwnerBinding>,
    versions: DocumentSaveVersions,
    load_request_id: u64,
    loaded: bool,
    mutation_identity: Arc<()>,
}

impl OwnerBinding {
    fn identity(&self, incarnation: Uuid) -> Option<DocumentIdentity> {
        (!self.document_id.is_empty()).then(|| DocumentIdentity::new(
            self.workspace_id.clone(), self.document_id.clone(), incarnation,
        ))
    }
}

impl OwnerState {
    /// `None` without a binding and for a new document, which nothing can save, load or recover by id.
    fn document_identity(&self) -> Option<DocumentIdentity> {
        self.binding.as_ref().and_then(|binding| binding.identity(self.incarnation))
    }

    fn current_context(&self) -> Option<EditorSaveContext> {
        if self.retired
            || self.binding.as_ref().is_some_and(|binding| {
                binding
                    .authentication
                    .as_ref()
                    .is_some_and(|authentication| !authentication.is_active())
            })
        {
            return None;
        }
        Some(EditorSaveContext {
            document_incarnation: self.incarnation,
            context_generation: self.generation,
            edit_revision: self.edits.edit_revision(),
        })
    }
}

pub struct DocumentSaveGate<'a> {
    state: &'a mut OwnerState,
}

impl DocumentSaveGate<'_> {
    pub fn document(&self) -> &BlockNode {
        self.state.edits.document()
    }

    pub fn current_context(&self) -> Option<EditorSaveContext> {
        self.state.current_context()
    }

    pub fn document_identity(&self) -> Option<DocumentIdentity> {
        self.state.document_identity()
    }

    pub fn known_server_version(&self) -> u64 {
        self.state.versions.known_server_version()
    }

    pub fn document_is_loaded(&self) -> bool {
        self.state.loaded
    }

    pub fn is_dirty(&self) -> bool {
        self.state.versions.is_dirty(self.state.edits.edit_revision())
    }

    pub fn observe_server_version(&mut self, expected: EditorSaveContext, version: u64) -> Result<(), DocumentOwnerError> {
        if self.current_context() != Some(expected) { return Err(DocumentOwnerError::StaleContext) }
        if !self.state.versions.observe_server_version(version) { return Err(DocumentOwnerError::OlderServerVersion) }
        Ok(())
    }

    pub fn accept_server_document(
        &mut self,
        expected: EditorSaveContext,
        document: BlockNode,
        server_version: u64,
    ) -> Result<EditorSaveContext, DocumentOwnerError> {
        if self.current_context() != Some(expected) { return Err(DocumentOwnerError::StaleContext) }
        if server_version < self.state.versions.known_server_version() { return Err(DocumentOwnerError::OlderServerVersion) }
        self.state.edits.edit(expected.edit_revision, |candidate, history| {
            *candidate = document;
            *history = UndoManager::new();
            Ok::<_, Infallible>(())
        }).map_err(|error| match error {
            EditError::StaleRevision => DocumentOwnerError::StaleContext,
            EditError::RevisionOverflow => DocumentOwnerError::CounterExhausted,
            EditError::Mutation(never) => match never {},
        })?;
        let edit_revision = self.state.edits.edit_revision();
        if !self.state.versions.record_server_document(edit_revision, server_version) {
            return Err(DocumentOwnerError::OlderServerVersion);
        }
        self.state.loaded = true;
        self.state.mutation_identity = Arc::new(());
        self.current_context().ok_or(DocumentOwnerError::Unavailable)
    }

    pub fn record_save_commit(&mut self, saved: EditorSaveContext, server_version: u64) -> bool {
        let Some(current) = self.current_context() else { return false };
        self.state.versions.record_save_commit(saved, current, server_version)
    }
}

impl DocumentEditOwner {
    pub fn new(document: BlockNode) -> Self {
        Self {
            undo_key: Arc::from(format!("note-document:{}", Uuid::now_v7())),
            undo_view: UndoView::default(),
            inner: Arc::new(Mutex::new(OwnerState {
                edits: DocumentEditState::new(document),
                incarnation: Uuid::now_v7(),
                generation: 0,
                retired: false,
                binding: None,
                versions: DocumentSaveVersions::default(),
                load_request_id: 0,
                loaded: false,
                mutation_identity: Arc::new(()),
            })),
        }
    }

    /// Read-only authority check for an additional mounted view. Never rebinds an owner.
    pub fn has_active_binding(&self, workspace_id: &str, endpoint: &str,
        authentication: &Arc<AuthenticatedContext>) -> bool {
        let state = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        authentication.is_active() && state.current_context().is_some()
            && state.binding.as_ref().is_some_and(|binding| {
                binding.workspace_id == workspace_id && binding.endpoint == endpoint
                    && binding.authentication.as_ref().is_some_and(|bound| Arc::ptr_eq(bound, authentication))
            })
    }

    pub(crate) fn undo_key(&self) -> Arc<str> {
        Arc::clone(&self.undo_key)
    }

    pub(crate) fn undo_view(&self) -> &UndoView {
        &self.undo_view
    }

    /// Undo goes through the view with the keyboard, else through any view that is still open.
    pub(crate) fn offer_undo_view(&self, view: &Arc<Mutex<RichEditorState>>, has_keyboard: bool) {
        let mut current = self.undo_view.lock().unwrap_or_else(|error| error.into_inner());
        if has_keyboard || current.strong_count() == 0 {
            *current = Arc::downgrade(view);
        }
    }

    pub fn same_owner(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }

    pub fn document_identity(&self) -> Option<DocumentIdentity> {
        self.with_save_gate(|gate| gate.document_identity())
    }

    /// Whether this is a new document: bound to its workspace, but not stored on the server yet.
    pub fn is_new_document(&self) -> bool {
        let state = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        !state.retired && state.binding.as_ref().is_some_and(|binding| binding.document_id.is_empty())
    }

    /// Whether the document was changed since it was loaded, saved or, for a new one, opened.
    pub fn is_dirty(&self) -> bool {
        self.with_save_gate(|gate| gate.is_dirty())
    }

    /// The server created the document of this new note from the text at `saved`: the note gets its id and its
    /// version for good. Edits made since then stay, as unsaved edits. Returns whether there are none.
    pub fn accept_created_document(
        &self,
        saved: EditorSaveContext,
        document_id: &str,
        server_version: u64,
    ) -> Result<bool, DocumentOwnerError> {
        let mut state = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        let current = state.current_context().ok_or(DocumentOwnerError::Unavailable)?;
        if current.document_incarnation != saved.document_incarnation {
            return Err(DocumentOwnerError::StaleContext);
        }
        let generation = state.generation.checked_add(1).ok_or(DocumentOwnerError::CounterExhausted)?;
        match state.binding.as_mut() {
            Some(binding) if binding.document_id.is_empty() && !document_id.is_empty() => {
                binding.document_id = document_id.to_owned();
            }
            _ => return Err(DocumentOwnerError::WrongDocument),
        }
        // The account binding may have been renewed in between; the text it saved is the same.
        let saved = EditorSaveContext { context_generation: current.context_generation, ..saved };
        let clean = state.versions.record_save_commit(saved, current, server_version);
        state.generation = generation;
        state.loaded = true;
        Ok(clean)
    }

    pub fn prepare_edit(&self) -> Result<DocumentEditCandidate, DocumentOwnerError> {
        let state = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        let context = state.current_context().ok_or(DocumentOwnerError::Unavailable)?;
        Ok(DocumentEditCandidate {
            owner: Arc::clone(&self.inner), context,
            document: state.edits.document().clone(), history: state.edits.history().clone(),
            mutation_identity: Arc::clone(&state.mutation_identity),
        })
    }

    pub fn commit_edit(&self, candidate: DocumentEditCandidate) -> Result<EditCommit<()>, DocumentOwnerError> {
        if !Arc::ptr_eq(&self.inner, &candidate.owner) { return Err(DocumentOwnerError::StaleContext) }
        let mut state = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        if state.current_context() != Some(candidate.context)
            || !Arc::ptr_eq(&state.mutation_identity, &candidate.mutation_identity)
        { return Err(DocumentOwnerError::StaleContext) }
        let commit = state.edits.edit(candidate.context.edit_revision, |document, history| {
            *document = candidate.document;
            *history = candidate.history;
            Ok::<_, Infallible>(())
        }).map_err(|error| match error {
            EditError::StaleRevision => DocumentOwnerError::StaleContext,
            EditError::RevisionOverflow => DocumentOwnerError::CounterExhausted,
            EditError::Mutation(never) => match never {},
        })?;
        state.mutation_identity = Arc::new(());
        Ok(commit)
    }

    pub fn current_context(&self) -> Result<EditorSaveContext, DocumentOwnerError> {
        self.inner.lock().unwrap_or_else(|error| error.into_inner())
            .current_context().ok_or(DocumentOwnerError::Unavailable)
    }

    pub fn document_snapshot(&self) -> Result<BlockNode, DocumentOwnerError> {
        let state = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        state.current_context().ok_or(DocumentOwnerError::Unavailable)?;
        Ok(state.edits.document().clone())
    }

    pub fn with_document<R>(&self, read: impl FnOnce(&BlockNode) -> R) -> Result<R, DocumentOwnerError> {
        let state = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        state.current_context().ok_or(DocumentOwnerError::Unavailable)?;
        Ok(read(state.edits.document()))
    }

    pub fn history_snapshot(&self) -> Result<UndoManager, DocumentOwnerError> {
        let state = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        state.current_context().ok_or(DocumentOwnerError::Unavailable)?;
        Ok(state.edits.history().clone())
    }

    pub fn edit<R, E>(
        &self,
        expected: EditorSaveContext,
        mutate: impl FnOnce(&mut BlockNode, &mut UndoManager) -> Result<R, E>,
    ) -> Result<EditCommit<R>, DocumentOwnerEditError<E>> {
        let mut state = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        let current = state.current_context()
            .ok_or(DocumentOwnerEditError::Owner(DocumentOwnerError::Unavailable))?;
        if current != expected {
            return Err(DocumentOwnerEditError::Owner(DocumentOwnerError::StaleContext));
        }
        let commit = state.edits.edit(expected.edit_revision, mutate).map_err(|error| match error {
            EditError::StaleRevision => DocumentOwnerEditError::Owner(DocumentOwnerError::StaleContext),
            EditError::RevisionOverflow => DocumentOwnerEditError::Owner(DocumentOwnerError::CounterExhausted),
            EditError::Mutation(error) => DocumentOwnerEditError::Mutation(error),
        })?;
        state.mutation_identity = Arc::new(());
        Ok(commit)
    }

    pub fn save_snapshot(&self) -> Result<DocumentSaveSnapshot, DocumentOwnerError> {
        let state = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        let context = state.current_context().ok_or(DocumentOwnerError::Unavailable)?;
        let document_identity = state.document_identity().ok_or(DocumentOwnerError::WrongDocument)?;
        Ok(DocumentSaveSnapshot {
            content_json: handshake_rich_document_model::doc_json::to_content_json_value(state.edits.document()),
            context,
            document_identity,
        })
    }

    pub fn with_save_gate<R>(&self, apply: impl FnOnce(&mut DocumentSaveGate<'_>) -> R) -> R {
        let mut state = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        apply(&mut DocumentSaveGate { state: &mut state })
    }

    /// Binds the owner to its workspace, endpoint, runtime and account. An empty `document_id` binds a new
    /// document; the first non-empty id then names it for good. Any other change of workspace or document is
    /// refused.
    pub fn bind_context(
        &self,
        workspace_id: &str,
        document_id: &str,
        endpoint: &str,
        runtime: Option<&tokio::runtime::Handle>,
        authentication: Option<Arc<AuthenticatedContext>>,
    ) -> Result<bool, DocumentOwnerError> {
        let mut state = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        if state.retired { return Err(DocumentOwnerError::Unavailable) }
        if workspace_id.is_empty() {
            return Err(DocumentOwnerError::WrongDocument);
        }
        if state.binding.as_ref().is_some_and(|binding| binding.workspace_id != workspace_id
            || (binding.document_id != document_id && !binding.document_id.is_empty()))
        {
            return Err(DocumentOwnerError::WrongDocument);
        }
        let runtime_id = runtime.map(tokio::runtime::Handle::id);
        let same = state.binding.as_ref().is_some_and(|binding| {
            binding.workspace_id == workspace_id && binding.document_id == document_id
                && binding.endpoint == endpoint && binding.runtime_id == runtime_id
                && match (&binding.authentication, &authentication) {
                    (Some(left), Some(right)) => Arc::ptr_eq(left, right)
                        && left.account_id == right.account_id && left.principal_id == right.principal_id
                        && left.session_id == right.session_id && left.access_space_id == right.access_space_id,
                    (None, None) => true,
                    _ => false,
                }
        });
        if same { return Ok(false) }
        state.generation = state.generation.checked_add(1).ok_or(DocumentOwnerError::CounterExhausted)?;
        state.binding = Some(OwnerBinding {
            workspace_id: workspace_id.to_owned(), document_id: document_id.to_owned(),
            endpoint: endpoint.to_owned(), runtime_id, authentication,
        });
        Ok(true)
    }

    pub fn invalidate(&self) {
        self.inner.lock().unwrap_or_else(|error| error.into_inner()).retired = true;
    }

    pub fn advance_context(&self) -> Result<EditorSaveContext, DocumentOwnerError> {
        let mut state = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        state.current_context().ok_or(DocumentOwnerError::Unavailable)?;
        state.generation = state.generation.checked_add(1).ok_or(DocumentOwnerError::CounterExhausted)?;
        state.current_context().ok_or(DocumentOwnerError::Unavailable)
    }

    pub fn begin_load(&self, pane_id: &str, view_incarnation: Uuid, dispatch_generation: u64) -> Result<RichDocumentLoadToken, DocumentOwnerError> {
        let mut state = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        let context = state.current_context().ok_or(DocumentOwnerError::Unavailable)?;
        state.load_request_id = state.load_request_id.checked_add(1).ok_or(DocumentOwnerError::CounterExhausted)?;
        let document_id = state.document_identity().ok_or(DocumentOwnerError::WrongDocument)?.document_id().to_owned();
        Ok(RichDocumentLoadToken {
            owner: Arc::clone(&self.inner), context, request_id: state.load_request_id,
            document_id, pane_id: pane_id.to_owned(), view_incarnation, dispatch_generation,
            observed_server_floor: state.versions.known_server_version(),
        })
    }

    pub fn apply_loaded_document<R>(
        &self,
        token: RichDocumentLoadToken,
        document: BlockNode,
        server_version: u64,
        install: impl FnOnce(&mut DocumentSaveGate<'_>, DocumentLoadDisposition) -> Result<R, DocumentOwnerError>,
    ) -> Result<R, DocumentOwnerError> {
        if !Arc::ptr_eq(&self.inner, &token.owner) { return Err(DocumentOwnerError::StaleContext) }
        let mut state = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        if state.current_context() != Some(token.context) || state.load_request_id != token.request_id {
            return Err(DocumentOwnerError::StaleContext);
        }
        match state.versions.load_eligibility(
            server_version, token.observed_server_floor, state.loaded, state.edits.edit_revision(),
        ) {
            Ok(LoadEligibility::MayInitialize) => {}
            Ok(LoadEligibility::KeepExisting) => {
                return install(&mut DocumentSaveGate { state: &mut state }, DocumentLoadDisposition::AlreadyLoaded);
            }
            Err(LoadRefusal::OlderServerVersion) => return Err(DocumentOwnerError::OlderServerVersion),
            Err(LoadRefusal::UnsavedChanges) => return Err(DocumentOwnerError::UnsavedChanges),
        }
        let next_generation = state.generation.checked_add(1).ok_or(DocumentOwnerError::CounterExhausted)?;
        let before_install = state.clone();
        state.edits.edit(token.context.edit_revision, |candidate, history| {
            *candidate = document;
            *history = UndoManager::new();
            Ok::<_, Infallible>(())
        }).map_err(|error| match error {
            EditError::StaleRevision => DocumentOwnerError::StaleContext,
            EditError::RevisionOverflow => DocumentOwnerError::CounterExhausted,
            EditError::Mutation(never) => match never {},
        })?;
        let edit_revision = state.edits.edit_revision();
        if !state.versions.record_server_document(edit_revision, server_version) {
            *state = before_install;
            return Err(DocumentOwnerError::OlderServerVersion);
        }
        state.generation = next_generation;
        state.loaded = true;
        state.mutation_identity = Arc::new(());
        match install(&mut DocumentSaveGate { state: &mut state }, DocumentLoadDisposition::Initialized) {
            Ok(result) => Ok(result),
            Err(error) => { *state = before_install; Err(error) }
        }
    }

    pub fn admit_load_failure<R>(
        &self,
        token: RichDocumentLoadToken,
        failure: impl FnOnce(&mut DocumentSaveGate<'_>) -> R,
    ) -> Result<R, DocumentOwnerError> {
        if !Arc::ptr_eq(&self.inner, &token.owner) { return Err(DocumentOwnerError::StaleContext) }
        let mut state = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        if state.current_context() != Some(token.context) || state.load_request_id != token.request_id
            || state.versions.known_server_version() > token.observed_server_floor
        { return Err(DocumentOwnerError::StaleContext) }
        Ok(failure(&mut DocumentSaveGate { state: &mut state }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ENDPOINT: &str = "http://127.0.0.1:9911";

    fn bind(owner: &DocumentEditOwner, workspace: &str, document: &str) -> Result<bool, DocumentOwnerError> {
        owner.bind_context(workspace, document, ENDPOINT, None, None)
    }

    fn owner() -> DocumentEditOwner {
        DocumentEditOwner::new(BlockNode::doc(vec![BlockNode::paragraph("draft")]))
    }

    #[test]
    fn new_document_binds_its_workspace_but_has_no_identity() {
        let owner = owner();
        assert_eq!(bind(&owner, "", ""), Err(DocumentOwnerError::WrongDocument));
        assert_eq!(bind(&owner, "workspace", ""), Ok(true));
        assert_eq!(bind(&owner, "workspace", ""), Ok(false));
        assert_eq!(bind(&owner, "other", ""), Err(DocumentOwnerError::WrongDocument));

        assert_eq!(owner.document_identity(), None);
        assert_eq!(owner.save_snapshot().err(), Some(DocumentOwnerError::WrongDocument));
        assert_eq!(owner.begin_load("pane", Uuid::now_v7(), 1).err(), Some(DocumentOwnerError::WrongDocument));
        assert!(owner.current_context().is_ok());
    }

    #[test]
    fn new_document_gets_its_id_once_and_cannot_switch() {
        let owner = owner();
        bind(&owner, "workspace", "").unwrap();
        let unnamed = owner.current_context().unwrap();
        assert_eq!(bind(&owner, "other", "DOC-1"), Err(DocumentOwnerError::WrongDocument));
        assert_eq!(bind(&owner, "workspace", "DOC-1"), Ok(true));

        let identity = owner.document_identity().unwrap();
        assert_eq!((identity.workspace_id(), identity.document_id()), ("workspace", "DOC-1"));
        assert_ne!(owner.current_context().unwrap(), unnamed);
        assert_eq!(owner.document_snapshot().unwrap(), BlockNode::doc(vec![BlockNode::paragraph("draft")]));

        assert_eq!(bind(&owner, "workspace", "DOC-1"), Ok(false));
        for document in ["DOC-2", ""] {
            assert_eq!(bind(&owner, "workspace", document), Err(DocumentOwnerError::WrongDocument));
        }
        assert_eq!(owner.document_identity(), Some(identity));
    }

    #[test]
    fn created_document_keeps_the_text_typed_while_it_was_being_created() {
        let owner = owner();
        bind(&owner, "workspace", "").unwrap();
        let type_text = |text: &str| {
            owner.edit(owner.current_context().unwrap(), |document, _| {
                *document = BlockNode::doc(vec![BlockNode::paragraph(text)]);
                Ok::<_, Infallible>(())
            }).unwrap();
        };
        type_text("one");
        let sent = owner.current_context().unwrap();
        type_text("one two");

        assert_eq!(owner.accept_created_document(sent, "DOC-1", 1), Ok(false));
        assert!(owner.is_dirty() && !owner.is_new_document());
        assert_eq!(owner.document_snapshot().unwrap(), BlockNode::doc(vec![BlockNode::paragraph("one two")]));
        assert_eq!(owner.accept_created_document(sent, "DOC-2", 1), Err(DocumentOwnerError::WrongDocument));
        // The answer of a load finds the note loaded and leaves the text alone.
        let token = owner.begin_load("pane", Uuid::now_v7(), 1).unwrap();
        let stored = BlockNode::doc(vec![BlockNode::paragraph("one")]);
        assert_eq!(
            owner.apply_loaded_document(token, stored, 1, |_, disposition| Ok(disposition)),
            Ok(DocumentLoadDisposition::AlreadyLoaded)
        );
    }
}
