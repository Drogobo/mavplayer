//! The demuxer thread: opens the input, starts the decoder threads
//! (`tracks.rs`) and keeps their packet queues filled. Also executes seeks
//! and track switches.

use super::av::{self, Dict, FormatCtx, Packet, ff};
use super::sync::PacketQueue;
use super::tracks::Components;
use super::types::*;
use super::{LoadOptions, SeekRequest, SessionCtx, subs};
use std::ffi::CString;
use std::os::raw::{c_int, c_void};
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

/// Packets are read until each decoder has more than `MIN_FRAMES` waiting and
/// enough seconds, or all of them together this much memory.
pub(super) const MAX_QUEUE_BYTES: usize = 64 * 1024 * 1024;
pub(super) const MIN_FRAMES: usize = 25;
/// Read-ahead for files and discs, in seconds (streams use the network cache setting).
const LOCAL_READ_AHEAD_SECS: f64 = 3.0;
/// A source that fails to read for this long, over and over, has ended.
const READ_ERROR_TIMEOUT: Duration = Duration::from_secs(10);

pub(super) unsafe extern "C" fn interrupt_cb(opaque: *mut c_void) -> c_int {
    let ctx = unsafe { &*(opaque as *const SessionCtx) };
    (!ctx.alive()) as c_int
}

pub fn open_input(source: &MediaSource, cfg: &EngineConfig, ctx: Option<&SessionCtx>) -> anyhow::Result<FormatCtx> {
    unsafe {
        let mut cd_toc = None;
        let mut ic = match source {
            MediaSource::Cd { device, track } => {
                let (io, toc) = super::cdda::open_track(device, *track)?;
                cd_toc = Some(toc);
                av::custom_io_context(io, 64 * 1024)?
            }
            _ => ff::avformat_alloc_context(),
        };
        if ic.is_null() {
            anyhow::bail!("out of memory");
        }
        if let Some(ctx) = ctx {
            (*ic).interrupt_callback.callback = Some(interrupt_cb);
            (*ic).interrupt_callback.opaque = ctx as *const SessionCtx as *mut c_void;
        }
        let mut opts = Dict::new();
        let mut fmt: *const ff::AVInputFormat = ptr::null();
        let mut file = None;
        let url = match source {
            MediaSource::File(p) => {
                file = Some(file_url(p));
                String::new()
            }
            MediaSource::Url(u) => {
                opts.set("user_agent", &cfg.user_agent);
                if u.starts_with("http") {
                    opts.set("reconnect", "1");
                    opts.set("reconnect_streamed", "1");
                    opts.set("reconnect_on_network_error", "1");
                    opts.set("reconnect_delay_max", "5");
                }
                opts.set("rw_timeout", "20000000");
                u.clone()
            }
            MediaSource::Dvd { path, title, angle } => {
                let name = av::cstr("dvdvideo");
                fmt = ff::av_find_input_format(name.as_ptr());
                if fmt.is_null() {
                    anyhow::bail!("this FFmpeg build has no DVD-Video support (needs libdvdnav/libdvdread)");
                }
                if *title > 0 {
                    opts.set("title", &title.to_string());
                }
                if *angle > 1 {
                    opts.set("angle", &angle.to_string());
                }
                if cfg.dvd_region > 0 {
                    opts.set("region", &cfg.dvd_region.to_string());
                }
                path.clone()
            }
            MediaSource::Cd { .. } => {
                // Raw CD audio: 44.1 kHz 16-bit stereo, little-endian.
                fmt = ff::av_find_input_format(av::cstr("s16le").as_ptr());
                opts.set("sample_rate", "44100");
                opts.set("ch_layout", "stereo");
                String::new()
            }
        };
        opts.set("scan_all_pmts", "1");
        let curl = file.unwrap_or_else(|| av::cstr(&url));
        // Custom I/O belongs to us until the context is opened.
        let io = (*ic).opaque;
        let r = ff::avformat_open_input(&mut ic, curl.as_ptr(), fmt, &mut opts.0);
        if r < 0 {
            // avformat_open_input frees `ic` on failure, but not custom I/O.
            av::free_custom_io(io);
            anyhow::bail!("{}", friendly_open_error(r, source));
        }
        let fctx = FormatCtx(ic);
        if let (Some(toc), MediaSource::Cd { track, .. }) = (&cd_toc, source) {
            set_cd_metadata(ic, toc, *track);
        }
        // The container's header usually lists the streams already: if one
        // is a video, start opening the hardware decoding device while the
        // streams are probed. (Not earlier: it costs about 100 MB, which a
        // music file shouldn't pay.)
        if ctx.is_some() && has_video(ic) {
            super::decoder::prewarm_hw(cfg.hwdec);
            super::upscale::prewarm(cfg);
        }
        let r = ff::avformat_find_stream_info(ic, ptr::null_mut());
        if ctx.is_some() {
            log::debug!("startup: media opened at {:.0} ms", crate::ms_since_start());
        }
        if r < 0 {
            log::warn!("could not find stream info: {}", av::err_str(r));
        }
        Ok(fctx)
    }
}

