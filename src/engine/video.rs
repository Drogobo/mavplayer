//! Video decode thread: decode → (optional) libavfilter chain → frame queue.

use super::av::{self, FormatCtx, Frame, ff};
use super::decoder::{DecodeResult, Decoder, GpuResize, GpuUpload};
use super::filters::Graph;
use super::sync::{Followed, Steady, VideoFrame};
use super::types::*;
use super::upscale::{self, Plan};
use super::{SessionCtx, present};
use std::os::raw::c_int;
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// How long the window size must stay put before a GPU upscaling graph is
/// rebuilt for it (rebuilding takes a moment; during a drag it would stall).
const RESIZE_SETTLE: Duration = Duration::from_millis(300);

/// How often other filters are rebuilt while the window size changes. (Most
/// videos have none, and only the presenter resizes: see `room_for`.)
const RESIZE_STEP: Duration = Duration::from_millis(100);

#[derive(Clone)]
pub struct StreamInfo {
    pub width: i32,
    pub height: i32,
    pub sar: f64,
    pub fps: f64,
    pub time_base: ff::AVRational,
    pub frame_rate: ff::AVRational,
    pub attached_pic: bool,
    /// Clockwise rotation from the container's display matrix, in degrees.
    pub rotation: i32,
}

impl StreamInfo {
    pub fn from_stream(ic: &FormatCtx, idx: usize) -> Self {
        unsafe {
            let st = ic.stream(idx);
            let par = &*(*st).codecpar;
            let sar = ff::av_guess_sample_aspect_ratio(ic.0, st, ptr::null_mut());
            let fr = ff::av_guess_frame_rate(ic.0, st, ptr::null_mut());
            let mut rotation = 0;
            let sd = ff::av_packet_side_data_get(
                par.coded_side_data,
                par.nb_coded_side_data,
                ff::AVPacketSideDataType::AV_PKT_DATA_DISPLAYMATRIX,
            );
            if !sd.is_null() && (*sd).size >= 36 {
                let theta = -ff::av_display_rotation_get((*sd).data as *const i32);
                if theta.is_finite() {
                    rotation = ((theta.round() as i32 % 360) + 360) % 360;
                    rotation = ((rotation + 45) / 90 * 90) % 360;
                }
            }
            StreamInfo {
                width: par.width,
                height: par.height,
                sar: if sar.num > 0 && sar.den > 0 { av::q2d(sar) } else { 1.0 },
                fps: av::q2d(fr),
                time_base: (*st).time_base,
                frame_rate: fr,
                attached_pic: (*st).disposition & ff::AV_DISPOSITION_ATTACHED_PIC as c_int != 0,
                rotation,
            }
        }
    }

    pub fn display_aspect(&self) -> f64 {
        if self.height <= 0 {
            return 16.0 / 9.0;
        }
        let a = self.width as f64 * self.sar / self.height as f64;
        if self.rotation == 90 || self.rotation == 270 { 1.0 / a } else { a }
    }
}

fn is_hdr(f: &Frame) -> bool {
    let trc = f.raw().color_trc as c_int;
    trc == ff::AVColorTransferCharacteristic::AVCOL_TRC_SMPTE2084 as c_int
        || trc == ff::AVColorTransferCharacteristic::AVCOL_TRC_ARIB_STD_B67 as c_int
}

/// Gives an HDR picture without a colour matrix or primaries the ones HDR
/// video uses. Tone mapping (zscale) refuses untagged pictures, and guessing
/// by size as for other video would take BT.709.
fn tag_hdr(f: &mut Frame) {
    if !is_hdr(f) {
        return;
    }
    let raw = unsafe { &mut *f.0 };
    if raw.colorspace == ff::AVColorSpace::AVCOL_SPC_UNSPECIFIED {
        raw.colorspace = ff::AVColorSpace::AVCOL_SPC_BT2020_NCL;
    }
    if raw.color_primaries == ff::AVColorPrimaries::AVCOL_PRI_UNSPECIFIED {
        raw.color_primaries = ff::AVColorPrimaries::AVCOL_PRI_BT2020;
    }
}

