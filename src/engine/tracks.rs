//! The decoder threads of the tracks being played: starting, switching,
//! draining and stopping them. Shared by the demuxer (`demux.rs`) and the DVD
//! navigator (`nav.rs`), which feed them.

use super::av::{self, FormatCtx, ff};
use super::decoder::{Decoder, open_codec};
use super::types::*;
use super::{SessionCtx, audio, present, subs, sync, video};
use std::os::raw::c_int;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;

/// A running decoder for one stream, and what it feeds (the presenter, the
/// audio device).
struct Component {
    stream: usize,
    stop: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
}

/// What is being decoded: at most one stream of each kind.
#[derive(Default)]
pub(super) struct Components {
    video: Option<Component>,
    audio: Option<Component>,
    sub: Option<Component>,
}

impl Components {
    fn get(&self, kind: TrackKind) -> Option<&Component> {
        match kind {
            TrackKind::Video => self.video.as_ref(),
            TrackKind::Audio => self.audio.as_ref(),
            TrackKind::Subtitle => self.sub.as_ref(),
        }
    }

    fn slot(&mut self, kind: TrackKind) -> &mut Option<Component> {
        match kind {
            TrackKind::Video => &mut self.video,
            TrackKind::Audio => &mut self.audio,
            TrackKind::Subtitle => &mut self.sub,
        }
    }

    /// The stream decoded as `kind`.
    pub fn stream(&self, kind: TrackKind) -> Option<usize> {
        self.get(kind).map(|c| c.stream)
    }

    pub fn has(&self, kind: TrackKind) -> bool {
        self.get(kind).is_some()
    }

    /// What stream `i` is decoded as, if it is.
    pub fn kind_of(&self, i: usize) -> Option<TrackKind> {
        [TrackKind::Audio, TrackKind::Video, TrackKind::Subtitle].into_iter().find(|&k| self.stream(k) == Some(i))
    }

    /// Whether video plays: a track that isn't cover art.
    pub fn video_plays(&self, ctx: &SessionCtx) -> bool {
        self.video.is_some() && ctx.video_active.load(Ordering::Acquire)
    }

    /// Makes `kind` decode stream `target` of `ic` (or nothing). Says whether
    /// that started a decoder; if it can't, nothing is decoded as `kind`.
    pub fn switch(
        &mut self,
        ctx: &Arc<SessionCtx>,
        ic: &FormatCtx,
        kind: TrackKind,
        target: Option<usize>,
        cfg: &EngineConfig,
    ) -> anyhow::Result<bool> {
        if self.stream(kind) == target {
            return Ok(false);
        }
        if let Some(old) = self.slot(kind).take() {
            unsafe { (*ic.stream(old.stream)).discard = ff::AVDiscard::AVDISCARD_ALL };
            old.stop(ctx, kind);
        }
        let started = match target {
            Some(i) => start(ctx, ic, kind, i, cfg).map(|c| *self.slot(kind) = Some(c)).map(|()| true),
            None => Ok(false),
        };
        if kind == TrackKind::Video && self.video.is_none() {
            // The old track's last picture.
            *ctx.last_frame.lock() = None;
            if ctx.is_current() {
                *ctx.shared.frame_slot.lock() = None;
            }
        }
        started
    }

    /// Asks the decoders to finish what they have: nothing more comes until a
    /// seek (or, on a DVD, after a still picture).
    pub fn drain(&self, ctx: &SessionCtx) {
        if self.video.is_some() {
            ctx.video_finished.store(-1, Ordering::Release);
            ctx.vq.put_drain();
        }
        if self.audio.is_some() {
            ctx.audio_finished.store(-1, Ordering::Release);
            ctx.aq.put_drain();
        }
        if self.sub.is_some() {
            ctx.sq.put_drain();
        }
        ctx.eof.store(true, Ordering::Release);
    }

    /// Everything the decoders were given has been played, the last picture
    /// for as long as it lasts.
    pub fn drained(&self, ctx: &SessionCtx) -> bool {
        let audio = self.audio.is_none()
            || (ctx.audio_finished.load(Ordering::Acquire) == ctx.aq.serial() && ctx.abuf.is_empty());
        let video = !self.video_plays(ctx)
            || (ctx.video_finished.load(Ordering::Acquire) == ctx.vq.serial() && ctx.frames.len() == 0 && {
                let showing = sync::now() < ctx.shown_until.get();
                !showing
            });
        audio && video
    }

    pub fn report_buffering(&self, ctx: &SessionCtx, st: &mut PlaybackState) {
        st.buffering = !ctx.paused() && self.starved(ctx);
    }