/// Track names from CD-Text or the cue sheet, as the container's tags.
unsafe fn set_cd_metadata(ic: *mut ff::AVFormatContext, toc: &super::cdda::CdToc, n: u32) {
    let set = |k: &str, v: &str| unsafe {
        ff::av_dict_set(&mut (*ic).metadata, av::cstr(k).as_ptr(), av::cstr(v).as_ptr(), 0);
    };
    let t = toc.track(n);
    set("title", t.and_then(|t| t.title.as_deref()).unwrap_or(&format!("Track {n}")));
    if let Some(a) = t.and_then(|t| t.artist.as_deref()) {
        set("artist", a);
    }
    if let Some(a) = toc.album.as_deref() {
        set("album", a);
    }
    if let Some(a) = toc.artist.as_deref() {
        set("album_artist", a);
    }
    set("track", &format!("{n}/{}", toc.tracks.len()));
}

/// A local path as an FFmpeg URL. The explicit `file:` protocol keeps names
/// such as `concat:a|b`, `subfile:…` or `pipe:0` (from a playlist or the
/// command line) from being interpreted as other FFmpeg protocols.
///
/// On Unix the name's own bytes: one that isn't UTF-8 (files from old Latin-1
/// systems) wouldn't be found under a lossy version of it.
fn file_url(p: &std::path::Path) -> CString {
    let mut url = b"file:".to_vec();
    #[cfg(unix)]
    url.extend_from_slice(std::os::unix::ffi::OsStrExt::as_bytes(p.as_os_str()));
    #[cfg(not(unix))]
    url.extend_from_slice(p.to_string_lossy().as_bytes());
    CString::new(url).unwrap_or_default()
}

fn friendly_open_error(code: c_int, source: &MediaSource) -> String {
    let base = av::err_str(code);
    match source {
        MediaSource::File(p) if !p.exists() => format!("File not found: {}", p.display()),
        MediaSource::Dvd { .. } => format!("Could not read the DVD ({base}). Encrypted discs need libdvdcss."),
        MediaSource::Cd { .. } => format!("Could not read the audio CD ({base})"),
        _ => format!("Could not open media: {base}"),
    }
}

