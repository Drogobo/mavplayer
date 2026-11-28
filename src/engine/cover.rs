//! Album art for music files: the picture embedded in the file (FFmpeg shows
//! it as an `attached_pic` stream), or else a cover image in the same folder.

use super::av::ff;
use super::thumbnails::cache::{CACHE_LOCK, create_private_dir};
use super::{EngineConfig, MediaSource, demux};
use image::{ImageFormat, RgbaImage};
use serde::Serialize;
use std::ffi::c_int;
use std::fs::{self, OpenOptions};
use std::io::{Cursor, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::SystemTime;

/// Folder images, most likely to be the front cover first.
const FOLDER_NAMES: &[&str] = &["cover", "folder", "front", "album", "albumart", "albumartsmall"];
const FOLDER_EXTENSIONS: &[&str] = &["jpg", "jpeg", "png"];

pub(crate) const MAGIC: &[u8; 8] = b"MAVART01";
/// The cache folder for covers, inside the thumbnail cache (and pruned with it).
pub(crate) const DIRECTORY: &str = "cover-v1";
static TEMP_ID: AtomicU64 = AtomicU64::new(0);

/// [`album_art`] through the disk cache in `directory`: a file read before
/// (and not changed since, nor its folder's cover) isn't opened again. Files
/// without a cover are remembered too. Call on a worker thread. `stop` keeps a
/// cancelled read from writing to the cache (a "Clear cache" may be running).
pub fn cached_album_art(
    path: &Path,
    folder: Option<&Path>,
    max: u32,
    directory: &Path,
    stop: &AtomicBool,
) -> Option<RgbaImage> {
    let Some(key) = Key::new(path, folder, max) else {
        return album_art(path, folder, max);
    };
    match load(directory, &key) {
        Ok(image) => return image,
        Err(err) if err.downcast_ref::<std::io::Error>().is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) => {}
        Err(err) => log::debug!("album art cache: {err}"),
    }
    let image = album_art(path, folder, max);
    if let Err(err) = save(directory, &key, image.as_ref(), stop) {
        log::debug!("album art cache: {err}");
    }
    image
}

/// What a cached cover was made from: a change to the file or to its folder's
/// cover image makes a new entry.
#[derive(Serialize)]
struct Key {
    path: PathBuf,
    size: u64,
    modified: SystemTime,
    folder: Option<(PathBuf, u64, SystemTime)>,
    max: u32,
}

impl Key {
    fn new(path: &Path, folder: Option<&Path>, max: u32) -> Option<Self> {
        let path = path.canonicalize().ok()?;
        let meta = path.metadata().ok()?;
        let folder = match folder {
            Some(f) => {
                let meta = f.metadata().ok()?;
                Some((f.to_path_buf(), meta.len(), meta.modified().ok()?))
            }
            None => None,
        };
        Some(Self { path, size: meta.len(), modified: meta.modified().ok()?, folder, max })
    }

    fn bytes(&self) -> Vec<u8> {
        serde_json::to_vec(self).unwrap_or_default()
    }

    fn file(&self, directory: &Path, bytes: &[u8]) -> PathBuf {
        let hash = bytes.iter().fold(0xcbf29ce484222325u64, |h, b| (h ^ u64::from(*b)).wrapping_mul(0x100000001b3));
        directory.join(DIRECTORY).join(format!("{hash:016x}.bin"))
    }
}

/// Entry layout: magic, key length (u32 LE), key JSON, then either nothing
/// (the file has no cover) or a JPEG.
fn load(directory: &Path, key: &Key) -> anyhow::Result<Option<RgbaImage>> {
    let bytes = key.bytes();
    let file = key.file(directory, &bytes);
    let mut data = Vec::new();
    fs::File::open(&file)?.take(4 * 1024 * 1024).read_to_end(&mut data)?;
    anyhow::ensure!(data.len() >= 12 && &data[..8] == MAGIC, "invalid album art entry");
    let len = u32::from_le_bytes(data[8..12].try_into()?) as usize;
    anyhow::ensure!(data.get(12..12 + len) == Some(&bytes[..]), "stale album art entry");
    let jpeg = &data[12 + len..];
    let image = if jpeg.is_empty() {
        None
    } else {
        let mut reader = image::ImageReader::with_format(Cursor::new(jpeg), ImageFormat::Jpeg);
        let mut limits = image::Limits::default();
        limits.max_image_width = Some(key.max);
        limits.max_image_height = Some(key.max);
        reader.limits(limits);
        Some(reader.decode()?.into_rgba8())
    };
    // Recently shown covers are the last to be pruned.
    if let Ok(handle) = OpenOptions::new().write(true).open(&file) {
        let _ = handle.set_modified(SystemTime::now());
    }
    Ok(image)
}