    /// Playback has run out of data that is still to come. An audio track
    /// that ends before the video isn't that: pictures are still queued.
    fn starved(&self, ctx: &SessionCtx) -> bool {
        let video_queued = ctx.video_active.load(Ordering::Acquire) && ctx.vq.len() > 0;
        self.audio.is_some()
            && ctx.aq.len() == 0
            && ctx.abuf.is_empty()
            && !video_queued
            && !ctx.eof.load(Ordering::Acquire)
    }

    pub fn stop(self, ctx: &SessionCtx) {
        for (kind, c) in
            [(TrackKind::Video, self.video), (TrackKind::Audio, self.audio), (TrackKind::Subtitle, self.sub)]
        {
            if let Some(c) = c {
                c.stop(ctx, kind);
            }
        }
    }
}

impl Component {
    /// Ends its threads and drops what they had queued.
    fn stop(self, ctx: &SessionCtx, kind: TrackKind) {
        match kind {
            TrackKind::Audio => {
                ctx.audio_active.store(false, Ordering::Release);
                ctx.aq.flush();
                ctx.abuf.flush(ctx.aq.serial());
            }
            TrackKind::Video => {
                ctx.video_active.store(false, Ordering::Release);
                ctx.cover_art.store(false, Ordering::Release);
                ctx.vq.flush();
                ctx.frames.clear();
            }
            TrackKind::Subtitle => {
                ctx.sq.flush();
                ctx.subs.clear_embedded();
            }
        }
        self.stop.store(true, Ordering::Release);
        for t in self.threads {
            let _ = t.join();
        }
    }
}

fn start(
    ctx: &Arc<SessionCtx>,
    ic: &FormatCtx,
    kind: TrackKind,
    idx: usize,
    cfg: &EngineConfig,
) -> anyhow::Result<Component> {
    unsafe { (*ic.stream(idx)).discard = ff::AVDiscard::AVDISCARD_DEFAULT };
    let stop = Arc::new(AtomicBool::new(false));
    let threads = match kind {
        TrackKind::Video => start_video(ctx, ic, idx, cfg, &stop),
        TrackKind::Audio => start_audio(ctx, ic, idx, cfg, &stop),
        TrackKind::Subtitle => start_subtitles(ctx, ic, idx, cfg, &stop),
    }?;
    Ok(Component { stream: idx, stop, threads })
}

fn spawn(name: &str, f: impl FnOnce() + Send + 'static) -> JoinHandle<()> {
    std::thread::Builder::new().name(name.into()).spawn(f).expect("spawn thread")
}

fn start_video(
    ctx: &Arc<SessionCtx>,
    ic: &FormatCtx,
    idx: usize,
    cfg: &EngineConfig,
    stop: &Arc<AtomicBool>,
) -> anyhow::Result<Vec<JoinHandle<()>>> {
    let info = video::StreamInfo::from_stream(ic, idx);
    // Cover art is one picture: no hardware device for it.
    let hw_mode = (!info.attached_pic).then_some(cfg.hwdec);
    let opened = open_codec(ic.stream(idx), cfg.decoder_threads, hw_mode, None)?;
    let params = VideoParams {
        width: info.width,
        height: info.height,
        display_aspect: info.display_aspect(),
        hwdec: opened.hw.as_ref().map(|h| h.name.clone()),
        fps: info.fps,
        decoder: opened.decoder_name.clone(),
        ..Default::default()
    };
    let dec = Decoder::new(opened, ctx.vq.clone(), stop.clone());
    ctx.update_state(|st| st.video = Some(params));
    ctx.video_active.store(!info.attached_pic, Ordering::Release);
    ctx.cover_art.store(info.attached_pic, Ordering::Release);
    let (c, s) = (ctx.clone(), stop.clone());
    let decoding = spawn("video-dec", move || video::run_decoder(c, dec, info, s));
    let (c, s) = (ctx.clone(), stop.clone());
    Ok(vec![decoding, spawn("present", move || present::run(c, s))])
}