pub fn build_media_info(ic: &FormatCtx, source: &MediaSource) -> MediaInfo {
    unsafe {
        let f = ic.get();
        let mut info = MediaInfo { source_name: source.display_name(), ..Default::default() };
        if !f.iformat.is_null() {
            info.format_name = av::from_cstr((*f.iformat).name).unwrap_or_default();
            info.format_long_name = av::from_cstr((*f.iformat).long_name).unwrap_or_default();
        }
        info.duration = if f.duration > 0 { f.duration as f64 / ff::AV_TIME_BASE as f64 } else { 0.0 };
        info.start_time = if f.start_time != av::NOPTS { f.start_time as f64 / ff::AV_TIME_BASE as f64 } else { 0.0 };
        info.bitrate = f.bit_rate;
        info.is_live = info.duration <= 0.0 && matches!(source, MediaSource::Url(_));
        info.seekable = !f.pb.is_null() && (*f.pb).seekable != 0 || matches!(source, MediaSource::Dvd { .. });
        if f.pb.is_null() && !matches!(source, MediaSource::Url(_)) {
            info.seekable = true;
        }
        info.metadata = av::dict_all(f.metadata);
        info.title = av::dict_get(f.metadata, "title");
        info.artist = av::dict_get(f.metadata, "artist").or_else(|| av::dict_get(f.metadata, "album_artist"));
        info.album = av::dict_get(f.metadata, "album");
        if let MediaSource::File(p) = source {
            info.file_size = std::fs::metadata(p).ok().map(|m| m.len());
        }
        for i in 0..f.nb_chapters as usize {
            let ch = &**f.chapters.add(i);
            let tb = ch.time_base;
            info.chapters.push(Chapter {
                start: av::ts_to_secs(ch.start, tb) - info.start_time,
                end: av::ts_to_secs(ch.end, tb) - info.start_time,
                title: av::dict_get(ch.metadata, "title").unwrap_or_else(|| format!("Chapter {}", i + 1)),
            });
        }
        // The first title and artist among the audio streams' tags.
        let (mut audio_title, mut audio_artist) = (None, None);
        for i in 0..ic.nb_streams() {
            let st = &*ic.stream(i);
            let par = &*st.codecpar;
            let kind = match par.codec_type {
                ff::AVMediaType::AVMEDIA_TYPE_VIDEO => TrackKind::Video,
                ff::AVMediaType::AVMEDIA_TYPE_AUDIO => TrackKind::Audio,
                ff::AVMediaType::AVMEDIA_TYPE_SUBTITLE => TrackKind::Subtitle,
                _ => continue,
            };
            let title = av::dict_get(st.metadata, "title");
            if kind == TrackKind::Audio {
                audio_title = audio_title.or_else(|| title.clone());
                audio_artist = audio_artist.or_else(|| av::dict_get(st.metadata, "artist"));
            }
            let disp = st.disposition;
            let fr = ff::av_guess_frame_rate(ic.0, ic.stream(i), ptr::null_mut());
            info.tracks.push(Track {
                id: TrackId::Stream(i),
                kind,
                codec: av::codec_name(par.codec_id),
                language: av::dict_get(st.metadata, "language"),
                title,
                default: disp & ff::AV_DISPOSITION_DEFAULT as c_int != 0,
                forced: disp & ff::AV_DISPOSITION_FORCED as c_int != 0,
                hearing_impaired: disp & ff::AV_DISPOSITION_HEARING_IMPAIRED as c_int != 0,
                width: par.width,
                height: par.height,
                fps: av::q2d(fr),
                is_cover_art: disp & ff::AV_DISPOSITION_ATTACHED_PIC as c_int != 0,
                channels: par.ch_layout.nb_channels,
                channel_layout: if kind == TrackKind::Audio {
                    av::channel_layout_name(&par.ch_layout)
                } else {
                    String::new()
                },
                sample_rate: par.sample_rate,
                bitrate: par.bit_rate,
                external_path: None,
            });
        }
        info.take_audio_tags(audio_title, audio_artist);
        info
    }
}

fn pick_by_lang<'a>(tracks: impl Iterator<Item = &'a Track>, langs: &[String]) -> Option<&'a Track> {
    let tracks: Vec<&Track> = tracks.collect();
    for l in langs {
        if let Some(t) = tracks.iter().find(|t| t.language.as_deref().is_some_and(|tl| language_matches(tl, l))) {
            return Some(t);
        }
    }
    None
}