/// A video filter chain: the libavfilter description ("" = none needed) and
/// the GPU upscaling at its end, if any.
#[derive(PartialEq, Clone)]
struct Chain {
    desc: String,
    upscale: Option<Plan>,
    /// Whether anything in it fits the picture to the window.
    fits: bool,
}

/// The libavfilter chain for the current settings. `upscale` is false when
/// GPU upscaling failed for these settings.
fn build_chain(
    adj: &VideoAdjust,
    cfg: &EngineConfig,
    info: &StreamInfo,
    frame: &Frame,
    interlaced: bool,
    target: (u32, u32),
    upscale: bool,
) -> Chain {
    let mut f: Vec<String> = Vec::new();
    let mut fits = false;
    // The picture's size and pixel aspect as it leaves each filter, for
    // fitting the upscaled picture to the window.
    let (mut w, mut h) = (frame.width(), frame.height());
    let mut sar = {
        let s = frame.raw().sample_aspect_ratio;
        if s.num > 0 && s.den > 0 { av::q2d(s) } else { info.sar }
    };
    match cfg.deinterlace {
        Deinterlace::Off => {}
        Deinterlace::Auto if !interlaced => {}
        mode => {
            let deint = if mode == Deinterlace::On { "all" } else { "interlaced" };
            if av::filter_available("bwdif") {
                f.push(format!("bwdif=mode=send_frame:parity=auto:deint={deint}"));
            } else if av::filter_available("yadif") {
                f.push(format!("yadif=mode=send_frame:parity=auto:deint={deint}"));
            }
        }
    }
    if cfg.tone_map_hdr && is_hdr(frame) && av::filter_available("zscale") && av::filter_available("tonemap") {
        // Tone mapping in linear float is expensive: do it at display size.
        let (dw, dh) = present::output_size(frame.width(), frame.height(), sar, target, false);
        let (dw, dh) = (dw & !1, dh & !1);
        if dw < frame.width() as u32 || dh < frame.height() as u32 {
            let filter = match cfg.scale_quality {
                ScaleQuality::Nearest => "point",
                ScaleQuality::Linear => "bilinear",
                ScaleQuality::Good => "bicubic",
                ScaleQuality::Best => "lanczos",
            };
            f.push(format!("zscale=w={dw}:h={dh}:f={filter},setsar=1"));
            (w, h, sar) = (dw as i32, dh as i32, 1.0);
            fits = true;
        }
        f.push(
            "zscale=t=linear:npl=100,format=gbrpf32le,zscale=p=bt709,tonemap=tonemap=hable:desat=0,zscale=t=bt709:m=bt709:r=tv,format=yuv420p"
                .into(),
        );
    }
    if let Some([l, t, r, b]) = adj.crop {
        let (l, t, r, b) = (l.clamp(0.0, 0.45), t.clamp(0.0, 0.45), r.clamp(0.0, 0.45), b.clamp(0.0, 0.45));
        let (fw, fh) = (1.0 - l - r, 1.0 - t - b);
        f.push(format!("crop=w=trunc(iw*{fw}/2)*2:h=trunc(ih*{fh}/2)*2:x=iw*{l}:y=ih*{t}"));
        w = (w as f32 * fw / 2.0).trunc() as i32 * 2;
        h = (h as f32 * fh / 2.0).trunc() as i32 * 2;
    }
    let rotation = rotation(adj, info);
    match rotation {
        90 => f.push("transpose=clock".into()),
        180 => f.push("hflip,vflip".into()),
        270 => f.push("transpose=cclock".into()),
        _ => {}
    }
    if rotation % 180 == 90 {
        (w, h, sar) = (h, w, 1.0 / sar);
    }
    if adj.hflip {
        f.push("hflip".into());
    }
    if adj.vflip {
        f.push("vflip".into());
    }
    if adj.denoise {
        f.push("hqdn3d".into());
    }
    let eq_needed = adj.brightness.abs() > 0.001
        || (adj.contrast - 1.0).abs() > 0.001
        || (adj.saturation - 1.0).abs() > 0.001
        || (adj.gamma - 1.0).abs() > 0.001;
    if eq_needed {
        f.push(format!(
            "eq=brightness={:.3}:contrast={:.3}:saturation={:.3}:gamma={:.3}",
            adj.brightness, adj.contrast, adj.saturation, adj.gamma
        ));
    }
    if adj.hue.abs() > 0.5 || adj.grayscale {
        let s = if adj.grayscale { 0.0 } else { 1.0 };
        f.push(format!("hue=h={:.1}:s={s}", adj.hue));
    }
    if adj.sharpen > 0.01 {
        f.push(format!("unsharp=5:5:{:.2}:5:5:0", adj.sharpen.min(3.0)));
    }
    if adj.negate {
        f.push("negate".into());
    }
    // Last, so the shaders see the finished picture and nothing after them
    // works at display size.
    let upscale = if upscale { upscale::plan(cfg, w, h, sar, target) } else { None };
    if let Some(p) = &upscale {
        f.push(p.desc.clone());
        fits = true;
    }
    Chain { desc: f.join(","), upscale, fits }
}

