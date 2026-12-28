//! The presenter thread: shows each decoded frame at the right moment
//! relative to the master clock, converting it to BGRA just in time.

use super::SessionCtx;
use super::av::{self, Frame, ff};
use super::decoder::cuda_algo;
use super::filters::Graph;
use super::sync::{Steady, VideoFrame, now};
use super::types::*;
use std::os::raw::{c_int, c_void};
use std::path::PathBuf;
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

const SYNC_THRESHOLD_MIN: f64 = 0.04;
const SYNC_THRESHOLD_MAX: f64 = 0.1;
const FRAMEDUP_THRESHOLD: f64 = 0.1;
const NOSYNC_THRESHOLD: f64 = 10.0;
const MAX_FRAME_DURATION: f64 = 10.0;
/// Border around presented pictures (see [`extend_edges`]). One pixel is
/// all bilinear sampling reaches.
const PRESENT_PAD: u32 = 1;

/// Cached swscale context for YUV → BGRA (+ scale) conversion, and the GPU
/// conversion for pictures still on the GPU ([`GpuConvert`]).
pub struct Converter {
    sws: *mut ff::SwsContext,
    key: (i32, i32, c_int, u32, u32, c_int, c_int, i32),
    /// The output's alpha channel needs forcing to opaque.
    fix_alpha: bool,
    /// U and V planes split out of NV12/NV21 chroma (see [`split_chroma`]).
    chroma: Vec<u8>,
    gpu: GpuConvert,
    /// When a picture was last converted on the GPU.
    gpu_used: std::time::Instant,
}
unsafe impl Send for Converter {}

/// Set once converting on the GPU has failed to start (FFmpeg before 9.1,
/// whose `scale_cuda` has no RGB output): pictures are downloaded instead.
static GPU_CONVERT_BROKEN: AtomicBool = AtomicBool::new(false);

/// Whether the presenter can convert pictures that are still on the GPU
/// there (assumed until it fails), so the video thread may leave them there.
pub fn gpu_convert_ok() -> bool {
    !GPU_CONVERT_BROKEN.load(Ordering::Relaxed)
}

/// Converts a hardware (CUDA) picture to BGRA on the GPU with `scale_cuda`
/// and downloads the result straight into the presented image.
///
/// The queue's pictures are window-sized NV12 on the GPU
/// (`decoder::GpuScaler`). Downloading them and converting with swscale took
/// the presenter 1–2 ms a frame at 1080p and kept the queue in system memory;
/// here the CPU only copies the finished picture out of the driver's staging
/// buffer. The colours match swscale's (checked for BT.601, BT.709, full
/// range and 10-bit sources), and the alpha channel comes out opaque.
struct GpuConvert {
    graph: Option<(GpuConvertKey, Graph)>,
    out: Frame,
}

#[derive(Clone, Copy, PartialEq)]
struct GpuConvertKey {
    frames: usize,
    src: (i32, i32),
    dst: (u32, u32),
    algo: &'static str,
    colorspace: c_int,
    range: c_int,
}

impl GpuConvert {
    /// `f` to `dw`×`dh` BGRA, inside a `pad`-pixel border; `None` if the GPU
    /// can't (`GPU_CONVERT_BROKEN` says whether it ever will).
    fn convert(&mut self, f: &Frame, dw: u32, dh: u32, pad: u32, quality: ScaleQuality) -> Option<Vec<u8>> {
        let r = f.raw();
        // A plain colour conversion: bilinear keeps every luma sample as it
        // is and interpolates the chroma (swscale's fast path repeats it).
        let algo = match quality {
            _ if (dw as i32, dh as i32) == (r.width, r.height) => "bilinear",
            q => cuda_algo(q),
        };
        let key = GpuConvertKey {
            frames: unsafe { (*r.hw_frames_ctx).data } as usize,
            src: (r.width, r.height),
            dst: (dw, dh),
            algo,
            colorspace: r.colorspace as c_int,
            range: r.color_range as c_int,
        };
        if self.graph.as_ref().is_none_or(|(k, _)| *k != key) {
            self.graph = None;
            let args = format!(
                "video_size={}x{}:pix_fmt={}:time_base=1/1000:pixel_aspect=1/1:colorspace={}:range={}",
                r.width, r.height, r.format, key.colorspace, key.range
            );
            let chain = format!("scale_cuda=w={dw}:h={dh}:interp_algo={algo}:format=bgra");
            match Graph::hw(&args, r.hw_frames_ctx, &chain) {
                Ok(g) => self.graph = Some((key, g)),
                Err(e) => {
                    log::debug!("video: converting on the GPU unavailable, downloading pictures instead: {e:#}");
                    GPU_CONVERT_BROKEN.store(true, Ordering::Relaxed);
                    return None;
                }
            }
        }
        let (_, g) = self.graph.as_mut()?;
        let mut src = f.clone_ref()?;
        if g.push(&mut src).is_err() || !g.pull(&mut self.out) {
            self.graph = None;
            return None;
        }
        let (pad, w, h) = (pad as usize, dw as usize, dh as usize);
        let stride = (w + 2 * pad) * 4;
        let len = stride * (h + 2 * pad);
        // Not zeroed: the download writes every byte of the picture, and
        // the border is copied from it. Pinned, the GPU writes it directly;
        // otherwise the driver copies through a staging buffer of its own
        // (6.5% of a core for 1080p60, a quarter of one at 4K).
        let mut out = match crate::mem::frame_buffer(len) {
            Some((v, pinned)) => {
                if !pinned && pin::pin(v.as_ptr(), v.capacity(), self.out.raw().hw_frames_ctx) {
                    crate::mem::mark_pinned(v.as_ptr(), pin::unpin);
                }
                v
            }
            None => Vec::with_capacity(len),
        };
        let dst = Frame::new();
        // No unpinning (another session's presenter letting go of the GPU)
        // while the GPU writes.
        let busy = pin::busy();
        let r = unsafe {
            let d = &mut *dst.0;
            // A frame without a buffer gets one of FFmpeg's own, and the
            // pointers set here are ignored: lend it `out`.
            d.buf[0] = ff::av_buffer_create(out.as_mut_ptr(), len, Some(borrowed), ptr::null_mut(), 0);
            if d.buf[0].is_null() {
                self.out.unref();
                return None;
            }
            d.format = ff::AVPixelFormat::AV_PIX_FMT_BGRA as c_int;
            d.width = dw as c_int;
            d.height = dh as c_int;
            d.data[0] = out.as_mut_ptr().add(pad * stride + pad * 4);
            d.linesize[0] = stride as c_int;
            ff::av_hwframe_transfer_data(dst.0, self.out.0, 0)
        };
        drop(busy);
        drop(dst);
        if r < 0 {
            self.out.unref();
            log::debug!("video: downloading a converted picture failed: {}", av::err_str(r));
            return None;
        }
        // SAFETY: the download filled the picture; extend_edges fills the
        // border from it before anything reads it.
        unsafe { out.set_len(len) };
        self.out.unref();
        if pad > 0 {
            extend_edges(&mut out, w, h, pad);
        }
        Some(out)
    }
}

