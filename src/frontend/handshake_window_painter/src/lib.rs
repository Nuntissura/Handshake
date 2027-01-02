//! Draws one Kumihimo frame after the other into a window. What did not change stays on the graphics card.
//!
//! The graphics owner supplies the device, the memory, the command buffer, the submission and its settlement. Kumihimo
//! supplies a pipeline and recorded commands only. Kumihimo draws into an image of its own, which is then copied into
//! the window's image, because the two can have another order of colours.

mod device;
mod pass;

use ash::vk::{self, Handle};
use handshake_shell_surface::{WindowContent, WindowResources};
use handshake_vulkan_renderer::{
    AttachmentFormat, ClaimInfo, DeviceLease, Extent, Frame, ImageLayout, OperationKind, RecordAborted, Recording,
    SwapchainInfo,
};
pub use kumihimo_vulkan::kept::KeptFrame;

use device::load_instance;
use pass::Kept;

/// What draws in one window. `source` makes the picture for the given size in physical pixels, and the colour behind it
/// (red, green, blue, opacity). Its frames come from one `KeptFrames`. When it is told `true`, the frame before was not
/// drawn or the graphics card holds nothing any more: it must call `KeptFrames::invalidate` first. It runs on the
/// window's thread and must not call the shell.
pub fn painter(
    source: impl FnMut(&ClaimInfo, Extent, bool) -> Result<(KeptFrame, [u8; 4]), RecordAborted> + 'static,
) -> Box<dyn WindowContent> {
    Box::new(Painter { source, kept: None, pending: None, anew: true })
}

struct Painter<F> {
    source: F,
    kept: Option<Kept>,
    pending: Option<Pending>,
    /// The next frame cannot build on the last one.
    anew: bool,
}

/// The frame between its preparation and the end of the graphics card's work on it.
struct Pending {
    frame: KeptFrame,
    swap: SwapchainInfo,
    ground: [u8; 4],
    recorded: bool,
    submitted: bool,
}

impl<F> Painter<F> {
    /// Gives back everything on the device, when the graphics card is done with it. `false` means later.
    fn clear(&mut self) -> bool {
        if self.kept.as_mut().is_some_and(|kept| !kept.destroy()) {
            return false;
        }
        self.kept = None;
        self.pending = None;
        self.anew = true;
        true
    }
}

impl<F> WindowContent for Painter<F>
where
    F: FnMut(&ClaimInfo, Extent, bool) -> Result<(KeptFrame, [u8; 4]), RecordAborted>,
{
    fn prepare(&mut self, resources: &WindowResources<'_>, swap: SwapchainInfo) -> Result<(), RecordAborted> {
        let info = resources.info();
        if self.pending.is_some() || info.operation != OperationKind::Display || !swap.usage.transfer_dst {
            return Err(RecordAborted);
        }
        // The second time with nothing kept: what stayed of earlier frames can leave too little memory for this one.
        for _ in 0..2 {
            let lease = resources.lease().map_err(|_| RecordAborted)?;
            check_copy(&lease, swap.format)?;
            if self.kept.as_ref().is_some_and(|kept| !kept.stands(lease.generation())) && !self.clear() {
                return Err(RecordAborted);
            }
            if self.kept.is_none() {
                self.kept = Some(Kept::new(lease)?);
            }
            let anew = std::mem::replace(&mut self.anew, true);
            let (frame, ground) = (self.source)(&info, swap.extent, anew)?;
            if frame.extent() != (swap.extent.width, swap.extent.height) {
                return Err(RecordAborted);
            }
            if self.kept.as_mut().is_some_and(|kept| kept.ready(resources, &frame).is_ok()) {
                self.pending = Some(Pending { frame, swap, ground, recorded: false, submitted: false });
                return Ok(());
            }
            if !self.clear() {
                return Err(RecordAborted);
            }
        }
        Err(RecordAborted)
    }

    fn record(&mut self, recording: &Recording<'_>, image: &Frame, end: ImageLayout) -> Result<(), RecordAborted> {
        let (Some(pending), Some(kept)) = (self.pending.as_mut(), self.kept.as_mut()) else {
            return Err(RecordAborted);
        };
        if std::mem::replace(&mut pending.recorded, true) {
            return Err(RecordAborted);
        }
        let to = image.attachment();
        if image.swapchain() != pending.swap.swapchain
            || to.extent != pending.swap.extent
            || to.format != pending.swap.format
            || to.generation != kept.generation()
            || !to.usage.transfer_dst
            || !matches!(end, ImageLayout::Present | ImageLayout::TransferSrc)
            || (end == ImageLayout::TransferSrc && !to.usage.transfer_src)
        {
            return Err(RecordAborted);
        }
        // The owner checks that this is the open recording, the device and the acquired image.
        recording
            .transition(image, ImageLayout::Undefined, ImageLayout::TransferDst)
            .map_err(|_| RecordAborted)?;
        kept.record(recording, &pending.frame, pending.ground)?;
        recording
            .transition(kept.target()?, ImageLayout::ColorAttachment, ImageLayout::TransferSrc)
            .map_err(|_| RecordAborted)?;
        copy(kept, recording, to.image, to.extent)?;
        recording.transition(image, ImageLayout::TransferDst, end).map_err(|_| RecordAborted)
    }

    fn submitted(&mut self) {
        if let Some(pending) = &mut self.pending {
            pending.submitted = true;
            self.anew = false;
        }
    }

    fn retire(&mut self) -> bool {
        let Some(kept) = self.kept.as_mut() else {
            self.pending = None;
            return true;
        };
        // A refused present can have queued the work too. The lease knows all submissions of this window.
        if !kept.idle() {
            return false;
        }
        let drawn = self.pending.as_ref().is_some_and(|pending| pending.submitted);
        if kept.end_frame(drawn).is_err() {
            // The device is lost, or the objects are in doubt: nothing of them is used again.
            return self.clear();
        }
        self.pending = None;
        true
    }

    fn let_go(&mut self) -> bool {
        self.clear()
    }
}