/// Clockwise rotation of the picture, in degrees: the container's and the
/// user's.
fn rotation(adj: &VideoAdjust, info: &StreamInfo) -> i32 {
    let user = match adj.rotation {
        Rotation::None => 0,
        Rotation::R90 => 90,
        Rotation::R180 => 180,
        Rotation::R270 => 270,
    };
    (info.rotation + user) % 360
}

/// Whether the chain deinterlaces (see `build_chain`).
fn deinterlacing(cfg: &EngineConfig, interlaced: bool) -> bool {
    match cfg.deinterlace {
        Deinterlace::Off => false,
        Deinterlace::Auto => interlaced,
        _ => true,
    }
}

/// The size to resize a hardware-decoded picture to on the GPU (see
/// `decoder::GpuScaler`), or `None` to download it whole.
///
/// Only when nothing in the chain needs the full picture: deinterlacing
/// needs whole fields, tone mapping its own scaling, crop and rotation
/// change what "display size" means, and GPU upscaling enlarges the
/// original. The rest of the chain (flips, colour adjustments, denoise,
/// sharpen) then works on the smaller picture. Never enlarges.
///
/// `upscale` is the window's size if GPU upscaling may enlarge to it. `room`
/// is what the picture is made to fit: the window when filters follow.
/// Otherwise the whole screen, and the presenter fits it to the window as it
/// shows it. Pictures resized for the window here would be blown up when it
/// grows: those in the queue already, and the paused one.
fn gpu_resize(
    adj: &VideoAdjust,
    cfg: &EngineConfig,
    info: &StreamInfo,
    frame: &Frame,
    interlaced: bool,
    room: (u32, u32),
    upscale: Option<(u32, u32)>,
) -> Option<GpuResize> {
    if deinterlacing(cfg, interlaced)
        || (cfg.tone_map_hdr && is_hdr(frame))
        || adj.crop.is_some()
        || rotation(adj, info) != 0
    {
        return None;
    }
    let (w, h, sar) = (frame.width(), frame.height(), frame_sar(frame, info));
    if upscale.is_some_and(|window| upscale::plan(cfg, w, h, sar, window).is_some()) {
        return None;
    }
    let (dw, dh) = present::gpu_size(w, h, sar, room);
    // As decoded, in a format swscale converts fast, for a presenter that
    // can't convert on the GPU: just download it.
    if (dw, dh) == (w, h)
        && frame.sw_format() == ff::AVPixelFormat::AV_PIX_FMT_NV12 as c_int
        && !present::gpu_convert_ok()
    {
        return None;
    }
    Some(GpuResize { w: dw, h: dh, quality: cfg.scale_quality })
}

