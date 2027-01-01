//! Typed text survives closing, saving, conflicts, late answers and a change of account.

use std::future::ready;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use handshake_rich_document_model::doc_json::{from_json_value, to_content_json_value};
use handshake_rich_document_model::node::BlockNode;
use handshake_rich_editor_composition::Composition;
use handshake_rich_editor_document_state::{AccountSession, DocumentOwnerError};
use handshake_rich_editor_drafts::{DraftBackend, DraftError, DraftLoadFuture, DraftManager, DraftWriteFuture};
use handshake_rich_editor_links::client::{
    BacklinksResponse, LoomBlockTransclusion, WikilinkBackend, WikilinkFuture, WikilinkResult,
};
use handshake_rich_editor_links::runtime::WikilinkRuntime;
use handshake_rich_editor_saving::first_save::{holds_text, title_of, FirstSave};
use handshake_rich_editor_saving::{RecoveryLoadFuture, SaveBackend, SaveError, SaveFuture, SaveManager, SaveState};
use handshake_rich_editor_session::{ConflictOutcome, DraftBannerOutcome, EditorSession};
use handshake_rich_formatting::{EditAction, FormattingCommand};
use serde_json::{json, Value};
use tokio::runtime::{Builder, Handle, Runtime};

type Session = EditorSession<()>;
const NOTE: &str = "note-1";

struct Account(AtomicBool);

impl AccountSession for Account {
    fn is_active(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

fn account() -> Arc<Account> {
    Arc::new(Account(AtomicBool::new(true)))
}

struct Stored {
    version: u64,
    content: Value,
    draft: Option<Value>,
    saves: usize,
    lose_answers: bool,
}

/// One note as the backend keeps it. An answer arrives when the runtime is given time.
struct Server(Mutex<Stored>);

impl Server {
    fn new(text: &str) -> Arc<Self> {
        Arc::new(Self(Mutex::new(Stored {
            version: 1,
            content: content(text),
            draft: None,
            saves: 0,
            lose_answers: false,
        })))
    }

    fn text(&self) -> String {
        plain(&from_json_value(&self.0.lock().unwrap().content).unwrap())
    }

    fn draft_text(&self) -> Option<String> {
        let stored = self.0.lock().unwrap();
        let draft = stored.draft.as_ref()?;
        Some(plain(&from_json_value(&draft["content_json"]).unwrap()))
    }

    fn document(stored: &Stored) -> Value {
        json!({ "rich_document_id": NOTE, "doc_version": stored.version, "content_json": stored.content })
    }
}

impl SaveBackend for Server {
    fn load_document(&self, _: &str) -> RecoveryLoadFuture {
        Box::pin(ready(Ok(Self::document(&self.0.lock().unwrap()))))
    }

    fn save_document(&self, _: &str, content_json: Value, expected_version: u64) -> SaveFuture {
        let mut stored = self.0.lock().unwrap();
        stored.saves += 1;
        if stored.version != expected_version {
            let server = serde_json::from_value(Self::document(&stored)).unwrap();
            return Box::pin(ready(Err(SaveError::VersionConflict(Box::new(server)))));
        }
        stored.version += 1;
        stored.content = content_json;
        if stored.lose_answers {
            return Box::pin(ready(Err(SaveError::Network("answer lost".into()))));
        }
        let result = json!({
            "document": Self::document(&stored), "backlinks_persisted": 0,
            "backlinks_error": null, "backlinks_skipped_reason": null,
        });
        Box::pin(ready(Ok(serde_json::from_value(result).unwrap())))
    }
}

impl DraftBackend for Server {
    fn load_draft(&self, _: &str) -> DraftLoadFuture {
        let stored = self.0.lock().unwrap();
        let load = json!({ "current_doc_version": stored.version, "draft": stored.draft });
        Box::pin(ready(Ok(serde_json::from_value(load).unwrap())))
    }

    fn upsert_draft(&self, _: &str, version: u64, sha256: String, content_json: Value) -> DraftWriteFuture {
        let mut stored = self.0.lock().unwrap();
        stored.draft = Some(json!({
            "base_doc_version": version, "base_content_sha256": sha256, "content_json": content_json,
        }));
        Box::pin(ready(if stored.lose_answers { Err(DraftError::Network("answer lost".into())) } else { Ok(()) }))
    }

    fn clear_draft(&self, _: &str) -> DraftWriteFuture {
        self.0.lock().unwrap().draft = None;
        Box::pin(ready(Ok(())))
    }
}

struct NoLinks;

impl WikilinkBackend for NoLinks {
    fn search<'a>(&'a self, _: &'a str, _: &'a str, _: usize) -> WikilinkFuture<'a, Vec<WikilinkResult>> {
        Box::pin(ready(Ok(Vec::new())))
    }