pub(super) fn choose_tracks(ic: &FormatCtx, info: &MediaInfo, cfg: &EngineConfig) -> Selected {
    let best = |ty: ff::AVMediaType, related: c_int| unsafe {
        let r = ff::av_find_best_stream(ic.0, ty, -1, related, ptr::null_mut(), 0);
        if r >= 0 { Some(r as usize) } else { None }
    };
    let video = info
        .tracks_of(TrackKind::Video)
        .find(|t| !t.is_cover_art && t.default)
        .map(|t| t.id)
        .or_else(|| best(ff::AVMediaType::AVMEDIA_TYPE_VIDEO, -1).map(TrackId::Stream))
        .or_else(|| info.tracks_of(TrackKind::Video).next().map(|t| t.id));
    let vidx = match video {
        Some(TrackId::Stream(i)) => i as c_int,
        _ => -1,
    };
    let audio = pick_by_lang(info.tracks_of(TrackKind::Audio), &cfg.audio_langs)
        .map(|t| t.id)
        .or_else(|| best(ff::AVMediaType::AVMEDIA_TYPE_AUDIO, vidx).map(TrackId::Stream));
    let subtitle = if cfg.show_subs { super::types::pick_subtitle(info, &cfg.sub_langs) } else { None };
    Selected { video, audio, subtitle }
}

pub(super) fn stream_index(id: Option<TrackId>) -> Option<usize> {
    match id {
        Some(TrackId::Stream(i)) => Some(i),
        _ => None,
    }
}

/// The tracks to start with: those `chosen` (a reload keeps them) as far as
/// they exist, otherwise the preferred ones.
fn starting_tracks(ic: &FormatCtx, info: &MediaInfo, cfg: &EngineConfig, chosen: Option<&Selected>) -> Selected {
    let mut tracks = choose_tracks(ic, info, cfg);
    if let Some(chosen) = chosen {
        let exists = |kind, id: Option<TrackId>| id.is_none() || info.tracks_of(kind).any(|t| Some(t.id) == id);
        for kind in [TrackKind::Video, TrackKind::Audio] {
            if exists(kind, chosen.get(kind)) {
                tracks.set(kind, chosen.get(kind));
            }
        }
        // (An external file is no stream: `load_external_subs` selects it.)
        tracks.subtitle = chosen.subtitle.filter(|&id| exists(TrackKind::Subtitle, Some(id)));
    }
    tracks
}

/// Loads external subtitles: those asked for first, then the files named
/// like the media next to it. The first is selected if it was asked for or
/// nothing else is (`embedded`: a subtitle track of the file plays).
fn load_external_subs(
    ctx: &Arc<SessionCtx>,
    source: &MediaSource,
    opts: &LoadOptions,
    cfg: &EngineConfig,
    embedded: bool,
) {
    let mut files = opts.external_subs.clone();
    if cfg.auto_load_subs
        && let MediaSource::File(p) = source
    {
        let sidecars = subs::find_sidecar_subtitles(p, &cfg.sub_langs);
        files.extend(sidecars.into_iter().filter(|s| !opts.external_subs.contains(s)));
    }
    let select_first = match &opts.tracks {
        Some(t) => matches!(t.subtitle, Some(TrackId::External(_))),
        None => (!embedded && cfg.show_subs) || !opts.external_subs.is_empty(),
    };
    for (n, p) in files.into_iter().enumerate() {
        subs::load_external_async(ctx.clone(), p, n == 0 && select_first);
    }
}

