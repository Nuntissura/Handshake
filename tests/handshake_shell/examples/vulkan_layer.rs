//! A Vulkan layer for the checks. It counts submissions and whole-device waits, and plays a lost device: a submission
//! first lets the real queue finish, then reports VK_ERROR_DEVICE_LOST, as does every later call on that device. The
//! real driver is never reset.
//!
//! `HSK_LOSE_AT`: the submission of a device that loses it. `HSK_LOSSES`: how many devices are still to be lost; kept
//! in the environment, because this library is loaded anew for each new device. `HSK_SLOW_DEVICE`: how many
//! milliseconds a new device takes at least.
//!
//! It prints how long the calls took that open, end and show things, with the clock and the thread (`STEP`); calls of a
//! frame only when they were slow. Between `vkDestroyInstance` and the next `vkCreateInstance` lies the loading of the
//! driver.
#![allow(clippy::missing_safety_doc)]

use std::collections::HashMap;
use std::ffi::{c_char, c_void, CStr};
use std::mem::transmute;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ash::vk::{self, Handle};

type Void = vk::PFN_vkVoidFunction;

#[repr(C)]
struct Link {
    next: *mut Link,
    instance_proc: vk::PFN_vkGetInstanceProcAddr,
    /// The physical-device lookup in an instance link, the device lookup in a device link.
    other_proc: *const c_void,
}

#[repr(C)]
struct LoaderInfo {
    s_type: i32,
    next: *const c_void,
    function: i32,
    link: *mut Link,
}

#[repr(C)]
pub struct Negotiate {
    s_type: i32,
    next: *const c_void,
    version: u32,
    instance_proc: Option<vk::PFN_vkGetInstanceProcAddr>,
    device_proc: Option<vk::PFN_vkGetDeviceProcAddr>,
    physical_proc: *const c_void,
}

struct Device {
    proc: vk::PFN_vkGetDeviceProcAddr,
    device: vk::Device,
    submits: AtomicU64,
    lost: AtomicBool,
}

struct Instance(vk::Instance, vk::PFN_vkGetInstanceProcAddr);

static INSTANCES: LazyLock<Mutex<HashMap<usize, Instance>>> = LazyLock::new(Mutex::default);
static DEVICES: LazyLock<Mutex<HashMap<usize, Arc<Device>>>> = LazyLock::new(Mutex::default);
static SUBMITS: AtomicU64 = AtomicU64::new(0);
static DEVICE_WAITS: AtomicU64 = AtomicU64::new(0);

#[no_mangle]
pub extern "system" fn hsk_submits() -> u64 {
    SUBMITS.load(SeqCst)
}

#[no_mangle]
pub extern "system" fn hsk_device_waits() -> u64 {
    DEVICE_WAITS.load(SeqCst)
}

fn setting(name: &str) -> u64 {
    std::env::var(name).ok().and_then(|value| value.parse().ok()).unwrap_or(0)
}

/// Run `call`, and print what it took when it took at least `least`.
fn timed<T>(name: &str, least: Duration, call: impl FnOnce() -> T) -> T {
    let (from, start) = (SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default(), Instant::now());
    let result = call();
    let took = start.elapsed();
    if took >= least {
        // The system's number: this library counts its own threads from 1 again each time it is loaded.
        // SAFETY: takes nothing and gives a number.
        let thread = unsafe { windows_sys::Win32::System::Threading::GetCurrentThreadId() };
        println!("STEP from={} thread={thread} {name} ms={}", from.as_millis(), took.as_millis());
    }
    result
}

const SLOW_FRAME: Duration = Duration::from_millis(100);

/// The loader's table pointer: one for an instance and its physical devices, one for a device and its queues.
unsafe fn key(raw: u64) -> usize {
    *(raw as *const usize)
}

unsafe fn device(raw: u64) -> Arc<Device> {
    DEVICES.lock().unwrap()[&key(raw)].clone()
}

