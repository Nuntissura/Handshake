//! The chat answers that are being written now, by the id that their client chose for the launch. A launch answers only
//! when its turn has ended; under this id the same login can read what is written so far, and stop it. The text is only
//! in memory; what counts is the stored answer.

use std::collections::hash_map::{Entry, HashMap};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;

use uuid::Uuid;

use super::resource_scope::ExactResourceScopeAttribution;
use crate::model_runtime::CancellationToken;
use crate::terminal::redaction::{PatternRedactor, SecretRedactor};

/// How long an ended answer can still be read, so that its reader meets the end.
const END_STAYS: Duration = Duration::from_secs(10);

/// What is written of an answer. `end` is absent until the last part has come, and then `completed`, `cancelled` or
/// `failed`.
#[derive(Clone, Default, serde::Serialize)]
pub(crate) struct Written {
    text: String,
    end: Option<&'static str>,
    #[serde(skip)]
    cut: bool,
}

#[derive(Default)]
pub(crate) struct LiveChats(Mutex<HashMap<Uuid, Arc<LiveChat>>>);

struct LiveChat {
    /// The login that started the launch. Nobody else can read or stop it.
    scope: ExactResourceScopeAttribution,
    stop: CancellationToken,
    written: Mutex<Written>,
    /// The run that holds the message, once it is stored.
    run_id: OnceLock<String>,
}

impl LiveChat {
    fn written(&self) -> MutexGuard<'_, Written> {
        self.written.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn write(&self, part: &str, until: Option<&str>) {
        let mut written = self.written();
        if written.cut { return; }
        written.text.push_str(part);
        if let Some(end) = until.and_then(|until| written.text.find(until)) {
            written.text.truncate(end);
            written.cut = true;
        }
    }
}

impl LiveChats {
    /// `None` when another launch has this id.
    pub(crate) fn begin(
        self: &Arc<Self>, launch_id: Uuid, scope: &ExactResourceScopeAttribution,
    ) -> Option<LiveAnswer> {
        let chat = Arc::new(LiveChat {
            scope: scope.clone(), stop: CancellationToken::new(), written: Mutex::default(), run_id: OnceLock::new(),
        });
        match self.chats().entry(launch_id) {
            Entry::Occupied(_) => return None,
            Entry::Vacant(free) => free.insert(Arc::clone(&chat)),
        };
        Some(LiveAnswer { launch_id, chats: Arc::clone(self), chat })
    }

    /// Asks the launch to stop. `false` when this login has no such launch, or it has ended.
    pub(crate) fn stop(&self, launch_id: Uuid, scope: &ExactResourceScopeAttribution) -> bool {
        let running = self.chat(launch_id, scope).filter(|chat| chat.written().end.is_none());
        if let Some(chat) = &running { chat.stop.cancel(); }
        running.is_some()
    }

    /// What is written so far, without secrets, as the stored answer. `None` when this login has no such
    /// launch, or it ended a while ago.
    pub(crate) fn read(&self, launch_id: Uuid, scope: &ExactResourceScopeAttribution) -> Option<Written> {
        let mut written = self.chat(launch_id, scope)?.written().clone();
        written.text = PatternRedactor.redact_chunk(written.text.as_bytes()).redacted;
        Some(written)
    }

    /// The run of a launch of this login whose message is stored: a chat goes on from it, also after a stop.
    pub(crate) fn run_id(&self, launch_id: Uuid, scope: &ExactResourceScopeAttribution) -> Option<String> {
        self.chat(launch_id, scope)?.run_id.get().cloned()
    }

    fn chat(&self, launch_id: Uuid, scope: &ExactResourceScopeAttribution) -> Option<Arc<LiveChat>> {
        self.chats().get(&launch_id).filter(|chat| chat.scope == *scope).cloned()
    }

    fn chats(&self) -> MutexGuard<'_, HashMap<Uuid, Arc<LiveChat>>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Held by the launch until its end, also when its caller has gone away.
pub(crate) struct LiveAnswer {
    launch_id: Uuid,
    chats: Arc<LiveChats>,
    chat: Arc<LiveChat>,
}

impl LiveAnswer {
    pub(crate) fn stop_asked(&self) -> bool { self.chat.stop.is_cancelled() }

    pub(crate) async fn until_stop_asked(&self) { self.chat.stop.cancelled().await }

    /// The message of this launch is stored in the run `run_id`.
    pub(crate) fn stored(&self, run_id: &str) { let _ = self.chat.run_id.set(run_id.to_owned()); }

    /// Adds the next part of the answer.
    pub(crate) fn write(&self, part: &str) { self.chat.write(part, None); }

    /// Adds the parts that it is called with, up to the text `until`.
    pub(crate) fn writer(&self, until: Option<&'static str>) -> Arc<dyn Fn(&str) + Send + Sync> {
        // A second try writes from the beginning.
        *self.chat.written() = Written::default();
        let chat = Arc::clone(&self.chat);
        Arc::new(move |part: &str| chat.write(part, until))
    }

    /// What is written so far.
    pub(crate) fn written_text(&self) -> String { self.chat.written().text.clone() }

    /// Nothing more will come.
    pub(crate) fn end(&self, how: &'static str) { self.chat.written().end.get_or_insert(how); }
}

impl Drop for LiveAnswer {
    fn drop(&mut self) {
        self.end("failed");
        let (chats, launch_id) = (Arc::clone(&self.chats), self.launch_id);
        let forget = move || { chats.chats().remove(&launch_id); };
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => { runtime.spawn(async move { tokio::time::sleep(END_STAYS).await; forget(); }); }
            Err(_) => forget(),
        }
    }
}