pub fn run(ctx: Arc<SessionCtx>, source: MediaSource, opts: LoadOptions) {
    let cfg = ctx.controls.config.get();
    let _hold = match &source {
        MediaSource::Dvd { path, .. } => super::disc::hold(path),
        _ => None,
    };
    // With libdvdnav, single titles go through the navigator too: FFmpeg's
    // `dvdvideo` demuxer drops audio frames (see `nav::HeldAudio`).
    #[cfg(has_dvdnav)]
    if let MediaSource::Dvd { path, .. } = &source {
        let path = path.clone();
        return super::nav::run(ctx, source, path, &opts);
    }
    let ic = match open_input(&source, &cfg, Some(&ctx)) {
        Ok(ic) => ic,
        Err(e) => return ctx.fail(e.to_string()),
    };
    if !ctx.alive() {
        return;
    }
    let info = Arc::new(build_media_info(&ic, &source));
    ctx.start_time.set(info.start_time);
    ctx.duration.set(info.duration);
    for i in 0..ic.nb_streams() {
        unsafe { (*ic.stream(i)).discard = ff::AVDiscard::AVDISCARD_ALL };
    }

    let mut selected = starting_tracks(&ic, &info, &cfg, opts.tracks.as_ref());
    let mut comps = Components::default();
    for kind in [TrackKind::Audio, TrackKind::Video, TrackKind::Subtitle] {
        match comps.switch(&ctx, &ic, kind, stream_index(selected.get(kind)), &cfg) {
            Ok(true) => log::debug!("startup: {kind:?} decoder ready at {:.0} ms", crate::ms_since_start()),
            Ok(false) => {}
            Err(e) => {
                log::warn!("{kind:?} track: {e}");
                if kind == TrackKind::Video {
                    ctx.emit(PlayerEvent::Warning(format!("Video: {e}")));
                }
                selected.set(kind, None);
            }
        }
    }
    if !comps.has(TrackKind::Audio) && !comps.has(TrackKind::Video) {
        comps.stop(&ctx);
        return ctx.fail("No playable audio or video streams".to_string());
    }

    let paused = ctx.paused();
    ctx.update_state(|st| {
        st.media = Some(info.clone());
        st.selected = selected.clone();
        st.status = if paused { Status::Paused } else { Status::Playing };
    });
    ctx.emit(PlayerEvent::Loaded);
    load_external_subs(&ctx, &source, &opts, &cfg, selected.subtitle.is_some());
    if let Some(t) = opts.start_at.filter(|t| *t > 0.5) {
        ctx.seek_to(t);
    }

    let mut demuxer = Demuxer {
        // How far to read ahead. A stream needs a cushion against the
        // network; a file or disc only against a slow disk, and every second
        // of a high-bitrate film read ahead is several MB held in memory.
        read_ahead: match &source {
            MediaSource::Url(_) => cfg.network_cache_secs.min(if info.is_live { 4.0 } else { 120.0 }),
            _ => cfg.network_cache_secs.min(LOCAL_READ_AHEAD_SECS),
        }
        .max(1.0),
        ctx: ctx.clone(),
        ic,
        cfg,
        seekable: info.seekable,
        comps,
        pkt: Packet::new(),
        source_paused: false,
        end_reported: false,
        failing: None,
        cover_serial: -1,
    };
    while ctx.alive() {
        demuxer.step();
    }
    ctx.abort_queues();
    demuxer.comps.stop(&ctx);
}

/// Reads an opened input for as long as its session lives.
struct Demuxer {
    ctx: Arc<SessionCtx>,
    ic: FormatCtx,
    cfg: EngineConfig,
    seekable: bool,
    /// In seconds.
    read_ahead: f64,
    comps: Components,
    pkt: Packet,
    /// The source was told to pause (network streams).
    source_paused: bool,
    /// Playback has reached the end, and whoever cares knows.
    end_reported: bool,
    /// Since when every read has failed.
    failing: Option<Instant>,
    /// The serial the cover art was last queued for.
    cover_serial: i32,
}

