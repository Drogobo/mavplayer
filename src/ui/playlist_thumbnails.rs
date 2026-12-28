//! Bounded, cache-only playlist previews. Explicit regeneration uses a separate worker.
use super::thumbnails::{Preview, TimelineThumbnails, nearest};
use super::worker::{FileJob, JobQueue, Poll, Reader, Waker, Worker};
use crate::engine::{
    EngineConfig, MediaSource, PlaybackState, Status, TrackKind,
    probe::probe,
    thumbnails::{
        GenerationProgress, Thumbnail, ThumbnailSpec,
        cache::{GenerationControl, load_cached, load_or_generate, stream_cached},
        representative_fraction, sample_count,
    },
};
use crate::playlist::PlaylistItem;
use crate::settings::{PlaylistThumbnails, Settings, cache_dir};
use gpui::{Bounds, ImageId, Pixels, Point};
use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

#[derive(Clone, PartialEq, Eq)]
pub(super) struct Key {
    pub path: PathBuf,
    pub stream: usize,
    pub count: u32,
}
impl Key {
    pub(super) fn new(item: &PlaylistItem) -> Option<Self> {
        let MediaSource::File(path) = &item.source else { return None };
        let duration = item.duration.filter(|d| d.is_finite() && *d > 0.0)?;
        Some(Self { path: path.clone(), stream: item.video_stream?, count: sample_count(duration) })
    }
    pub fn selection_key(&self) -> String {
        format!("{}:{}", self.stream, self.path.to_string_lossy())
    }
    pub fn representative_time(&self, settings: &Settings, duration: f64) -> f64 {
        settings
            .playlist_thumbnail_times
            .get(&self.selection_key())
            .copied()
            .filter(|t| t.is_finite() && *t >= 0.0 && *t <= duration)
            .unwrap_or(duration * representative_fraction(&self.path))
    }
    fn spec(&self) -> ThumbnailSpec {
        ThumbnailSpec::preview(self.stream, self.count)
    }
}

pub(super) struct Hover {
    pub id: u64,
    pub key: Key,
    pub duration: f64,
    pub fraction: f32,
    pub bounds: Bounds<Pixels>,
}
impl Hover {
    /// The place in the file under the pointer.
    pub fn time(&self) -> f64 {
        self.duration * f64::from(self.fraction)
    }
}
/// What to make for a file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Make {
    /// Every sample of the timeline: covers the representative picture too.
    Filmstrip,
    /// The one picture that stands for the file.
    Representative,
}

/// Pictures to make for a file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Request {
    pub path: PathBuf,
    /// The video stream (`None`: the one that would play).
    pub stream: Option<usize>,
    pub make: Make,
    /// Even if they are in the cache.
    pub force: bool,
}
impl FileJob for Request {
    fn path(&self) -> &Path {
        &self.path
    }
}
impl Request {
    fn same_media(&self, path: &Path, stream: Option<usize>) -> bool {
        self.path == path && (self.stream.is_none() || stream.is_none() || self.stream == stream)
    }
    /// Doing this does `other` as well (but for its `force`).
    fn covers(&self, other: &Self) -> bool {
        self.same_media(&other.path, other.stream) && (self.make == other.make || self.make == Make::Filmstrip)
    }
}

/// The request being worked on.
struct Active {
    request: Request,
    /// The cache didn't have it (or it was forced): pictures are being made.
    generating: Arc<AtomicBool>,
    progress: Arc<GenerationProgress>,
    worker: Worker<anyhow::Result<Made>>,
}

/// What came of a request.
enum Made {
    Filmstrip {
        key: Key,
        duration: f64,
        images: Vec<Thumbnail>,
    },
    Representative {
        key: Key,
        time: f64,
        image: Thumbnail,
    },
    /// There was one in the cache already.
    Cached {
        key: Key,
        time: f64,
        image: Thumbnail,
    },
    /// The file has no video.
    Nothing,
}

