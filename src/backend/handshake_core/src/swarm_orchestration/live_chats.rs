//! The chat answers that are being written now, by the id that their client chose for the launch. A launch answers only
//! when its turn has ended; under this id the same login can stop it before.

use std::collections::hash_map::{Entry, HashMap};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use uuid::Uuid;

use super::resource_scope::ExactResourceScopeAttribution;
use crate::model_runtime::CancellationToken;

#[derive(Default)]
pub(crate) struct LiveChats(Mutex<HashMap<Uuid, Arc<LiveChat>>>);

struct LiveChat {
    /// The login that started the launch. Nobody else can stop it.
    scope: ExactResourceScopeAttribution,
    stop: CancellationToken,
}

impl LiveChats {
    /// `None` when another launch has this id.
    pub(crate) fn begin(
        self: &Arc<Self>, launch_id: Uuid, scope: &ExactResourceScopeAttribution,
    ) -> Option<LiveAnswer> {
        let chat = Arc::new(LiveChat { scope: scope.clone(), stop: CancellationToken::new() });
        match self.chats().entry(launch_id) {
            Entry::Occupied(_) => return None,
            Entry::Vacant(free) => free.insert(Arc::clone(&chat)),
        };
        Some(LiveAnswer { launch_id, chats: Arc::clone(self), chat })
    }

    /// Asks the launch to stop. `false` when this login has no such launch, or it has ended.
    pub(crate) fn stop(&self, launch_id: Uuid, scope: &ExactResourceScopeAttribution) -> bool {
        let chat = self.chats().get(&launch_id).filter(|chat| chat.scope == *scope).cloned();
        if let Some(chat) = &chat { chat.stop.cancel(); }
        chat.is_some()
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
}

impl Drop for LiveAnswer {
    fn drop(&mut self) { self.chats.chats().remove(&self.launch_id); }
}