impl Demuxer {
    /// Does what was asked of it, then reads a packet or waits.
    fn step(&mut self) {
        self.pause_source();
        let switches = std::mem::take(&mut *self.ctx.switch_req.lock());
        if !switches.is_empty() {
            self.switch_tracks(switches);
        }
        if let Some(req) = self.ctx.seeks.take(self.ctx.vq.serial()) {
            self.seek(req);
        }
        // Cover art to decode again (`SessionCtx::redo_cover`).
        if self.ctx.cover_redo.swap(false, Ordering::AcqRel) {
            self.queue_cover_art(true);
        }

        let cached = self.cache_ahead();
        self.report_cache(cached);
        let full = self.queues_full(cached);
        let eof = self.ctx.eof.load(Ordering::Acquire);
        if !full && !(eof && !self.ctx.seeks.waiting()) {
            self.read();
            return;
        }
        if eof {
            super::preload_next(&self.ctx);
            self.report_end();
        }
        // Paused, or with the end reported, nothing changes until this
        // thread is woken for it (`wake_threads`). With enough queued there
        // is at least a second to spare. The end of a file should be noticed
        // at once: the next item may follow.
        let ms = if self.end_reported || self.ctx.paused() {
            100
        } else if eof {
            10
        } else {
            40
        };
        self.ctx.demuxer_wait(ms, || self.ctx.demuxer_asked());
    }

    /// Pauses network streams at the protocol level (e.g. RTSP).
    fn pause_source(&mut self) {
        let paused = self.ctx.paused();
        if paused != self.source_paused {
            self.source_paused = paused;
            unsafe {
                if paused {
                    ff::av_read_pause(self.ic.0);
                } else {
                    ff::av_read_play(self.ic.0);
                }
            }
        }
    }

    fn switch_tracks(&mut self, switches: Vec<(TrackKind, Option<TrackId>)>) {
        let ctx = &self.ctx;
        let pos = ctx.position();
        let mut started = false;
        for (kind, id) in switches {
            match self.comps.switch(ctx, &self.ic, kind, stream_index(id), &self.cfg) {
                Ok(s) => started |= s,
                Err(e) => {
                    // `Player::select_track` took it for the one playing.
                    ctx.update_state(|st| st.selected.set(kind, None));
                    ctx.emit(PlayerEvent::Warning(format!("Could not switch track: {e}")));
                }
            }
        }
        ctx.emit(PlayerEvent::TracksChanged);
        // Seek to where playback is, so the new track starts here rather
        // than where reading has got to. Turning one off (or picking an
        // external subtitle file) needs none: it would only interrupt.
        if started && self.seekable {
            ctx.seek_to(pos);
        }
    }

    fn seek(&mut self, req: SeekRequest) {
        let ctx = &self.ctx;
        let start = ctx.start_time.get();
        let dur = ctx.duration.get();
        let target = if dur > 0.0 { req.target.min((dur - 0.05).max(0.0)) } else { req.target };
        let keyframe = self.keyframe_near(start + target, req.slack);
        if let Err(e) = self.seek_file(keyframe.unwrap_or(start + target)) {
            log::warn!("{e}");
            ctx.seeks.end();
            if self.end_reported {
                // `Player::seek` took it for playing again.
                ctx.update_state(|st| st.status = Status::Ended);
            }
            ctx.wake();
            return;
        }
        self.end_reported = false;
        ctx.seeked(start + target, keyframe.is_none(), self.comps.video_plays(ctx));
    }

    /// Moves reading to the last keyframe before `target` (stream time).
    fn seek_file(&self, target: f64) -> anyhow::Result<()> {
        let ts = (target * ff::AV_TIME_BASE as f64) as i64;
        unsafe {
            if ff::avformat_seek_file(self.ic.0, -1, i64::MIN, ts, ts, 0) >= 0 {
                return Ok(());
            }
            // Old demuxers may not support avformat_seek_file.
            av::check(ff::av_seek_frame(self.ic.0, -1, ts, ff::AVSEEK_FLAG_BACKWARD as c_int), "seek failed")?;
        }
        Ok(())
    }

