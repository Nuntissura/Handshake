//! What stays on the graphics card between the frames of one window: the pipeline, pages, pictures, buffers and the
//! image that is drawn into. Kumihimo says what it needs; the graphics owner makes it, and gets it back here.

use std::time::Duration;

use ash::vk::{self, Handle};
use handshake_shell_surface::WindowResources;
use handshake_vulkan_renderer::{
    AttachmentFormat, AuthorizeRefusal, BufferMemory, BufferRequest, BufferUsage, DeviceLease, Extent, ImageLayout,
    ImageRequest, ImageUsage, OwnerBuffer, OwnerImage, RecordAborted, Recording,
};
use kumihimo_vulkan::borrowed::{BorrowedDevice, BufferBinding, ImageBinding, ImageFormat, ReleaseAuthorization};
use kumihimo_vulkan::kept::{KeptFrame, KeptObjects, KeptResource};

use crate::device::{borrowed_device, load_instance};

/// The shell has one frame of a window on the card at a time.
const SLOT: usize = 0;
/// Above this a buffer gets no room to grow: the memory of a window is small.
const ROOMY: usize = 8 << 20;

pub(crate) struct Kept {
    objects: KeptObjects,
    device: BorrowedDevice,
    pub(crate) gpu: ash::Device,
    /// The frame recorded last, until its work is over.
    serial: Option<u64>,
    target: Option<OwnerImage>,
    /// Pages and pictures.
    images: Vec<OwnerImage>,
    buffers: Vec<OwnerBuffer>,
    // The last to go, after everything that was made on the device.
    lease: DeviceLease,
}

impl Kept {
    pub(crate) fn new(lease: DeviceLease) -> Result<Self, RecordAborted> {
        let handles = lease.handles().map_err(refused)?;
        let device = borrowed_device(handles);
        // SAFETY: the lease, which stays here to the end, holds the loader, the instance and the device.
        let gpu = unsafe { ash::Device::load(load_instance(handles).fp_v1_0(), vk::Device::from_raw(handles.device)) };
        // SAFETY: a live lease, and only the window's thread uses the objects.
        let objects = unsafe { KeptObjects::create(device, SLOT + 1) }.map_err(refused)?;
        Ok(Self { objects, device, gpu, serial: None, target: None, images: Vec::new(), buffers: Vec::new(), lease })
    }

    /// Whether this is still the device of the window.
    pub(crate) fn stands(&self, generation: u64) -> bool {
        self.lease.generation() == generation && self.lease.handles().is_ok()
    }

    pub(crate) fn generation(&self) -> u64 {
        self.lease.generation()
    }

    pub(crate) fn target(&self) -> Result<&OwnerImage, RecordAborted> {
        self.target.as_ref().ok_or(RecordAborted)
    }

    /// Makes what `frame` still needs and hands over its bytes. No earlier frame is on the card any more.
    pub(crate) fn ready(&mut self, resources: &WindowResources<'_>, frame: &KeptFrame) -> Result<(), RecordAborted> {
        self.lease.handles().map_err(refused)?;
        let (width, height) = frame.extent();
        let extent = Extent { width, height };
        let fits = |target: &OwnerImage| target.attachment().is_ok_and(|made| made.extent == extent);
        if !self.target.as_ref().is_some_and(fits) {
            self.target = None;
            let usage = ImageUsage { color_attachment: true, transfer_src: true, ..ImageUsage::default() };
            self.target = Some(image(resources, extent, usage)?);
        }
        let needs = self.objects.needs(SLOT, frame).map_err(refused)?;
        for texture in needs.textures {
            let usage = ImageUsage { sampled: true, transfer_dst: true, ..ImageUsage::default() };
            let made = image(resources, Extent { width: texture.width, height: texture.height }, usage)?;
            let binding = image_binding(&made, self.device).map_err(refused)?;
            self.objects.bind_texture(texture, binding).map_err(refused)?;
            self.images.push(made);
        }
        let usage = BufferUsage { transfer_src: true, ..BufferUsage::default() };
        let upload = self.buffer(resources, needs.upload_bytes, frame.upload_bytes().len(), usage)?;
        let usage = BufferUsage { vertex: true, ..BufferUsage::default() };
        let instances = self.buffer(resources, needs.instance_bytes, frame.instance_bytes().len(), usage)?;
        self.objects.bind_buffers(SLOT, upload, instances).map_err(refused)?;
        let (upload, instances) = self.objects.buffers(SLOT).ok_or(RecordAborted)?;
        self.write(upload, frame.upload_bytes())?;
        self.write(instances, frame.instance_bytes())
    }

    fn buffer(
        &mut self,
        resources: &WindowResources<'_>,
        wanted: Option<usize>,
        bytes: usize,
        usage: BufferUsage,
    ) -> Result<Option<BufferBinding>, RecordAborted> {
        let Some(wanted) = wanted else { return Ok(None) };
        let size = if bytes > ROOMY { bytes } else { wanted } as u64;
        let made = resources.create_buffer(&BufferRequest { size, usage, memory: BufferMemory::Upload }).map_err(refused)?;
        let binding = buffer_binding(&made, self.device).map_err(refused)?;
        self.buffers.push(made);
        Ok(Some(binding))
    }