impl Device {
    /// The next function of the chain, as type `F`.
    unsafe fn next<F: Copy>(&self, name: &CStr) -> F {
        let found = (self.proc)(self.device, name.as_ptr());
        assert!(found.is_some() && size_of::<F>() == size_of::<Void>());
        *(&found as *const Void).cast::<F>()
    }

    fn is_lost(&self) -> bool {
        self.lost.load(SeqCst)
    }
}

unsafe fn link(mut next: *const c_void, s_type: i32) -> *mut LoaderInfo {
    while !next.is_null() {
        let info = next as *mut LoaderInfo;
        if (*info).s_type == s_type && (*info).function == 0 {
            return info;
        }
        next = (*info).next;
    }
    panic!("the loader gave no link");
}

unsafe extern "system" fn create_instance(
    info: *const vk::InstanceCreateInfo<'_>,
    allocator: *const vk::AllocationCallbacks<'_>,
    out: *mut vk::Instance,
) -> vk::Result {
    let chain = link((*info).p_next, 47);
    let proc = (*(*chain).link).instance_proc;
    (*chain).link = (*(*chain).link).next;
    let create: vk::PFN_vkCreateInstance = transmute(proc(vk::Instance::null(), c"vkCreateInstance".as_ptr()));
    let result = timed("vkCreateInstance", Duration::ZERO, || create(info, allocator, out));
    if result == vk::Result::SUCCESS {
        INSTANCES.lock().unwrap().insert(key((*out).as_raw()), Instance(*out, proc));
    }
    result
}

unsafe extern "system" fn create_device(
    physical: vk::PhysicalDevice,
    info: *const vk::DeviceCreateInfo<'_>,
    allocator: *const vk::AllocationCallbacks<'_>,
    out: *mut vk::Device,
) -> vk::Result {
    let chain = link((*info).p_next, 48);
    let (instance_proc, device_proc) = ((*(*chain).link).instance_proc, (*(*chain).link).other_proc);
    (*chain).link = (*(*chain).link).next;
    let instance = INSTANCES.lock().unwrap()[&key(physical.as_raw())].0;
    let create: vk::PFN_vkCreateDevice = transmute(instance_proc(instance, c"vkCreateDevice".as_ptr()));
    let result = timed("vkCreateDevice", Duration::ZERO, || {
        std::thread::sleep(Duration::from_millis(setting("HSK_SLOW_DEVICE")));
        create(physical, info, allocator, out)
    });
    if result == vk::Result::SUCCESS {
        let made = Device {
            proc: transmute::<*const c_void, vk::PFN_vkGetDeviceProcAddr>(device_proc),
            device: *out,
            submits: AtomicU64::new(0),
            lost: AtomicBool::new(false),
        };
        DEVICES.lock().unwrap().insert(key((*out).as_raw()), Arc::new(made));
    }
    result
}

unsafe extern "system" fn queue_submit(
    queue: vk::Queue,
    count: u32,
    submits: *const vk::SubmitInfo<'_>,
    fence: vk::Fence,
) -> vk::Result {
    let device = device(queue.as_raw());
    if device.is_lost() {
        return vk::Result::ERROR_DEVICE_LOST;
    }
    SUBMITS.fetch_add(1, SeqCst);
    let (nth, at) = (device.submits.fetch_add(1, SeqCst) + 1, setting("HSK_LOSE_AT"));
    let losses = setting("HSK_LOSSES");
    if at != 0 && nth >= at && losses > 0 {
        std::env::set_var("HSK_LOSSES", (losses - 1).to_string());
        let wait: vk::PFN_vkQueueWaitIdle = device.next(c"vkQueueWaitIdle");
        let _ = timed("the check's own wait before it loses the device", Duration::ZERO, || wait(queue));
        device.lost.store(true, SeqCst);
        return vk::Result::ERROR_DEVICE_LOST;
    }
    let submit: vk::PFN_vkQueueSubmit = device.next(c"vkQueueSubmit");
    timed("vkQueueSubmit", SLOW_FRAME, || submit(queue, count, submits, fence))
}