    fn resolve_transclusion<'a>(&'a self, _: &'a str, _: &'a str) -> WikilinkFuture<'a, LoomBlockTransclusion> {
        Box::pin(std::future::pending())
    }

    fn list_backlinks<'a>(&'a self, _: &'a str) -> WikilinkFuture<'a, BacklinksResponse> {
        Box::pin(std::future::pending())
    }
}

fn content(text: &str) -> Value {
    to_content_json_value(&BlockNode::doc(vec![BlockNode::paragraph(text)]))
}

fn plain(document: &BlockNode) -> String {
    handshake_rich_editor_saving::first_save::title_of(document, "")
}

fn text(session: &Session) -> String {
    plain(&session.document_snapshot().unwrap())
}

fn insert(session: &mut Session, text: &str) {
    session.type_edit(EditAction::Insert(text.to_owned()));
}

fn runtime() -> Runtime {
    Builder::new_current_thread().build().unwrap()
}

fn let_answers_arrive(runtime: &Runtime) {
    runtime.block_on(async {
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
    });
}

fn empty_session(runtime: &Handle) -> Session {
    let links = WikilinkRuntime::new("project", Arc::new(NoLinks), Some(runtime.clone()));
    Session::new(BlockNode::doc(vec![BlockNode::paragraph("")]), links)
}

fn bind(session: &Session, note: &str, runtime: &Handle, account: &Arc<Account>) -> Result<bool, DocumentOwnerError> {
    session.document_owner().bind_context("project", note, "http://server", Some(runtime), Some(account.clone()))
}

/// Opens the note as the shell does: load it, then look for a safety copy.
fn open(server: &Arc<Server>, runtime: &Handle, account: &Arc<Account>) -> Session {
    let mut session = empty_session(runtime);
    bind(&session, NOTE, runtime, account).unwrap();
    let owner = session.document_owner();
    let token = owner.begin_load("pane", uuid::Uuid::new_v4(), 1).unwrap();
    let (version, content) = {
        let stored = server.0.lock().unwrap();
        (stored.version, stored.content.clone())
    };
    let mut save = SaveManager::new(server.clone(), Some(runtime.clone()), NOTE, version);
    let mut draft = DraftManager::new(server.clone(), Some(runtime.clone()), NOTE, version, &content);
    let look = owner
        .apply_loaded_document(token, from_json_value(&content).unwrap(), version, |gate, _| {
            assert!(save.bind_owner(gate) && draft.bind_owner(gate));
            Ok(draft.prepare_check_on_mount(gate))
        })
        .unwrap();
    DraftManager::launch_mount_load(look.expect("a clean note looks for a safety copy"));
    session.save = Some(save);
    session.draft = Some(draft);
    session
}

fn offered(session: &Session) -> bool {
    session.draft.as_ref().unwrap().banner_visible()
}

/// PROT-052, PROT-068, PROT-063
#[test]
fn last_words_are_stored_on_close_offered_again_and_kept_until_saved() {
    let runtime = runtime();
    let (server, account) = (Server::new("Server."), account());
    let mut session = open(&server, runtime.handle(), &account);
    let_answers_arrive(&runtime);
    session.drain_saves();
    insert(&mut session, "Last words. ");
    session.send_waiting_draft().expect("typed text is stored without a pause");
    drop(session);
    let_answers_arrive(&runtime);
    assert_eq!(server.draft_text().as_deref(), Some("Last words. Server."));

    let mut session = open(&server, runtime.handle(), &account);
    let_answers_arrive(&runtime);
    session.drain_saves();
    assert!(offered(&session));
    assert_eq!(text(&session), "Server.");
    session.answer_draft_offer(DraftBannerOutcome::Restore);
    let_answers_arrive(&runtime);
    assert_eq!(text(&session), "Last words. Server.");
    assert!(session.document_owner().is_dirty() && !offered(&session));
    assert!(server.draft_text().is_some(), "restoring alone saves nothing");

    assert!(session.request_save_for_host());
    let_answers_arrive(&runtime);
    session.drain_saves();
    let_answers_arrive(&runtime);
    assert_eq!(server.text(), "Last words. Server.");
    assert!(!session.document_owner().is_dirty());
    assert_eq!(server.draft_text(), None);
}

