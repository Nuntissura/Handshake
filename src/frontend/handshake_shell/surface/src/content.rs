//! A window's optional drawing on its existing Display claim.

use handshake_shell_window::Refusal;
use handshake_vulkan_renderer::{
    AuthorizeRefusal, BufferRequest, Claim, ClaimInfo, DeviceLease, Frame, GpuClient, ImageLayout,
    ImageRequest, OwnerBuffer, OwnerImage, RecordAborted, Recording, ResourceRefusal, SwapchainInfo,
};

/// Why a window did not take a drawing provider.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContentRefusal {
    /// A window keeps its provider through resize, loss and recovery.
    AlreadyInstalled,
    /// The window is unavailable or refused a frame request.
    Window(Refusal),
}

/// Allocation and lease access only. The presenter owns admission, submission and settlement.
pub struct WindowResources<'a> {
    pub(crate) client: &'a GpuClient,
    pub(crate) claim: &'a Claim,
}

impl WindowResources<'_> {
    /// Identity of the Display claim used by this frame.
    pub fn info(&self) -> ClaimInfo {
        self.claim.info()
    }

    /// Borrow the device for this claim, retaining the lease through retirement.
    pub fn lease(&self) -> Result<DeviceLease, AuthorizeRefusal> {
        self.client.lease(self.claim)
    }

    /// Allocate an owner image within this window's reservation.
    pub fn create_image(&self, request: &ImageRequest) -> Result<OwnerImage, ResourceRefusal> {
        self.client.create_image(self.claim, request)
    }

    /// Allocate an owner buffer within this window's reservation.
    pub fn create_buffer(&self, request: &BufferRequest) -> Result<OwnerBuffer, ResourceRefusal> {
        self.client.create_buffer(self.claim, request)
    }
}

/// Records into this window's presentation submission. Calls run on the window thread.
/// Never wait for the GPU or reenter the shell here. Keep borrowed objects and their original
/// lease alive until the owner confirms retirement, including on an error or cancellation.
pub trait WindowContent {
    /// Prepare one acquired frame using only its own window's resources.
    fn prepare(
        &mut self,
        resources: &WindowResources<'_>,
        swap: SwapchainInfo,
    ) -> Result<(), RecordAborted>;

    /// Draw into the acquired image, entering Undefined and leaving it in `end`.
    /// The presenter handles any requested capture and the transition after capture.
    fn record(
        &mut self,
        recording: &Recording<'_>,
        image: &Frame,
        end: ImageLayout,
    ) -> Result<(), RecordAborted>;

    /// The frame recorded last was handed to the graphics card. Without this call before [`Self::retire`] it was not
    /// drawn, as far as the presenter knows.
    fn submitted(&mut self) {}

    /// Release the last preparation when safe, including after a failed handover.
    /// Return false to retry on a later look. Retain unresolved work even on shutdown.
    fn retire(&mut self) -> bool;

    /// Give back everything that stays between frames, the lease too: the device was lost or the window goes. Called
    /// after [`Self::retire`] agreed; return false to be asked again. The device is replaced, and the claim settled,
    /// only after this.
    fn let_go(&mut self) -> bool {
        true
    }
}