/// Page-locking picture buffers (`mem::frame_buffer`) for CUDA, through the
/// driver library FFmpeg loaded.
#[cfg(target_os = "linux")]
mod pin {
    use super::ff;
    use std::os::raw::{c_int, c_uint, c_void};
    use std::sync::OnceLock;

    struct Cuda {
        register: unsafe extern "C" fn(*mut c_void, usize, c_uint) -> c_int,
        unregister: unsafe extern "C" fn(*mut c_void) -> c_int,
        push: unsafe extern "C" fn(ff::CUcontext) -> c_int,
        pop: unsafe extern "C" fn(*mut ff::CUcontext) -> c_int,
    }

    fn cuda() -> Option<&'static Cuda> {
        static CUDA: OnceLock<Option<Cuda>> = OnceLock::new();
        CUDA.get_or_init(|| unsafe {
            let lib = libc::dlopen(c"libcuda.so.1".as_ptr(), libc::RTLD_NOW | libc::RTLD_NOLOAD);
            if lib.is_null() {
                return None;
            }
            let f = |name: &std::ffi::CStr| libc::dlsym(lib, name.as_ptr());
            let (r, u, pu, po) = (
                f(c"cuMemHostRegister_v2"),
                f(c"cuMemHostUnregister"),
                f(c"cuCtxPushCurrent_v2"),
                f(c"cuCtxPopCurrent_v2"),
            );
            // The library stays loaded: FFmpeg holds it while a device is open,
            // and the reference taken here keeps it for good.
            if r.is_null() || u.is_null() || pu.is_null() || po.is_null() {
                return None;
            }
            Some(Cuda {
                register: std::mem::transmute::<*mut c_void, unsafe extern "C" fn(*mut c_void, usize, c_uint) -> c_int>(
                    r,
                ),
                unregister: std::mem::transmute::<*mut c_void, unsafe extern "C" fn(*mut c_void) -> c_int>(u),
                push: std::mem::transmute::<*mut c_void, unsafe extern "C" fn(ff::CUcontext) -> c_int>(pu),
                pop: std::mem::transmute::<*mut c_void, unsafe extern "C" fn(*mut ff::CUcontext) -> c_int>(po),
            })
        })
        .as_ref()
    }

    /// The CUDA device buffers were pinned through (a reference of our own,
    /// so it stays open until they are unpinned), and how many are pinned.
    static DEVICE: parking_lot::Mutex<(usize, usize)> = parking_lot::Mutex::new((0, 0));

    /// `CU_MEMHOSTREGISTER_PORTABLE`: pinned for every CUDA context.
    const PORTABLE: c_uint = 1;

    unsafe fn context(dev: *mut ff::AVBufferRef) -> ff::CUcontext {
        unsafe {
            let hw = (*dev).data as *const ff::AVHWDeviceContext;
            (*((*hw).hwctx as *const ff::AVCUDADeviceContext)).cuda_ctx
        }
    }

    /// Pins `size` bytes at `ptr` for the device of `frames` (a CUDA frames
    /// context). False if it can't.
    pub fn pin(ptr: *const u8, size: usize, frames: *mut ff::AVBufferRef) -> bool {
        let Some(cu) = cuda() else { return false };
        let mut d = DEVICE.lock();
        unsafe {
            let fc = (*frames).data as *const ff::AVHWFramesContext;
            let dev = (*fc).device_ref;
            // Pins through another device are still held: don't mix.
            if d.0 != 0 && (*(d.0 as *mut ff::AVBufferRef)).data != (*dev).data {
                return false;
            }
            if (cu.push)(context(dev)) != 0 {
                return false;
            }
            let r = (cu.register)(ptr as *mut c_void, size, PORTABLE);
            let mut popped = std::ptr::null_mut();
            (cu.pop)(&mut popped);
            if r != 0 {
                log::debug!("video: pinning a picture buffer failed ({r})");
                return false;
            }
            if d.0 == 0 {
                d.0 = ff::av_buffer_ref(dev) as usize;
            }
        }
        d.1 += 1;
        true
    }

    /// Holds off [`unpin`] while the GPU writes into a pinned buffer.
    pub fn busy() -> parking_lot::MutexGuard<'static, (usize, usize)> {
        DEVICE.lock()
    }

    /// Unpins a buffer [`pin`] pinned (`mem` calls it before unmapping).
    pub fn unpin(ptr: *mut u8, _size: usize) {
        let Some(cu) = cuda() else { return };
        let mut d = DEVICE.lock();
        if d.0 == 0 {
            return;
        }
        unsafe {
            let dev = d.0 as *mut ff::AVBufferRef;
            if (cu.push)(context(dev)) == 0 {
                (cu.unregister)(ptr as *mut c_void);
                let mut popped = std::ptr::null_mut();
                (cu.pop)(&mut popped);
            }
            d.1 = d.1.saturating_sub(1);
            if d.1 == 0 {
                let mut dev = dev;
                ff::av_buffer_unref(&mut dev);
                d.0 = 0;
            }
        }
    }
}

#[cfg(not(target_os = "linux"))]
mod pin {
    pub fn pin(_: *const u8, _: usize, _: *mut super::ff::AVBufferRef) -> bool {
        false
    }
    pub fn unpin(_: *mut u8, _: usize) {}
    pub struct Busy;
    pub fn busy() -> Busy {
        Busy
    }
}

/// The free callback of a buffer that only borrows its memory.
unsafe extern "C" fn borrowed(_: *mut c_void, _: *mut u8) {}

impl Converter {
    pub fn new() -> Self {
        Self {
            sws: ptr::null_mut(),
            key: (0, 0, -1, 0, 0, -1, -1, 0),
            fix_alpha: true,
            chroma: Vec::new(),
            gpu: GpuConvert { graph: None, out: Frame::new() },
            gpu_used: std::time::Instant::now(),
        }
    }

    /// Drops the GPU conversion if it went unused for `idle`, returning
    /// whether it did (see `GPU_IDLE`).
    fn release_gpu_if_idle(&mut self, idle: Duration) -> bool {
        if self.gpu.graph.is_none() || self.gpu_used.elapsed() < idle {
            return false;
        }
        self.gpu = GpuConvert { graph: None, out: Frame::new() };
        true
    }

