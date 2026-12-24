//! Draws one prepared Kumihimo frame into an owner image and reads it back.
//!
//! The MT-203 owner supplies the device, the memory, the command buffer, the submission and its settlement.
//! Kumihimo supplies a pipeline and recorded commands only.

use ash::vk::{self, Handle};
use handshake_vulkan_renderer::{
    AccessRefusal, AttachmentFormat, AuthorizeRefusal, BufferMemory, BufferRequest, BufferUsage,
    Claim, DeviceHandles, DeviceLease, Extent, GpuClient, ImageLayout, ImageRequest, ImageUsage,
    MAX_WAIT, OwnerBuffer, OwnerImage, RecordAborted, ResourceRefusal, SubmissionObservation,
    SubmissionRefusal, SubmissionState, SubmitRefusal,
};
use kumihimo_vulkan::borrowed::{
    Bindings, BorrowError, BorrowedDevice, BorrowedLimits, BufferBinding, ImageBinding,
    ImageFormat, PassObjects, RecordedOnly, ReleaseAuthorization, TextureBinding,
};
use kumihimo_vulkan::prepare::{FrameCaps, PreparedFrame};

#[derive(Debug)]
pub enum DrawError {
    NotAuthorized(AuthorizeRefusal),
    Resource(ResourceRefusal),
    Access(AccessRefusal),
    Asset(BorrowError),
    Submit(SubmitRefusal),
    Observe(SubmissionRefusal),
    /// The work did not complete: still pending after [`MAX_WAIT`], or the device was lost.
    Unfinished(SubmissionState),
}

impl std::fmt::Display for DrawError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for DrawError {}

#[derive(Debug)]
pub struct DrawnFrame {
    /// Tightly packed RGBA8, as the device wrote it.
    pub rgba: Vec<u8>,
    pub recorded: RecordedOnly,
}

/// The asset's objects and the lease they were made from. They are destroyed once the owner says that no work
/// uses them, and before the lease returns. If that never becomes true, both are kept: the owner then keeps the
/// device too, and reports it at its close.
struct HeldPass {
    objects: Option<PassObjects>,
    lease: Option<DeviceLease>,
    device: BorrowedDevice,
}

impl Drop for HeldPass {
    fn drop(&mut self) {
        let (Some(mut objects), Some(lease)) = (self.objects.take(), self.lease.take()) else {
            return;
        };
        if lease.wait_release(MAX_WAIT).is_err() {
            std::mem::forget(lease);
            return;
        }
        let generation = self.device.generation;
        let authorization = if lease.handles().is_ok() {
            ReleaseAuthorization::Retired { generation }
        } else {
            ReleaseAuthorization::HandlesToReleaseAfterLoss { generation }
        };
        // SAFETY: the owner just confirmed that no work of this client runs on the leased device, and the lease
        // keeps that device alive until it is dropped below.
        let destroyed = unsafe { objects.destroy(self.device, authorization) };
        debug_assert_eq!(destroyed, Ok(()));
        drop(lease);
    }
}