    /// Where to seek for the keyframe nearest to `target` (stream time), if
    /// there is one less than `slack` seconds away, as far as the file's index
    /// is known.
    fn keyframe_near(&self, target: f64, slack: f64) -> Option<f64> {
        /// The index has decoding times. A picture is shown a little later.
        const SHOWN_LATER: f64 = 0.25;
        if slack <= 0.0 {
            return None;
        }
        unsafe {
            let stream = usize::try_from(ff::av_find_default_stream_index(self.ic.0)).ok()?;
            let st = self.ic.stream(stream);
            let secs = |ts| av::ts_to_secs(ts, (*st).time_base);
            let wanted = (target / secs(1)) as i64;
            [ff::AVSEEK_FLAG_BACKWARD as c_int, 0]
                .into_iter()
                .filter_map(|flags| ff::avformat_index_get_entry_from_timestamp(st, wanted, flags).as_ref())
                .map(|e| secs(e.timestamp))
                .filter(|at| (at - target).abs() < slack)
                .min_by(|a, b| (a - target).abs().total_cmp(&(b - target).abs()))
                .map(|at| at + SHOWN_LATER)
        }
    }

    /// Tells everyone playback has ended, once everything read has played.
    fn report_end(&mut self) {
        let ctx = &self.ctx;
        if self.end_reported || ctx.paused() || !ctx.is_current() || !self.comps.drained(ctx) {
            return;
        }
        self.end_reported = true;
        if !super::advance(ctx) {
            ctx.update_state(|st| st.status = Status::Ended);
            ctx.emit(PlayerEvent::EndOfFile);
        }
    }

    fn read(&mut self) {
        let r = unsafe { ff::av_read_frame(self.ic.0, self.pkt.0) };
        if r < 0 {
            let ended = self.read_failed(r);
            let ctx = &self.ctx;
            if ended && !ctx.eof.load(Ordering::Acquire) {
                self.comps.drain(ctx);
            }
            ctx.demuxer_wait(10, || ctx.demuxer_asked());
            return;
        }
        self.failing = None;
        let ctx = &self.ctx;
        ctx.eof.store(false, Ordering::Release);
        let stream = self.pkt.stream_index() as usize;
        match self.comps.kind_of(stream) {
            Some(TrackKind::Audio) => ctx.aq.put(self.pkt.take()),
            // Cover art comes from `attached_pic` instead, see below.
            Some(TrackKind::Video) if self.is_cover_art(stream) => self.pkt.unref(),
            Some(TrackKind::Video) => ctx.vq.put(self.pkt.take()),
            Some(TrackKind::Subtitle) => ctx.sq.put(self.pkt.take()),
            None => self.pkt.unref(),
        }
        self.queue_cover_art(false);
    }

    /// Reading failed with `error`. Says whether that is the end of the input.
    fn read_failed(&mut self, error: c_int) -> bool {
        // A failed I/O context (after FFmpeg's own reconnect attempts)
        // won't recover either: end the input rather than retry forever.
        let at_eof = error == ff::AVERROR_EOF
            || unsafe {
                let pb = (*self.ic.0).pb;
                !pb.is_null() && (ff::avio_feof(pb) != 0 || (*pb).error < 0)
            };
        let since = *self.failing.get_or_insert_with(|| {
            if !at_eof {
                log::warn!("read error: {}", av::err_str(error));
            }
            Instant::now()
        });
        // Demuxers with their own connections (RTSP) have no I/O context
        // to tell a lost one by: don't wait for it forever.
        let gave_up = error != av::EAGAIN && since.elapsed() > READ_ERROR_TIMEOUT;
        at_eof || gave_up || error == ff::AVERROR_EXIT
    }

    fn is_cover_art(&self, stream: usize) -> bool {
        unsafe { (*self.ic.stream(stream)).disposition & ff::AV_DISPOSITION_ATTACHED_PIC as c_int != 0 }
    }