unsafe extern "system" fn destroy_device(raw: vk::Device, allocator: *const vk::AllocationCallbacks<'_>) {
    if raw == vk::Device::null() {
        return;
    }
    let known = device(raw.as_raw());
    let table = key(raw.as_raw());
    let destroy: vk::PFN_vkDestroyDevice = known.next(c"vkDestroyDevice");
    DEVICES.lock().unwrap().remove(&table);
    timed("vkDestroyDevice", Duration::ZERO, || destroy(raw, allocator));
}

/// The next function of an instance's chain, as type `F`.
unsafe fn next_of<F: Copy>(instance: vk::Instance, name: &CStr) -> F {
    let proc = INSTANCES.lock().unwrap()[&key(instance.as_raw())].1;
    let found = proc(instance, name.as_ptr());
    assert!(found.is_some() && size_of::<F>() == size_of::<Void>());
    *(&found as *const Void).cast::<F>()
}

unsafe extern "system" fn destroy_instance(instance: vk::Instance, allocator: *const vk::AllocationCallbacks<'_>) {
    if instance == vk::Instance::null() {
        return;
    }
    let destroy: vk::PFN_vkDestroyInstance = next_of(instance, c"vkDestroyInstance");
    INSTANCES.lock().unwrap().remove(&key(instance.as_raw()));
    timed("vkDestroyInstance", Duration::ZERO, || destroy(instance, allocator));
}

unsafe extern "system" fn create_surface(
    instance: vk::Instance,
    info: *const vk::Win32SurfaceCreateInfoKHR<'_>,
    allocator: *const vk::AllocationCallbacks<'_>,
    out: *mut vk::SurfaceKHR,
) -> vk::Result {
    let create: vk::PFN_vkCreateWin32SurfaceKHR = next_of(instance, c"vkCreateWin32SurfaceKHR");
    timed("vkCreateWin32SurfaceKHR", Duration::ZERO, || create(instance, info, allocator, out))
}

unsafe extern "system" fn destroy_surface(
    instance: vk::Instance,
    surface: vk::SurfaceKHR,
    allocator: *const vk::AllocationCallbacks<'_>,
) {
    let destroy: vk::PFN_vkDestroySurfaceKHR = next_of(instance, c"vkDestroySurfaceKHR");
    timed("vkDestroySurfaceKHR", Duration::ZERO, || destroy(instance, surface, allocator));
}

unsafe extern "system" fn create_swapchain(
    raw: vk::Device,
    info: *const vk::SwapchainCreateInfoKHR<'_>,
    allocator: *const vk::AllocationCallbacks<'_>,
    out: *mut vk::SwapchainKHR,
) -> vk::Result {
    let create: vk::PFN_vkCreateSwapchainKHR = device(raw.as_raw()).next(c"vkCreateSwapchainKHR");
    timed("vkCreateSwapchainKHR", Duration::ZERO, || create(raw, info, allocator, out))
}

unsafe extern "system" fn destroy_swapchain(
    raw: vk::Device,
    chain: vk::SwapchainKHR,
    allocator: *const vk::AllocationCallbacks<'_>,
) {
    let destroy: vk::PFN_vkDestroySwapchainKHR = device(raw.as_raw()).next(c"vkDestroySwapchainKHR");
    timed("vkDestroySwapchainKHR", Duration::ZERO, || destroy(raw, chain, allocator));
}

unsafe extern "system" fn device_wait_idle(raw: vk::Device) -> vk::Result {
    DEVICE_WAITS.fetch_add(1, SeqCst);
    let device = device(raw.as_raw());
    let result = device.next::<vk::PFN_vkDeviceWaitIdle>(c"vkDeviceWaitIdle")(raw);
    if device.is_lost() { vk::Result::ERROR_DEVICE_LOST } else { result }
}

