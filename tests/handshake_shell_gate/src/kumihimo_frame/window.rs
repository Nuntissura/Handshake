//! Record the same borrowed pass inside the presenting window's submission.

use std::time::{Duration, Instant};

use ash::vk::{self, Handle};
use handshake_shell_surface::{ContentRefusal, Shell, WindowContent, WindowResources};
use handshake_shell_window::WindowKey;
use handshake_vulkan_renderer::{
    AttachmentFormat, ClaimInfo, DeviceLease, Extent, Frame, ImageLayout, OperationKind,
    RecordAborted, Recording, SwapchainInfo,
};
use kumihimo_vulkan::prepare::PreparedFrame;

use super::{Checkout, FrameSlot, FrameTimes, Resources, load_instance, prepare_pass};

/// Use a distinct slot for each window and retain it through the presenter's shutdown.
/// The source builds display lists for the supplied extent without calling back into the shell.
pub fn install_window_painter(
    shell: &Shell<'_>,
    key: WindowKey,
    slot: &'static FrameSlot,
    source: impl FnMut(&ClaimInfo, Extent) -> Result<(PreparedFrame, [u8; 4]), RecordAborted> + 'static,
) -> Result<(), ContentRefusal> {
    shell.set_content(key, Box::new(WindowPainter { slot, source, pending: None }))
}

// Only the presenter can call retire, after present returns, never between recording and handover.
struct WindowPainter<F> {
    slot: &'static FrameSlot,
    source: F,
    pending: Option<Pending>,
}

struct Pending {
    checkout: Checkout,
    swap: SwapchainInfo,
    clear: Option<[u8; 4]>,
}