/// Draws `frame` over `clear` under `claim` and returns its texels. Waits for the device, so it is not for a
/// frame loop.
pub fn draw_offscreen(
    client: &GpuClient,
    claim: &Claim,
    frame: PreparedFrame,
    clear: [u8; 4],
) -> Result<DrawnFrame, DrawError> {
    let lease = client.lease(claim).map_err(DrawError::NotAuthorized)?;
    let device = borrowed_device(lease.handles().map_err(DrawError::NotAuthorized)?);

    let (width, height) = frame.extent();
    let target = image(
        client,
        claim,
        (width, height),
        ImageUsage {
            color_attachment: true,
            transfer_src: true,
            ..ImageUsage::default()
        },
    )?;
    let textures = frame
        .textures()
        .iter()
        .map(|texture| {
            let usage = ImageUsage {
                sampled: true,
                transfer_dst: true,
                ..ImageUsage::default()
            };
            image(client, claim, (texture.width, texture.height), usage)
        })
        .collect::<Result<Vec<_>, _>>()?;
    let upload = upload_buffer(
        client,
        claim,
        frame.upload_bytes(),
        BufferUsage {
            transfer_src: true,
            ..BufferUsage::default()
        },
    )?;
    let instances = upload_buffer(
        client,
        claim,
        frame.instance_bytes(),
        BufferUsage {
            vertex: true,
            ..BufferUsage::default()
        },
    )?;
    let texels = u64::from(width) * u64::from(height) * 4;
    let readback = client
        .create_buffer(
            claim,
            &BufferRequest {
                size: texels,
                usage: BufferUsage::READBACK,
                memory: BufferMemory::Readback,
            },
        )
        .map_err(DrawError::Resource)?;

    let target_binding = image_binding(&target, device)?;
    let bindings = Bindings {
        target: target_binding,
        upload: buffer_binding(&upload, device)?,
        instances: buffer_binding(&instances, device)?,
        textures: frame
            .textures()
            .iter()
            .zip(&textures)
            .map(|(required, made)| {
                Ok(TextureBinding {
                    kind: required.kind,
                    image: image_binding(made, device)?,
                })
            })
            .collect::<Result<_, DrawError>>()?,
    };
    // SAFETY: the lease just confirmed the live device, every binding is an owner resource of the same claim and
    // generation with the stated usage, and the two buffers hold the frame's exact bytes. All of them outlive the
    // objects: locals drop in reverse order, so `held` goes first.
    let objects =
        unsafe { PassObjects::create(device, frame, bindings) }.map_err(DrawError::Asset)?;
    let mut held = HeldPass {
        objects: Some(objects),
        lease: Some(lease),
        device,
    };

    let mut recorded = None;
    let submission = client.submit(claim, |recording| {
        for texture in &textures {
            recording
                .transition(texture, ImageLayout::Undefined, ImageLayout::ShaderRead)
                .map_err(|_| RecordAborted)?;
        }
        recording
            .transition(
                &target,
                ImageLayout::Undefined,
                ImageLayout::ColorAttachment,
            )
            .map_err(|_| RecordAborted)?;
        let objects = held.objects.as_mut().expect("held until the end");
        // SAFETY: the owner's command buffer of the same generation is recording, no rendering is active, and
        // the transitions above put every image in the layout the asset asks for. The owner makes the host's
        // buffer writes visible by submitting after them.
        let outcome =
            unsafe { objects.record(device, recording.command_buffer(), target_binding, clear) };
        let succeeded = outcome.is_ok();
        recorded = Some(outcome);
        if !succeeded {
            return Err(RecordAborted);
        }
        recording
            .read_back(
                &target,
                ImageLayout::ColorAttachment,
                &readback,
                ImageLayout::TransferSrc,
            )
            .map_err(|_| RecordAborted)
    });
    let submission = match (submission, recorded) {
        (_, Some(Err(refused))) => return Err(DrawError::Asset(refused)),
        (submission, _) => submission.map_err(DrawError::Submit)?,
    };
    match client
        .wait(&submission, MAX_WAIT)
        .map_err(DrawError::Observe)?
    {
        SubmissionState::Finished(SubmissionObservation::Completed) => {}
        unfinished => return Err(DrawError::Unfinished(unfinished)),
    }
    let mut rgba = vec![0; texels as usize];
    readback.read(0, &mut rgba).map_err(DrawError::Access)?;
    Ok(DrawnFrame {
        rgba,
        recorded: recorded
            .and_then(Result::ok)
            .expect("a finished submission was recorded"),
    })
}

fn image(
    client: &GpuClient,
    claim: &Claim,
    (width, height): (u32, u32),
    usage: ImageUsage,
) -> Result<OwnerImage, DrawError> {
    client
        .create_image(
            claim,
            &ImageRequest {
                format: AttachmentFormat::Rgba8Unorm,
                extent: Extent { width, height },
                usage,
            },
        )
        .map_err(DrawError::Resource)
}

