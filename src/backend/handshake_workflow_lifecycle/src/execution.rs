use std::any::Any;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::pin::Pin;
use std::task::{Context, Poll};

use futures_util::future::poll_fn;
use tokio::time::{timeout_at, Instant};

pub trait ExecutionDriver<R> {
    type Output;
    type Error;

    fn poll_advance(
        self: Pin<&mut Self>,
        resources: Pin<&mut R>,
        cx: &mut Context<'_>,
    ) -> Poll<Result<Self::Output, Self::Error>>;

    fn request_cancel(self: Pin<&mut Self>, resources: Pin<&mut R>);
}

pub enum ExecutionObservation<'a, O, E> {
    Pending,
    Returned(&'a Result<O, E>),
    PanickedUnknown,
}

#[derive(Debug, PartialEq, Eq)]
pub enum ExecutionAdvanceError {
    Deadline,
    PanickedUnknown,
}

/// Owns execution resources independently of any host finalizer.
/// A returned driver result does not establish host finalization.
pub struct OwnedExecution<R, D: ExecutionDriver<R>> {
    resources: Pin<Box<R>>,
    driver: Pin<Box<D>>,
    original_deadline: Instant,
    returned: Option<Result<D::Output, D::Error>>,
    cancel_requested: bool,
    panic_payload: Option<Box<dyn Any + Send + 'static>>,
}

impl<R, D: ExecutionDriver<R>> OwnedExecution<R, D> {
    pub fn new(resources: R, driver: D, original_deadline: Instant) -> Self {
        Self {
            resources: Box::pin(resources),
            driver: Box::pin(driver),
            original_deadline,
            returned: None,
            cancel_requested: false,
            panic_payload: None,
        }
    }

    pub fn original_deadline(&self) -> Instant {
        self.original_deadline
    }

    pub fn request_cancel(&mut self) -> Result<(), ExecutionAdvanceError> {
        if self.panic_payload.is_some() {
            return Err(ExecutionAdvanceError::PanickedUnknown);
        }
        if self.returned.is_some() || self.cancel_requested {
            return Ok(());
        }

        self.cancel_requested = true;
        match catch_unwind(AssertUnwindSafe(|| {
            self.driver
                .as_mut()
                .request_cancel(self.resources.as_mut());
        })) {
            Ok(()) => Ok(()),
            Err(payload) => {
                self.panic_payload = Some(payload);
                Err(ExecutionAdvanceError::PanickedUnknown)
            }
        }
    }

    pub async fn advance_until(
        &mut self,
    ) -> Result<ExecutionObservation<'_, D::Output, D::Error>, ExecutionAdvanceError> {
        if self.panic_payload.is_some() {
            return Err(ExecutionAdvanceError::PanickedUnknown);
        }
        if self.returned.is_some() {
            return Ok(self.observation());
        }

        let deadline = self.original_deadline;
        let progress = poll_fn(|cx| {
            match catch_unwind(AssertUnwindSafe(|| {
                self.driver
                    .as_mut()
                    .poll_advance(self.resources.as_mut(), cx)
            })) {
                Ok(Poll::Pending) => Poll::Pending,
                Ok(Poll::Ready(result)) => {
                    self.returned = Some(result);
                    Poll::Ready(Ok(()))
                }
                Err(payload) => {
                    self.panic_payload = Some(payload);
                    Poll::Ready(Err(ExecutionAdvanceError::PanickedUnknown))
                }
            }
        });

        match timeout_at(deadline, progress).await {
            Ok(result) => result?,
            Err(_) => return Err(ExecutionAdvanceError::Deadline),
        }

        Ok(self.observation())
    }

    pub fn observation(&self) -> ExecutionObservation<'_, D::Output, D::Error> {
        if self.panic_payload.is_some() {
            ExecutionObservation::PanickedUnknown
        } else if let Some(result) = self.returned.as_ref() {
            ExecutionObservation::Returned(result)
        } else {
            ExecutionObservation::Pending
        }
    }
}