/// Makes the pictures `request` asks for. For a worker thread.
fn make_pictures(
    request: &Request,
    cfg: &EngineConfig,
    stop: &AtomicBool,
    generating: &AtomicBool,
    progress: &GenerationProgress,
) -> anyhow::Result<Made> {
    let Request { path, stream, make, force } = request;
    anyhow::ensure!(!stop.load(Ordering::Relaxed), "thumbnail generation cancelled");
    let probe = probe(&MediaSource::File(path.clone()), cfg).ok_or_else(|| anyhow::anyhow!("could not probe media"))?;
    let Some(stream) = stream.or(probe.video_stream) else {
        anyhow::ensure!(!force, "no video stream");
        return Ok(Made::Nothing);
    };
    let duration = probe.duration;
    let key = Key { path: path.clone(), stream, count: sample_count(duration) };
    let time = duration * representative_fraction(path);
    let (filmstrip, single) = (key.spec(), key.spec().single());
    if !force {
        let found = load_cached(path, filmstrip, cache_dir(), Some(time)).or_else(|err| match make {
            Make::Representative => load_cached(path, single, cache_dir(), Some(time)),
            Make::Filmstrip => Err(err),
        });
        if let Some(image) = found.ok().and_then(|mut images| images.pop()) {
            return Ok(Made::Cached { key, time, image: image.into_bgra() });
        }
    }
    let control = GenerationControl { stop, generating, progress };
    match make {
        Make::Representative => {
            let mut images = load_or_generate(path, cfg, single, cache_dir(), *force, control)?;
            let image = images.pop().ok_or_else(|| anyhow::anyhow!("no representative thumbnail"))?;
            Ok(Made::Representative { key, time, image: image.into_bgra() })
        }
        Make::Filmstrip => {
            progress.set_total(key.count);
            let images = load_or_generate(path, cfg, filmstrip, cache_dir(), true, control)?;
            Ok(Made::Filmstrip { key, duration, images: images.into_iter().map(Thumbnail::into_bgra).collect() })
        }
    }
}

struct HoverJob {
    key: Key,
    /// The time under the pointer (as bits): that picture is read first.
    desired: Arc<AtomicU64>,
    worker: Worker<HoverResult>,
}
enum HoverResult {
    Picture(Thumbnail),
    Finished(anyhow::Result<()>),
}

struct ActiveGeneration {
    progress: Arc<GenerationProgress>,
    filename: String,
    index: usize,
    total: usize,
}
#[derive(Default)]
pub(super) struct QueueActivity(parking_lot::Mutex<Option<ActiveGeneration>>);
impl QueueActivity {
    pub fn label(&self) -> String {
        let activity = self.0.lock();
        let Some(ActiveGeneration { progress, filename, index, total }) = activity.as_ref() else {
            return "Thumbnail queue finished".into();
        };
        let (count, percent, extracted) = progress.snapshot();
        let status = if count == 1 && extracted == 0 {
            "Preparing thumbnails".into()
        } else {
            format!("Generating up to {count} thumbnails ({percent}% done, {extracted} generated)")
        };
        format!("{status}\n{filename} ({index}/{total})")
    }
}

#[derive(Default)]
pub(super) struct PlaylistPreviews {
    pub hover: Option<Hover>,
    pub pointer: Option<Point<Pixels>>,
    entries: VecDeque<(Key, f64, Option<Preview>)>,
    full: Option<(Key, Vec<Preview>)>,
    recent: VecDeque<(Key, Vec<Preview>)>,
    partial: Vec<Preview>,
    hover_worker: Option<HoverJob>,
    waker: Waker,
    /// Representative pictures rows wait for, most wanted first.
    pending: Vec<(Key, f64)>,
    reader: Reader<(Key, f64), Option<Thumbnail>>,
    /// Pictures to make, asked for or automatically.
    queue: JobQueue<Request>,
    active: Option<Active>,
    /// How many of the batch in `queue` were started (for the progress shown).
    started: usize,
    activity: Arc<QueueActivity>,
    mode: Option<PlaylistThumbnails>,
    retired: Vec<ImageId>,
    maintenance_pending: bool,
    completed: Option<(Key, f64)>,
    message: Option<String>,
}
impl PlaylistPreviews {
    pub fn new(waker: Waker) -> Self {
        Self { waker: waker.clone(), reader: Reader::new(waker), ..Default::default() }
    }
    /// The pointer left item `id`. Returns whether it was scrubbing there.
    pub fn end_hover(&mut self, id: u64) -> bool {
        self.hover.take_if(|h| h.id == id).is_some()
    }
    /// The rows on screen, then those near it: pictures for others needn't be
    /// read any more.
    pub fn set_rows(&mut self, rows: &[Key]) {
        let mut order: Vec<_> = std::mem::take(&mut self.pending)
            .into_iter()
            .filter_map(|wanted| Some((rows.iter().position(|key| *key == wanted.0)?, wanted)))
            .collect();
        order.sort_by_key(|(position, _)| *position);
        self.pending = order.into_iter().map(|(_, wanted)| wanted).collect();
    }
    /// Whether rows wait for a picture.
    pub fn is_waiting(&self) -> bool {
        !self.pending.is_empty()
    }

