//! Draws one prepared Kumihimo frame into each frame of a window.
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
pub use kumihimo_vulkan::prepare::PreparedFrame;

use device::load_instance;
use pass::Pass;

/// What draws in one window. `source` makes the picture for the given size in physical pixels, and the colour behind it
/// (red, green, blue, opacity). It runs on the window's thread and must not call the shell.
pub fn painter(
    source: impl FnMut(&ClaimInfo, Extent) -> Result<(PreparedFrame, [u8; 4]), RecordAborted> + 'static,
) -> Box<dyn WindowContent> {
    Box::new(Painter { source, pending: None })
}

struct Painter<F> {
    source: F,
    pending: Option<Pending>,
}

/// The frame between its preparation and the end of the graphics card's work on it.
struct Pending {
    pass: Box<Pass>,
    swap: SwapchainInfo,
    ground: [u8; 4],
    recorded: bool,
}

impl<F> WindowContent for Painter<F>
where
    F: FnMut(&ClaimInfo, Extent) -> Result<(PreparedFrame, [u8; 4]), RecordAborted>,
{
    fn prepare(&mut self, resources: &WindowResources<'_>, swap: SwapchainInfo) -> Result<(), RecordAborted> {
        let info = resources.info();
        if self.pending.is_some() || info.operation != OperationKind::Display || !swap.usage.transfer_dst {
            return Err(RecordAborted);
        }
        let lease = resources.lease().map_err(|_| RecordAborted)?;
        check_copy(&lease, swap.format)?;
        let (frame, ground) = (self.source)(&info, swap.extent)?;
        if frame.extent() != (swap.extent.width, swap.extent.height) {
            return Err(RecordAborted);
        }
        let pass = Pass::prepare(resources, lease, frame).map_err(|_| RecordAborted)?;
        self.pending = Some(Pending { pass, swap, ground, recorded: false });
        Ok(())
    }

    fn record(&mut self, recording: &Recording<'_>, image: &Frame, end: ImageLayout) -> Result<(), RecordAborted> {
        let pending = self.pending.as_mut().ok_or(RecordAborted)?;
        if std::mem::replace(&mut pending.recorded, true) {
            return Err(RecordAborted);
        }
        let pass = &mut pending.pass;
        let to = image.attachment();
        if image.swapchain() != pending.swap.swapchain
            || to.extent != pending.swap.extent
            || to.format != pending.swap.format
            || to.generation != pass.lease.generation()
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
        pass.record(recording, pending.ground).map_err(|_| RecordAborted)?;
        recording
            .transition(&pass.target, ImageLayout::ColorAttachment, ImageLayout::TransferSrc)
            .map_err(|_| RecordAborted)?;
        copy(pass, recording, to.image, to.extent)?;
        recording.transition(image, ImageLayout::TransferDst, end).map_err(|_| RecordAborted)
    }

    fn retire(&mut self) -> bool {
        // A refused present can have queued the work too. The lease of this frame knows all of its submissions.
        let released = self.pending.as_mut().is_none_or(|pending| pending.pass.release());
        if released {
            self.pending = None;
        }
        released
    }
}

impl<F> Drop for Painter<F> {
    fn drop(&mut self) {
        // The graphics card can still use what is not released: it is kept for as long as the program runs.
        if let Some(mut pending) = self.pending.take() {
            if !pending.pass.release() {
                std::mem::forget(pending);
            }
        }
    }
}

fn copy(pass: &Pass, recording: &Recording<'_>, to: u64, extent: Extent) -> Result<(), RecordAborted> {
    let from = pass.target.attachment().map_err(|_| RecordAborted)?;
    if from.extent != extent || from.format != AttachmentFormat::Rgba8Unorm || !from.usage.transfer_src {
        return Err(RecordAborted);
    }
    let handles = pass.lease.handles().map_err(|_| RecordAborted)?;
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
        let instance = load_instance(handles);
        let device = ash::Device::load(instance.fp_v1_0(), vk::Device::from_raw(handles.device));
        device.cmd_blit_image(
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
