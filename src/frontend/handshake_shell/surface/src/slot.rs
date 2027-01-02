//! One window's presentation: its client handle, its Display claim, its surface and what the presenter knows of its
//! swapchain. The GPU calls are here; when they are made is `host.rs`'s, what follows from them `decide.rs`'s.

use handshake_shell_window::{PhysicalSize, Refusal, WindowKey};
use handshake_vulkan_renderer::{
    AuthorizationProvenance, Claim, ClaimDisposition, ClaimRequest, ClientId, Extent, GpuClient,
    GpuOwner, ImageLayout, OperationId, OperationKind, OwnerSurface, PresentRefusal,
    PresentResult, Presented, PresentsProof, RebindRefusal, RecordAborted, SettleOutcome,
    SettleRefusal, Settlement, SubmissionObservation, SurfaceTarget, SwapchainInfo,
    SwapchainRequest, SwapchainStatus,
};
use std::time::Instant;

use crate::clear::ClearFrame;
use crate::content::{WindowContent, WindowResources};
use crate::decide::{Swap, Tried};
use crate::error::PresentError;
use crate::shell::PresentConfig;
use crate::readback::{readback_buffer, FrameReadback, PendingReadback, ReadbackError};
use crate::watch::PresentWatch;

/// A capture of a presented frame (the swapchain image itself, read back in the frame's own submission).
pub(crate) enum Capture {
    None,
    /// The next presented frame is read back.
    Wanted,
    Pending(Box<PendingReadback>),
    Done(Result<FrameReadback, ReadbackError>),
}

/// How a claim's settlement stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Settled {
    /// This call settled it (and released what it retained).
    Now,
    /// There is none (any more).
    Nothing,
    /// Work or resources of it may still exist: again later.
    Waiting,
    /// Refused for a reason that does not pass: recorded, and the claim is let go.
    Refused(SettleRefusal),
}

pub(crate) struct Slot {
    pub(crate) key: WindowKey,
    client: GpuClient,
    claim: Option<Claim>,
    pub(crate) content: Option<Box<dyn WindowContent>>,
    pub(crate) content_pending: bool,
    surface: Option<OwnerSurface>,
    /// The surface is at a call on another thread ([`Self::take_surface`]) and comes back.
    pub(crate) lent: bool,
    /// The application was told that the window can draw, or that it gets no surface.
    pub(crate) told: bool,
    pub(crate) swap: Swap,
    info: Option<SwapchainInfo>,
    /// The current swapchain was presented: replacing it leaves the owner a swapchain to end.
    presented_on_current: bool,
    pub(crate) watch: PresentWatch,
    pub(crate) closing: bool,
    /// The device was lost: the surface is released and the claim waits to be moved onto the device that replaces it
    /// (AC214-9). A window opened meanwhile has no claim yet and waits for the same device.
    pub(crate) lost: bool,
    pub(crate) destroy_asked: bool,
    pub(crate) error: Option<PresentError>,
    pub(crate) failures: u32,
    /// Suboptimal presents in a row: drawn again at once only twice, so a surface that stays suboptimal does not draw
    /// without end.
    pub(crate) suboptimal: u32,
    /// Acquires in a row that found no free image.
    pub(crate) not_ready: u32,
    pub(crate) retire_frames: u32,
    pub(crate) capture: Capture,
    /// Closing, its presents are being proven ended before the surface is released, until this time (MT-214 SF-2).
    pub(crate) proving: Option<Instant>,
    /// Closing, the window was hidden, with what the window crate answered: only once the proof ended (E5-F2).
    pub(crate) hidden: Option<Result<(), Refusal>>,
}

pub(crate) fn swapchain_request(inner: PhysicalSize, config: &PresentConfig) -> SwapchainRequest {
    SwapchainRequest {
        extent: Extent {
            width: inner.width,
            height: inner.height,
        },
        format: config.format,
        mode: config.mode,
    }
}

impl Slot {
    /// A client handle for a window, which has no claim and no surface yet.
    pub(crate) fn open(owner: &GpuOwner, config: &PresentConfig, key: WindowKey) -> Result<Self, PresentError> {
        let client = owner
            .attach_client(
                config.module,
                ClientId(config.client_base.saturating_add(key.number())),
            )
            .map_err(PresentError::Attach)?;
        Ok(Self {
            key,
            client,
            claim: None,
            content: None,
            content_pending: false,
            surface: None,
            lent: false,
            told: false,
            swap: Swap::None,
            info: None,
            presented_on_current: false,
            watch: PresentWatch::new(),
            closing: false,
            lost: false,
            destroy_asked: false,
            error: None,
            failures: 0,
            suboptimal: 0,
            not_ready: 0,
            retire_frames: 0,
            capture: Capture::None,
            proving: None,
            hidden: None,
        })
    }

