use std::sync::{Arc, Mutex, MutexGuard, Weak};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DispatchDisposition {
    Unmanaged,
    Owned,
    Terminal,
    Taken,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryError {
    OwnerMismatch,
    AlreadyOwned,
    NotTerminal,
    Pinned,
    Taken,
    Unknown,
}

pub enum EntryPayloadRef<'a, P, T> {
    Present { payload: &'a P, observation: Option<&'a T> },
    Taken,
}

pub struct EntryUpdateRejected<T> {
    error: EntryError,
    incoming: T,
}

impl<T> EntryUpdateRejected<T> {
    pub fn into_parts(self) -> (EntryError, T) {
        (self.error, self.incoming)
    }
}

struct EntryInner<P, T> {
    payload: Option<P>,
    observation: Option<T>,
    disposition: DispatchDisposition,
    owner: Option<Weak<()>>,
}

impl<P, T> EntryInner<P, T> {
    fn refresh_owner(&mut self) -> Result<(), EntryError> {
        if matches!(self.disposition, DispatchDisposition::Owned | DispatchDisposition::Terminal)
            && self.owner.as_ref().and_then(Weak::upgrade).is_none()
        {
            self.disposition = DispatchDisposition::Unknown;
        }
        if self.disposition == DispatchDisposition::Unknown {
            Err(EntryError::Unknown)
        } else {
            Ok(())
        }
    }

    fn require_owner(&mut self, owner: &Arc<()>) -> Result<(), EntryError> {
        self.refresh_owner()?;
        if self.disposition == DispatchDisposition::Taken {
            return Err(EntryError::Taken);
        }
        match self.owner.as_ref().and_then(Weak::upgrade) {
            Some(current) if Arc::ptr_eq(&current, owner) => Ok(()),
            _ => Err(EntryError::OwnerMismatch),
        }
    }
}

pub struct Entry<P, T> {
    inner: Arc<Mutex<EntryInner<P, T>>>,
}

pub struct EntryPin<P, T> {
    inner: Arc<Mutex<EntryInner<P, T>>>,
}

pub struct EntryPayloadGuard<'a, P, T> {
    inner: MutexGuard<'a, EntryInner<P, T>>,
}

fn lock_payload<P, T>(
    inner: &Mutex<EntryInner<P, T>>,
) -> Result<EntryPayloadGuard<'_, P, T>, EntryError> {
    let mut inner = inner.lock().map_err(|_| EntryError::Unknown)?;
    inner.refresh_owner()?;
    Ok(EntryPayloadGuard { inner })
}

impl<P, T> Entry<P, T> {
    pub fn new(payload: P) -> Self {
        Self {
            inner: Arc::new(Mutex::new(EntryInner {
                payload: Some(payload),
                observation: None,
                disposition: DispatchDisposition::Unmanaged,
                owner: None,
            })),
        }
    }

    pub fn claim_existing(&self, owner: &Arc<()>) -> Result<EntryPin<P, T>, EntryError> {
        let mut inner = self.inner.lock().map_err(|_| EntryError::Unknown)?;
        inner.refresh_owner()?;
        match inner.disposition {
            DispatchDisposition::Unmanaged => {
                inner.owner = Some(Arc::downgrade(owner));
                inner.disposition = DispatchDisposition::Owned;
                Ok(EntryPin { inner: Arc::clone(&self.inner) })
            }
            DispatchDisposition::Taken => Err(EntryError::Taken),
            _ => Err(EntryError::AlreadyOwned),
        }
    }

    pub fn pin(&self, owner: &Arc<()>) -> Result<EntryPin<P, T>, EntryError> {
        let mut inner = self.inner.lock().map_err(|_| EntryError::Unknown)?;
        inner.require_owner(owner)?;
        Ok(EntryPin { inner: Arc::clone(&self.inner) })
    }

    pub fn payload(&self) -> Result<EntryPayloadGuard<'_, P, T>, EntryError> {
        lock_payload(&self.inner)
    }

    pub fn observe(
        &self,
        owner: &Arc<()>,
        incoming: T,
        terminal: bool,
    ) -> Result<Option<T>, EntryUpdateRejected<T>> {
        let mut inner = match self.inner.lock() {
            Ok(inner) => inner,
            Err(_) => return Err(EntryUpdateRejected { error: EntryError::Unknown, incoming }),
        };
        if let Err(error) = inner.require_owner(owner) {
            return Err(EntryUpdateRejected { error, incoming });
        }
        if inner.disposition == DispatchDisposition::Terminal {
            return Err(EntryUpdateRejected { error: EntryError::AlreadyOwned, incoming });
        }
        let previous = inner.observation.replace(incoming);
        if terminal {
            inner.disposition = DispatchDisposition::Terminal;
        }
        Ok(previous)
    }

    pub fn take_terminal(&mut self, owner: &Arc<()>) -> Result<(P, Option<T>), EntryError> {
        let mut inner = self.inner.lock().map_err(|_| EntryError::Unknown)?;
        inner.require_owner(owner)?;
        if inner.disposition != DispatchDisposition::Terminal {
            return Err(EntryError::NotTerminal);
        }
        if Arc::strong_count(&self.inner) != 1 {
            return Err(EntryError::Pinned);
        }
        let payload = match inner.payload.take() {
            Some(payload) => payload,
            None => {
                inner.disposition = DispatchDisposition::Unknown;
                return Err(EntryError::Unknown);
            }
        };
        let observation = inner.observation.take();
        inner.disposition = DispatchDisposition::Taken;
        Ok((payload, observation))
    }
}

impl<P, T> EntryPin<P, T> {
    pub fn payload(&self) -> Result<EntryPayloadGuard<'_, P, T>, EntryError> {
        lock_payload(&self.inner)
    }
}

impl<P, T> EntryPayloadGuard<'_, P, T> {
    /// References cannot outlive the borrow of this guard.
    ///
    /// ```compile_fail
    /// use handshake_workflow_lifecycle::{Entry, EntryPayloadRef};
    /// let entry = Entry::<String, ()>::new(String::from("payload"));
    /// let guard = entry.payload().unwrap();
    /// let payload = match guard.view() {
    ///     EntryPayloadRef::Present { payload, .. } => payload,
    ///     EntryPayloadRef::Taken => unreachable!(),
    /// };
    /// drop(guard);
    /// assert_eq!(payload, "payload");
    /// ```
    pub fn view(&self) -> EntryPayloadRef<'_, P, T> {
        match self.inner.payload.as_ref() {
            Some(payload) => EntryPayloadRef::Present {
                payload,
                observation: self.inner.observation.as_ref(),
            },
            None => EntryPayloadRef::Taken,
        }
    }

    pub fn dispatch_disposition(&self) -> DispatchDisposition {
        if matches!(self.inner.disposition, DispatchDisposition::Owned | DispatchDisposition::Terminal)
            && self.inner.owner.as_ref().and_then(Weak::upgrade).is_none()
        {
            DispatchDisposition::Unknown
        } else {
            self.inner.disposition
        }
    }
}