    /// Converts `f` to tightly-packed BGRA of `dw`×`dh`, surrounded by a
    /// border of `pad` pixels that repeat the picture's outermost pixels (so
    /// the image is `dw + 2*pad` × `dh + 2*pad`).
    pub fn convert(&mut self, f: &Frame, dw: u32, dh: u32, pad: u32, quality: ScaleQuality) -> Option<Vec<u8>> {
        if !f.raw().hw_frames_ctx.is_null() {
            self.gpu_used = std::time::Instant::now();
            if gpu_convert_ok()
                && let Some(out) = self.gpu.convert(f, dw, dh, pad, quality)
            {
                return Some(out);
            }
            // Download it and convert it here.
            let sw = Frame::new();
            unsafe {
                if ff::av_hwframe_transfer_data(sw.0, f.0, 0) < 0 || ff::av_frame_copy_props(sw.0, f.0) < 0 {
                    return None;
                }
            }
            return self.convert(&sw, dw, dh, pad, quality);
        }
        let r = f.raw();
        let scaled = dw as i32 != r.width || dh as i32 != r.height;
        let flags = match quality {
            ScaleQuality::Nearest => ff::SwsFlags::SWS_POINT,
            ScaleQuality::Linear => ff::SwsFlags::SWS_BILINEAR,
            ScaleQuality::Good => ff::SwsFlags::SWS_BICUBIC,
            ScaleQuality::Best => ff::SwsFlags::SWS_LANCZOS,
        } as c_int;
        // The quality setting is for resizing. Without a resize this is a
        // plain colour conversion, and only swscale's unscaled SIMD path
        // (which exact rounding turns off) keeps it cheap: 0.7 ms for a 1080p
        // frame instead of 6-15 ms. "Linear" always takes the fast paths.
        // "Good" adds exact rounding, and "Best" (and nearest neighbour, for
        // hard-edged enlarging) also full horizontal chroma, which doubles
        // the cost of a downscale.
        let accurate = ff::SwsFlags::SWS_ACCURATE_RND as c_int;
        let full_chroma = ff::SwsFlags::SWS_FULL_CHR_H_INT as c_int;
        let flags = match quality {
            _ if !scaled => flags,
            ScaleQuality::Linear => flags,
            ScaleQuality::Good => flags | accurate,
            ScaleQuality::Best | ScaleQuality::Nearest => flags | accurate | full_chroma,
        };
        // swscale has no fast path from NV12 (what hardware decoders hand
        // over) to RGB, but a fast one from planar YUV: split the chroma
        // into planes first, which costs a fraction of the difference.
        let split = !scaled && flags & accurate == 0 && nv_planar(r.format).is_some();
        let src_format = match nv_planar(r.format) {
            Some(planar) if split => planar,
            _ => r.format,
        };
        let key = (r.width, r.height, src_format, dw, dh, r.colorspace as c_int, r.color_range as c_int, flags);
        unsafe {
            if self.sws.is_null() || self.key != key {
                ff::sws_freeContext(self.sws);
                self.sws = ptr::null_mut();
                let src_fmt: ff::AVPixelFormat = std::mem::transmute(r.format);
                let ctx = ff::sws_alloc_context();
                if ctx.is_null() {
                    return None;
                }
                let set = |k: &str, v: i64| {
                    let k = av::cstr(k);
                    ff::av_opt_set_int(ctx as *mut c_void, k.as_ptr(), v, 0);
                };
                set("srcw", r.width as i64);
                set("srch", r.height as i64);
                set("src_format", src_format as i64);
                set("dstw", dw as i64);
                set("dsth", dh as i64);
                set("dst_format", ff::AVPixelFormat::AV_PIX_FMT_BGRA as i64);
                set("sws_flags", flags as i64);
                let threads = std::thread::available_parallelism().map(|n| n.get().min(8)).unwrap_or(4);
                set("threads", threads as i64);
                if ff::sws_init_context(ctx, ptr::null_mut(), ptr::null_mut()) < 0 {
                    ff::sws_freeContext(ctx);
                    log::warn!("swscale cannot convert from {}", av::pix_fmt_name(r.format));
                    return None;
                }
                // Correct YUV matrix: BT.709 for HD unless tagged otherwise.
                let mut cs = r.colorspace as c_int;
                if cs == ff::AVColorSpace::AVCOL_SPC_UNSPECIFIED as c_int
                    || cs == ff::AVColorSpace::AVCOL_SPC_RESERVED as c_int
                {
                    cs = if r.height > 576 { ff::SWS_CS_ITU709 as c_int } else { ff::SWS_CS_ITU601 as c_int };
                }
                let full_src = r.color_range == ff::AVColorRange::AVCOL_RANGE_JPEG || is_rgb_or_jpeg(src_fmt);
                ff::sws_setColorspaceDetails(
                    ctx,
                    ff::sws_getCoefficients(cs),
                    full_src as c_int,
                    ff::sws_getCoefficients(ff::SWS_CS_DEFAULT as c_int),
                    1,
                    0,
                    1 << 16,
                    1 << 16,
                );
                self.sws = ctx;
                self.key = key;
                self.fix_alpha = !opaque_yuv(r.format);
            }
            let (pad, w, h) = (pad as usize, dw as usize, dh as usize);
            let stride = (w + 2 * pad) * 4;
            let len = stride * (h + 2 * pad);
            let first = pad * stride + pad * 4;
            // Not zeroed first: swscale writes every byte of the picture and
            // the border is copied from it, and clearing a 4K frame's 33 MB
            // each time costs as much as a fast conversion.
            let mut out: Vec<u8> = Vec::with_capacity(len);
            let dst_data = [out.as_mut_ptr().add(first), ptr::null_mut(), ptr::null_mut(), ptr::null_mut()];
            let dst_stride = [stride as c_int, 0, 0, 0];
            let (mut src_data, mut src_stride) = (r.data, r.linesize);
            if split {
                let (cw, ch) = (((r.width + 1) / 2) as usize, ((r.height + 1) / 2) as usize);
                let swap = r.format == ff::AVPixelFormat::AV_PIX_FMT_NV21 as c_int;
                split_chroma(r.data[1], r.linesize[1] as isize, cw, ch, swap, &mut self.chroma);
                let (u, v) = self.chroma.split_at_mut(cw * ch);
                src_data[1] = u.as_mut_ptr();
                src_data[2] = v.as_mut_ptr();
                src_stride[1] = cw as c_int;
                src_stride[2] = cw as c_int;
            }
            let done = ff::sws_scale(
                self.sws,
                src_data.as_ptr() as *const *const u8,
                src_stride.as_ptr(),
                0,
                r.height,
                dst_data.as_ptr(),
                dst_stride.as_ptr(),
            );
            if done <= 0 {
                return None;
            }
            // Rows swscale didn't produce (never expected for a whole frame).
            let done = (done as usize).min(h);
            if done < h {
                ptr::write_bytes(out.as_mut_ptr().add((pad + done) * stride), 0, (h - done) * stride);
            }
            out.set_len(len);
            // Force opaque alpha. swscale already writes 255 when converting
            // from YUV without alpha (nearly all video), so only RGB(X) and
            // alpha sources need this full-frame pass.
            if self.fix_alpha {
                for px in out.as_chunks_mut::<4>().0 {
                    px[3] = 255;
                }
            }
            if pad > 0 {
                extend_edges(&mut out, w, h, pad);
            }
            Some(out)
        }
    }
}

/// Fills the `pad`-pixel border around a `w`×`h` BGRA picture (stored with
/// that border, row stride `(w + 2*pad) * 4`) with copies of its edge pixels.
///
/// The GPU samples pictures with bilinear filtering, which near an edge
/// blends in the texel beyond it. GPUI packs images into shared atlas
/// textures without any gap, so without this border the picture's outermost
/// rows and columns picked up the neighbouring video frame or uninitialised
/// texture memory, and flickered as frames alternated between atlas slots.
fn extend_edges(buf: &mut [u8], w: usize, h: usize, pad: usize) {
    let stride = (w + 2 * pad) * 4;
    for row in buf.chunks_exact_mut(stride).skip(pad).take(h) {
        let (l, r) = (pad * 4, (pad + w - 1) * 4);
        let (left, right): ([u8; 4], [u8; 4]) = (row[l..l + 4].try_into().unwrap(), row[r..r + 4].try_into().unwrap());
        for px in row[..l].as_chunks_mut::<4>().0 {
            *px = left;
        }
        for px in row[r + 4..].as_chunks_mut::<4>().0 {
            *px = right;
        }
    }
    let (top, bottom) = (pad * stride, (pad + h - 1) * stride);
    for y in 0..pad {
        buf.copy_within(top..top + stride, y * stride);
        buf.copy_within(bottom..bottom + stride, (pad + h + y) * stride);
    }
}