    pub fn inline_pair(&mut self, key: &Key, target: f64, default: f64) -> Option<Preview> {
        let chosen = self.inline(key, target);
        if target == default {
            return chosen;
        }
        let original = self.inline(key, default);
        chosen.or(original)
    }
    fn inline(&mut self, key: &Key, target: f64) -> Option<Preview> {
        let mut known_missing = false;
        if let Some(index) = self.entries.iter().position(|(k, t, _)| k == key && *t == target) {
            let entry = self.entries.remove(index)?;
            let image = entry.2.clone();
            self.entries.push_back(entry);
            if image.is_some() {
                return image;
            }
            known_missing = true;
        }
        if let Some(p) = self.full_scrub(key, target).cloned() {
            self.remember(key.clone(), target, Some(p.clone()));
            return Some(p);
        }
        if !known_missing && !self.pending.iter().any(|(k, t)| k == key && *t == target) {
            self.pending.push((key.clone(), target));
        }
        None
    }
    fn remember(&mut self, key: Key, target: f64, preview: Option<Preview>) {
        let old =
            self.entries.iter().position(|(k, t, _)| k == &key && *t == target).and_then(|i| self.entries.remove(i));
        let preview = preview.or_else(|| old.as_ref().and_then(|(_, _, p)| p.clone()));
        let preview = preview.map(|p| {
            self.entries
                .iter()
                .find_map(|(k, _, existing)| {
                    if k == &key { existing.as_ref().filter(|existing| existing.time == p.time).cloned() } else { None }
                })
                .unwrap_or(p)
        });
        self.entries.push_back((key, target, preview));
        if let Some((_, _, Some(p))) = old {
            self.retire_if_unused(p.image.id);
        }
        if self.entries.len() > 192
            && let Some((_, _, Some(p))) = self.entries.pop_front()
        {
            self.retire_if_unused(p.image.id);
        }
    }
    pub fn remember_selection(&mut self, key: Key, time: f64, preview: Preview) {
        self.pending.retain(|(k, t)| k != &key || *t != time);
        self.remember(key, time, Some(preview));
    }
    fn retire_if_unused(&mut self, id: ImageId) {
        if !self.entries.iter().any(|(_, _, p)| p.as_ref().is_some_and(|p| p.image.id == id))
            && !self.full.as_ref().is_some_and(|(_, images)| images.iter().any(|p| p.image.id == id))
            && !self.recent.iter().any(|(_, images)| images.iter().any(|p| p.image.id == id))
            && !self.partial.iter().any(|p| p.image.id == id)
            && !self.retired.contains(&id)
        {
            self.retired.push(id);
        }
    }
    pub fn scrub(&self, key: &Key, time: f64) -> Option<&Preview> {
        self.full_scrub(key, time).or_else(|| {
            if self.hover_worker.as_ref().is_some_and(|job| &job.key == key) {
                nearest(&self.partial, time)
            } else {
                None
            }
        })
    }
    fn full_scrub(&self, key: &Key, time: f64) -> Option<&Preview> {
        let (_, images) = self.full.iter().chain(self.recent.iter()).find(|(k, _)| k == key)?;
        nearest(images, time)
    }
    pub fn enqueue(&mut self, request: Request) {
        if let Some(queued) = self.queue.find(&request.path, |queued| queued.covers(&request)) {
            queued.force |= request.force;
            return;
        }
        if let Some(active) = self.active.as_ref().filter(|a| !a.worker.stopped() && a.request.covers(&request)) {
            // A forced one waits for it, unless it is making new pictures anyway.
            if !request.force || active.request.force || active.generating.load(Ordering::Relaxed) {
                return;
            }
        }
        // The ones it covers have nothing left to do.
        while let Some(i) = self.queue.position(&request.path, |queued| request.covers(queued)) {
            self.queue.remove(i);
        }
        if self.queue.is_empty() && self.active.is_none() {
            self.started = 0;
        }
        self.queue.push(request);
        self.refresh_activity();
    }
    pub fn has_generation(&self) -> bool {
        self.active.is_some() || !self.queue.is_empty()
    }
    /// Drops the work for files that don't pass `keep`. Returns whether there was any.
    pub fn retain_generation(&mut self, keep: impl Fn(&Path) -> bool) -> bool {
        self.retain_requests(|request| keep(&request.path))
    }
    fn retain_requests(&mut self, keep: impl Fn(&Request) -> bool) -> bool {
        let cancelled = self.active.as_ref().is_some_and(|a| !keep(&a.request) && a.worker.stop());
        let changed = self.queue.retain(keep) || cancelled;
        if changed {
            self.refresh_activity();
        }
        changed
    }
    pub fn invalidate(&mut self, path: &Path) {
        self.pending.retain(|(k, _)| k.path != path);
        // (It may be reading the old one. The others are asked for again.)
        self.reader.cancel();
        if self.hover_worker.as_ref().is_some_and(|w| w.key.path == path) {
            self.cancel_hover();
        }
        let mut kept = VecDeque::new();
        let mut removed = Vec::new();
        for (k, target, p) in self.entries.drain(..) {
            if k.path == path {
                if let Some(p) = p {
                    removed.push(p.image.id);
                }
            } else {
                kept.push_back((k, target, p));
            }
        }
        self.entries = kept;
        if self.full.as_ref().is_some_and(|(k, _)| k.path == path) {
            self.drop_full();
        }
        self.recent.retain(|(k, images)| {
            if k.path == path {
                removed.extend(images.iter().map(|p| p.image.id));
                false
            } else {
                true
            }
        });
        for id in removed {
            self.retire_if_unused(id);
        }
    }
    fn drop_full(&mut self) {
        if let Some((_, images)) = self.full.take() {
            for p in images {
                self.retire_if_unused(p.image.id);
            }
        }
    }
    fn replace_full(&mut self, key: Key, images: Vec<Preview>) {
        if let Some((old_key, old_images)) = self.full.take() {
            if old_key != key && !old_images.is_empty() {
                self.recent.push_back((old_key, old_images));
            } else {
                for p in old_images {
                    self.retire_if_unused(p.image.id);
                }
            }
        }
        self.full = Some((key, images));
        // Keep at most two older sets and at most 32 MiB of additional pixels.
        while self.recent.len() > 2
            || self
                .recent
                .iter()
                .flat_map(|(_, images)| images)
                .map(|p| u64::from(p.width) * u64::from(p.height) * 4)
                .sum::<u64>()
                > 32 * 1024 * 1024
        {
            if let Some((_, images)) = self.recent.pop_front() {
                for p in images {
                    self.retire_if_unused(p.image.id);
                }
            }
        }
    }
    pub fn resume_hover(&mut self) {
        if let Some(h) = self.hover.as_mut() {
            if let Some(pos) = self.pointer.filter(|p| h.bounds.contains(p)) {
                let width = f32::from(h.bounds.size.width);
                if width > 0.0 {
                    h.fraction = (f32::from(pos.x - h.bounds.left()) / width).clamp(0.0, 1.0);
                }
            } else {
                self.hover = None;
            }
        }
    }
    fn refresh_activity(&self) {
        let active = self.active.as_ref().filter(|a| !a.worker.stopped()).map(|a| ActiveGeneration {
            progress: a.progress.clone(),
            filename: a.request.path.file_name().unwrap_or_default().to_string_lossy().into_owned(),
            index: self.started,
            total: self.started + self.queue.len(),
        });
        *self.activity.0.lock() = active;
    }
    pub fn progress(&self) -> Option<Arc<QueueActivity>> {
        self.activity.0.lock().is_some().then(|| self.activity.clone())
    }
    pub fn generating_for(&self, path: &Path, stream: Option<usize>) -> bool {
        self.active.as_ref().is_some_and(|a| a.request.same_media(path, stream))
    }
    /// Takes in the representative pictures read, and has the ones rows wait
    /// for read. Returns whether a row's picture changed.
    pub fn update_rows(&mut self, visible: bool) -> bool {
        if !visible {
            self.reader.cancel();
            self.pending.clear();
            return false;
        }
        let mut changed = false;
        for ((key, target), image) in self.reader.take() {
            self.pending.retain(|(k, t)| k != &key || *t != target);
            changed |= image.is_some();
            self.remember(key, target, image.map(Preview::from_bgra));
        }
        self.reader.want("playlist-representatives", self.pending.clone(), || {
            |(key, target): &(Key, f64), _: &AtomicBool| {
                let load = |spec| load_cached(&key.path, spec, cache_dir(), Some(*target));
                let found = load(key.spec()).or_else(|_| load(key.spec().single()));
                found.ok().and_then(|mut images| images.pop()).map(Thumbnail::into_bgra)
            }
        });
        changed
    }

