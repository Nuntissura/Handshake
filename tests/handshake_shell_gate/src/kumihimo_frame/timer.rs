//! How long the graphics card worked on a frame: one timestamp before its commands and one after them.

use std::time::Duration;

use ash::vk::{self, Handle};
use handshake_vulkan_renderer::DeviceHandles;

use super::load_instance;

pub(super) struct Timer {
    pool: vk::QueryPool,
    /// Nanoseconds of one tick.
    tick: f64,
    stopped: bool,
}

unsafe fn device(handles: &DeviceHandles) -> ash::Device {
    // SAFETY: the caller's lease holds the instance and the device.
    unsafe { ash::Device::load(load_instance(handles).fp_v1_0(), vk::Device::from_raw(handles.device)) }
}

/// Every function needs the handles of the lease the timer was made under.
impl Timer {
    pub(super) unsafe fn new(handles: &DeviceHandles) -> Self {
        // SAFETY: the caller's.
        unsafe {
            let physical = vk::PhysicalDevice::from_raw(handles.physical_device);
            let limits = load_instance(handles).get_physical_device_properties(physical).limits;
            let wanted = vk::QueryPoolCreateInfo::default().query_type(vk::QueryType::TIMESTAMP).query_count(2);
            let pool = device(handles).create_query_pool(&wanted, None).unwrap_or_default();
            Self { pool, tick: f64::from(limits.timestamp_period), stopped: false }
        }
    }

    pub(super) unsafe fn start(&self, handles: &DeviceHandles, commands: u64) {
        if self.pool != vk::QueryPool::null() {
            let commands = vk::CommandBuffer::from_raw(commands);
            // SAFETY: the caller's.
            unsafe {
                let device = device(handles);
                device.cmd_reset_query_pool(commands, self.pool, 0, 2);
                device.cmd_write_timestamp(commands, vk::PipelineStageFlags::TOP_OF_PIPE, self.pool, 0);
            }
        }
    }

    pub(super) unsafe fn stop(&mut self, handles: &DeviceHandles, commands: u64) {
        if self.pool != vk::QueryPool::null() {
            let commands = vk::CommandBuffer::from_raw(commands);
            // SAFETY: the caller's.
            unsafe {
                device(handles).cmd_write_timestamp(commands, vk::PipelineStageFlags::BOTTOM_OF_PIPE, self.pool, 1)
            };
            self.stopped = true;
        }
    }

    /// The time, when the work `finished`. The pool goes either way.
    pub(super) unsafe fn finish(&mut self, handles: &DeviceHandles, finished: bool) -> Option<Duration> {
        let pool = std::mem::take(&mut self.pool);
        if pool == vk::QueryPool::null() {
            return None;
        }
        let mut ticks = [0u64; 2];
        // SAFETY: the caller's; the work that used the pool ended.
        unsafe {
            let device = device(handles);
            let read = finished
                && self.stopped
                && device.get_query_pool_results(pool, 0, &mut ticks, vk::QueryResultFlags::TYPE_64).is_ok();
            device.destroy_query_pool(pool, None);
            read.then(|| Duration::from_nanos((ticks[1].wrapping_sub(ticks[0]) as f64 * self.tick) as u64))
        }
    }
}