/// The planar layout of a semi-planar 8-bit 4:2:0 format (NV12, NV21).
fn nv_planar(fmt: c_int) -> Option<c_int> {
    use ff::AVPixelFormat::*;
    (fmt == AV_PIX_FMT_NV12 as c_int || fmt == AV_PIX_FMT_NV21 as c_int).then_some(AV_PIX_FMT_YUV420P as c_int)
}

/// Splits interleaved chroma (`cw` pairs per row, `ch` rows, rows `stride`
/// bytes apart, which is negative for flipped pictures) into a U plane
/// followed by a V plane in `out`. `swap` is for NV21's V-first order.
fn split_chroma(src: *const u8, stride: isize, cw: usize, ch: usize, swap: bool, out: &mut Vec<u8>) {
    out.resize(cw * ch * 2, 0);
    let (u, v) = out.split_at_mut(cw * ch);
    let (u, v) = if swap { (v, u) } else { (u, v) };
    for (y, (ur, vr)) in u.chunks_exact_mut(cw).zip(v.chunks_exact_mut(cw)).enumerate() {
        // SAFETY: the frame's chroma plane holds `ch` rows of at least
        // `2 * cw` bytes, `stride` apart.
        let row = unsafe { std::slice::from_raw_parts(src.offset(y as isize * stride), cw * 2) };
        for ((pair, u), v) in row.as_chunks::<2>().0.iter().zip(ur).zip(vr) {
            *u = pair[0];
            *v = pair[1];
        }
    }
}

/// A YUV (or gray) format without alpha: swscale's conversion to BGRA
/// fills the alpha channel with 255 itself.
fn opaque_yuv(fmt: c_int) -> bool {
    unsafe {
        let d = ff::av_pix_fmt_desc_get(std::mem::transmute::<c_int, ff::AVPixelFormat>(fmt));
        if d.is_null() {
            return false;
        }
        let flags = (*d).flags;
        let bad =
            ff::AV_PIX_FMT_FLAG_RGB | ff::AV_PIX_FMT_FLAG_ALPHA | ff::AV_PIX_FMT_FLAG_PAL | ff::AV_PIX_FMT_FLAG_HWACCEL;
        flags & bad as u64 == 0
    }
}

fn is_rgb_or_jpeg(f: ff::AVPixelFormat) -> bool {
    use ff::AVPixelFormat::*;
    matches!(
        f,
        AV_PIX_FMT_YUVJ420P
            | AV_PIX_FMT_YUVJ422P
            | AV_PIX_FMT_YUVJ444P
            | AV_PIX_FMT_RGB24
            | AV_PIX_FMT_BGR24
            | AV_PIX_FMT_RGBA
            | AV_PIX_FMT_BGRA
            | AV_PIX_FMT_ARGB
            | AV_PIX_FMT_ABGR
            | AV_PIX_FMT_GBRP
            | AV_PIX_FMT_PAL8
    )
}

impl Drop for Converter {
    fn drop(&mut self) {
        unsafe { ff::sws_freeContext(self.sws) }
    }
}

/// Output size: square pixels, fitted inside the target. Never larger than
/// the source unless `enlarge` is set (otherwise the GPU does the enlarging).
///
/// A resized picture gets an even width: swscale's SIMD output paths need
/// one, and an odd width made every conversion about three times slower
/// (9 ms instead of 3 for 1080p into a 1447-pixel-wide window).
pub fn output_size(w: i32, h: i32, sar: f64, target: (u32, u32), enlarge: bool) -> (u32, u32) {
    let sar = if sar.is_finite() && sar > 0.0 { sar } else { 1.0 };
    let (mut dw, mut dh) =
        if sar >= 1.0 { ((w as f64 * sar).round(), h as f64) } else { (w as f64, (h as f64 / sar).round()) };
    let (tw, th) = (target.0.max(16) as f64, target.1.max(16) as f64);
    let fit = (tw / dw).min(th / dh);
    let scale = if enlarge { fit } else { fit.min(1.0) };
    dw = (dw * scale).round().max(2.0);
    dh = (dh * scale).round().max(2.0);
    let dw = dw as u32;
    let dw = if dw as i32 != w && dw % 2 == 1 { dw - 1 } else { dw };
    (dw, dh as u32)
}

/// The size a hardware-decoded `w`×`h` picture is resized to on the GPU for
/// `target` (see `decoder::GpuScaler`): [`output_size`] without enlarging,
/// with an even height too when resized (NV12 halves it for chroma).
pub fn gpu_size(w: i32, h: i32, sar: f64, target: (u32, u32)) -> (i32, i32) {
    let (dw, dh) = output_size(w, h, sar, target, false);
    let (dw, dh) = (dw as i32, dh as i32);
    let dh = if dh != h && dh % 2 == 1 { dh - 1 } else { dh };
    (dw, dh.max(2))
}

/// Once-a-second presenter statistics for `-v`, to see where video stalls.
struct Stats {
    since: std::time::Instant,
    shown: u32,
    dropped: u32,
    converted: u32,
    convert_time: Duration,
    size: (u32, u32),
}

impl Stats {
    fn new() -> Self {
        Self {
            since: std::time::Instant::now(),
            shown: 0,
            dropped: 0,
            converted: 0,
            convert_time: Duration::ZERO,
            size: (0, 0),
        }
    }

    fn report(&mut self, ctx: &SessionCtx) {
        if self.since.elapsed() < Duration::from_secs(1) || !log::log_enabled!(log::Level::Debug) {
            return;
        }
        if self.shown + self.dropped + self.converted > 0 || !ctx.paused() {
            log::debug!(
                "video: {} shown, {} dropped, {} converted at {}x{} (avg {:.1} ms); {} queued{}{}",
                self.shown,
                self.dropped,
                self.converted,
                self.size.0,
                self.size.1,
                self.convert_time.as_secs_f64() * 1000.0 / self.converted.max(1) as f64,
                ctx.frames.len(),
                if ctx.paused() { ", paused" } else { "" },
                if ctx.audio_pending() { ", waiting for audio" } else { "" },
            );
        }
        *self = Self::new();
    }
}

/// A picture converted ahead of time.
struct Prepared {
    pts: f64,
    serial: i32,
    /// What it was converted for: a resize or a quality change redoes it.
    look: Look,
    image: PresentedFrame,
}

impl Prepared {
    fn is_for(&self, vf: &VideoFrame, look: Look) -> bool {
        self.serial == vf.serial && self.pts.to_bits() == vf.pts.to_bits() && self.look == look
    }
}