/// What a filter graph was built for.
#[derive(PartialEq, Clone)]
struct GraphKey {
    w: i32,
    h: i32,
    fmt: c_int,
    chain: Chain,
    sar: (i32, i32),
    /// A seek starts a new graph: deinterlacers and denoisers hold frames
    /// from before it, which would be shown under the new position.
    serial: i32,
}

struct FilterGraph {
    key: GraphKey,
    graph: Graph,
    /// It has given a picture.
    works: bool,
}

/// The window size filters are built for. It follows the window's, but not
/// at every step while that is changing: meanwhile the presenter scales.
struct FilterSize {
    size: (u32, u32),
    /// When `size` last changed.
    changed: Instant,
    window: Steady<(u32, u32)>,
    /// The serial `size` was last chosen for: after a seek, the size the
    /// window has now is taken at once (a paused picture is redone that way).
    serial: i32,
}

pub fn run_decoder(ctx: Arc<SessionCtx>, dec: Decoder, info: StreamInfo, stop: Arc<AtomicBool>) {
    let mut stage = VideoStage::new(ctx, dec, info);
    let mut frame = Frame::new();
    while stage.ctx.alive() && !stop.load(Ordering::Acquire) {
        match stage.dec.decode(&mut frame) {
            DecodeResult::Aborted => break,
            DecodeResult::Frame => stage.process(&mut frame),
            DecodeResult::Eof => stage.finish(),
            DecodeResult::Restart => stage.restart(),
        }
        frame.unref();
    }
}

/// Everything between the video decoder and the frame queue: resizing on the
/// GPU, downloading, filters.
struct VideoStage {
    ctx: Arc<SessionCtx>,
    dec: Decoder,
    info: StreamInfo,
    /// Seconds a frame lasts by the stream's frame rate (0 if unknown).
    frame_dur: f64,
    adj: Followed<VideoAdjust>,
    cfg: Followed<EngineConfig>,
    size: FilterSize,
    graph: Option<FilterGraph>,
    filtered: Frame,
    /// GPU upscaling that failed to start; not retried until settings change.
    broken_upscale: Option<upscale::ShaderSetKey>,
    /// Filters that failed on this video, not tried again until the settings
    /// (or the video's format) ask for something else; it plays without them.
    broken_chain: Option<Chain>,
    /// The decoded size and pixel aspect of pictures resized on the GPU.
    source: Option<(i32, i32, f64)>,
    to_gpu: ToGpu,
    saw_interlaced: bool,
    /// The UI knows the pixel format and colours.
    format_reported: bool,
}

impl VideoStage {
    fn new(ctx: Arc<SessionCtx>, dec: Decoder, info: StreamInfo) -> Self {
        let fr = info.frame_rate;
        let window = ctx.controls.target_size.get();
        Self {
            frame_dur: if fr.num > 0 && fr.den > 0 { 1.0 / av::q2d(fr) } else { 0.0 },
            adj: ctx.controls.video_adjust.follow(),
            cfg: ctx.controls.config.follow(),
            size: FilterSize { size: window, changed: Instant::now(), window: Steady::new(window), serial: -1 },
            graph: None,
            filtered: Frame::new(),
            broken_upscale: None,
            broken_chain: None,
            source: None,
            to_gpu: ToGpu { up: GpuUpload::new(), fit: None, active: false },
            saw_interlaced: false,
            format_reported: false,
            ctx,
            dec,
            info,
        }
    }

