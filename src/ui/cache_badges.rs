//! What the caches have for the playlist's rows: badges, and the waveforms
//! drawn in music rows.
use super::worker::{Reader, Waker};
use crate::engine::{
    MediaSource,
    thumbnails::{ThumbnailSpec, cache, sample_count},
    waveform,
};
use crate::playlist::PlaylistItem;
use crate::settings::cache_dir;
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, atomic::AtomicBool},
    time::{Duration, Instant},
};

/// How often everything on screen is looked up again.
const REFRESH: Duration = Duration::from_secs(30);

#[derive(Clone, Debug, PartialEq)]
pub(super) struct Entry {
    id: u64,
    path: PathBuf,
    video: Option<ThumbnailSpec>,
    audio: Option<usize>,
}
impl Entry {
    pub(super) fn new(item: &PlaylistItem) -> Option<Self> {
        let MediaSource::File(path) = &item.source else {
            return None;
        };
        let video = item
            .video_stream
            .zip(item.duration.filter(|d| d.is_finite() && *d > 0.0))
            .map(|(stream, duration)| ThumbnailSpec::preview(stream, sample_count(duration)));
        if video.is_none() && item.audio_stream.is_none() {
            return None;
        }
        Some(Self { id: item.id, path: path.clone(), video, audio: item.audio_stream })
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Availability {
    pub video: bool,
    pub audio: bool,
}
/// What was found for an entry.
type Found = (Availability, Option<Arc<waveform::Peaks>>);

struct Known {
    entry: Entry,
    /// The round it was looked up in.
    round: u64,
    availability: Availability,
    peaks: Option<Arc<waveform::Peaks>>,
}

pub(super) struct CacheBadges {
    /// The rows on screen and near it, most wanted first.
    rows: Vec<Entry>,
    /// By item ID, so that they outlast scrolling and reordering.
    known: HashMap<u64, Known>,
    /// Counts the times everything on screen had to be looked up again.
    round: u64,
    /// When the last round started (`None`: a new one is due, the cache
    /// changed).
    refreshed: Option<Instant>,
    reader: Reader<(Entry, u64), Found>,
}

impl CacheBadges {
    pub(super) fn new(waker: Waker) -> Self {
        Self { rows: Vec::new(), known: HashMap::new(), round: 0, refreshed: None, reader: Reader::new(waker) }
    }

    /// The rows on screen, then those near it.
    pub(super) fn set_rows(&mut self, rows: Vec<Entry>) {
        self.rows = rows;
        if self.known.len() > 512 {
            self.known.retain(|_, known| self.rows.contains(&known.entry));
        }
    }

    fn known(&self, entry: &Entry) -> Option<&Known> {
        self.known.get(&entry.id).filter(|known| known.entry == *entry)
    }

    pub(super) fn get(&self, entry: &Entry) -> Availability {
        self.known(entry).map(|known| known.availability).unwrap_or_default()
    }

    pub(super) fn waveform(&self, entry: &Entry) -> Option<Arc<waveform::Peaks>> {
        self.known(entry)?.peaks.clone()
    }

    pub(super) fn invalidate(&mut self) {
        self.refreshed = None;
    }

    fn missing(&self) -> impl Iterator<Item = &Entry> {
        self.rows.iter().filter(|entry| self.known(entry).is_none_or(|known| known.round != self.round))
    }

    /// Whether rows wait to be looked up.
    pub(super) fn is_waiting(&self) -> bool {
        self.missing().next().is_some()
    }

    /// Takes in what was looked up, and has the rows that weren't yet looked
    /// up. Returns whether what a row shows changed.
    pub(super) fn update(&mut self, shown: bool) -> bool {
        if !shown {
            self.rows.clear();
        }
        let mut changed = false;
        for ((entry, round), (availability, peaks)) in self.reader.take() {
            changed |= self.get(&entry) != availability;
            self.known.insert(entry.id, Known { entry, round, availability, peaks });
        }
        // Work done in this window asks for a new round. The periodic one only
        // catches other windows and changed files, so it can be slow. In
        // between, only rows that scrolled into view are looked up.
        if !self.rows.is_empty() && self.refreshed.is_none_or(|at| at.elapsed() >= REFRESH) {
            self.refreshed = Some(Instant::now());
            self.round += 1;
        }
        let missing = self.missing().map(|entry| (entry.clone(), self.round)).collect();
        self.reader.want("playlist-cache-status", missing, || {
            |(entry, _): &(Entry, u64), _: &AtomicBool| {
                let video = entry.video.is_some_and(|spec| cache::cached(&entry.path, spec, cache_dir()));
                let peaks = entry
                    .audio
                    .and_then(|stream| waveform::load_cached(&entry.path, stream, cache_dir()).ok())
                    .map(Arc::new);
                (Availability { video, audio: peaks.is_some() }, peaks)
            }
        });
        changed
    }
}
