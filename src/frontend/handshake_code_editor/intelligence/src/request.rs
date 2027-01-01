use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use crate::RequestIdentity;

/// An answer together with the request it belongs to.
#[derive(Debug)]
pub struct Delivery<T> {
    pub request: RequestIdentity,
    pub value: T,
}

/// One kind of request. Only the answer to the newest request counts; an older one that arrives late is dropped.
pub struct Requests<T> {
    sender: Sender<T>,
    shown: Mutex<Option<RequestIdentity>>,
}

/// The side of the running task.
pub struct Sender<T> {
    generation: Arc<AtomicU64>,
    waiting: Arc<Mutex<Option<Delivery<T>>>>,
}

impl<T> Clone for Sender<T> {
    fn clone(&self) -> Self {
        Self {
            generation: Arc::clone(&self.generation),
            waiting: Arc::clone(&self.waiting),
        }
    }
}

impl<T> Default for Requests<T> {
    fn default() -> Self {
        Self {
            sender: Sender {
                generation: Arc::default(),
                waiting: Arc::default(),
            },
            shown: Mutex::default(),
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

impl<T> Requests<T> {
    /// Starts a request and returns its generation. An answer to an earlier one no longer counts.
    pub fn begin(&self) -> u64 {
        self.sender.generation.fetch_add(1, Ordering::Relaxed) + 1
    }

    pub fn generation(&self) -> u64 {
        self.sender.generation.load(Ordering::Relaxed)
    }

    pub fn sender(&self) -> Sender<T> {
        self.sender.clone()
    }

    /// Takes the waiting answer, if there is one.
    pub fn take(&self) -> Option<Delivery<T>> {
        lock(&self.sender.waiting).take()
    }

    /// What is on screen belongs to `request`.
    pub fn show(&self, request: RequestIdentity) {
        *lock(&self.shown) = Some(request);
    }

    /// Nothing is on screen and no running request counts any more.
    pub fn close(&self) {
        self.begin();
        *lock(&self.shown) = None;
    }

    /// The request of what is on screen.
    pub fn shown(&self) -> Option<RequestIdentity> {
        lock(&self.shown).clone()
    }
}

impl<T> Sender<T> {
    pub fn is_newest(&self, request: &RequestIdentity) -> bool {
        self.generation.load(Ordering::Relaxed) == request.generation
    }

    /// Delivers an answer, unless the answer to a newer request is already waiting.
    pub fn send(&self, request: RequestIdentity, value: T) {
        let mut waiting = lock(&self.waiting);
        if waiting
            .as_ref()
            .is_none_or(|current| request.can_replace(&current.request))
        {
            *waiting = Some(Delivery { request, value });
        }
    }
}