fn upload_buffer(
    client: &GpuClient,
    claim: &Claim,
    bytes: &[u8],
    usage: BufferUsage,
) -> Result<OwnerBuffer, DrawError> {
    let buffer = client
        .create_buffer(
            claim,
            &BufferRequest {
                // A frame without draws has no bytes; a buffer must have some.
                size: (bytes.len() as u64).max(1),
                usage,
                memory: BufferMemory::Upload,
            },
        )
        .map_err(DrawError::Resource)?;
    buffer.write(0, bytes).map_err(DrawError::Access)?;
    Ok(buffer)
}

fn image_binding(image: &OwnerImage, device: BorrowedDevice) -> Result<ImageBinding, DrawError> {
    let made = image.attachment().map_err(DrawError::NotAuthorized)?;
    Ok(ImageBinding {
        image: made.image,
        view: made.view,
        width: made.extent.width,
        height: made.extent.height,
        format: match made.format {
            AttachmentFormat::Rgba8Unorm => ImageFormat::Rgba8Unorm,
            other => ImageFormat::Other(other.vk_format() as u32),
        },
        generation: made.generation,
        device: device.device,
        sampled: made.usage.sampled,
        transfer_destination: made.usage.transfer_dst,
        color_attachment: made.usage.color_attachment,
    })
}

fn buffer_binding(
    buffer: &OwnerBuffer,
    device: BorrowedDevice,
) -> Result<BufferBinding, DrawError> {
    let made = buffer.handles().map_err(DrawError::NotAuthorized)?;
    Ok(BufferBinding {
        buffer: made.buffer,
        bytes: made.size as usize,
        generation: made.generation,
        device: device.device,
        vertex: made.usage.vertex,
        transfer_source: made.usage.transfer_src,
    })
}

/// What the asset needs to know of the leased device, as the driver answers it.
fn borrowed_device(handles: &DeviceHandles) -> BorrowedDevice {
    let physical = vk::PhysicalDevice::from_raw(handles.physical_device);
    // SAFETY: the caller's lease keeps the instance and device alive, the address is the loader's
    // `vkGetInstanceProcAddr`, and both calls only read properties.
    let (limits, max_buffer, format) = unsafe {
        let static_fn = ash::StaticFn {
            get_instance_proc_addr: std::mem::transmute::<usize, vk::PFN_vkGetInstanceProcAddr>(
                handles.get_instance_proc_addr,
            ),
        };
        let instance = ash::Instance::load(&static_fn, vk::Instance::from_raw(handles.instance));
        let mut vulkan13 = vk::PhysicalDeviceVulkan13Properties::default();
        let limits = {
            let mut all = vk::PhysicalDeviceProperties2::default().push_next(&mut vulkan13);
            instance.get_physical_device_properties2(physical, &mut all);
            all.properties.limits
        };
        let format = instance
            .get_physical_device_format_properties(physical, vk::Format::R8G8B8A8_UNORM)
            .optimal_tiling_features;
        (limits, vulkan13.max_buffer_size, format)
    };
    let recipe = vk::FormatFeatureFlags::COLOR_ATTACHMENT_BLEND
        | vk::FormatFeatureFlags::SAMPLED_IMAGE
        | vk::FormatFeatureFlags::TRANSFER_DST;
    BorrowedDevice {
        get_instance_proc_addr: handles.get_instance_proc_addr,
        instance: handles.instance,
        physical_device: handles.physical_device,
        device: handles.device,
        generation: handles.generation,
        api_version: handles.api_version,
        dynamic_rendering_enabled: handles.features.contains(&"dynamicRendering"),
        rgba8_recipe_supported: format.contains(recipe)
            && limits.max_push_constants_size >= 8
            && limits.max_per_stage_descriptor_sampled_images >= 3
            && limits.max_descriptor_set_sampled_images >= 3,
        limits: BorrowedLimits {
            target_width: limits
                .max_framebuffer_width
                .min(limits.max_viewport_dimensions[0]),
            target_height: limits
                .max_framebuffer_height
                .min(limits.max_viewport_dimensions[1]),
            texture_side: limits.max_image_dimension2_d,
            buffer_bytes: usize::try_from(max_buffer).unwrap_or(usize::MAX),
            descriptor_sets: FrameCaps::default().max_descriptors,
        },
    }
}