    /// Queues the cover art picture for decoding: once per serial (after each
    /// seek), or again with `again` (the picture shows at once even if paused).
    fn queue_cover_art(&mut self, again: bool) {
        let ctx = &self.ctx;
        let serial = ctx.vq.serial();
        let Some(stream) = self.comps.stream(TrackKind::Video).filter(|&i| self.is_cover_art(i)) else { return };
        if self.cover_serial == serial && !again {
            return;
        }
        self.cover_serial = serial;
        let picture = Packet(unsafe { ff::av_packet_clone(&(*self.ic.stream(stream)).attached_pic) });
        if !picture.0.is_null() {
            if again && ctx.paused() {
                ctx.show_one.store(true, Ordering::Release);
            }
            ctx.vq.put(picture);
            ctx.vq.put_drain();
        }
    }

    /// Back-pressure: whether every queue has enough. `cached`: see `cache_ahead`.
    fn queues_full(&self, cached: f64) -> bool {
        let ctx = &self.ctx;
        let enough = |q: &PacketQueue, active: bool| !active || q.len() > MIN_FRAMES;
        ctx.queued_bytes() > MAX_QUEUE_BYTES
            || (enough(&ctx.vq, self.comps.video_plays(ctx))
                && enough(&ctx.aq, self.comps.has(TrackKind::Audio))
                && cached > self.read_ahead)
    }

    /// The queues of the tracks being played, and their time bases.
    fn queues(&self) -> impl Iterator<Item = (&PacketQueue, f64)> {
        let ctx = &self.ctx;
        let audio = self.comps.stream(TrackKind::Audio).map(|i| (&*ctx.aq, i));
        let video = self.comps.stream(TrackKind::Video).filter(|_| self.comps.video_plays(ctx)).map(|i| (&*ctx.vq, i));
        audio.into_iter().chain(video).map(|(q, i)| (q, av::q2d(unsafe { (*self.ic.stream(i)).time_base })))
    }

    /// Seconds queued, of the stream with the least.
    fn cache_ahead(&self) -> f64 {
        self.queues().map(|(q, tb)| q.duration_ts() as f64 * tb).reduce(f64::min).unwrap_or(0.0)
    }

    /// How far the demuxer has read, for the seek bar: where the packets read
    /// last end (the stream furthest behind counts; NaN while one has nothing
    /// yet), or the whole duration once it reached the end. Unlike
    /// `cache_ahead`, this doesn't drop each time a decoder takes packets off
    /// a queue.
    fn read_until(&self) -> f64 {
        if self.ctx.eof.load(Ordering::Acquire) {
            return self.ctx.duration.get();
        }
        let ends = self.queues().map(|(q, tb)| q.end_ts().map_or(f64::NAN, |e| e as f64 * tb));
        let end = ends.reduce(|a, b| if a.is_nan() || b.is_nan() { f64::NAN } else { a.min(b) });
        end.unwrap_or(f64::NAN) - self.ctx.start_time.get()
    }

    fn report_cache(&self, cached: f64) {
        let ctx = &self.ctx;
        if ctx.is_current()
            && let Some(mut st) = ctx.shared.state.try_lock()
        {
            st.cache_secs = cached;
            st.cache_end = self.read_until();
            self.comps.report_buffering(ctx, &mut st);
        }
    }
}

/// A stream that plays as video (not cover art).
unsafe fn has_video(ic: *mut ff::AVFormatContext) -> bool {
    unsafe {
        (0..(*ic).nb_streams as usize).any(|i| {
            let st = *(*ic).streams.add(i);
            (*(*st).codecpar).codec_type == ff::AVMediaType::AVMEDIA_TYPE_VIDEO
                && (*st).disposition & ff::AV_DISPOSITION_ATTACHED_PIC as c_int == 0
        })
    }
}