    /// The window's Display claim, on the device that is there now.
    pub(crate) fn admit(&mut self, config: &PresentConfig) -> Result<(), PresentError> {
        self.claim = Some(admit(&self.client, self.key, config.reserve_per_window, config.provenance)?);
        Ok(())
    }

    pub(crate) fn swapchain(&self) -> Option<SwapchainInfo> {
        self.surface.as_ref().and_then(OwnerSurface::swapchain)
    }

    /// Lend the surface to a call on another thread; until [`Self::give_surface`] the window has none.
    pub(crate) fn take_surface(&mut self) -> Option<OwnerSurface> {
        let surface = self.surface.take();
        self.lent = surface.is_some();
        surface
    }

    pub(crate) fn give_surface(&mut self, surface: OwnerSurface) {
        self.surface = Some(surface);
        self.lent = false;
    }

    pub(crate) fn has_surface(&self) -> bool {
        self.surface.is_some()
    }

    pub(crate) fn recovery_surface_generation(&self) -> Result<u64, &'static str> {
        self.surface.as_ref().map(OwnerSurface::generation).ok_or_else(|| match self.error {
            Some(PresentError::Rebind(refusal)) => refusal.key(),
            Some(error) => error.code(),
            None => PresentRefusal::Released.key(),
        })
    }

    /// A swapchain of the window exists, suspended ones included: the owner counts it as live.
    pub(crate) fn holds_swapchain(&self) -> bool {
        self.surface.is_some() && self.info.is_some()
    }

    /// The current swapchain was presented.
    pub(crate) fn presented_on_current(&self) -> bool {
        self.presented_on_current
    }

    /// Acquire back images of the surface, so that the owner proves its presents ended (`OwnerSurface::prove_presents`).
    pub(crate) fn prove(&self) -> Result<PresentsProof, PresentRefusal> {
        self.surface
            .as_ref()
            .ok_or(PresentRefusal::Released)?
            .prove_presents()
    }

    /// Create the swapchain for the window's size now, or create it again with the current one as `oldSwapchain`
    /// (VUID-VkSwapchainCreateInfoKHR-oldSwapchain-01933). A window without size suspends it: on Win32 a surface's
    /// extent is always the window's, and "the window size may become (0, 0) ... (e.g. when the window is minimized),
    /// and so a swapchain cannot be created until the size changes" (Vulkan specification, WSI, Win32 Platform).
    /// Returns whether a presented swapchain was replaced, which the owner ends once its presents are proven ended.
    pub(crate) fn configure(
        &mut self,
        inner: PhysicalSize,
        config: &PresentConfig,
    ) -> Result<bool, PresentRefusal> {
        let surface = self.surface.as_ref().ok_or(PresentRefusal::Released)?;
        let made = surface.configure(&swapchain_request(inner, config));
        self.configured(made)
    }

    /// Take in what a configuration of this window's surface answered; the same answer as [`Self::configure`].
    pub(crate) fn configured(
        &mut self,
        made: Result<SwapchainStatus, PresentRefusal>,
    ) -> Result<bool, PresentRefusal> {
        let before = self.info.map(|info| info.swapchain);
        match made {
            Ok(SwapchainStatus::Ready(info)) => {
                self.swap = Swap::Ready;
                self.info = Some(info);
                let replaced = before.is_some_and(|old| old != info.swapchain);
                let presented = std::mem::take(&mut self.presented_on_current);
                Ok(replaced && presented)
            }
            // The old swapchain is kept, as the old one of the next configuration.
            Ok(SwapchainStatus::Suspended) => {
                self.swap = Swap::Suspended;
                Ok(false)
            }
            Err(refusal) => {
                self.swap = Swap::None;
                Err(refusal)
            }
        }
    }

    /// Stop acquiring: the window was minimised.
    pub(crate) fn suspend(&mut self) -> Result<(), PresentRefusal> {
        if let Some(surface) = &self.surface {
            surface.suspend()?;
        }
        self.swap = Swap::Suspended;
        Ok(())
    }

    /// A presentation error can follow a queued submission. Only the original
    /// lease can authorize destruction, even when present returned no submission.
    pub(crate) fn retire_content(&mut self) -> bool {
        if self.content_pending {
            self.content_pending = self.content.as_mut().is_some_and(|content| !content.retire());
        }
        !self.content_pending
    }

    /// The content also gives back what it keeps between frames.
    pub(crate) fn let_content_go(&mut self) -> bool {
        self.retire_content() && self.content.as_mut().is_none_or(|content| content.let_go())
    }

    /// Proof frames neither invoke application drawing nor fulfill an application capture.
    pub(crate) fn draw_proof(&mut self, frame: &ClearFrame) -> Tried {
        self.draw_frame(frame, true)
    }

    pub(crate) fn draw(&mut self, frame: &ClearFrame) -> Tried {
        self.draw_frame(frame, false)
    }

    fn draw_frame(&mut self, frame: &ClearFrame, proof: bool) -> Tried {
        if !self.retire_content() {
            return Tried::Refused(PresentRefusal::NotReady);
        }
        let (Some(surface), Some(claim)) = (self.surface.as_ref(), self.claim.as_ref()) else {
            return Tried::Refused(PresentRefusal::Released);
        };
        let Some(info) = self.info else {
            return Tried::Refused(PresentRefusal::NoSwapchain);
        };
        let mut content = self.content.as_mut().filter(|_| !proof);
        if content.is_none() && !info.usage.transfer_dst {
            return Tried::NotClearable;
        }
        let image = match surface.acquire() {
            Ok(image) => image,
            Err(refusal) => return Tried::Refused(refusal),
        };
        let attachment = *image.attachment();
        if let Some(draw) = &mut content {
            self.content_pending = true;
            let resources = WindowResources { client: &self.client, claim };
            if draw.prepare(&resources, info).is_err() {
                return Tried::Refused(PresentRefusal::RecordAborted);
            }
        }
        let capture = match self.capture {
            Capture::Wanted if proof => None,
            Capture::Wanted if !attachment.usage.transfer_src => {
                self.capture = Capture::Done(Err(ReadbackError::NotReadable));
                None
            }
            Capture::Wanted => {
                match readback_buffer(&self.client, claim, attachment.format, attachment.extent) {
                    Ok(buffer) => Some(buffer),
                    Err(error) => {
                        self.capture = Capture::Done(Err(error));
                        None
                    }
                }
            }
            _ => None,
        };
        let presented = self.client.present(claim, image, |recording, image| {
            // Leaves the image in PRESENT_SRC_KHR (VUID-VkPresentInfoKHR-pImageIndices-01430).
            let end = if capture.is_some() {
                ImageLayout::TransferSrc
            } else {
                ImageLayout::Present
            };
            if let Some(draw) = content {
                draw.record(recording, image, end)?;
            } else {
                frame
                    .record(recording, image, attachment.format, ImageLayout::Undefined, end)
                    .map_err(|_| RecordAborted)?;
            }
            if let Some(buffer) = &capture {
                recording
                    .read_back(image, end, buffer, ImageLayout::Present)
                    .map_err(|_| RecordAborted)?;
            }
            Ok(())
        });
        match presented {
            Ok(Presented { submission, result }) => {
                if let Some(draw) = self.content.as_mut().filter(|_| !proof) {
                    draw.submitted();
                }
                let shown = matches!(
                    result,
                    PresentResult::Presented | PresentResult::Suboptimal
                );
                if shown {
                    self.presented_on_current = true;
                    if let Some(buffer) = capture {
                        self.capture = Capture::Pending(Box::new(PendingReadback::new(
                            None,
                            buffer,
                            submission,
                            attachment.format,
                            attachment.extent,
                        )));
                    }
                }
                Tried::Shown(result)
            }
            Err(refusal) => Tried::Refused(refusal),
        }
    }

    /// Look at a pending capture without waiting. Returns whether it is still pending.
    pub(crate) fn poll_capture(&mut self) -> bool {
        let Capture::Pending(pending) = &self.capture else {
            return false;
        };
        match pending.poll(&self.client) {
            Ok(None) => true,
            Ok(Some(readback)) => {
                self.capture = Capture::Done(Ok(readback));
                false
            }
            Err(error) => {
                self.capture = Capture::Done(Err(error));
                false
            }
        }
    }

    /// Release the surface: the owner destroys its swapchains and the surface once their work and presents ended, and
    /// then drops the window's target. Returns whether there was one.
    pub(crate) fn release_surface(&mut self) -> bool {
        // The owner retains an outstanding surface independently. The slot keeps
        // any unresolved pass and its lease through the later settlement attempts.
        self.retire_content();
        self.proving = None;
        self.info = None;
        self.swap = Swap::None;
        self.presented_on_current = false;
        if let Capture::Pending(_) | Capture::Wanted = self.capture {
            self.capture = Capture::None;
        }
        self.watch.set_probe(None);
        self.surface.take().is_some()
    }

    /// Make the surface on the window `target` names: the first one, or a new one after the old one was lost.
    pub(crate) fn remake_surface(
        &mut self,
        target: Box<dyn SurfaceTarget>,
    ) -> Result<(), PresentError> {
        self.release_surface();
        let claim = self.claim.as_ref().ok_or(PresentError::Frame(PresentRefusal::Released))?;
        let surface = self
            .client
            .create_surface(claim, target)
            .map_err(PresentError::Surface)?;
        self.watch.set_probe(Some(surface.probe()));
        self.give_surface(surface);
        self.swap = Swap::Stale;
        self.lost = false;
        Ok(())
    }

    /// The device was lost: let go of the surface (the owner ends it with the lost device), and end what cannot survive
    /// with a typed outcome: a capture that was pending ends as the lost device's submission did. The claim stays; it is
    /// moved by [`Self::rebind`]. Returns whether there was a surface.
    pub(crate) fn lose(&mut self) -> bool {
        let pending = matches!(self.capture, Capture::Pending(_));
        let had = self.release_surface();
        if pending {
            self.capture = Capture::Done(Err(ReadbackError::Ended(SubmissionObservation::DeviceLost)));
        }
        self.lost = true;
        had
    }

    /// Move the claim onto the device that replaced the lost one (`GpuClient::rebind_claim`). A claim that is already on
    /// the current generation stays as it is.
    ///
    /// # Errors
    ///
    /// The owner's refusal; the claim stays as it was.
    pub(crate) fn rebind(&mut self) -> Result<(), RebindRefusal> {
        let Some(claim) = self.claim.as_ref() else {
            return Err(RebindRefusal::NotOpen);
        };
        match self.client.rebind_claim(claim) {
            Ok(moved) => {
                self.claim = Some(moved);
                Ok(())
            }
            Err(RebindRefusal::NotLost) => Ok(()),
            Err(refusal) => Err(refusal),
        }
    }

    /// Settle the window's claim once, with what the owner observed, and release what it retains. Only after the
    /// surface was released.
    pub(crate) fn settle(&mut self) -> Settled {
        if self.surface.is_some() || !self.let_content_go() {
            return Settled::Waiting;
        }
        let Some(claim) = self.claim.as_ref() else {
            return Settled::Nothing;
        };
        let _ = self.client.poll();
        let mut outcome = SettleOutcome::Completed;
        for _ in 0..2 {
            match self.client.settle(claim, Settlement::clean(outcome)) {
                Ok(receipt) => {
                    if let ClaimDisposition::Retained { .. } = receipt.disposition {
                        let _ = self.client.release_retained(claim);
                    }
                    self.claim = None;
                    return Settled::Now;
                }
                Err(SettleRefusal::OutcomeContradicted { observed }) => {
                    outcome = if observed.lost > 0 {
                        SettleOutcome::Lost
                    } else if observed.completed == 0 {
                        SettleOutcome::NoEffect
                    } else {
                        SettleOutcome::Completed
                    };
                }
                Err(
                    SettleRefusal::InFlight { .. }
                    | SettleRefusal::LeaseOutstanding { .. }
                    | SettleRefusal::ResourcesOutstanding { .. },
                ) => return Settled::Waiting,
                Err(
                    SettleRefusal::DoubleRelease
                    | SettleRefusal::LateRelease
                    | SettleRefusal::AlreadySettled,
                ) => {
                    self.claim = None;
                    return Settled::Nothing;
                }
                Err(refusal) => {
                    self.claim = None;
                    return Settled::Refused(refusal);
                }
            }
        }
        Settled::Waiting
    }

    /// Let the claim go unsettled: the owner closes it once it observed the end of its work.
    pub(crate) fn abandon_claim(&mut self) -> bool {
        self.claim.take().is_some()
    }

    pub(crate) fn holds_claim(&self) -> bool {
        self.claim.is_some()
    }
}

fn admit(
    client: &GpuClient,
    key: WindowKey,
    reserve_bytes: u64,
    provenance: AuthorizationProvenance,
) -> Result<Claim, PresentError> {
    let request = ClaimRequest {
        operation: OperationKind::Display,
        operation_id: OperationId(u128::from(key.number())),
        reserve_bytes,
        provenance,
    };
    client.admit(&request).map_err(PresentError::Admission)
}