/// The window size pictures are made for, which follows the window's in steps
/// while that is changing. Each new size costs about 20 ms (`scale_cuda`
/// graphs can't change size), too much for every step of a drag, so meanwhile
/// pictures are a bit larger than needed and the GPU fits them as it draws.
struct FitSize {
    /// The window size last seen, and since when.
    seen: (u32, u32),
    since: std::time::Instant,
    size: (u32, u32),
}

/// How long the window keeps its size before pictures are made exactly for it.
const FIT_SETTLE: Duration = Duration::from_millis(150);

impl FitSize {
    fn new(target: (u32, u32)) -> Self {
        Self { seen: target, since: std::time::Instant::now(), size: target }
    }

    /// The size to use for a window of `target` now, on a screen (or window)
    /// of `room`.
    fn get(&mut self, target: (u32, u32), room: (u32, u32)) -> (u32, u32) {
        let settled = self.since.elapsed() >= FIT_SETTLE;
        if target != self.seen {
            self.seen = target;
            self.since = std::time::Instant::now();
            self.size = Self::step(self.size, target, room, settled);
        } else if settled {
            self.size = target;
        }
        self.size
    }

    /// The size after a change to `target`: `size` as long as it does.
    /// `first`: the window was at rest, so this may be all there is to it
    /// (maximizing), and not the start of a drag.
    fn step(size: (u32, u32), target: (u32, u32), room: (u32, u32), first: bool) -> (u32, u32) {
        let does = |have: u32, want: u32| have >= want && have as u64 * 4 <= want as u64 * 5;
        if does(size.0, target.0) && does(size.1, target.1) {
            size
        } else if first {
            target
        } else {
            let spare = |want: u32, room: u32| (want + want / 7).min(room.max(want));
            (spare(target.0, room.0), spare(target.1, room.1))
        }
    }
}

/// How pictures are converted for the screen.
#[derive(Clone, Copy, PartialEq)]
struct Look {
    /// The window size to fit them to.
    size: (u32, u32),
    /// The filter to make them smaller with.
    quality: ScaleQuality,
    /// The filter to enlarge them with, if the GPU drawing them doesn't.
    enlarge: Option<ScaleQuality>,
    /// The window is out of sight: nothing is converted at all.
    hidden: bool,
}

/// Time left until the next picture that makes it worth redoing the one on
/// screen for a window that grew.
const RESHOW_MARGIN: f64 = 0.008;

/// How long the window must keep its new size before a picture is decoded
/// again for it.
const REFRESH_SETTLE: Duration = Duration::from_millis(300);

/// Decides when the picture on screen should be decoded again for a new look:
/// once that has settled, and once for each.
struct Refresh {
    look: Steady<Option<Look>>,
    done: Option<Look>,
}

impl Refresh {
    fn new() -> Self {
        Self { look: Steady::new(None), done: None }
    }

    /// `look` is what pictures should look like now, and `stale` whether the
    /// one on screen can't be made to from what was decoded.
    fn due(&mut self, look: Look, stale: impl FnOnce() -> bool) -> bool {
        let settled = self.look.see(Some(look)) >= REFRESH_SETTLE;
        let due = settled && !look.hidden && self.done != Some(look) && stale();
        if due {
            self.done = Some(look);
        }
        due
    }
}

/// When a picture shows and for how long.
#[derive(Clone, Copy)]
struct Timing {
    pts: f64,
    duration: f64,
    serial: i32,
}

impl Timing {
    fn of(vf: &VideoFrame) -> Self {
        Self { pts: vf.pts, duration: vf.duration, serial: vf.serial }
    }

    /// Seconds until the picture after it: its own duration if the time
    /// stamps make no sense.
    fn until(&self, next: &Timing) -> f64 {
        let d = next.pts - self.pts;
        if d.is_finite() && d > 0.0 && d <= MAX_FRAME_DURATION { d } else { self.duration }
    }
}

pub fn run(ctx: Arc<SessionCtx>, stop: Arc<AtomicBool>) {
    let mut presenter = Presenter::new(ctx);
    while presenter.ctx.alive() && !stop.load(Ordering::Acquire) {
        presenter.step();
    }
}

struct Presenter {
    ctx: Arc<SessionCtx>,
    conv: Converter,
    fit: FitSize,
    /// When the picture on screen was due ([`now`] time).
    frame_timer: f64,
    /// The last picture taken off the queue.
    last: Option<Timing>,
    /// The next picture.
    prepared: Option<Prepared>,
    /// The look of the picture on screen.
    shown_look: Option<Look>,
    paused_refresh: Refresh,
    cover_refresh: Refresh,
    dropped: u64,
    stats: Stats,
}

impl Presenter {
    fn new(ctx: Arc<SessionCtx>) -> Self {
        Self {
            conv: Converter::new(),
            fit: FitSize::new(ctx.controls.target_size.get()),
            frame_timer: now(),
            last: None,
            prepared: None,
            shown_look: None,
            paused_refresh: Refresh::new(),
            cover_refresh: Refresh::new(),
            dropped: 0,
            stats: Stats::new(),
            ctx,
        }
    }

    /// How pictures should look now.
    fn look(&mut self) -> Look {
        let c = &self.ctx.controls;
        let window = c.target_size.get();
        let size = self.fit.get(window, c.room_for(window));
        let hidden = c.video_hidden.load(Ordering::Relaxed);
        c.config.with(|cfg| Look { size, quality: cfg.scale_quality, enlarge: cfg.upscaler.presenter_filter(), hidden })
    }

    /// Shows the next picture if it is due, or waits a little.
    fn step(&mut self) {
        let ctx = self.ctx.clone();
        self.stats.report(&ctx);
        if self.conv.release_gpu_if_idle(GPU_IDLE) {
            let_go_of_gpu(&ctx);
        }
        let paused = ctx.paused();
        let step = ctx.step.load(Ordering::Acquire);
        let show_one = ctx.show_one.load(Ordering::Acquire);
        let serial = ctx.vq.serial();
        let (head, next) = ctx.frames.with_front(|a, b| (a.map(Timing::of), b.map(Timing::of)));
        let Some(head) = head else {
            self.refresh_cover();
            // A new picture ends the wait; the rest can take a moment. (Music
            // with cover art spends the whole track here.)
            ctx.frames.wait(Duration::from_millis(50));
            return;
        };
        // Discard frames from before the latest seek.
        if head.serial != serial {
            ctx.frames.pop();
            return;
        }

        // Preloaded next item: have the first picture ready for the switch.
        if ctx.is_standby() {
            self.prepare_next(serial);
            ctx.frames.idle(Duration::from_millis(50), || !ctx.is_standby());
            self.frame_timer = now();
            return;
        }

        // While paused, or while the audio device is still opening, show the
        // first picture straight away but hold the rest (so a file opened
        // paused isn't black, and audio and video start together).
        let first = self.last.is_none_or(|l| l.serial != serial);
        let held = paused || ctx.audio_pending();
        if held && !first && !step && !show_one {
            self.hold(serial, paused);
            self.frame_timer = now();
            return;
        }
        if first {
            self.frame_timer = now();
        }

        let instant = step || show_one || held;
        if !instant && !self.due(&head) {
            return;
        }
        if !instant && self.late_for(&head, next.as_ref()) {
            self.drop_picture();
            return;
        }
        self.prepare_next(serial);
        // (Set while the picture is still queued: with an empty queue, this
        // tells whether everything has been shown.)
        let lasts = if head.duration <= MAX_FRAME_DURATION { head.duration / self.speed() } else { 0.0 };
        ctx.shown_until.set(now() + lasts);
        self.show_next(step);
        if step {
            ctx.step.store(false, Ordering::Release);
        }
        if show_one {
            ctx.show_one.store(false, Ordering::Release);
        }
    }