impl<F> Drop for Painter<F> {
    fn drop(&mut self) {
        // The graphics card can still use what is not released: it is kept for as long as the program runs.
        if !self.clear() {
            std::mem::forget(self.kept.take());
        }
    }
}

fn copy(kept: &Kept, recording: &Recording<'_>, to: u64, extent: Extent) -> Result<(), RecordAborted> {
    let from = kept.target()?.attachment().map_err(|_| RecordAborted)?;
    if from.extent != extent || from.format != AttachmentFormat::Rgba8Unorm || !from.usage.transfer_src {
        return Err(RecordAborted);
    }
    kept.lease().handles().map_err(|_| RecordAborted)?;
    let corner = vk::Offset3D {
        x: i32::try_from(extent.width).map_err(|_| RecordAborted)?,
        y: i32::try_from(extent.height).map_err(|_| RecordAborted)?,
        z: 1,
    };
    let layer = vk::ImageSubresourceLayers::default().aspect_mask(vk::ImageAspectFlags::COLOR).layer_count(1);
    let whole = [vk::Offset3D::default(), corner];
    let region =
        vk::ImageBlit::default().src_subresource(layer).src_offsets(whole).dst_subresource(layer).dst_offsets(whole);
    // SAFETY: both images have one layer and are, with the open command buffer, on this leased device. The owner checked
    // the transitions, and the sizes are equal, so the copy only changes the order of the colours.
    unsafe {
        kept.gpu.cmd_blit_image(
            vk::CommandBuffer::from_raw(recording.command_buffer()),
            vk::Image::from_raw(from.image),
            vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
            vk::Image::from_raw(to),
            vk::ImageLayout::TRANSFER_DST_OPTIMAL,
            &[region],
            vk::Filter::NEAREST,
        );
    }
    Ok(())
}

/// Whether the device can copy between the two orders of colours.
fn check_copy(lease: &DeviceLease, format: AttachmentFormat) -> Result<(), RecordAborted> {
    let to = match format {
        AttachmentFormat::Rgba8Unorm => vk::Format::R8G8B8A8_UNORM,
        AttachmentFormat::Bgra8Unorm => vk::Format::B8G8R8A8_UNORM,
        _ => return Err(RecordAborted),
    };
    let handles = lease.handles().map_err(|_| RecordAborted)?;
    let physical = vk::PhysicalDevice::from_raw(handles.physical_device);
    // SAFETY: the live lease owns this physical device's instance for both questions.
    let supported = unsafe {
        let instance = load_instance(handles);
        let features = |format| instance.get_physical_device_format_properties(physical, format).optimal_tiling_features;
        features(vk::Format::R8G8B8A8_UNORM).contains(vk::FormatFeatureFlags::BLIT_SRC)
            && features(to).contains(vk::FormatFeatureFlags::BLIT_DST)
    };
    supported.then_some(()).ok_or(RecordAborted)
}