    /// Takes a decoded picture to the frame queue.
    fn process(&mut self, frame: &mut Frame) {
        let serial = self.dec.pkt_serial;
        let ts = frame.raw().best_effort_timestamp;
        let pts = av::ts_to_secs(ts, self.info.time_base);
        unsafe { (*frame.0).pts = ts };
        // Exact seek: skip frames before the target (not cover art, which is
        // the picture for the whole file). Never true for a NaN.
        let off = self.dec.queue.from() - pts;
        if off > self.frame_dur.max(0.001) * 0.5 && !self.info.attached_pic && !self.ctx.seeks.good_enough(off) {
            return;
        }

        tag_hdr(frame);
        if !self.format_reported {
            self.report_format(frame);
        }
        self.adj.refresh(&self.ctx.controls.video_adjust);
        self.cfg.refresh(&self.ctx.controls.config);
        self.saw_interlaced |= frame.raw().flags & ff::AV_FRAME_FLAG_INTERLACED as c_int != 0;
        // Until the window has a size there is nothing to fit pictures to.
        let sized = self.ctx.controls.target_known.load(Ordering::Relaxed);
        let upscale = sized && self.broken_upscale.as_ref().is_none_or(|k| *k != upscale::ShaderSetKey::of(&self.cfg));
        self.follow_window(frame, serial, upscale);
        self.take_screenshot(frame);

        let mut chain = self.chain(frame, upscale);
        if self.dec.is_hw(frame) {
            if self.resize_on_gpu(frame, chain.desc.is_empty(), sized, upscale) {
                chain = self.chain(frame, upscale);
            }
            // A picture with no filters left to run waits in the queue on the
            // GPU, and the presenter fits it to the window and converts it
            // there as it downloads it. Anything else is downloaded now.
            if self.source.is_some() && chain.desc.is_empty() && present::gpu_convert_ok() {
                self.dec.release_downloads();
            } else if !self.dec.download(frame) {
                return;
            }
        } else {
            self.source = None;
        }
        let may_upload =
            self.cfg.hwdec != HwDecode::Off && chain.upscale.is_none() && sized && present::gpu_convert_ok();
        self.to_gpu.fit = may_upload.then(|| UploadFit {
            window: self.size.size,
            room: self.ctx.controls.room_for(self.size.size),
            quality: self.cfg.scale_quality,
        });

        if chain.desc.is_empty() || self.broken_chain.as_ref() == Some(&chain) {
            self.graph = None;
            self.queue(frame, pts, self.info.time_base, serial, None);
        } else {
            self.filter(frame, chain, pts, serial);
        }
    }

    fn report_format(&mut self, frame: &Frame) {
        self.format_reported = true;
        log::debug!("startup: first video frame decoded at {:.0} ms", crate::ms_since_start());
        self.ctx.update_state(|st| {
            if let Some(v) = st.video.as_mut() {
                v.pix_fmt = av::pix_fmt_name(frame.sw_format());
                v.color = color_desc(frame);
                v.hdr = is_hdr(frame);
            }
        });
    }

    /// Chooses the window size to build filters for, for `frame` of `serial`.
    /// `upscale`: GPU upscaling may be used.
    fn follow_window(&mut self, frame: &Frame, serial: i32, upscale: bool) {
        let window = self.ctx.controls.target_size.get();
        let steady_for = self.size.window.see(window);
        let new_serial = std::mem::replace(&mut self.size.serial, serial) != serial;
        if window == self.size.size {
            return;
        }
        // (Cover art is decoded again only once the window's size has
        // settled: see `redo_cover`.)
        let playing = (self.graph.is_some() || self.source.is_some() || self.to_gpu.active) && !self.info.attached_pic;
        let upscaling = || {
            self.graph.as_ref().is_some_and(|g| g.key.chain.upscale.is_some())
                || (upscale && {
                    let (w, h, sar) = (frame.width(), frame.height(), frame_sar(frame, &self.info));
                    upscale::plan(&self.cfg, w, h, sar, window).is_some()
                })
        };
        let now = !playing
            || new_serial
            || if upscaling() {
                steady_for >= RESIZE_SETTLE
            } else {
                self.graph.is_none() || self.size.changed.elapsed() >= RESIZE_STEP
            };
        if now {
            self.size.size = window;
            self.size.changed = Instant::now();
        }
    }