/// PROT-062, PROT-063
#[test]
fn text_typed_during_a_save_stays_unsaved_and_the_next_save_takes_the_newest() {
    let runtime = runtime();
    let (server, account) = (Server::new("Server."), account());
    let mut session = open(&server, runtime.handle(), &account);
    let_answers_arrive(&runtime);
    session.drain_saves();
    insert(&mut session, "One ");
    session.send_waiting_draft();
    session.request_save_for_host();
    insert(&mut session, "two ");
    let_answers_arrive(&runtime);
    session.drain_saves();
    let_answers_arrive(&runtime);
    assert_eq!(server.text(), "One Server.");
    assert!(session.document_owner().is_dirty());
    assert!(server.draft_text().is_some(), "the saved text is not the newest text");

    session.request_save_for_host();
    insert(&mut session, "three ");
    session.request_save_for_host();
    insert(&mut session, "four ");
    session.request_save_for_host();
    for _ in 0..3 {
        let_answers_arrive(&runtime);
        session.drain_saves();
    }
    assert_eq!(server.text(), "One two three four Server.");
    assert!(!session.document_owner().is_dirty());
}

/// PROT-062
#[test]
fn a_clash_shows_both_versions_and_overwrites_only_after_a_second_yes() {
    let runtime = runtime();
    let (server, account) = (Server::new("Server."), account());
    let mut session = open(&server, runtime.handle(), &account);
    let_answers_arrive(&runtime);
    session.drain_saves();
    {
        let mut stored = server.0.lock().unwrap();
        stored.version = 5;
        stored.content = content("Theirs.");
    }
    insert(&mut session, "Mine. ");
    session.request_save_for_host();
    let_answers_arrive(&runtime);
    session.drain_saves();
    match &session.save.as_ref().unwrap().state {
        SaveState::Conflict { server, local_content } => {
            assert_eq!(server.content_json, Some(content("Theirs.")));
            assert_eq!(*local_content, content("Mine. Server."));
        }
        state => panic!("no conflict: {state:?}"),
    }
    session.answer_conflict(ConflictOutcome::ConfirmKeepYours);
    session.request_save_for_host();
    let_answers_arrive(&runtime);
    session.drain_saves();
    assert_eq!((server.text().as_str(), text(&session).as_str()), ("Theirs.", "Mine. Server."));

    session.answer_conflict(ConflictOutcome::RequestKeepYours);
    session.answer_conflict(ConflictOutcome::ConfirmKeepYours);
    let_answers_arrive(&runtime);
    session.drain_saves();
    assert_eq!(server.text(), "Mine. Server.");
}

/// PROT-062, PROT-063
#[test]
fn a_lost_answer_keeps_the_text_and_sends_nothing_by_itself() {
    let runtime = runtime();
    let (server, account) = (Server::new("Server."), account());
    let mut session = open(&server, runtime.handle(), &account);
    let_answers_arrive(&runtime);
    session.drain_saves();
    server.0.lock().unwrap().lose_answers = true;
    insert(&mut session, "Mine. ");
    session.send_waiting_draft();
    let_answers_arrive(&runtime);
    session.request_save_for_host();
    let_answers_arrive(&runtime);
    session.drain_saves();
    session.request_save_for_host();
    let_answers_arrive(&runtime);
    session.drain_saves();
    assert!(session.save.as_ref().unwrap().requires_recovery());
    assert_eq!(server.0.lock().unwrap().saves, 1);
    assert_eq!(text(&session), "Mine. Server.");
    assert!(session.document_owner().is_dirty() && server.draft_text().is_some());

    session.draft.as_mut().unwrap().discard_draft();
    let_answers_arrive(&runtime);
    assert!(!session.draft.as_ref().unwrap().release_ready(), "the lost write may still arrive after the delete");
}

