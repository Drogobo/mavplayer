//! FFmpeg's GPU device contexts (hardware decoding, GPU upscaling), opened
//! once per process instead of once per file: opening one takes 200–500 ms on
//! some drivers (Vulkan a second or more), which every file, and every
//! playlist step, would otherwise wait for.

use super::av::{self, ff};
use parking_lot::Mutex;
use std::ptr;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub(super) type DeviceType = ff::AVHWDeviceType;

/// A counted reference to a device context.
pub(super) struct DeviceRef(*mut ff::AVBufferRef);

// SAFETY: FFmpeg device contexts are reference counted and may be used from
// any thread once created; their users only take new references to them.
unsafe impl Send for DeviceRef {}

impl DeviceRef {
    fn another(&self) -> Option<DeviceRef> {
        let r = unsafe { ff::av_buffer_ref(self.0) };
        (!r.is_null()).then_some(DeviceRef(r))
    }

    /// Another reference, for an FFmpeg context that will own it. Null if
    /// out of memory.
    pub fn new_ref(&self) -> *mut ff::AVBufferRef {
        unsafe { ff::av_buffer_ref(self.0) }
    }

    /// Hands this reference to an FFmpeg context that will own it.
    pub fn into_raw(self) -> *mut ff::AVBufferRef {
        std::mem::ManuallyDrop::new(self).0
    }
}

impl Drop for DeviceRef {
    fn drop(&mut self) {
        unsafe { ff::av_buffer_unref(&mut self.0) };
    }
}

enum Slot {
    Untried,
    /// It failed to open, and isn't tried again.
    Unavailable,
    /// The device, and when it was last seen in use.
    Ready(DeviceRef, Instant),
}

impl Slot {
    fn take_ref(&mut self) -> Option<DeviceRef> {
        let Slot::Ready(dev, used) = self else { return None };
        *used = Instant::now();
        dev.another()
    }
}

static SLOTS: Mutex<Vec<(DeviceType, Arc<Mutex<Slot>>)>> = Mutex::new(Vec::new());

fn slot(ty: DeviceType) -> Arc<Mutex<Slot>> {
    let mut slots = SLOTS.lock();
    if let Some((_, s)) = slots.iter().find(|(t, _)| *t == ty) {
        return s.clone();
    }
    let s = Arc::new(Mutex::new(Slot::Untried));
    slots.push((ty, s.clone()));
    s
}

/// The shared device of type `ty`, opened on first use. Callers that arrive
/// while it is being opened wait for it.
pub(super) fn get(ty: DeviceType) -> Option<DeviceRef> {
    let slot = slot(ty);
    let mut slot = slot.lock();
    if let Slot::Untried = *slot {
        *slot = open(ty).map_or(Slot::Unavailable, |dev| Slot::Ready(dev, Instant::now()));
    }
    slot.take_ref()
}

/// The shared device of type `ty` if it is open already. Never opens it: a
/// CUDA device costs about 100 MB, which only a video that decodes on the GPU
/// (or the prewarm for one, `decoder::prewarm_hw`) should start paying.
pub(super) fn get_if_open(ty: DeviceType) -> Option<DeviceRef> {
    slot(ty).try_lock()?.take_ref()
}

fn open(ty: DeviceType) -> Option<DeviceRef> {
    let t0 = Instant::now();
    let mut dev: *mut ff::AVBufferRef = ptr::null_mut();
    let r = unsafe { ff::av_hwdevice_ctx_create(&mut dev, ty, ptr::null(), ptr::null_mut(), 0) };
    if r < 0 || dev.is_null() {
        log::debug!("GPU device {ty:?} unavailable: {}", av::err_str(r));
        return None;
    }
    #[cfg(target_os = "linux")]
    if ty == DeviceType::AV_HWDEVICE_TYPE_CUDA {
        unsafe { trim_cuda_context(dev) };
    }
    log::debug!("GPU device {ty:?} ready in {:.0} ms", t0.elapsed().as_secs_f64() * 1000.0);
    Some(DeviceRef(dev))
}

/// Closes devices that nothing has held for `idle` (call it every second or
/// so: that is how often use is noticed). A CUDA device costs about 100 MB
/// and a Vulkan one tens, which a window left open after the video ended
/// shouldn't keep; the next video opens it again (100–200 ms).
pub(super) fn release_idle(idle: Duration) {
    let slots: Vec<_> = SLOTS.lock().clone();
    for (ty, slot) in slots {
        let Some(mut slot) = slot.try_lock() else { continue };
        let Slot::Ready(dev, used) = &mut *slot else { continue };
        // Only the slot's own reference left: nothing uses it.
        if unsafe { ff::av_buffer_get_ref_count(dev.0) } > 1 {
            *used = Instant::now();
        } else if used.elapsed() >= idle {
            log::debug!("closing the idle GPU device {ty:?}");
            *slot = Slot::Untried;
        }
    }
}

/// Shrinks the per-thread stack of a new CUDA context from 1 KB to 256
/// bytes. CUDA reserves local memory for that stack for every thread the GPU
/// can run at once, 30 of a context's 102 MB of VRAM on an RTX 2070; NVDEC
/// is fixed-function hardware and FFmpeg's scaling kernels need no stack.
/// (A kernel that needs more gets it: the driver grows local memory to fit
/// at launch.)
#[cfg(target_os = "linux")]
unsafe fn trim_cuda_context(dev: *mut ff::AVBufferRef) {
    use std::os::raw::c_int;
    type Push = unsafe extern "C" fn(ctx: ff::CUcontext) -> c_int;
    type Pop = unsafe extern "C" fn(ctx: *mut ff::CUcontext) -> c_int;
    type SetLimit = unsafe extern "C" fn(limit: c_int, value: usize) -> c_int;
    const CU_LIMIT_STACK_SIZE: c_int = 0;
    unsafe {
        // FFmpeg has loaded the driver library already.
        let lib = libc::dlopen(c"libcuda.so.1".as_ptr(), libc::RTLD_NOW | libc::RTLD_NOLOAD);
        if lib.is_null() {
            return;
        }
        let push = libc::dlsym(lib, c"cuCtxPushCurrent_v2".as_ptr());
        let pop = libc::dlsym(lib, c"cuCtxPopCurrent_v2".as_ptr());
        let set = libc::dlsym(lib, c"cuCtxSetLimit".as_ptr());
        if !push.is_null() && !pop.is_null() && !set.is_null() {
            let push = std::mem::transmute::<*mut libc::c_void, Push>(push);
            let pop = std::mem::transmute::<*mut libc::c_void, Pop>(pop);
            let set = std::mem::transmute::<*mut libc::c_void, SetLimit>(set);
            let hw = (*dev).data as *const ff::AVHWDeviceContext;
            let cu = (*hw).hwctx as *const ff::AVCUDADeviceContext;
            if push((*cu).cuda_ctx) == 0 {
                let r = set(CU_LIMIT_STACK_SIZE, 256);
                let mut popped = ptr::null_mut();
                pop(&mut popped);
                if r != 0 {
                    log::debug!("cuCtxSetLimit failed: {r}");
                }
            }
        }
        libc::dlclose(lib);
    }
}
