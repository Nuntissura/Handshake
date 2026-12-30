//! Native commands accept only grants issued here. The underlying owner repeats
//! its ordinary authorization at placement and queue hand-over.

use super::{PortClient, PortGrant};
use crate::{
    BufferRequest, DeviceBinding, DeviceFault, DeviceIdentity, Frame, ImageRequest, OwnerBuffer,
    OwnerImage, OwnerSurface, PresentRefusal, Presented, RecordAborted, Recording, ResourceRefusal,
    Submission, SubmissionRefusal, SubmissionState, SubmitRefusal, SurfaceTarget,
};
use std::time::Duration;

impl PortClient {
    pub fn identity(&self) -> DeviceIdentity {
        self.client.identity()
    }

    pub fn device(&self) -> Option<DeviceBinding> {
        self.client.device()
    }

    pub fn create_image(
        &self,
        grant: &PortGrant,
        request: &ImageRequest,
    ) -> Result<OwnerImage, ResourceRefusal> {
        let claim = self.claim(grant).map_err(ResourceRefusal::NotAuthorized)?;
        self.client.create_image(claim, request)
    }

    pub fn create_buffer(
        &self,
        grant: &PortGrant,
        request: &BufferRequest,
    ) -> Result<OwnerBuffer, ResourceRefusal> {
        let claim = self.claim(grant).map_err(ResourceRefusal::NotAuthorized)?;
        self.client.create_buffer(claim, request)
    }

    pub fn create_surface(
        &self,
        grant: &PortGrant,
        target: Box<dyn SurfaceTarget>,
    ) -> Result<OwnerSurface, ResourceRefusal> {
        let claim = self.claim(grant).map_err(ResourceRefusal::NotAuthorized)?;
        self.client.create_surface(claim, target)
    }

    pub fn submit<F>(&self, grant: &PortGrant, record: F) -> Result<Submission, SubmitRefusal>
    where
        F: FnOnce(&Recording<'_>) -> Result<(), RecordAborted>,
    {
        let claim = self.claim(grant).map_err(SubmitRefusal::NotAuthorized)?;
        self.client.submit(claim, record)
    }

    pub fn present<F>(
        &self,
        grant: &PortGrant,
        frame: Frame,
        record: F,
    ) -> Result<Presented, PresentRefusal>
    where
        F: FnOnce(&Recording<'_>, &Frame) -> Result<(), RecordAborted>,
    {
        let claim = self.claim(grant).map_err(PresentRefusal::NotAuthorized)?;
        self.client.present(claim, frame, record)
    }

    #[cfg(feature = "fault-seam")]
    pub fn try_loss(
        &self,
        grant: &PortGrant,
        deadline: std::time::Instant,
    ) -> Result<(), SubmitRefusal> {
        let claim = self.claim(grant).map_err(SubmitRefusal::NotAuthorized)?;
        self.client.try_loss(claim, deadline)
    }

    pub fn observe(&self, submission: &Submission) -> Result<SubmissionState, SubmissionRefusal> {
        self.client.observe(submission)
    }

    pub fn wait(
        &self,
        submission: &Submission,
        timeout: Duration,
    ) -> Result<SubmissionState, SubmissionRefusal> {
        self.client.wait(submission, timeout)
    }

    pub fn poll(&self) -> Result<(), DeviceFault> {
        self.client.poll()
    }
}