    /// Takes the screenshot asked for of a picture that was resized on the
    /// GPU: saves this one, as decoded (downloaded whole), instead.
    fn take_screenshot(&mut self, frame: &Frame) {
        let Some(path) = self.ctx.screenshot_req.lock().take() else { return };
        let whole = frame.clone_ref().map(|mut f| (!self.dec.is_hw(&f) || self.dec.download(&mut f), f));
        match whole {
            Some((true, whole)) => {
                present::save_screenshot(self.ctx.clone(), whole, frame_sar(frame, &self.info), path)
            }
            _ => self.ctx.emit(PlayerEvent::Warning("Screenshot failed".into())),
        }
    }

    fn chain(&self, frame: &Frame, upscale: bool) -> Chain {
        build_chain(&self.adj, &self.cfg, &self.info, frame, self.saw_interlaced, self.size.size, upscale)
    }

    /// Resizes a hardware frame on the GPU if that is worth it. `plain`: no
    /// filters are to run.
    fn resize_on_gpu(&mut self, frame: &mut Frame, plain: bool, sized: bool, upscale: bool) -> bool {
        let window = self.size.size;
        // With no filters to run, pictures keep room for any window size and
        // the presenter fits them (on the GPU: swscale would pay for every
        // extra pixel).
        let room = if plain && present::gpu_convert_ok() { self.ctx.controls.room_for(window) } else { window };
        let decoded = (frame.width(), frame.height(), frame_sar(frame, &self.info));
        let resize = if sized && self.dec.can_resize(frame) {
            let upscale = upscale.then_some(window);
            gpu_resize(&self.adj, &self.cfg, &self.info, frame, self.saw_interlaced, room, upscale)
        } else {
            None
        };
        let resized = resize.is_some_and(|r| self.dec.resize_on_gpu(frame, r));
        self.source = resized.then_some(decoded);
        resized
    }

    /// Runs `chain` on `frame` and queues what comes out.
    fn filter(&mut self, frame: &mut Frame, chain: Chain, pts: f64, serial: i32) {
        let sar = frame.raw().sample_aspect_ratio;
        let key = GraphKey {
            w: frame.width(),
            h: frame.height(),
            fmt: frame.format(),
            chain,
            sar: (sar.num, sar.den),
            serial,
        };
        if self.graph.as_ref().is_none_or(|g| g.key != key) {
            let upscaling = key.chain.upscale.is_some();
            let t0 = Instant::now();
            match make_graph(frame, &self.info, &key.chain) {
                Ok(graph) => {
                    if upscaling {
                        log::debug!("upscale: graph built in {:.0} ms", t0.elapsed().as_secs_f64() * 1000.0);
                    }
                    self.graph = Some(FilterGraph { key, graph, works: false });
                }
                Err(e) if upscaling => {
                    // Play on without it; the next frame builds the rest.
                    log::warn!("GPU upscaling disabled: {e}");
                    self.ctx.emit(PlayerEvent::Warning(format!("GPU upscaling failed: {e}")));
                    self.broken_upscale = Some(upscale::ShaderSetKey::of(&self.cfg));
                    self.graph = None;
                    return;
                }
                Err(e) => {
                    self.give_up_filters(key.chain, e);
                    self.queue(frame, pts, self.info.time_base, serial, None);
                    return;
                }
            }
        }
        let Some(g) = &mut self.graph else { return };
        let upscaling = g.key.chain.upscale.is_some();
        // libplacebo times its output by frame durations: give untimed
        // frames the stream's frame rate (or a tick).
        if upscaling && frame.raw().duration <= 0 {
            let ticks = (self.frame_dur / av::q2d(self.info.time_base)).round() as i64;
            unsafe { (*frame.0).duration = ticks.max(1) };
        }
        if let Err(e) = g.graph.push(frame) {
            log::debug!("{e}");
            // Some filters only find out what they can't do from the first
            // picture. Without this none would ever be shown.
            match self.graph.take() {
                Some(g) if !g.works && !upscaling => self.give_up_filters(g.key.chain, e),
                _ => {}
            }
            return;
        }
        // The filters hold a reference, and work in place if it is the only one.
        frame.unref();
        self.queue_filtered(Some(pts));
    }

