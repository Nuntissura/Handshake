//! Draws one prepared Kumihimo frame into an owner image for readback or presentation.
//!
//! The MT-203 owner supplies the device, the memory, the command buffer, the submission and its settlement.
//! Kumihimo supplies a pipeline and recorded commands only.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use ash::vk::{self, Handle};
#[cfg(windows)]
use handshake_shell_surface::WindowResources;
use handshake_vulkan_renderer::{
    AccessRefusal, AttachmentFormat, AuthorizeRefusal, BufferMemory, BufferRequest, BufferUsage,
    DeviceHandles, DeviceLease, Extent, ImageLayout, ImageRequest, ImageUsage, MAX_WAIT, OwnerBuffer,
    OwnerImage, PortClient, PortGrant, RecordAborted, Recording, ReleaseRefusal, ResourceRefusal,
    Submission, SubmissionObservation, SubmissionRefusal, SubmissionState, SubmitRefusal,
    port::{ClientRefusal, GpuClientPort},
};
use kumihimo_vulkan::borrowed::{
    Bindings, BorrowError, BorrowedDevice, BorrowedLimits, BufferBinding, ImageBinding,
    ImageFormat, PassObjects, RecordedOnly, ReleaseAuthorization, TextureBinding,
};
use kumihimo_vulkan::prepare::{FrameCaps, PreparedFrame};

mod timer;
#[cfg(windows)]
mod window;
#[cfg(windows)]
pub use window::install_window_painter;

#[derive(Debug)]
pub enum DrawError {
    Occupied,
    Grant(ClientRefusal),
    Release(ReleaseRefusal),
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

/// One fixed slot per gate client. Its caller supplies storage lasting through shutdown so even
/// cancellation or unwinding cannot discard a submitted pass. No owner points back to this slot.
pub struct FrameSlot {
    slot: Mutex<Slot>,
    times: Mutex<Vec<FrameTimes>>,
}

/// What one frame of a window took.
#[derive(Clone, Copy, Debug)]
pub struct FrameTimes {
    began: Instant,
    /// The source: layout, display list and the frame's bytes.
    pub source: Duration,
    /// The owner's resources and the asset's pipeline for this frame.
    pub objects: Duration,
    /// Of those, the asset's own: layouts, pipeline and descriptors, made anew for every frame.
    pub pipeline: Duration,
    /// Recording the commands.
    pub record: Duration,
    /// From the start until the frame was submitted and handed to the system: all of the above and more.
    pub whole: Option<Duration>,
    /// Timestamp queries around the frame's commands.
    pub gpu: Option<Duration>,
}

enum Slot {
    Empty,
    Busy,
    Held(Box<HeldPass>),
}

struct HeldPass {
    objects: PassObjects,
    submission: Option<Submission>,
    target: OwnerImage,
    textures: Vec<OwnerImage>,
    upload: OwnerBuffer,
    instances: OwnerBuffer,
    readback: Option<OwnerBuffer>,
    capabilities: Capabilities,
    timer: timer::Timer,
    /// How long the asset took for `objects`.
    made_in: Duration,
    // Last to drop, after explicit pass destruction and every binding.
    lease: DeviceLease,
}

impl HeldPass {
    fn transition(&self, recording: &Recording<'_>) -> Result<(), RecordAborted> {
        for texture in &self.textures {
            recording
                .transition(texture, ImageLayout::Undefined, ImageLayout::ShaderRead)
                .map_err(|_| RecordAborted)?;
        }
        recording
            .transition(&self.target, ImageLayout::Undefined, ImageLayout::ColorAttachment)
            .map_err(|_| RecordAborted)?;
        Ok(())
    }

