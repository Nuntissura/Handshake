//! The leased device as Kumihimo asks for it.

use ash::vk::{self, Handle};
use handshake_vulkan_renderer::DeviceHandles;
use kumihimo_vulkan::borrowed::{BorrowedDevice, BorrowedLimits};
use kumihimo_vulkan::prepare::FrameCaps;

/// What the asset needs to know of the leased device, as the driver answers it.
struct Capabilities {
    rgba8_recipe_supported: bool,
    limits: BorrowedLimits,
}

/// # Safety
/// The lease of `handles` must hold the loader and the instance for every use.
pub(crate) unsafe fn load_instance(handles: &DeviceHandles) -> ash::Instance {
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

pub(crate) fn borrowed_device(handles: &DeviceHandles) -> BorrowedDevice {
    let capabilities = capabilities(handles);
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