impl<F> WindowContent for WindowPainter<F>
where
    F: FnMut(&ClaimInfo, Extent) -> Result<(PreparedFrame, [u8; 4]), RecordAborted>,
{
    fn prepare(
        &mut self,
        resources: &WindowResources<'_>,
        swap: SwapchainInfo,
    ) -> Result<(), RecordAborted> {
        let began = Instant::now();
        let info = resources.info();
        if self.pending.is_some() || info.operation != OperationKind::Display || !swap.usage.transfer_dst {
            return Err(RecordAborted);
        }
        let mut checkout = self.slot.checkout().map_err(|_| RecordAborted)?;
        if checkout.pass.is_some() {
            return Err(RecordAborted);
        }
        let lease = resources.lease().map_err(|_| RecordAborted)?;
        check_blit(&lease, swap.format)?;
        let (frame, clear) = (self.source)(&info, swap.extent)?;
        if frame.extent() != (swap.extent.width, swap.extent.height) {
            return Err(RecordAborted);
        }
        let source = began.elapsed();
        let pass = prepare_pass(Resources::Window(resources), lease, frame).map_err(|_| RecordAborted)?;
        let pipeline = pass.made_in;
        checkout.pass = Some(pass);
        let objects = began.elapsed() - source;
        let record = Duration::ZERO;
        self.slot.times().push(FrameTimes { began, source, objects, pipeline, record, whole: None, gpu: None });
        self.pending = Some(Pending { checkout, swap, clear: Some(clear) });
        Ok(())
    }

    fn record(
        &mut self,
        recording: &Recording<'_>,
        image: &Frame,
        end: ImageLayout,
    ) -> Result<(), RecordAborted> {
        let began = Instant::now();
        let pending = self.pending.as_mut().ok_or(RecordAborted)?;
        let clear = pending.clear.take().ok_or(RecordAborted)?;
        let pass = pending.checkout.pass.as_mut().ok_or(RecordAborted)?;
        let dst = image.attachment();
        if image.swapchain() != pending.swap.swapchain
            || dst.extent != pending.swap.extent
            || dst.format != pending.swap.format
            || dst.generation != pass.lease.generation()
            || !dst.usage.transfer_dst
            || !matches!(end, ImageLayout::Present | ImageLayout::TransferSrc)
            || (end == ImageLayout::TransferSrc && !dst.usage.transfer_src)
        {
            return Err(RecordAborted);
        }
        // SAFETY: the open command buffer and the pool are on this leased device.
        unsafe { pass.timer.start(pass.lease.handles().map_err(|_| RecordAborted)?, recording.command_buffer()) };
        // The owner checks the recording seat, generation and exact acquired frame.
        recording
            .transition(image, ImageLayout::Undefined, ImageLayout::TransferDst)
            .map_err(|_| RecordAborted)?;
        pass.transition(recording)?;
        pass.record(recording, clear).map_err(|_| RecordAborted)?;
        recording
            .transition(&pass.target, ImageLayout::ColorAttachment, ImageLayout::TransferSrc)
            .map_err(|_| RecordAborted)?;

        let src = pass.target.attachment().map_err(|_| RecordAborted)?;
        if src.extent != dst.extent || src.format != AttachmentFormat::Rgba8Unorm || !src.usage.transfer_src {
            return Err(RecordAborted);
        }
        let handles = pass.lease.handles().map_err(|_| RecordAborted)?;
        let far = vk::Offset3D {
            x: i32::try_from(dst.extent.width).map_err(|_| RecordAborted)?,
            y: i32::try_from(dst.extent.height).map_err(|_| RecordAborted)?,
            z: 1,
        };
        let layer = vk::ImageSubresourceLayers::default()
            .aspect_mask(vk::ImageAspectFlags::COLOR)
            .layer_count(1);
        let offsets = [vk::Offset3D::default(), far];
        let region = vk::ImageBlit::default()
            .src_subresource(layer)
            .src_offsets(offsets)
            .dst_subresource(layer)
            .dst_offsets(offsets);
        // SAFETY: both single-layer images and the open command buffer are on this leased
        // device. The owner checked the transitions, the source matches the prepared extent
        // and the unscaled blit converts channel order without changing the transfer function.
        unsafe {
            let instance = load_instance(handles);
            let device = ash::Device::load(instance.fp_v1_0(), vk::Device::from_raw(handles.device));
            device.cmd_blit_image(
                vk::CommandBuffer::from_raw(recording.command_buffer()),
                vk::Image::from_raw(src.image),
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                vk::Image::from_raw(dst.image),
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                &[region],
                vk::Filter::NEAREST,
            );
        }
        recording.transition(image, ImageLayout::TransferDst, end).map_err(|_| RecordAborted)?;
        // SAFETY: as for the start.
        unsafe { pass.timer.stop(pass.lease.handles().map_err(|_| RecordAborted)?, recording.command_buffer()) };
        if let Some(last) = self.slot.times().last_mut() {
            last.record = began.elapsed();
        }
        Ok(())
    }

    fn retire(&mut self) -> bool {
        // Even a refused present can have queued the work. The original lease checks all
        // submissions on this attachment. On early drop, Checkout returns it to the slot.
        if let Some(pending) = &mut self.pending {
            if pending.checkout.drain(Duration::ZERO).is_err() {
                return false;
            }
        }
        self.pending = None;
        true
    }
}

fn check_blit(lease: &DeviceLease, format: AttachmentFormat) -> Result<(), RecordAborted> {
    let dst = match format {
        AttachmentFormat::Rgba8Unorm => vk::Format::R8G8B8A8_UNORM,
        AttachmentFormat::Bgra8Unorm => vk::Format::B8G8R8A8_UNORM,
        _ => return Err(RecordAborted),
    };
    let handles = lease.handles().map_err(|_| RecordAborted)?;
    let physical = vk::PhysicalDevice::from_raw(handles.physical_device);
    // SAFETY: the live lease owns this physical device's instance for both queries.
    let supported = unsafe {
        let instance = load_instance(handles);
        let features = |format| {
            instance.get_physical_device_format_properties(physical, format).optimal_tiling_features
        };
        features(vk::Format::R8G8B8A8_UNORM).contains(vk::FormatFeatureFlags::BLIT_SRC)
            && features(dst).contains(vk::FormatFeatureFlags::BLIT_DST)
    };
    supported.then_some(()).ok_or(RecordAborted)
}
