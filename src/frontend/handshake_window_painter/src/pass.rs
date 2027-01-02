//! One frame: its images, buffers and pipeline, from preparation to release.

use std::time::Duration;

use handshake_shell_surface::WindowResources;
use handshake_vulkan_renderer::{
    AttachmentFormat, AuthorizeRefusal, BufferMemory, BufferRequest, BufferUsage, DeviceLease, Extent, ImageLayout,
    ImageRequest, ImageUsage, OwnerBuffer, OwnerImage, RecordAborted, Recording,
};
use kumihimo_vulkan::borrowed::{
    Bindings, BorrowedDevice, BufferBinding, ImageBinding, ImageFormat, PassObjects, ReleaseAuthorization,
    TextureBinding,
};
use kumihimo_vulkan::prepare::PreparedFrame;

use crate::device::{borrowed_device, capabilities, Capabilities};

pub(crate) struct Pass {
    objects: PassObjects,
    pub(crate) target: OwnerImage,
    textures: Vec<OwnerImage>,
    upload: OwnerBuffer,
    instances: OwnerBuffer,
    capabilities: Capabilities,
    // The last to go, after everything that was made on the device.
    pub(crate) lease: DeviceLease,
}

impl Pass {
    pub(crate) fn prepare(
        resources: &WindowResources<'_>,
        lease: DeviceLease,
        frame: PreparedFrame,
    ) -> Result<Box<Self>, RecordAborted> {
        let capabilities = capabilities(lease.handles().map_err(refused)?);
        let usage = ImageUsage { color_attachment: true, transfer_src: true, ..ImageUsage::default() };
        let target = image(resources, frame.extent(), usage)?;
        let usage = ImageUsage { sampled: true, transfer_dst: true, ..ImageUsage::default() };
        let textures = frame
            .textures()
            .iter()
            .map(|texture| image(resources, (texture.width, texture.height), usage))
            .collect::<Result<Vec<_>, _>>()?;
        let usage = BufferUsage { transfer_src: true, ..BufferUsage::default() };
        let upload = filled_buffer(resources, frame.upload_bytes(), usage)?;
        let usage = BufferUsage { vertex: true, ..BufferUsage::default() };
        let instances = filled_buffer(resources, frame.instance_bytes(), usage)?;

        let device = borrowed_device(lease.handles().map_err(refused)?, capabilities);
        let bindings = Bindings {
            target: image_binding(&target, device).map_err(refused)?,
            upload: buffer_binding(&upload, device).map_err(refused)?,
            instances: buffer_binding(&instances, device).map_err(refused)?,
            textures: frame
                .textures()
                .iter()
                .zip(&textures)
                .map(|(wanted, made)| {
                    let image = image_binding(made, device).map_err(refused)?;
                    Ok(TextureBinding { kind: wanted.kind, image })
                })
                .collect::<Result<_, RecordAborted>>()?,
        };
        // SAFETY: a live lease, images and buffers of the owner that fit this frame, and the frame's own bytes. All of
        // them stay in this pass for as long as its objects exist.
        let objects = unsafe { PassObjects::create(device, frame, bindings) }.map_err(refused)?;
        Ok(Box::new(Self { objects, target, textures, upload, instances, capabilities, lease }))
    }

    /// Draws into [`Pass::target`] and leaves it as a colour attachment.
    pub(crate) fn record(&mut self, recording: &Recording<'_>, ground: [u8; 4]) -> Result<(), RecordAborted> {
        for texture in &self.textures {
            recording.transition(texture, ImageLayout::Undefined, ImageLayout::ShaderRead).map_err(refused)?;
            texture.attachment().map_err(refused)?;
        }
        recording
            .transition(&self.target, ImageLayout::Undefined, ImageLayout::ColorAttachment)
            .map_err(refused)?;
        self.upload.handles().map_err(refused)?;
        self.instances.handles().map_err(refused)?;
        let device = borrowed_device(self.lease.handles().map_err(refused)?, self.capabilities);
        let target = image_binding(&self.target, device).map_err(refused)?;
        if recording.generation() != device.generation {
            return Err(RecordAborted);
        }
        // SAFETY: the owner allowed this command buffer and these images and buffers on this device, and the transitions
        // above gave them the layouts that the objects need.
        unsafe { self.objects.record(device, recording.command_buffer(), target, ground) }.map_err(refused)?;
        Ok(())
    }

    /// Destroys the objects once the graphics card is done with them, without waiting for it. `false` means later.
    pub(crate) fn release(&mut self) -> bool {
        if self.lease.wait_release(Duration::ZERO).is_err() {
            return false;
        }
        let generation = self.lease.generation();
        let (handles, authorization) = match self.lease.handles() {
            Ok(handles) => (handles, ReleaseAuthorization::Retired { generation }),
            Err(_) => {
                (self.lease.handles_to_release(), ReleaseAuthorization::HandlesToReleaseAfterLoss { generation })
            }
        };
        let device = borrowed_device(handles, self.capabilities);
        // SAFETY: the owner confirmed that this lease's work is over, and everything the objects use is still here.
        unsafe { self.objects.destroy(device, authorization) }.is_ok()
    }
}

/// The presenter takes one answer only: this frame is not drawn.
fn refused<E>(_: E) -> RecordAborted {
    RecordAborted
}

fn image(
    resources: &WindowResources<'_>,
    (width, height): (u32, u32),
    usage: ImageUsage,
) -> Result<OwnerImage, RecordAborted> {
    let request = ImageRequest { format: AttachmentFormat::Rgba8Unorm, extent: Extent { width, height }, usage };
    resources.create_image(&request).map_err(refused)
}

fn filled_buffer(
    resources: &WindowResources<'_>,
    bytes: &[u8],
    usage: BufferUsage,
) -> Result<OwnerBuffer, RecordAborted> {
    // A frame that draws nothing has no bytes, and a buffer must have some.
    let size = (bytes.len() as u64).max(1);
    let buffer =
        resources.create_buffer(&BufferRequest { size, usage, memory: BufferMemory::Upload }).map_err(refused)?;
    buffer.write(0, bytes).map_err(refused)?;
    Ok(buffer)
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
