//! Album art for the music rows on screen in the playlist. Covers are read on
//! a worker thread, through the disk cache (`engine::cover::cached_album_art`,
//! in the thumbnail cache folder and pruned with it), and the ones shown
//! lately are kept in memory.
use super::thumbnails::Preview;
use super::worker::{Reader, Waker};
use crate::engine::{MediaSource, cover, thumbnails::Thumbnail};
use crate::playlist::PlaylistItem;
use crate::settings::cache_dir;
use gpui::ImageId;
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

/// Covers are stored at twice the playlist's picture height, for HiDPI screens.
const SIZE: u32 = 96;
/// Covers kept in memory, so scrolling back doesn't read them again.
const KEEP: usize = 256;

pub(super) struct AlbumArt {
    /// The files of the rows on screen and near it, most wanted first.
    rows: Vec<PathBuf>,
    /// Counts the times `rows` was set; covers are stamped with it.
    clock: u64,
    /// The cover (`None`: the file has none, and neither has its folder) and
    /// when a row last wanted it.
    covers: HashMap<PathBuf, (Option<Preview>, u64)>,
    reader: Reader<PathBuf, Option<Thumbnail>>,
    /// Covers were read, so the disk cache may have grown.
    finished: bool,
}

impl AlbumArt {
    pub(super) fn new(waker: Waker) -> Self {
        Self { rows: Vec::new(), clock: 0, covers: HashMap::new(), reader: Reader::new(waker), finished: false }
    }

    /// The file a music row's cover would come from.
    pub(super) fn path(item: &PlaylistItem) -> Option<&Path> {
        match &item.source {
            MediaSource::File(path) if item.video_stream.is_none() && item.audio_stream.is_some() => Some(path),
            _ => None,
        }
    }

    pub(super) fn get(&self, path: &Path) -> Option<&Preview> {
        self.covers.get(path).and_then(|(cover, _)| cover.as_ref())
    }

    /// The music rows on screen, then those near it. Returns covers to free.
    pub(super) fn set_rows(&mut self, rows: Vec<PathBuf>) -> Vec<ImageId> {
        self.clock += 1;
        for path in &rows {
            if let Some((_, seen)) = self.covers.get_mut(path) {
                *seen = self.clock;
            }
        }
        self.rows = rows;
        let mut retired = Vec::new();
        if self.covers.len() > KEEP {
            let mut by_age: Vec<(u64, PathBuf)> = self.covers.iter().map(|(p, (_, seen))| (*seen, p.clone())).collect();
            by_age.sort_unstable();
            for (_, path) in by_age.into_iter().take(self.covers.len() - KEEP) {
                if let Some((Some(cover), _)) = self.covers.remove(&path) {
                    retired.push(cover.image.id);
                }
            }
        }
        retired
    }

    fn missing(&self) -> impl Iterator<Item = &PathBuf> {
        self.rows.iter().filter(|path| !self.covers.contains_key(*path))
    }

    /// Whether rows wait for a cover.
    pub(super) fn is_waiting(&self) -> bool {
        self.missing().next().is_some()
    }

    /// Stops reading covers (the disk cache is being cleared). Rows still on
    /// screen ask again.
    pub(super) fn cancel(&mut self) {
        self.reader.cancel();
    }

    /// Forgets every cover (the setting was turned off). Returns covers to free.
    pub(super) fn clear(&mut self) -> Vec<ImageId> {
        self.reader.cancel();
        self.rows.clear();
        self.covers.drain().filter_map(|(_, (cover, _))| cover.map(|p| p.image.id)).collect()
    }

    /// Whether the disk cache may have changed since the last call.
    pub(super) fn take_finished(&mut self) -> bool {
        std::mem::take(&mut self.finished)
    }

    /// Takes in the covers read, and has the ones rows wait for read. Returns
    /// whether a row's picture changed.
    pub(super) fn update(&mut self, shown: bool) -> bool {
        if !shown {
            self.reader.cancel();
            self.rows.clear();
            return false;
        }
        let mut changed = false;
        for (path, image) in self.reader.take() {
            changed |= image.is_some();
            self.finished = true;
            self.covers.insert(path, (image.map(Preview::from_bgra), self.clock));
        }
        let missing = self.missing().cloned().collect();
        self.reader.want("album-art", missing, || {
            // Tracks of one album share a folder: look for its cover image once.
            let mut folders: HashMap<PathBuf, Option<PathBuf>> = HashMap::new();
            move |path, stop| {
                let dir = path.parent().map(Path::to_path_buf).unwrap_or_default();
                let folder = folders.entry(dir.clone()).or_insert_with(|| cover::folder_cover(&dir));
                cover::cached_album_art(path, folder.as_deref(), SIZE, cache_dir(), stop)
                    .map(|image| Thumbnail { time: 0.0, image }.into_bgra())
            }
        });
        changed
    }
}