    fn record(&mut self, recording: &Recording<'_>, clear: [u8; 4]) -> Result<RecordedOnly, DrawError> {
        self.upload.handles().map_err(DrawError::NotAuthorized)?;
        self.instances.handles().map_err(DrawError::NotAuthorized)?;
        for texture in &self.textures {
            texture.attachment().map_err(DrawError::NotAuthorized)?;
        }
        let handles = self.lease.handles().map_err(DrawError::NotAuthorized)?;
        let device = borrowed_device(handles, self.capabilities);
        let target = image_binding(&self.target, device)?;
        if recording.generation() != device.generation {
            return Err(DrawError::Asset(BorrowError::DeviceMismatch));
        }
        // SAFETY: the owner authorized this command buffer and the original bindings on this
        // generation. The transitions in Self::transition established the required layouts.
        unsafe { self.objects.record(device, recording.command_buffer(), target, clear) }
            .map_err(DrawError::Asset)
    }
}

struct Checkout {
    slot: &'static FrameSlot,
    pass: Option<Box<HeldPass>>,
}

impl Drop for Checkout {
    fn drop(&mut self) {
        let next = self.pass.take().map_or(Slot::Empty, Slot::Held);
        *self.slot.slot.lock().unwrap_or_else(|e| e.into_inner()) = next;
    }
}

#[derive(Debug)]
pub struct Retirement {
    pub generation: u64,
    pub submission: Option<SubmissionState>,
    pub authorization: ReleaseAuthorization,
}

impl FrameSlot {
    pub const fn new() -> Self {
        Self { slot: Mutex::new(Slot::Empty), times: Mutex::new(Vec::new()) }
    }

    fn times(&self) -> std::sync::MutexGuard<'_, Vec<FrameTimes>> {
        self.times.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Call in the loop's own event of the frame, which comes after the presenter submitted and presented it.
    pub fn handed_over(&self) {
        if let Some(last) = self.times().last_mut().filter(|last| last.whole.is_none()) {
            last.whole = Some(last.began.elapsed());
        }
    }

    /// The times of every window frame since the last call, but the newest: the graphics card still works on it.
    pub fn take_times_but_last(&self) -> Vec<FrameTimes> {
        let mut times = self.times();
        let keep = times.len().saturating_sub(1);
        times.drain(..keep).collect()
    }

    // Only the state transfer takes the lock. The owner and callbacks run outside it.
    fn checkout(&'static self) -> Result<Checkout, DrawError> {
        let mut slot = self.slot.lock().unwrap_or_else(|e| e.into_inner());
        let pass = match std::mem::replace(&mut *slot, Slot::Busy) {
            Slot::Busy => return Err(DrawError::Occupied),
            Slot::Empty => None,
            Slot::Held(pass) => Some(pass),
        };
        Ok(Checkout { slot: self, pass })
    }

    /// Call after each frame, cancellation or error and before shutdown. A refusal leaves this
    /// exact pass in the slot for the next drain, including after loss or client revocation.
    pub fn drain(&'static self, timeout: Duration) -> Result<Option<Retirement>, DrawError> {
        self.checkout()?.drain(timeout)
    }
}

impl Checkout {
    fn drain(&mut self, timeout: Duration) -> Result<Option<Retirement>, DrawError> {
        let Some(pass) = self.pass.as_mut() else {
            return Ok(None);
        };
        pass.lease.wait_release(timeout).map_err(DrawError::Release)?;
        let generation = pass.lease.generation();
        let submission = pass.submission.as_ref().map(Submission::state);
        if submission == Some(SubmissionState::Pending) {
            return Err(DrawError::Unfinished(SubmissionState::Pending));
        }
        let (handles, authorization) = match pass.lease.handles() {
            Ok(handles) => (handles, ReleaseAuthorization::Retired { generation }),
            Err(_) => (
                pass.lease.handles_to_release(),
                ReleaseAuthorization::HandlesToReleaseAfterLoss { generation },
            ),
        };
        let device = borrowed_device(handles, pass.capabilities);
        // SAFETY: the owner confirmed retirement of this client's work on the original leased
        // generation. Every binding remains live until destroy succeeds.
        unsafe { pass.objects.destroy(device, authorization) }.map_err(DrawError::Asset)?;
        let finished = submission == Some(SubmissionState::Finished(SubmissionObservation::Completed))
            || (submission.is_none() && matches!(authorization, ReleaseAuthorization::Retired { .. }));
        // SAFETY: as above; the pool was made on this generation and is used no more.
        let gpu = unsafe { pass.timer.finish(handles, finished) };
        if let Some(last) = self.slot.times().last_mut().filter(|last| last.gpu.is_none()) {
            last.gpu = gpu;
        }
        drop(self.pass.take());
        Ok(Some(Retirement { generation, submission, authorization }))
    }
}

/// Dropping this handle cancels readback. The slot still owns all work until an explicit drain.
#[must_use = "read the frame or cancel it, then drain the frame slot"]
pub struct Submitted<'a> {
    checkout: Checkout,
    client: &'a PortClient,
    recorded: RecordedOnly,
    texels: usize,
}