/// PROT-064
#[test]
fn a_load_never_replaces_typed_text() {
    let runtime = runtime();
    let account = account();
    let mut session = empty_session(runtime.handle());
    bind(&session, NOTE, runtime.handle(), &account).unwrap();
    let owner = session.document_owner();
    let sent_before = owner.begin_load("pane", uuid::Uuid::new_v4(), 1).unwrap();
    insert(&mut session, "Mine.");
    let server = || BlockNode::doc(vec![BlockNode::paragraph("Server.")]);
    assert!(owner.apply_loaded_document(sent_before, server(), 1, |_, _| Ok(())).is_err());
    let sent_after = owner.begin_load("pane", uuid::Uuid::new_v4(), 2).unwrap();
    assert_eq!(
        owner.apply_loaded_document(sent_after, server(), 1, |_, _| Ok(())),
        Err(DocumentOwnerError::UnsavedChanges)
    );
    assert_eq!(text(&session), "Mine.");
}

/// PROT-069
#[test]
fn a_new_note_is_known_to_hold_text_and_keeps_what_is_typed_during_its_first_save() {
    let runtime = runtime();
    let account = account();
    let mut session = empty_session(runtime.handle());
    bind(&session, "", runtime.handle(), &account).unwrap();
    let owner = session.document_owner();
    assert!(owner.is_new_document() && !holds_text(&session.document_snapshot().unwrap()));
    insert(&mut session, "A plan");
    assert!(owner.is_dirty() && holds_text(&session.document_snapshot().unwrap()));
    assert!(session.request_save_for_host());
    assert_eq!(session.first_save, FirstSave::Requested);
    let sent = owner.current_context().unwrap();
    assert_eq!(title_of(&session.document_snapshot().unwrap(), "Untitled"), "A plan");
    insert(&mut session, " for later");
    assert_eq!(owner.accept_created_document(sent, NOTE, 1), Ok(false));
    assert!(!owner.is_new_document() && owner.is_dirty());
    assert_eq!(text(&session), "A plan for later");
}

/// PROT-075
#[test]
fn a_safety_copy_and_a_save_stay_with_the_account_and_project_they_belong_to() {
    let runtime = runtime();
    let (server, first, second) = (Server::new("Server."), account(), account());
    server.0.lock().unwrap().draft = Some(json!({
        "base_doc_version": 1, "base_content_sha256": "", "content_json": content("Of the first account."),
    }));
    let mut session = open(&server, runtime.handle(), &first);
    bind(&session, NOTE, runtime.handle(), &second).unwrap();
    let_answers_arrive(&runtime);
    session.drain_saves();
    assert!(!offered(&session));
    session.answer_draft_offer(DraftBannerOutcome::Restore);
    assert_eq!(text(&session), "Server.");

    let other_project =
        session.document_owner().bind_context("other", NOTE, "http://server", Some(runtime.handle()), Some(second.clone()));
    assert_eq!(other_project, Err(DocumentOwnerError::WrongDocument));

    let mut session = open(&server, runtime.handle(), &first);
    let_answers_arrive(&runtime);
    session.drain_saves();
    assert!(offered(&session), "the same account still gets it");
    first.0.store(false, Ordering::Relaxed);
    assert!(session.document_snapshot().is_err());
    assert!(session.send_waiting_draft().is_none());
}

#[test]
fn composed_text_enters_the_note_once_and_only_when_committed() {
    let runtime = runtime();
    let mut session = empty_session(runtime.handle());
    insert(&mut session, "ab");
    session.compose(&Composition::Enabled);
    session.compose(&Composition::Preedit { text: "ni".to_owned(), cursor: None });
    assert_eq!((text(&session).as_str(), session.preedit.text.as_str()), ("ab", "ni"));
    session.compose(&Composition::Commit("你".to_owned()));
    session.compose(&Composition::Disabled);
    insert(&mut session, "c");
    assert_eq!(text(&session), "ab你c");
    assert!(!session.preedit.is_active());
    session.compose(&Composition::Preedit { text: "x".to_owned(), cursor: None });
    session.compose(&Composition::Cancel);
    session.type_formatting(&FormattingCommand::Undo);
    session.type_formatting(&FormattingCommand::Undo);
    assert_eq!(text(&session), "ab");
}