/// Functions that only report the loss once the device is lost.
macro_rules! lost_after {
    ($($name:ident = $vulkan:literal $kind:ty, ($first:ident: $handle:ty $(, $argument:ident: $of:ty)*);)*) => {
        $(unsafe extern "system" fn $name($first: $handle $(, $argument: $of)*) -> vk::Result {
            let device = device($first.as_raw());
            if device.is_lost() {
                return vk::Result::ERROR_DEVICE_LOST;
            }
            let call = device.next::<$kind>($vulkan);
            timed(stringify!($name), SLOW_FRAME, || call($first $(, $argument)*))
        })*
    };
}

lost_after! {
    fence_status = c"vkGetFenceStatus" vk::PFN_vkGetFenceStatus, (device: vk::Device, fence: vk::Fence);
    wait_fences = c"vkWaitForFences" vk::PFN_vkWaitForFences,
        (device: vk::Device, count: u32, fences: *const vk::Fence, all: vk::Bool32, timeout: u64);
    acquire = c"vkAcquireNextImageKHR" vk::PFN_vkAcquireNextImageKHR,
        (device: vk::Device, chain: vk::SwapchainKHR, timeout: u64, semaphore: vk::Semaphore, fence: vk::Fence,
         index: *mut u32);
    present = c"vkQueuePresentKHR" vk::PFN_vkQueuePresentKHR, (queue: vk::Queue, info: *const vk::PresentInfoKHR<'_>);
}

fn own(name: &CStr) -> Void {
    let function = match name.to_bytes() {
        b"vkGetInstanceProcAddr" => instance_proc as *const c_void,
        b"vkGetDeviceProcAddr" => device_proc as *const c_void,
        b"vkCreateInstance" => create_instance as *const c_void,
        b"vkCreateDevice" => create_device as *const c_void,
        b"vkDestroyInstance" => destroy_instance as *const c_void,
        b"vkCreateWin32SurfaceKHR" => create_surface as *const c_void,
        b"vkDestroySurfaceKHR" => destroy_surface as *const c_void,
        _ => return own_device(name),
    };
    // SAFETY: a function of this file, called by Vulkan under its own name only.
    unsafe { transmute::<*const c_void, Void>(function) }
}

fn own_device(name: &CStr) -> Void {
    let function = match name.to_bytes() {
        b"vkGetDeviceProcAddr" => device_proc as *const c_void,
        b"vkQueueSubmit" => queue_submit as *const c_void,
        b"vkDeviceWaitIdle" => device_wait_idle as *const c_void,
        b"vkDestroyDevice" => destroy_device as *const c_void,
        b"vkCreateSwapchainKHR" => create_swapchain as *const c_void,
        b"vkDestroySwapchainKHR" => destroy_swapchain as *const c_void,
        b"vkGetFenceStatus" => fence_status as *const c_void,
        b"vkWaitForFences" => wait_fences as *const c_void,
        b"vkAcquireNextImageKHR" => acquire as *const c_void,
        b"vkQueuePresentKHR" => present as *const c_void,
        _ => return None,
    };
    // SAFETY: as above.
    unsafe { transmute::<*const c_void, Void>(function) }
}

unsafe extern "system" fn instance_proc(instance: vk::Instance, name: *const c_char) -> Void {
    own(CStr::from_ptr(name)).or_else(|| {
        if instance.is_null() {
            return None;
        }
        let next = INSTANCES.lock().unwrap().get(&key(instance.as_raw())).map(|known| known.1)?;
        next(instance, name)
    })
}

unsafe extern "system" fn device_proc(raw: vk::Device, name: *const c_char) -> Void {
    own_device(CStr::from_ptr(name)).or_else(|| {
        let next = device(raw.as_raw()).proc;
        next(raw, name)
    })
}

#[no_mangle]
pub unsafe extern "system" fn vkNegotiateLoaderLayerInterfaceVersion(negotiate: *mut Negotiate) -> vk::Result {
    (*negotiate).version = 2;
    (*negotiate).instance_proc = Some(instance_proc);
    (*negotiate).device_proc = Some(device_proc);
    (*negotiate).physical_proc = std::ptr::null();
    vk::Result::SUCCESS
}