impl Submitted<'_> {
    pub fn submission(&self) -> &Submission {
        self.checkout.pass.as_ref().unwrap().submission.as_ref().unwrap()
    }

    pub fn read(self) -> Result<DrawnFrame, DrawError> {
        match self.client.wait(self.submission(), MAX_WAIT).map_err(DrawError::Observe)? {
            SubmissionState::Finished(SubmissionObservation::Completed) => {}
            unfinished => return Err(DrawError::Unfinished(unfinished)),
        }
        let mut rgba = vec![0; self.texels];
        let pass = self.checkout.pass.as_ref().unwrap();
        pass.readback.as_ref().unwrap().read(0, &mut rgba).map_err(DrawError::Access)?;
        Ok(DrawnFrame { rgba, recorded: self.recorded })
    }
}

// The gate can draw under either the published client grant or the presenting window's
// existing Display reservation. A pass never switches between them.
#[derive(Clone, Copy)]
enum Resources<'a> {
    Offscreen(&'a PortClient, &'a PortGrant),
    #[cfg(windows)]
    Window(&'a WindowResources<'a>),
}

impl Resources<'_> {
    fn image(self, request: &ImageRequest) -> Result<OwnerImage, ResourceRefusal> {
        match self {
            Self::Offscreen(client, grant) => client.create_image(grant, request),
            #[cfg(windows)]
            Self::Window(window) => window.create_image(request),
        }
    }

    fn buffer(self, request: &BufferRequest) -> Result<OwnerBuffer, ResourceRefusal> {
        match self {
            Self::Offscreen(client, grant) => client.create_buffer(grant, request),
            #[cfg(windows)]
            Self::Window(window) => window.create_buffer(request),
        }
    }
}

/// Draw into a host-owned target without waiting. The next draw requires a drained slot.
pub fn draw_offscreen<'a>(
    slot: &'static FrameSlot,
    client: &'a PortClient,
    claim: &PortGrant,
    frame: PreparedFrame,
    clear: [u8; 4],
) -> Result<Submitted<'a>, DrawError> {
    let mut checkout = slot.checkout()?;
    if checkout.pass.is_some() {
        return Err(DrawError::Occupied);
    }
    let lease = client.lease(claim).map_err(DrawError::Grant)?;
    let (width, height) = frame.extent();
    let texels = u64::from(width) * u64::from(height) * 4;
    let pass = prepare_pass(Resources::Offscreen(client, claim), lease, frame)?;
    let held = checkout.pass.insert(pass);

    let mut recorded = None;
    let submission = client.submit(claim, |recording| {
        held.transition(recording)?;
        let outcome = held.record(recording, clear);
        let succeeded = outcome.is_ok();
        recorded = Some(outcome);
        if !succeeded {
            return Err(RecordAborted);
        }
        recording
            .read_back(
                &held.target,
                ImageLayout::ColorAttachment,
                held.readback.as_ref().ok_or(RecordAborted)?,
                ImageLayout::TransferSrc,
            )
            .map_err(|_| RecordAborted)
    });
    if let Some(Err(refusal)) = recorded {
        return Err(refusal);
    }
    held.submission = Some(submission.map_err(DrawError::Submit)?);
    let recorded = recorded.and_then(Result::ok).expect("a submitted pass was recorded");
    Ok(Submitted { checkout, client, recorded, texels: texels as usize })
}

