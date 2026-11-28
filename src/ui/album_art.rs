//! Album art for the music rows on screen in the playlist. Covers are read on
//! a worker thread, through the disk cache (`engine::cover::cached_album_art`,
//! in the thumbnail cache folder and pruned with it), and the ones shown
//! lately are kept in memory.
use super::thumbnails::Preview;
use crate::engine::{MediaSource, cover, thumbnails::Thumbnail};
use crate::playlist::PlaylistItem;
use gpui::ImageId;
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{Receiver, TryRecvError},
    },
};

/// Covers are stored at twice the playlist's picture height, for HiDPI screens.
const SIZE: u32 = 96;
/// Covers kept in memory, so scrolling back doesn't read them again.
const KEEP: usize = 256;
/// A row asked for its cover within this many list renders is still on screen.
/// (`uniform_list` also renders row 0 alone to measure it, so one call isn't
/// the whole screen.)
const RECENT: u64 = 8;

struct Worker {
    results: Receiver<(PathBuf, Option<Thumbnail>)>,
    stop: Arc<AtomicBool>,
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

#[derive(Default)]
pub(super) struct AlbumArt {
    /// Counts `note_visible` calls; rows are stamped with it.
    clock: u64,
    /// The cover (`None`: the file has none, and neither has its folder) and
    /// when a row last showed it.
    covers: HashMap<PathBuf, (Option<Preview>, u64)>,
    /// Rows waiting for their cover, and when they asked.
    wanted: HashMap<PathBuf, u64>,
    worker: Option<Worker>,
    /// A worker finished, so the disk cache may have grown.
    finished: bool,
}

impl AlbumArt {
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

    /// The music rows the playlist is drawing. Returns covers to free.
    pub(super) fn note_visible(&mut self, rows: Vec<PathBuf>) -> Vec<ImageId> {
        self.clock += 1;
        for path in rows {
            match self.covers.get_mut(&path) {
                Some((_, seen)) => *seen = self.clock,
                None => {
                    self.wanted.insert(path, self.clock);
                }
            }
        }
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

    /// Stops reading covers (the disk cache is being cleared). Rows still on
    /// screen ask again.
    pub(super) fn cancel(&mut self) {
        self.worker = None;
    }

    /// Forgets every cover (the setting was turned off). Returns covers to free.
    pub(super) fn clear(&mut self) -> Vec<ImageId> {
        self.worker = None;
        self.wanted.clear();
        self.covers.drain().filter_map(|(_, (cover, _))| cover.map(|p| p.image.id)).collect()
    }

    /// Whether the disk cache may have changed since the last call.
    pub(super) fn take_finished(&mut self) -> bool {
        std::mem::take(&mut self.finished)
    }

    /// Takes in finished covers and starts reading the ones rows are waiting
    /// for (`directory`: the cache folder). Returns whether a row's picture
    /// changed.
    pub(super) fn update(&mut self, shown: bool, directory: &Path) -> bool {
        if !shown {
            self.worker = None;
            self.wanted.clear();
            return false;
        }
        let mut changed = false;
        if let Some(worker) = &self.worker {
            loop {
                match worker.results.try_recv() {
                    Ok((path, image)) => {
                        changed |= image.is_some();
                        self.wanted.remove(&path);
                        let cover = image.map(|t| Preview::from_bgra(to_bgra(t)));
                        self.covers.insert(path, (cover, self.clock));
                    }
                    Err(TryRecvError::Empty) => return changed,
                    Err(TryRecvError::Disconnected) => break,
                }
            }
            self.worker = None;
            self.finished = true;
        }
        // Rows scrolled away before their turn don't need a cover any more.
        let since = self.clock.saturating_sub(RECENT);
        self.wanted.retain(|_, asked| *asked >= since);
        if self.wanted.is_empty() {
            return changed;
        }
        let mut missing: Vec<(u64, PathBuf)> = self.wanted.iter().map(|(p, asked)| (*asked, p.clone())).collect();
        // Most recently asked first: what is on screen now.
        missing.sort_unstable_by(|a, b| b.cmp(a));
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, results) = std::sync::mpsc::channel();
        let flag = stop.clone();
        let directory = directory.to_path_buf();
        let spawned = std::thread::Builder::new().name("album-art".into()).spawn(move || {
            // Tracks of one album share a folder: look for its cover image once.
            let mut folders: HashMap<PathBuf, Option<PathBuf>> = HashMap::new();
            for (_, path) in missing {
                if flag.load(Ordering::Relaxed) {
                    break;
                }
                let dir = path.parent().map(Path::to_path_buf).unwrap_or_default();
                let folder = folders.entry(dir.clone()).or_insert_with(|| cover::folder_cover(&dir));
                let image = cover::cached_album_art(&path, folder.as_deref(), SIZE, &directory, &flag)
                    .map(|image| Thumbnail { time: 0.0, image });
                if tx.send((path, image)).is_err() {
                    break;
                }
            }
        });
        match spawned {
            Ok(_) => self.worker = Some(Worker { results, stop }),
            Err(err) => log::debug!("could not start the album art reader: {err}"),
        }
        changed
    }
}

fn to_bgra(mut thumb: Thumbnail) -> Thumbnail {
    let pixels: &mut [u8] = thumb.image.as_mut();
    for pixel in pixels.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
    thumb
}
