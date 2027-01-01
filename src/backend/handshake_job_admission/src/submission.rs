use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};

use crate::basis::CheckedJobCreation;

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum SubmissionStateError {
    #[error("a writer is already attached")]
    WriterAlreadyAttached,
    #[error("the writer outcome is already cached")]
    WriterAlreadyCompleted,
}

#[must_use = "the rejected writer remains owned by this value"]
pub struct AttachRejected<H> {
    reason: SubmissionStateError,
    writer: H,
}

impl<H> AttachRejected<H> {
    pub fn reason(&self) -> SubmissionStateError {
        self.reason
    }

    pub fn writer(&self) -> &H {
        &self.writer
    }

    pub fn into_writer(self) -> H {
        self.writer
    }

    pub fn into_parts(self) -> (SubmissionStateError, H) {
        (self.reason, self.writer)
    }
}

impl<H> fmt::Debug for AttachRejected<H> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AttachRejected")
            .field("reason", &self.reason)
            .finish_non_exhaustive()
    }
}

pub enum JobCreationView<'a, W> {
    Prepared {
        creation: &'a CheckedJobCreation,
        cancellation_requested: bool,
    },
    Submitted {
        creation: &'a CheckedJobCreation,
        cancellation_requested: bool,
    },
    Ready {
        creation: &'a CheckedJobCreation,
        outcome: &'a W,
        cancellation_requested: bool,
    },
}

/// Future readiness describes this writer only; it does not establish engine or resource closure.
#[must_use = "the caller owns the writer and must retain the state for its required lifetime"]
pub struct JobCreationState<H: Future<Output = W> + Unpin, W> {
    creation: CheckedJobCreation,
    writer: Option<H>,
    outcome: Option<W>,
    cancellation_requested: bool,
}

impl<H: Future<Output = W> + Unpin, W> JobCreationState<H, W> {
    pub fn new(creation: CheckedJobCreation) -> Self {
        Self {
            creation,
            writer: None,
            outcome: None,
            cancellation_requested: false,
        }
    }

    pub fn creation(&self) -> &CheckedJobCreation {
        &self.creation
    }

    pub fn attach_writer(&mut self, writer: H) -> Result<(), AttachRejected<H>> {
        let reason = if self.outcome.is_some() {
            Some(SubmissionStateError::WriterAlreadyCompleted)
        } else if self.writer.is_some() {
            Some(SubmissionStateError::WriterAlreadyAttached)
        } else {
            None
        };
        if let Some(reason) = reason {
            return Err(AttachRejected { reason, writer });
        }
        self.writer = Some(writer);
        Ok(())
    }

    pub fn request_cancel(&mut self) -> bool {
        let first_request = !self.cancellation_requested;
        self.cancellation_requested = true;
        first_request
    }

    pub fn cancellation_requested(&self) -> bool {
        self.cancellation_requested
    }

    pub fn outcome(&self) -> Option<&W> {
        self.outcome.as_ref()
    }

    pub fn view(&self) -> JobCreationView<'_, W> {
        let creation = &self.creation;
        let cancellation_requested = self.cancellation_requested;
        if let Some(outcome) = &self.outcome {
            JobCreationView::Ready {
                creation,
                outcome,
                cancellation_requested,
            }
        } else if self.writer.is_some() {
            JobCreationView::Submitted {
                creation,
                cancellation_requested,
            }
        } else {
            JobCreationView::Prepared {
                creation,
                cancellation_requested,
            }
        }
    }

    pub fn poll_writer(&mut self, context: &mut Context<'_>) -> Poll<&W> {
        if self.outcome.is_none() {
            if let Some(writer) = &mut self.writer {
                if let Poll::Ready(outcome) = Pin::new(writer).poll(context) {
                    self.outcome = Some(outcome);
                }
            }
        }
        match &self.outcome {
            Some(outcome) => Poll::Ready(outcome),
            None => Poll::Pending,
        }
    }
}