fn start_audio(
    ctx: &Arc<SessionCtx>,
    ic: &FormatCtx,
    idx: usize,
    cfg: &EngineConfig,
    stop: &Arc<AtomicBool>,
) -> anyhow::Result<Vec<JoinHandle<()>>> {
    let stream = ic.stream(idx);
    let opened = open_codec(stream, cfg.decoder_threads, None, None)?;
    let (par, tb) = unsafe { (&*(*stream).codecpar, (*stream).time_base) };
    let channels = par.ch_layout.nb_channels;
    // Without the device's part, which is known once it is open.
    let params = AudioParams {
        decoder: opened.decoder_name.clone(),
        in_rate: par.sample_rate,
        in_layout: av::channel_layout_name(&par.ch_layout),
        in_format: av::sample_fmt_name(par.format),
        ..Default::default()
    };
    let dec = Decoder::new(opened, ctx.aq.clone(), stop.clone());
    // Opening a device can take a while (or hang on a broken sound server),
    // so that happens on the audio thread. Video shows its first frame
    // immediately and starts moving once audio is ready.
    let token = ctx.audio_tokens.fetch_add(1, Ordering::Relaxed) + 1;
    ctx.audio_pending.store(token, Ordering::Release);
    let (ctx, stop, cfg) = (ctx.clone(), stop.clone(), cfg.clone());
    Ok(vec![spawn("audio-dec", move || play_audio(ctx, dec, tb, channels, params, &cfg, token, stop))])
}

/// The audio thread: opens the output, or queues on the one that is open,
/// then decodes for it.
#[allow(clippy::too_many_arguments)]
fn play_audio(
    ctx: Arc<SessionCtx>,
    dec: Decoder,
    tb: ff::AVRational,
    channels: c_int,
    params: AudioParams,
    cfg: &EngineConfig,
    token: u64,
    stop: Arc<AtomicBool>,
) {
    let pending = PendingAudio(&ctx, token);
    let publish = |fmt: &audio::OutFormat| {
        let params =
            AudioParams { out_rate: fmt.rate, out_channels: fmt.channels, device: fmt.device.clone(), ..params };
        ctx.update_state(|st| st.audio = Some(params));
        ctx.audio_active.store(true, Ordering::Release);
    };
    // Preloaded next item: continue on the device that is playing now.
    if let Some((link, fmt)) = audio::adopt_output(&ctx, &stop, cfg, channels, token) {
        log::debug!("audio queued gaplessly on the open output");
        publish(&fmt);
        // `audio_pending` stays set until the output switches over.
        std::mem::forget(pending);
        audio::run_decoder(ctx.clone(), dec, tb, fmt, stop);
        audio::finish_output(&link, ctx.id, None);
        return;
    }
    log::debug!("startup: opening audio device at {:.0} ms", crate::ms_since_start());
    match audio::open_output(ctx.clone(), stop.clone(), cfg, channels) {
        Ok((out_thread, fmt, link)) => {
            log::info!("audio output ready: {} ({} Hz, {} ch)", fmt.device, fmt.rate, fmt.channels);
            publish(&fmt);
            drop(pending);
            audio::run_decoder(ctx.clone(), dec, tb, fmt, stop);
            audio::finish_output(&link, ctx.id, Some(out_thread));
        }
        Err(e) => {
            log::warn!("audio output failed: {e:#}");
            ctx.emit(PlayerEvent::Warning(format!("No audio output: {e}")));
            drop(pending);
            // Keep the demuxer from stalling on a full audio queue, and tell
            // it when the track ends.
            while let Some(p) = ctx.aq.get(&stop) {
                if p.pkt.is_empty() {
                    ctx.audio_finished.store(p.serial, Ordering::Release);
                    ctx.wake_demuxer();
                }
            }
        }
    }
}

/// Clears `audio_pending` when dropped, unless a newer audio component has
/// taken over the flag in the meantime.
struct PendingAudio<'a>(&'a SessionCtx, u64);

impl Drop for PendingAudio<'_> {
    fn drop(&mut self) {
        self.0.release_audio_pending(self.1);
    }
}

fn start_subtitles(
    ctx: &Arc<SessionCtx>,
    ic: &FormatCtx,
    idx: usize,
    cfg: &EngineConfig,
    stop: &Arc<AtomicBool>,
) -> anyhow::Result<Vec<JoinHandle<()>>> {
    let stream = ic.stream(idx);
    let tb = unsafe { (*stream).time_base };
    let (c, q, s) = (ctx.clone(), ctx.sq.clone(), stop.clone());
    // DVDs played with their menus draw subpictures (and buttons) themselves.
    #[cfg(has_dvdnav)]
    if let Some(overlay) = ctx.spu_overlay.lock().clone() {
        ctx.subs.clear_embedded();
        return Ok(vec![spawn("sub-dec", move || super::spu::run_decoder(c, overlay, q, tb, s))]);
    }
    let opened = open_codec(stream, 1, None, cfg.sub_charset.as_deref())?;
    ctx.subs.clear_embedded();
    Ok(vec![spawn("sub-dec", move || subs::run_decoder(c, opened, q, tb, s))])
}