    /// Plays on without `chain`, which failed.
    fn give_up_filters(&mut self, chain: Chain, e: anyhow::Error) {
        log::warn!("video filters disabled: {e}");
        self.ctx.emit(PlayerEvent::Warning(format!("Video filter error: {e}")));
        self.broken_chain = Some(chain);
        self.graph = None;
    }

    /// Queues the pictures that have come out of the filters. One without a
    /// timestamp gets `pts`, or is dropped if there is none.
    fn queue_filtered(&mut self, pts: Option<f64>) {
        let Some(mut g) = self.graph.take() else { return };
        let mut filtered = std::mem::replace(&mut self.filtered, Frame::new());
        let tb = g.graph.out_time_base();
        let fitted = g.key.chain.fits.then_some(self.size.size);
        while g.graph.pull(&mut filtered) {
            g.works = true;
            let p = Some(av::ts_to_secs(filtered.raw().pts, tb)).filter(|p| p.is_finite()).or(pts);
            if let Some(p) = p
                && !self.queue(&mut filtered, p, tb, g.key.serial, fitted)
            {
                break;
            }
            filtered.unref();
        }
        self.filtered = filtered;
        self.graph = Some(g);
    }

    /// Moves `frame` (its duration in units of `tb`) to the frame queue,
    /// waiting while that is full. False if it is no longer wanted there.
    fn queue(
        &mut self,
        frame: &mut Frame,
        pts: f64,
        tb: ff::AVRational,
        serial: i32,
        fitted: Option<(u32, u32)>,
    ) -> bool {
        let sar = frame_sar(frame, &self.info);
        let duration = frame_duration(frame, tb, self.frame_dur);
        let mut vf = VideoFrame { frame: frame.take(), pts, duration, serial, sar, source: self.source, fitted };
        self.to_gpu.apply(&mut vf);
        let wanted = self.ctx.frames.push(vf, |s| self.dec.queue.serial() != s);
        if let Some(mut st) = self.ctx.shared.state.try_lock()
            && self.ctx.is_current()
        {
            st.decoded_frames += 1;
        }
        wanted
    }

    /// The end of the stream (until a seek).
    fn finish(&mut self) {
        // The last frames a deinterlacer still holds.
        if let Some(g) = self.graph.as_mut().filter(|g| g.key.serial == self.dec.pkt_serial) {
            g.graph.push_eof();
            self.queue_filtered(None);
        }
        self.graph = None;
        // Its graph holds the CUDA device, which the decoder lets go of a
        // while after the end (`Decoder::park`).
        self.to_gpu.up = GpuUpload::new();
        let ctx = &self.ctx;
        ctx.video_finished.store(self.dec.finished, Ordering::Release);
        // A seek past the last picture (the audio goes on longer): none will
        // come to end it.
        if ctx.frames.len() == 0 {
            ctx.seeks.landed(self.dec.finished);
        }
        ctx.wake_demuxer();
    }

    /// The decoder was reopened and needs a keyframe: decodes again from
    /// where playback is. (A DVD's navigator decides where reading goes; its
    /// short GOPs bring the next keyframe soon enough.)
    fn restart(&mut self) {
        self.graph = None;
        if !self.ctx.plays_disc() {
            let pos = self.ctx.position();
            self.ctx.seeks.end(); // the one under way has lost its picture
            self.ctx.seek_to(pos);
        }
    }
}

/// Pictures in system memory sent to the GPU to be resized there
/// ([`GpuUpload`]), as hardware-decoded ones are, rather than by the
/// presenter's swscale.
struct ToGpu {
    up: GpuUpload,
    /// Set for each decoded picture; `None` if it may not be done (shader
    /// upscaling, no window size yet).
    fit: Option<UploadFit>,
    /// The last picture went to the GPU.
    active: bool,
}