    fn cancel_hover(&mut self) {
        self.hover_worker = None;
        let images = std::mem::take(&mut self.partial);
        for p in images {
            self.retire_if_unused(p.image.id);
        }
    }

    /// Called directly by pointer events and by worker wake-ups, not just the UI tick.
    pub fn update_hover(&mut self, settings: &Settings, visible: bool, timeline: &TimelineThumbnails) -> bool {
        let wanted = self
            .hover
            .as_ref()
            .filter(|h| {
                visible
                    && settings.playlist_thumbnails.scrubbing()
                    && timeline.for_playlist(&h.key, 0.0).is_none()
                    && !timeline.busy_for(&h.key.path, Some(h.key.stream))
            })
            .map(|h| (h.key.clone(), h.time()));
        let Some((key, time)) = wanted else {
            self.cancel_hover();
            return false;
        };
        if self.hover_worker.as_ref().is_some_and(|job| job.key != key) {
            self.cancel_hover();
        }
        let mut changed = false;
        if let Some(job) = self.hover_worker.take() {
            job.desired.store(time.to_bits(), Ordering::Relaxed);
            let mut finished = None;
            loop {
                match job.worker.poll() {
                    Poll::Result(HoverResult::Picture(thumb)) => {
                        self.partial.push(Preview::from_bgra(thumb));
                        changed = true;
                        continue;
                    }
                    Poll::Result(HoverResult::Finished(result)) => {
                        if let Err(err) = &result {
                            log::debug!("playlist hover cache: {err}");
                        }
                        finished = Some(result.is_ok());
                    }
                    Poll::Ended => finished = Some(false),
                    Poll::Working => {}
                }
                break;
            }
            if let Some(success) = finished {
                if success {
                    let images = std::mem::take(&mut self.partial);
                    self.replace_full(key.clone(), images);
                } else {
                    self.cancel_hover();
                    self.replace_full(key.clone(), Vec::new());
                }
                changed = true;
            } else {
                self.hover_worker = Some(job);
            }
        }
        if self.hover_worker.is_none()
            && self.full.as_ref().is_none_or(|(k, _)| k != &key)
            && let Some(index) = self.recent.iter().position(|(k, _)| k == &key)
            && let Some((key, images)) = self.recent.remove(index)
        {
            self.replace_full(key, images);
            changed = true;
        }
        if self.hover_worker.is_none() && self.full.as_ref().is_none_or(|(k, _)| k != &key) {
            let desired = Arc::new(AtomicU64::new(time.to_bits()));
            let (target, work, waker) = (desired.clone(), key.clone(), self.waker.clone());
            let worker = Worker::spawn("playlist-hover", move |out| {
                let mut count = 0;
                let result = stream_cached(&work.path, work.spec(), cache_dir(), &target, out.stop(), |thumb| {
                    if out.stopped() || !out.send(HoverResult::Picture(thumb.into_bgra())) {
                        return false;
                    }
                    count += 1;
                    if count == 1 || count % 8 == 0 {
                        waker.wake();
                    }
                    true
                });
                out.send(HoverResult::Finished(result));
                waker.wake();
            });
            if let Ok(worker) = worker {
                self.hover_worker = Some(HoverJob { key, desired, worker });
            }
        }
        changed
    }