fn save(directory: &Path, key: &Key, image: Option<&RgbaImage>, stop: &AtomicBool) -> anyhow::Result<()> {
    let bytes = key.bytes();
    let mut entry = Vec::with_capacity(16 * 1024);
    entry.extend_from_slice(MAGIC);
    entry.extend_from_slice(&u32::try_from(bytes.len())?.to_le_bytes());
    entry.extend_from_slice(&bytes);
    if let Some(image) = image {
        let rgb = image::DynamicImage::ImageRgba8(image.clone()).into_rgb8();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut entry, 90).encode_image(&rgb)?;
    }
    let _guard = CACHE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    anyhow::ensure!(!stop.load(Ordering::Relaxed), "cancelled");
    let parent = directory.join(DIRECTORY);
    create_private_dir(&parent)?;
    let temp = parent.join(format!(".tmp-{}-{}", std::process::id(), TEMP_ID.fetch_add(1, Ordering::Relaxed)));
    let result = (|| -> anyhow::Result<()> {
        let mut w = OpenOptions::new().write(true).create_new(true).open(&temp)?;
        w.write_all(&entry)?;
        drop(w);
        fs::rename(&temp, key.file(directory, &bytes))?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

/// The cover of `path`, scaled to fit in `max` × `max`. Call on a worker
/// thread: it opens the file. `folder` is where to look for a cover image when
/// the file has none (see [`folder_cover`]).
pub fn album_art(path: &Path, folder: Option<&Path>, max: u32) -> Option<RgbaImage> {
    let image = embedded(path).or_else(|| folder.and_then(|f| image::open(f).ok()))?;
    // Never enlarged here: the playlist scales a small cover when drawing it.
    let image = if image.width() > max || image.height() > max { image.thumbnail(max, max) } else { image };
    Some(image.to_rgba8())
}

/// The cover image in a folder, if any (`cover.jpg`, `folder.png`, …, in any case).
pub fn folder_cover(dir: &Path) -> Option<PathBuf> {
    let mut found: Vec<(usize, PathBuf)> = std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter_map(|e| {
            let p = e.path();
            let stem = p.file_stem()?.to_str()?.to_ascii_lowercase();
            let ext = p.extension()?.to_str()?.to_ascii_lowercase();
            let rank = FOLDER_NAMES.iter().position(|n| *n == stem)?;
            FOLDER_EXTENSIONS.contains(&ext.as_str()).then_some((rank, p))
        })
        .collect();
    found.sort();
    found.into_iter().next().map(|(_, p)| p)
}

fn embedded(path: &Path) -> Option<image::DynamicImage> {
    let source = MediaSource::File(path.to_path_buf());
    let ic = demux::open_input(&source, &EngineConfig::default(), None).ok()?;
    for i in 0..ic.nb_streams() {
        // SAFETY: the stream belongs to `ic`, which outlives this borrow; the
        // packet's data is owned by the stream until the context is closed.
        let data = unsafe {
            let st = ic.stream(i);
            if (*st).disposition & ff::AV_DISPOSITION_ATTACHED_PIC as c_int == 0 {
                continue;
            }
            let pkt = &(*st).attached_pic;
            if pkt.data.is_null() || pkt.size <= 0 {
                continue;
            }
            std::slice::from_raw_parts(pkt.data, pkt.size as usize)
        };
        if let Ok(image) = image::load_from_memory(data) {
            return Some(image);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folder_covers_are_found_in_any_case_and_ranked() {
        let dir = std::env::temp_dir().join(format!("mavplayer-cover-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(folder_cover(&dir), None);
        std::fs::write(dir.join("Folder.JPG"), b"").unwrap();
        std::fs::write(dir.join("notes.jpg"), b"").unwrap();
        assert_eq!(folder_cover(&dir), Some(dir.join("Folder.JPG")));
        std::fs::write(dir.join("cover.png"), b"").unwrap();
        assert_eq!(folder_cover(&dir), Some(dir.join("cover.png")));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn cache_keeps_covers_and_misses_and_notices_changes() -> anyhow::Result<()> {
        let root = std::env::temp_dir().join(format!("mavplayer-cover-cache-{}", std::process::id()));
        fs::create_dir_all(&root)?;
        let result = (|| -> anyhow::Result<()> {
            let track = root.join("track.flac");
            fs::write(&track, b"not really audio")?;
            let cover = root.join("cover.png");
            RgbaImage::from_pixel(200, 100, image::Rgba([200, 40, 40, 255])).save(&cover)?;
            let stop = AtomicBool::new(false);
            let cache = root.join("cache");
            // The folder cover, shrunk to fit, and stored.
            let image = cached_album_art(&track, Some(&cover), 96, &cache, &stop).unwrap();
            assert_eq!(image.dimensions(), (96, 48));
            let key = Key::new(&track, Some(&cover), 96).unwrap();
            let pixel = load(&cache, &key)?.unwrap().get_pixel(10, 10).0;
            assert!(pixel[0] > 180 && pixel[1] < 70, "{pixel:?}");
            // No cover is remembered as such.
            assert!(cached_album_art(&track, None, 96, &cache, &stop).is_none());
            assert!(load(&cache, &Key::new(&track, None, 96).unwrap())?.is_none());
            // A changed file is a different entry.
            fs::write(&track, b"different, longer contents")?;
            assert!(load(&cache, &Key::new(&track, Some(&cover), 96).unwrap()).is_err());
            let policy = super::super::thumbnails::cache::Policy { directory: cache.clone(), days: 0, mb: 0 };
            assert_eq!(super::super::thumbnails::cache::maintain(&policy, false)?.count, 2);
            // A cancelled read writes nothing.
            stop.store(true, Ordering::Relaxed);
            cached_album_art(&track, Some(&cover), 96, &cache, &stop);
            assert_eq!(super::super::thumbnails::cache::maintain(&policy, false)?.count, 2);
            assert_eq!(super::super::thumbnails::cache::maintain(&policy, true)?.count, 0);
            Ok(())
        })();
        let _ = fs::remove_dir_all(&root);
        result
    }
}