    /// Whether it is time to show `head`. If not, waits a little.
    fn due(&mut self, head: &Timing) -> bool {
        let last_duration = self.last.filter(|l| l.serial == head.serial).map_or(0.0, |l| l.until(head));
        let delay = target_delay(&self.ctx, last_duration / self.speed());
        let t = now();
        let left = self.frame_timer + delay - t;
        if left <= 0.0 {
            self.frame_timer += delay;
            if delay > 0.0 && t - self.frame_timer > SYNC_THRESHOLD_MAX {
                self.frame_timer = t;
            }
            return true;
        }
        // The window outgrew the picture on screen (maximized, say): don't
        // leave it blown up until the next one is due.
        let look = self.look();
        if self.shown_look.is_some_and(|l| look.size.0 > l.size.0 || look.size.1 > l.size.1)
            && !look.hidden
            && left > RESHOW_MARGIN
        {
            self.reshow(look);
        }
        self.prepare_next(head.serial);
        let wait = (self.frame_timer + delay - now()).clamp(0.0, 0.01);
        if wait > 0.0005 {
            std::thread::sleep(Duration::from_secs_f64(wait));
        }
        false
    }

    fn speed(&self) -> f64 {
        self.ctx.controls.speed().max(0.01)
    }

    /// Whether the picture after `head`, which is due, is overdue as well.
    fn late_for(&self, head: &Timing, next: Option<&Timing>) -> bool {
        let Some(next) = next.filter(|n| n.serial == head.serial) else { return false };
        self.ctx.audio_is_master() && now() > self.frame_timer + head.until(next) / self.speed()
    }

    fn drop_picture(&mut self) {
        if let Some(vf) = self.ctx.frames.pop() {
            self.last = Some(Timing::of(&vf));
        }
        self.prepared = None;
        self.dropped += 1;
        self.stats.dropped += 1;
        if let Some(mut st) = self.ctx.shared.state.try_lock()
            && self.ctx.is_current()
        {
            st.dropped_frames = self.dropped;
        }
    }

    /// Takes the next picture off the queue and shows it. `step`: for frame
    /// stepping.
    fn show_next(&mut self, step: bool) {
        let ctx = self.ctx.clone();
        let Some(vf) = ctx.frames.pop() else { return };
        let look = self.look();
        let image = match self.prepared.take() {
            // Out of sight: keep time, skip the conversion.
            _ if look.hidden => None,
            Some(p) if p.is_for(&vf, look) => Some(p.image),
            _ => self.convert(&vf, look),
        };
        if ctx.seeks.landed(vf.serial) {
            ctx.wake_demuxer(); // for the next one
        }
        if vf.pts.is_finite() {
            ctx.vclk.set(vf.pts, vf.serial);
            ctx.shown_pts.set(vf.pts);
            // Stepping moves the picture but no sound: take the position (and
            // where playback goes on from) along.
            if step && ctx.video_active.load(Ordering::Acquire) {
                ctx.aclk.set(vf.pts, ctx.aq.serial());
            }
        }
        self.last = Some(Timing::of(&vf));
        if image.is_none() && !look.hidden {
            return; // the conversion failed
        }
        self.stats.shown += 1;
        self.shown_look = Some(look);
        if let Some(image) = image
            && ctx.is_current()
        {
            *ctx.shared.frame_slot.lock() = Some(image);
        }
        *ctx.last_frame.lock() = Some(vf);
        ctx.wake();
    }