    pub fn update(
        &mut self,
        settings: &Settings,
        visible: bool,
        timeline: &TimelineThumbnails,
        current: &PlaybackState,
    ) -> (bool, Vec<ImageId>) {
        let mode = settings.playlist_thumbnails;
        let mut changed = self.apply_settings(settings, visible);
        changed |= self.update_hover(settings, visible, timeline);
        changed |= self.finish_request(mode);
        // Let playback finish opening the file before starting more I/O.
        if self.active.is_none() && current.status != Status::Loading {
            changed |= self.start_request(settings, timeline, current);
        }
        self.refresh_activity();
        (changed, std::mem::take(&mut self.retired))
    }

    /// Drops what the settings and the playlist's visibility leave no use for.
    fn apply_settings(&mut self, settings: &Settings, visible: bool) -> bool {
        let mode = settings.playlist_thumbnails;
        let mut changed = self.mode.replace(mode) != Some(mode);
        if !visible || !mode.scrubbing() {
            self.hover = None;
            self.cancel_hover();
        }
        if !visible {
            self.pending.clear();
        }
        if !settings.timeline_thumbnails {
            changed |= self.retain_requests(|request| request.make != Make::Filmstrip);
        }
        changed
    }

    /// Takes in what the worker made, if it is done.
    fn finish_request(&mut self, mode: PlaylistThumbnails) -> bool {
        let Some(active) = &self.active else { return false };
        let result = match active.worker.poll() {
            Poll::Working => return false,
            Poll::Result(result) => result,
            Poll::Ended => Err(anyhow::anyhow!("playlist thumbnail worker disconnected")),
        };
        let stopped = active.worker.stopped();
        // Only new pictures change what is in the cache.
        self.maintenance_pending |= stopped || active.generating.load(Ordering::Relaxed);
        self.active = None;
        if stopped {
            self.started = self.started.saturating_sub(1);
            return true;
        }
        match result {
            Ok(Made::Filmstrip { key, duration, images }) => {
                self.invalidate(&key.path);
                self.completed = Some((key.clone(), duration));
                if mode != PlaylistThumbnails::None && self.hover.as_ref().is_none_or(|h| h.key == key) {
                    self.replace_full(key, images.into_iter().map(Preview::from_bgra).collect());
                }
            }
            Ok(Made::Representative { key, time, image }) => {
                self.invalidate(&key.path);
                self.remember(key, time, Some(Preview::from_bgra(image)));
            }
            Ok(Made::Cached { key, time, image }) => {
                // It may have been made by another instance since the last
                // lookup. Discard only negative entries for it.
                self.entries.retain(|(k, _, p)| k != &key || p.is_some());
                if self.full.as_ref().is_some_and(|(k, images)| k == &key && images.is_empty()) {
                    self.drop_full();
                }
                self.remember(key, time, Some(Preview::from_bgra(image)));
            }
            Ok(Made::Nothing) => {}
            Err(err) => {
                log::debug!("playlist thumbnail generation: {err}");
                self.message = Some(format!("Thumbnail generation failed: {err}"));
            }
        }
        true
    }