fn prepare_pass(
    resources: Resources<'_>,
    lease: DeviceLease,
    frame: PreparedFrame,
) -> Result<Box<HeldPass>, DrawError> {
    let capabilities = capabilities(lease.handles().map_err(DrawError::NotAuthorized)?);

    let (width, height) = frame.extent();
    let target = image(
        resources,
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
            image(resources, (texture.width, texture.height), usage)
        })
        .collect::<Result<Vec<_>, _>>()?;
    let upload = upload_buffer(
        resources,
        frame.upload_bytes(),
        BufferUsage {
            transfer_src: true,
            ..BufferUsage::default()
        },
    )?;
    let instances = upload_buffer(
        resources,
        frame.instance_bytes(),
        BufferUsage {
            vertex: true,
            ..BufferUsage::default()
        },
    )?;

    // The presenter owns swapchain capture. Only a standalone draw needs a private readback.
    let readback = match resources {
        #[cfg(windows)]
        Resources::Window(_) => None,
        Resources::Offscreen(..) => Some(
            resources
                .buffer(&BufferRequest {
                    size: u64::from(width) * u64::from(height) * 4,
                    usage: BufferUsage::READBACK,
                    memory: BufferMemory::Readback,
                })
                .map_err(DrawError::Resource)?,
        ),
    };
    let device = borrowed_device(lease.handles().map_err(DrawError::NotAuthorized)?, capabilities);
    let bindings = Bindings {
        target: image_binding(&target, device)?,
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
    let device = borrowed_device(lease.handles().map_err(DrawError::NotAuthorized)?, capabilities);
    // SAFETY: fresh live lease, matching owner resources and the exact immutable prepared bytes.
    // The slot takes every binding before any command can reference the pass.
    let began = Instant::now();
    let objects = unsafe { PassObjects::create(device, frame, bindings) }.map_err(DrawError::Asset)?;
    let made_in = began.elapsed();
    // SAFETY: the same live lease.
    let timer = unsafe { timer::Timer::new(lease.handles().map_err(DrawError::NotAuthorized)?) };
    Ok(Box::new(HeldPass {
        objects,
        submission: None,
        target,
        textures,
        upload,
        instances,
        readback,
        capabilities,
        timer,
        made_in,
        lease,
    }))
}

fn image(
    resources: Resources<'_>,
    (width, height): (u32, u32),
    usage: ImageUsage,
) -> Result<OwnerImage, DrawError> {
    resources
        .image(&ImageRequest {
            format: AttachmentFormat::Rgba8Unorm,
            extent: Extent { width, height },
            usage,
        })
        .map_err(DrawError::Resource)
}

fn upload_buffer(
    resources: Resources<'_>,
    bytes: &[u8],
    usage: BufferUsage,
) -> Result<OwnerBuffer, DrawError> {
    let buffer = resources
        .buffer(&BufferRequest {
            // A frame without draws has no bytes; a buffer must have some.
            size: (bytes.len() as u64).max(1),
            usage,
            memory: BufferMemory::Upload,
        })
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
#[derive(Clone, Copy)]
struct Capabilities {
    rgba8_recipe_supported: bool,
    limits: BorrowedLimits,
}

// The original lease must still hold the loader and instance for every use.
unsafe fn load_instance(handles: &DeviceHandles) -> ash::Instance {
    // SAFETY: the caller passes handles from the currently authorized lease.
    unsafe {
        let static_fn = ash::StaticFn {
            get_instance_proc_addr: std::mem::transmute::<usize, vk::PFN_vkGetInstanceProcAddr>(
                handles.get_instance_proc_addr,
            ),
        };
        ash::Instance::load(&static_fn, vk::Instance::from_raw(handles.instance))
    }
}

fn capabilities(handles: &DeviceHandles) -> Capabilities {
    let physical = vk::PhysicalDevice::from_raw(handles.physical_device);
    // SAFETY: the caller's lease keeps the instance and device alive, the address is the loader's
    // `vkGetInstanceProcAddr`, and both calls only read properties.
    let (limits, max_buffer, format) = unsafe {
        let instance = load_instance(handles);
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
    Capabilities {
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

fn borrowed_device(handles: &DeviceHandles, capabilities: Capabilities) -> BorrowedDevice {
    BorrowedDevice {
        get_instance_proc_addr: handles.get_instance_proc_addr,
        instance: handles.instance,
        physical_device: handles.physical_device,
        device: handles.device,
        generation: handles.generation,
        api_version: handles.api_version,
        dynamic_rendering_enabled: handles.features.contains(&"dynamicRendering"),
        rgba8_recipe_supported: capabilities.rgba8_recipe_supported,
        limits: capabilities.limits,
    }
}