    /// Keeps the picture on screen while paused (or until the audio device
    /// is open), and waits a little.
    fn hold(&mut self, serial: i32, paused: bool) {
        let ctx = self.ctx.clone();
        // The window was resized (or the scaling changed) while paused: redo
        // the picture on screen rather than leave it stretched.
        let look = self.look();
        if self.shown_look.is_some_and(|l| l != look) && !look.hidden {
            self.reshow(look);
        }
        // If it was resized on the GPU for the old window size, what's on
        // screen now is that one rescaled. Once the window settles, decode it
        // again for the new size (as a paused filter change does).
        let stale = || paused && ctx.last_frame.lock().as_ref().is_some_and(|l| stale_for(l, look.size));
        if self.paused_refresh.due(look, stale) {
            log::debug!("video: redoing the paused picture for a {}x{} window", look.size.0, look.size.1);
            ctx.seek_here();
        }
        // Keep the next picture converted so un-pausing is instant.
        self.prepare_next(serial);
        if paused {
            // Unpausing, stepping and seeking all kick the queue.
            ctx.frames.idle(Duration::from_millis(50), || {
                !ctx.paused()
                    || ctx.step.load(Ordering::Acquire)
                    || ctx.show_one.load(Ordering::Acquire)
                    || ctx.vq.serial() != serial
            });
        } else {
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Cover art on screen for another window size or other scaling: once
    /// that settles, has it decoded (and upscaled) again.
    fn refresh_cover(&mut self) {
        if !self.ctx.cover_art.load(Ordering::Acquire) || self.ctx.is_standby() || self.shown_look.is_none() {
            return;
        }
        let look = self.look();
        if self.cover_refresh.due(look, || self.shown_look != Some(look)) {
            log::debug!("video: decoding the cover art again for a {}x{} window", look.size.0, look.size.1);
            self.ctx.redo_cover();
        }
    }

    /// Shows the picture on screen again, made for `look`.
    fn reshow(&mut self, look: Look) {
        self.shown_look = Some(look);
        let last = self.ctx.last_frame.lock().as_ref().and_then(VideoFrame::clone_ref);
        if let Some(vf) = last
            && let Some(image) = self.convert(&vf, look)
            && self.ctx.is_current()
        {
            *self.ctx.shared.frame_slot.lock() = Some(image);
            self.ctx.wake();
        }
    }

    /// Converts the picture at the head of the queue ahead of time.
    fn prepare_next(&mut self, serial: i32) {
        let look = self.look();
        if look.hidden {
            return;
        }
        // Convert outside the queue lock: take a reference to the picture.
        let prepared = self.prepared.as_ref();
        let vf = self.ctx.frames.with_front(|head, _| {
            head.filter(|vf| vf.serial == serial && !prepared.is_some_and(|p| p.is_for(vf, look)))?.clone_ref()
        });
        if let Some(vf) = vf
            && let Some(image) = self.convert(&vf, look)
        {
            self.prepared = Some(Prepared { pts: vf.pts, serial, look, image });
        }
    }

    fn convert(&mut self, vf: &VideoFrame, look: Look) -> Option<PresentedFrame> {
        let (w, h) = (vf.frame.width(), vf.frame.height());
        if w <= 0 || h <= 0 {
            return None;
        }
        // The GPU enlarges with bilinear filtering when it draws the picture,
        // which would blur away nearest neighbour's hard edges and is softer
        // than bicubic: those enlarge here instead. (Shader upscalers already
        // made the picture display-sized.)
        let (dw, dh) = output_size(w, h, vf.sar, look.size, look.enlarge.is_some());
        let enlarging = dw > w as u32 || dh > h as u32;
        let quality = look.enlarge.filter(|_| enlarging).unwrap_or(look.quality);
        let t0 = std::time::Instant::now();
        let bgra = self.conv.convert(&vf.frame, dw, dh, PRESENT_PAD, quality);
        self.stats.converted += 1;
        self.stats.convert_time += t0.elapsed();
        self.stats.size = (dw, dh);
        let Some(bgra) = bgra else {
            log::debug!("video: converting a {w}x{h} frame to {dw}x{dh} failed");
            return None;
        };
        // Bitmap subtitles are positioned on the picture as decoded.
        let (cw, ch) = vf.source.map_or((w, h), |(sw, sh, _)| (sw, sh));
        self.ctx.sub_canvas.set((cw as u32, ch as u32));
        Some(PresentedFrame { width: dw, height: dh, pad: PRESENT_PAD, bgra })
    }
}

/// Whether the picture on screen has to be decoded again for a window of
/// `target`: filters fitted it to another size, or it was resized on the GPU
/// to less than the window shows.
fn stale_for(shown: &VideoFrame, target: (u32, u32)) -> bool {
    shown.fitted.is_some_and(|size| size != target)
        || shown.source.is_some_and(|(w, h, sar)| {
            let (w, h) = gpu_size(w, h, sar, target);
            w > shown.frame.width() || h > shown.frame.height()
        })
}

/// How long the presenter goes without converting a picture on the GPU
/// before it lets go of it: paused, or at the end of a file. The picture on
/// screen, the last frame and the pinned buffers would otherwise keep the
/// CUDA device (about 100 MB of video memory and 40 MB of RAM) open after
/// the decoder has closed (`gpu_device::release_idle`).
const GPU_IDLE: Duration = Duration::from_secs(10);

fn let_go_of_gpu(ctx: &SessionCtx) {
    log::debug!("video: idle, letting go of the GPU");
    if let Some(l) = ctx.last_frame.lock().as_mut()
        && !l.frame.raw().hw_frames_ctx.is_null()
    {
        // Into a buffer of our own: one FFmpeg allocates for the download
        // comes from a pool that holds the device.
        let sw = Frame::new();
        // SAFETY: a fresh frame, given its own buffer, filled from a
        // hardware frame we hold.
        let ok = unsafe {
            let fc = (*l.frame.raw().hw_frames_ctx).data as *const ff::AVHWFramesContext;
            (*sw.0).format = (*fc).sw_format as c_int;
            (*sw.0).width = l.frame.width();
            (*sw.0).height = l.frame.height();
            ff::av_frame_get_buffer(sw.0, 0) >= 0
                && ff::av_hwframe_transfer_data(sw.0, l.frame.0, 0) >= 0
                && ff::av_frame_copy_props(sw.0, l.frame.0) >= 0
        };
        if ok {
            l.frame = sw;
        }
    }
    crate::mem::unpin_all();
}

/// ffplay's `compute_target_delay`: stretch or shrink the wait so the video
/// clock converges on the master (audio) clock.
fn target_delay(ctx: &SessionCtx, delay: f64) -> f64 {
    if !ctx.audio_is_master() {
        return delay;
    }
    let master = ctx.master_clock() + ctx.controls.audio_delay.get();
    let diff = ctx.vclk.get(ctx.vq.serial()) - master;
    let thr = delay.clamp(SYNC_THRESHOLD_MIN, SYNC_THRESHOLD_MAX);
    if !diff.is_finite() || diff.abs() >= NOSYNC_THRESHOLD {
        return delay;
    }
    if diff <= -thr {
        (delay + diff).max(0.0)
    } else if diff >= thr && delay > FRAMEDUP_THRESHOLD {
        delay + diff
    } else if diff >= thr {
        2.0 * delay
    } else {
        delay
    }
}

/// Saves the last shown frame at native resolution as PNG.
pub fn screenshot_async(ctx: Arc<SessionCtx>, path: PathBuf) {
    let frame = ctx.last_frame.lock().as_ref().and_then(|l| l.frame.clone_ref().map(|f| (f, l.sar)));
    let Some((frame, sar)) = frame else {
        ctx.emit(PlayerEvent::Warning("No picture to capture".into()));
        return;
    };
    save_screenshot(ctx, frame, sar, path);
}

/// Saves `frame` (in system memory) at its own resolution as PNG, on a
/// thread of its own.
pub fn save_screenshot(ctx: Arc<SessionCtx>, frame: Frame, sar: f64, path: PathBuf) {
    std::thread::spawn(move || {
        let mut conv = Converter::new();
        let (w, h) = output_size(frame.width(), frame.height(), sar, (u32::MAX / 2, u32::MAX / 2), false);
        let Some(mut bgra) = conv.convert(&frame, w, h, 0, ScaleQuality::Best) else {
            ctx.emit(PlayerEvent::Warning("Screenshot failed".into()));
            return;
        };
        for px in bgra.as_chunks_mut::<4>().0 {
            px.swap(0, 2);
        }
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        match image::RgbaImage::from_raw(w, h, bgra).map(|img| img.save(&path)) {
            Some(Ok(())) => ctx.emit(PlayerEvent::ScreenshotSaved(path)),
            Some(Err(e)) => ctx.emit(PlayerEvent::Warning(format!("Screenshot failed: {e}"))),
            None => ctx.emit(PlayerEvent::Warning("Screenshot failed".into())),
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_size_shrinks_but_only_enlarges_when_asked() {
        // 1080p into a 960x540 area: halved either way.
        assert_eq!(output_size(1920, 1080, 1.0, (960, 540), false), (960, 540));
        assert_eq!(output_size(1920, 1080, 1.0, (960, 540), true), (960, 540));
        // 320x240 into 1280x960: left to the GPU, or enlarged 4x here.
        assert_eq!(output_size(320, 240, 1.0, (1280, 960), false), (320, 240));
        assert_eq!(output_size(320, 240, 1.0, (1280, 960), true), (1280, 960));
        // Anamorphic 720x480 (32:27 SAR) keeps its shape when enlarged.
        assert_eq!(output_size(720, 480, 32.0 / 27.0, (1706, 960), true), (1706, 960));
        // Resized pictures get an even width; unresized ones keep theirs.
        assert_eq!(output_size(1920, 1080, 1.0, (1447, 900), false), (1446, 814));
        assert_eq!(output_size(1279, 720, 1.0, (1920, 1080), false), (1279, 720));
    }

    #[test]
    fn pictures_follow_a_resized_window_in_steps() {
        let room = (1920, 1080);
        // Maximizing is one change: made for exactly that.
        assert_eq!(FitSize::step((880, 500), (1920, 950), room, true), (1920, 950));
        // Dragging: always enough pixels, never far too many, few sizes.
        for sizes in [(500..1900).step_by(7).collect::<Vec<u32>>(), (500..1900).rev().step_by(7).collect()] {
            let mut size = (sizes[0], sizes[0] / 2);
            let mut made = 0;
            for w in sizes {
                let new = FitSize::step(size, (w, w / 2), room, false);
                made += (new != size) as u32;
                size = new;
                assert!(size.0 >= w && size.1 >= w / 2, "{size:?} for {w}");
                assert!(size.0 * 4 <= w * 5 && size.0 <= room.0, "{size:?} for {w}");
            }
            assert!(made <= 12, "{made} sizes");
        }
        // Once the window has its size, pictures are made for exactly that.
        let mut fit = FitSize { seen: (900, 500), since: std::time::Instant::now() - FIT_SETTLE, size: (1000, 560) };
        assert_eq!(fit.get((900, 500), room), (900, 500));
    }

    fn test_frame(fmt: ff::AVPixelFormat, w: i32, h: i32) -> Frame {
        let f = Frame::new();
        unsafe {
            (*f.0).width = w;
            (*f.0).height = h;
            (*f.0).format = fmt as c_int;
            assert!(ff::av_frame_get_buffer(f.0, 0) >= 0);
            // Pixel values don't matter for these tests; the luma plane gets
            // a mid grey so the conversion has something defined to read.
            std::ptr::write_bytes((*f.0).data[0], 120, (*f.0).linesize[0] as usize * h as usize);
        }
        f
    }

    #[test]
    fn conversion_output_is_opaque() {
        use ff::AVPixelFormat::*;
        for quality in [ScaleQuality::Nearest, ScaleQuality::Linear, ScaleQuality::Good, ScaleQuality::Best] {
            // YUV skips the alpha pass, packed RGB with padding doesn't.
            for fmt in [AV_PIX_FMT_YUV420P, AV_PIX_FMT_NV12, AV_PIX_FMT_YUV420P10LE, AV_PIX_FMT_GRAY8, AV_PIX_FMT_BGR0]
            {
                let f = test_frame(fmt, 64, 36);
                let mut conv = Converter::new();
                for (dw, dh) in [(64, 36), (32, 18), (128, 72)] {
                    let out = conv.convert(&f, dw, dh, 0, quality).unwrap_or_else(|| panic!("{fmt:?} {quality:?}"));
                    assert_eq!(out.len(), (dw * dh * 4) as usize);
                    assert!(out.as_chunks::<4>().0.iter().all(|p| p[3] == 255), "{fmt:?} {quality:?} {dw}x{dh}");
                }
            }
        }
    }

    #[test]
    fn nv12_converts_like_planar_yuv() {
        use ff::AVPixelFormat::*;
        let (w, h) = (66, 38);
        let px = |x: usize, y: usize, c: usize| ((x * 37 + y * 11 + c * 101) % 256) as u8;
        let nv12 = test_frame(AV_PIX_FMT_NV12, w, h);
        let nv21 = test_frame(AV_PIX_FMT_NV21, w, h);
        let yuv = test_frame(AV_PIX_FMT_YUV420P, w, h);
        unsafe {
            for f in [&nv12, &nv21, &yuv] {
                let r = &*f.0;
                for y in 0..h as usize {
                    for x in 0..w as usize {
                        *r.data[0].add(y * r.linesize[0] as usize + x) = px(x, y, 0);
                    }
                }
            }
            for y in 0..h as usize / 2 {
                for x in 0..w as usize / 2 {
                    let (u, v) = (px(x, y, 1), px(x, y, 2));
                    let (a, b, c) = (&*nv12.0, &*nv21.0, &*yuv.0);
                    *a.data[1].add(y * a.linesize[1] as usize + 2 * x) = u;
                    *a.data[1].add(y * a.linesize[1] as usize + 2 * x + 1) = v;
                    *b.data[1].add(y * b.linesize[1] as usize + 2 * x) = v;
                    *b.data[1].add(y * b.linesize[1] as usize + 2 * x + 1) = u;
                    *c.data[1].add(y * c.linesize[1] as usize + x) = u;
                    *c.data[2].add(y * c.linesize[2] as usize + x) = v;
                }
            }
        }
        let convert = |f: &Frame| Converter::new().convert(f, w as u32, h as u32, 1, ScaleQuality::Good).unwrap();
        let want = convert(&yuv);
        assert_eq!(convert(&nv12), want);
        assert_eq!(convert(&nv21), want);

        // Flipped pictures (the vflip filter) have negative strides.
        let flip = |f: &Frame| unsafe {
            let r = &mut *f.0;
            for (p, rows) in [(0, h), (1, h / 2), (2, h / 2)] {
                if !r.data[p].is_null() {
                    r.data[p] = r.data[p].offset((rows - 1) as isize * r.linesize[p] as isize);
                    r.linesize[p] = -r.linesize[p];
                }
            }
        };
        flip(&nv12);
        flip(&yuv);
        assert_eq!(convert(&nv12), convert(&yuv));
        flip(&nv12);
        flip(&yuv);
    }

    #[test]
    fn padded_conversion_repeats_the_edges() {
        let f = test_frame(ff::AVPixelFormat::AV_PIX_FMT_YUV420P, 64, 36);
        let mut conv = Converter::new();
        let (w, h, pad) = (48usize, 27usize, 2usize);
        let out = conv.convert(&f, w as u32, h as u32, pad as u32, ScaleQuality::Good).unwrap();
        let stride = w + 2 * pad;
        assert_eq!(out.len(), stride * (h + 2 * pad) * 4);
        let px = |x: usize, y: usize| &out[(y * stride + x) * 4..(y * stride + x) * 4 + 4];
        for y in 0..h + 2 * pad {
            for x in 0..stride {
                let (cx, cy) = (x.clamp(pad, pad + w - 1), y.clamp(pad, pad + h - 1));
                assert_eq!(px(x, y), px(cx, cy), "({x},{y})");
                assert_eq!(px(x, y)[3], 255);
            }
        }
    }

    #[test]
    fn extend_edges_copies_outermost_pixels() {
        // 2x2 picture with distinct pixels, 1-pixel border.
        let (w, h, pad) = (2, 2, 1);
        let stride = w + 2 * pad;
        let mut buf = vec![0u8; stride * (h + 2 * pad) * 4];
        let ids = [[1u8, 2], [3, 4]];
        for (y, row) in ids.iter().enumerate() {
            for (x, &v) in row.iter().enumerate() {
                buf[((y + pad) * stride + x + pad) * 4..][..4].copy_from_slice(&[v; 4]);
            }
        }
        extend_edges(&mut buf, w, h, pad);
        let got: Vec<u8> = buf.chunks_exact(4).map(|p| p[0]).collect();
        assert_eq!(got, vec![1, 1, 2, 2, 1, 1, 2, 2, 3, 3, 4, 4, 3, 3, 4, 4]);
    }

    #[test]
    fn old_fast_scaling_setting_still_loads() {
        let q: ScaleQuality = serde_json::from_str("\"Fast\"").unwrap();
        assert_eq!(q, ScaleQuality::Linear);
        let q: ScaleQuality = serde_json::from_str("\"Nearest\"").unwrap();
        assert_eq!(q, ScaleQuality::Nearest);
    }
}