    /// Starts on the next request: the file playing first.
    fn start_request(&mut self, settings: &Settings, timeline: &TimelineThumbnails, current: &PlaybackState) -> bool {
        // (The timeline's own worker may be at that file. The others can go
        // ahead meanwhile.)
        let free = |request: &Request| !timeline.busy_for(&request.path, request.stream);
        let playing = current.file().zip(current.stream(TrackKind::Video)).and_then(|(path, stream)| {
            self.queue
                .position(path, |r| r.stream == Some(stream))
                .or_else(|| self.queue.position(path, |r| r.stream.is_none()))
        });
        let next = playing
            .filter(|&i| self.queue.iter().nth(i).is_some_and(free))
            .or_else(|| self.queue.iter().position(free));
        let Some(request) = next.and_then(|i| self.queue.remove(i)) else { return false };
        self.started += 1;
        let cfg = settings.engine_config();
        let (generating, progress) = (Arc::new(AtomicBool::new(false)), Arc::new(GenerationProgress::new(1)));
        let work = (request.clone(), generating.clone(), progress.clone());
        let worker = Worker::spawn("playlist-thumbnails", move |out| {
            super::background_priority::lower();
            let (request, generating, progress) = work;
            out.send(make_pictures(&request, &cfg, out.stop(), &generating, &progress));
        });
        match worker {
            Ok(worker) => self.active = Some(Active { request, generating, progress, worker }),
            Err(err) => self.message = Some(format!("Could not start thumbnail generation: {err}")),
        }
        true
    }