/// What uploaded pictures are resized for: the window's size, the size to
/// keep room for (see [`gpu_resize`]) and the scaling filter.
#[derive(Clone, Copy)]
struct UploadFit {
    window: (u32, u32),
    room: (u32, u32),
    quality: ScaleQuality,
}

impl ToGpu {
    fn apply(&mut self, vf: &mut VideoFrame) {
        self.active = false;
        let Some(fit) = self.fit.filter(|_| vf.source.is_none()) else { return };
        let (w, h, sar) = (vf.frame.width(), vf.frame.height(), vf.sar);
        let resize = |size| {
            let (w, h) = present::gpu_size(w, h, sar, size);
            GpuResize { w, h, quality: fit.quality }
        };
        if GpuUpload::worth_it(&vf.frame, resize(fit.window)) && self.up.run(&mut vf.frame, resize(fit.room)) {
            vf.source = Some((w, h, sar));
            vf.sar = 1.0;
            self.active = true;
        }
    }
}

fn frame_sar(f: &Frame, info: &StreamInfo) -> f64 {
    let s = f.raw().sample_aspect_ratio;
    if s.num > 0 && s.den > 0 { av::q2d(s) } else { info.sar }
}

fn frame_duration(f: &Frame, tb: ff::AVRational, fallback: f64) -> f64 {
    let d = f.raw().duration;
    if d > 0 { d as f64 * av::q2d(tb) } else { fallback }
}

fn make_graph(frame: &Frame, info: &StreamInfo, chain: &Chain) -> anyhow::Result<Graph> {
    let f = frame.raw();
    let sar = if f.sample_aspect_ratio.num > 0 { f.sample_aspect_ratio } else { ff::AVRational { num: 1, den: 1 } };
    let tb = info.time_base;
    let fr = if info.frame_rate.num > 0 { info.frame_rate } else { ff::AVRational { num: 25, den: 1 } };
    let args = format!(
        "video_size={}x{}:pix_fmt={}:time_base={}/{}:pixel_aspect={}/{}:frame_rate={}/{}:colorspace={}:range={}",
        f.width,
        f.height,
        f.format,
        tb.num,
        tb.den,
        sar.num,
        sar.den,
        fr.num,
        fr.den,
        f.colorspace as c_int,
        f.color_range as c_int
    );
    let threads = std::thread::available_parallelism().map(|n| n.get().min(8) as i32).unwrap_or(4);
    match &chain.upscale {
        Some(plan) => Graph::with_setup("buffer", &args, "buffersink", &chain.desc, threads, &mut |f| {
            upscale::setup_filter(f, plan)
        }),
        None => Graph::new("buffer", &args, "buffersink", &chain.desc, threads),
    }
}

fn color_desc(f: &Frame) -> String {
    unsafe {
        let r = f.raw();
        let cs = av::from_cstr(ff::av_color_space_name(r.colorspace)).unwrap_or_default();
        let pr = av::from_cstr(ff::av_color_primaries_name(r.color_primaries)).unwrap_or_default();
        let trc = av::from_cstr(ff::av_color_transfer_name(r.color_trc)).unwrap_or_default();
        let range = av::from_cstr(ff::av_color_range_name(r.color_range)).unwrap_or_default();
        let known = |v: &String| !v.is_empty() && v != "unknown" && v != "reserved" && v != "unspecified";
        let mut parts: Vec<String> = [cs, pr, trc].into_iter().filter(known).collect();
        parts.dedup();
        let range = match range.as_str() {
            "tv" => "limited range",
            "pc" => "full range",
            _ => "",
        };
        match (parts.is_empty(), range.is_empty()) {
            (true, true) => String::new(),
            (true, false) => range.to_string(),
            (false, true) => parts.join("/"),
            (false, false) => format!("{} ({range})", parts.join("/")),
        }
    }
}