    fn write(&self, to: Option<BufferBinding>, bytes: &[u8]) -> Result<(), RecordAborted> {
        if bytes.is_empty() {
            return Ok(());
        }
        let to = to.ok_or(RecordAborted)?.buffer;
        let made = self.buffers.iter().find(|made| made.handles().is_ok_and(|handles| handles.buffer == to));
        made.ok_or(RecordAborted)?.write(0, bytes).map_err(refused)
    }

    /// Draws into [`Kept::target`] and leaves it as a colour attachment.
    pub(crate) fn record(
        &mut self,
        recording: &Recording<'_>,
        frame: &KeptFrame,
        ground: [u8; 4],
    ) -> Result<(), RecordAborted> {
        self.lease.handles().map_err(refused)?;
        for image in &self.images {
            image.attachment().map_err(refused)?;
        }
        for buffer in &self.buffers {
            buffer.handles().map_err(refused)?;
        }
        if recording.generation() != self.device.generation {
            return Err(RecordAborted);
        }
        let target = self.target()?;
        recording.transition(target, ImageLayout::Undefined, ImageLayout::ColorAttachment).map_err(refused)?;
        let target = image_binding(target, self.device).map_err(refused)?;
        // SAFETY: the owner allowed this command buffer and these images and buffers on this device. The buffers hold
        // the bytes of this frame and change only after its work is over, and a window's frames go to the owner's one
        // queue in their order.
        let recorded =
            unsafe { self.objects.record(self.device, SLOT, frame, recording.command_buffer(), target, ground) }
                .map_err(refused)?;
        self.serial = Some(recorded.serial);
        Ok(())
    }

    /// Whether the graphics card is done with everything here, without waiting for it.
    pub(crate) fn idle(&self) -> bool {
        self.lease.wait_release(Duration::ZERO).is_ok()
    }

    /// Ends the last frame and gives back what no later frame needs. Only when [`Kept::idle`]. `drawn` is whether its
    /// work was handed over.
    pub(crate) fn end_frame(&mut self, drawn: bool) -> Result<(), RecordAborted> {
        self.lease.handles().map_err(refused)?;
        if let Some(serial) = self.serial {
            let retired = ReleaseAuthorization::Retired { generation: self.lease.generation() };
            // SAFETY: the owner confirmed that the work of this lease is over, or never took this frame.
            unsafe {
                if drawn {
                    self.objects.retire(self.device, retired, serial)
                } else {
                    self.objects.abandon(self.device, retired, serial)
                }
            }
            .map_err(refused)?;
            self.serial = None;
        }
        for resource in self.objects.released() {
            match resource {
                KeptResource::Image(gone) => {
                    self.images.retain(|made| made.attachment().map_or(true, |made| made.image != gone.image));
                }
                KeptResource::Buffer(gone) => {
                    self.buffers.retain(|made| made.handles().map_or(true, |made| made.buffer != gone.buffer));
                }
            }
        }
        Ok(())
    }

    /// Destroys the objects once the graphics card is done with them, without waiting for it, so that all of this can
    /// be dropped. `false` means later.
    pub(crate) fn destroy(&mut self) -> bool {
        if self.objects.is_destroyed() {
            return true;
        }
        if !self.idle() {
            return false;
        }
        let generation = self.lease.generation();
        let authorization = match self.lease.handles() {
            Ok(_) => ReleaseAuthorization::Retired { generation },
            Err(_) => ReleaseAuthorization::HandlesToReleaseAfterLoss { generation },
        };
        // SAFETY: the owner confirmed that this lease's work is over, and everything the objects use is still here.
        unsafe { self.objects.destroy(self.device, authorization) }.is_ok()
    }

    pub(crate) fn lease(&self) -> &DeviceLease {
        &self.lease
    }
}

/// The presenter takes one answer only: this frame is not drawn.
fn refused<E>(_: E) -> RecordAborted {
    RecordAborted
}

fn image(resources: &WindowResources<'_>, extent: Extent, usage: ImageUsage) -> Result<OwnerImage, RecordAborted> {
    resources.create_image(&ImageRequest { format: AttachmentFormat::Rgba8Unorm, extent, usage }).map_err(refused)
}

fn image_binding(image: &OwnerImage, device: BorrowedDevice) -> Result<ImageBinding, AuthorizeRefusal> {
    let made = image.attachment()?;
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
) -> Result<BufferBinding, AuthorizeRefusal> {
    let made = buffer.handles()?;
    Ok(BufferBinding {
        buffer: made.buffer,
        bytes: made.size as usize,
        generation: made.generation,
        device: device.device,
        vertex: made.usage.vertex,
        transfer_source: made.usage.transfer_src,
    })
}