    pub fn take_message(&mut self) -> Option<String> {
        self.message.take()
    }
    pub fn take_completed(&mut self) -> Option<(Key, f64)> {
        self.completed.take()
    }
    pub fn clear(&mut self) {
        self.active = None;
        self.cancel_hover();
        self.reader.cancel();
        self.queue.clear();
        self.started = 0;
        self.pending.clear();
        self.hover = None;
        self.drop_full();
        let recent = std::mem::take(&mut self.recent);
        for (_, images) in recent {
            for p in images {
                self.retire_if_unused(p.image.id);
            }
        }
        let removed: Vec<_> = self.entries.drain(..).filter_map(|(_, _, p)| p.map(|p| p.image.id)).collect();
        for id in removed {
            self.retire_if_unused(id);
        }
        self.refresh_activity();
    }
    pub fn take_maintenance(&mut self) -> bool {
        std::mem::take(&mut self.maintenance_pending)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn playlist_thumbnail_mode_is_independent_of_timeline() {
        let mut settings = Settings::default();
        settings.timeline_thumbnails = false;
        settings.playlist_thumbnails = PlaylistThumbnails::StaticInline;
        assert!(settings.playlist_thumbnails.inline());
        assert!(settings.playlist_thumbnail_auto_video);
        assert!(!settings.filmstrip_auto_video);
    }

    #[test]
    fn playlist_representative_pair_survives_inline_mode_switch() {
        let mut settings = Settings::default();
        settings.playlist_thumbnails = PlaylistThumbnails::Inline;
        settings.timeline_thumbnails = true;
        let key = Key { path: "movie.mp4".into(), stream: 0, count: 20 };
        let make = |time| Preview::from_bgra(Thumbnail { time, image: image::RgbaImage::new(2, 2) });
        let default = make(5.0);
        let chosen = make(35.0);
        let mut previews = PlaylistPreviews { mode: Some(PlaylistThumbnails::Inline), ..Default::default() };
        previews.full = Some((key.clone(), vec![default.clone(), chosen.clone()]));
        assert!(Arc::ptr_eq(&previews.inline_pair(&key, 35., 5.).unwrap().image, &chosen.image));
        previews.drop_full();
        settings.playlist_thumbnails = PlaylistThumbnails::InlineSide;
        let (_, retired) = previews.update(&settings, true, &TimelineThumbnails::default(), &PlaybackState::default());
        assert!(retired.is_empty());
        assert!(Arc::ptr_eq(&previews.inline_pair(&key, 5., 5.).unwrap().image, &default.image));
        assert!(Arc::ptr_eq(&previews.inline_pair(&key, 35., 5.).unwrap().image, &chosen.image));
        assert!(previews.pending.is_empty());
    }

    #[test]
    fn recent_scrub_sets_are_reused_and_invalidated() {
        let mut previews = PlaylistPreviews::default();
        let make_key = |path: &str| Key { path: path.into(), stream: 0, count: 20 };
        let make = |time| Preview::from_bgra(Thumbnail { time, image: image::RgbaImage::new(2, 2) });
        let a = make_key("a.mp4");
        let b = make_key("b.mp4");
        let original = make(5.0);
        previews.replace_full(a.clone(), vec![original.clone()]);
        previews.replace_full(b, vec![make(10.0)]);
        assert!(Arc::ptr_eq(&previews.scrub(&a, 5.0).unwrap().image, &original.image));
        previews.invalidate(&a.path);
        assert!(previews.scrub(&a, 5.0).is_none());
    }

    fn request(name: &str, make: Make, force: bool) -> Request {
        Request { path: name.into(), stream: Some(0), make, force }
    }
    fn missing(name: &str) -> Request {
        request(name, Make::Filmstrip, false)
    }

    fn queued(previews: &PlaylistPreviews) -> Vec<Request> {
        previews.queue.iter().cloned().collect()
    }

    /// Pretends that a worker started on the first request.
    fn start_first(previews: &mut PlaylistPreviews) -> crate::ui::worker::Outlet<anyhow::Result<Made>> {
        let request = previews.queue.remove(0).unwrap();
        let (worker, outlet) = Worker::pair();
        let progress = Arc::new(GenerationProgress::new(20));
        previews.active = Some(Active { request, generating: Default::default(), progress, worker });
        previews.started += 1;
        outlet
    }

    #[test]
    fn a_forced_request_upgrades_the_one_waiting() {
        let mut previews = PlaylistPreviews::default();
        previews.enqueue(missing("movie.mp4"));
        previews.enqueue(missing("movie.mp4"));
        assert_eq!(queued(&previews), [missing("movie.mp4")]);
        previews.enqueue(request("movie.mp4", Make::Filmstrip, true));
        previews.enqueue(missing("movie.mp4"));
        assert_eq!(queued(&previews), [request("movie.mp4", Make::Filmstrip, true)]);
        // Also when one of them left the stream open.
        let any_stream = Request { stream: None, ..missing("other.mp4") };
        previews.enqueue(any_stream.clone());
        previews.enqueue(request("other.mp4", Make::Filmstrip, true));
        assert_eq!(queued(&previews)[1..], [Request { force: true, ..any_stream }]);
    }

    #[test]
    fn filmstrip_request_supersedes_pending_single_thumbnail() {
        let mut previews = PlaylistPreviews::default();
        let single = request("movie.mp4", Make::Representative, false);
        previews.enqueue(single.clone());
        previews.enqueue(missing("movie.mp4"));
        previews.enqueue(single);
        assert_eq!(queued(&previews), [missing("movie.mp4")]);
    }

    #[test]
    fn removing_media_prunes_queue_and_cancels_active_generation() {
        let mut previews = PlaylistPreviews::default();
        previews.enqueue(missing("a.mp4"));
        let outlet = start_first(&mut previews);
        previews.enqueue(missing("b.mp4"));
        previews.enqueue(missing("c.mp4"));
        assert!(previews.retain_generation(|p| p == Path::new("c.mp4")));
        assert!(outlet.stopped());
        assert!(previews.active.is_some()); // Wait for acknowledgement before starting another job.
        assert_eq!(queued(&previews), [missing("c.mp4")]);
        assert!(previews.progress().is_none());
        previews.enqueue(missing("a.mp4")); // Re-adding a cancelled file is allowed.
        assert_eq!(previews.queue.len(), 2);
    }

    #[test]
    fn queued_thumbnail_requests_do_not_cancel_current_generation() {
        let mut previews = PlaylistPreviews::default();
        let force = |name| request(name, Make::Filmstrip, true);
        previews.enqueue(force("first.mp4"));
        let outlet = start_first(&mut previews);
        for name in ["second.mp4", "third.mp4", "first.mp4", "second.mp4"] {
            previews.enqueue(force(name));
        }
        assert!(!outlet.stopped());
        assert!(previews.progress().unwrap().label().ends_with("first.mp4 (1/3)"));
        assert_eq!(queued(&previews), [force("second.mp4"), force("third.mp4")]);
    }

    #[test]
    fn a_forced_request_waits_for_one_that_only_looks_in_the_cache() {
        let mut previews = PlaylistPreviews::default();
        previews.enqueue(missing("a.mp4"));
        let _outlet = start_first(&mut previews);
        previews.enqueue(missing("a.mp4"));
        assert!(previews.queue.is_empty());
        previews.enqueue(request("a.mp4", Make::Filmstrip, true));
        assert_eq!(queued(&previews), [request("a.mp4", Make::Filmstrip, true)]);
    }
}
