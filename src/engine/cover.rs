//! Album art for music files: the picture embedded in the file (FFmpeg shows
//! it as an `attached_pic` stream), or else a cover image in the same folder.

use super::av::ff;
use super::disk_cache::{self, COVERS, KeyPath, SourceId};
use super::{EngineConfig, MediaSource, demux};
use image::{ImageFormat, RgbaImage};
use serde::Serialize;
use std::ffi::c_int;
use std::fs;
use std::io::{Cursor, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::SystemTime;

/// Folder images, most likely to be the front cover first.
const FOLDER_NAMES: &[&str] = &["cover", "folder", "front", "album", "albumart", "albumartsmall"];
const FOLDER_EXTENSIONS: &[&str] = &["jpg", "jpeg", "png"];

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
    let Ok(key) = Key::new(path, folder, max) else {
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
    #[serde(flatten)]
    source: SourceId,
    folder: Option<(KeyPath, u64, SystemTime)>,
    max: u32,
}

impl Key {
    fn new(path: &Path, folder: Option<&Path>, max: u32) -> anyhow::Result<Self> {
        let folder = match folder {
            Some(f) => {
                let meta = f.metadata()?;
                Some((KeyPath(f.to_path_buf()), meta.len(), meta.modified()?))
            }
            None => None,
        };
        Ok(Self { source: SourceId::of(path)?, folder, max })
    }
}

/// Entry layout: magic, key length (u32 LE), key JSON, then either nothing
/// (the file has no cover) or a JPEG.
fn load(directory: &Path, key: &Key) -> anyhow::Result<Option<RgbaImage>> {
    let bytes = serde_json::to_vec(key)?;
    let file = COVERS.file(directory, &bytes);
    let mut data = Vec::new();
    fs::File::open(&file)?.take(4 * 1024 * 1024).read_to_end(&mut data)?;
    anyhow::ensure!(data.len() >= 12 && &data[..8] == COVERS.magic, "invalid album art entry");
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
    disk_cache::touch(&file);
    Ok(image)
}

fn save(directory: &Path, key: &Key, image: Option<&RgbaImage>, stop: &AtomicBool) -> anyhow::Result<()> {
    let bytes = serde_json::to_vec(key)?;
    let mut entry = Vec::with_capacity(16 * 1024);
    entry.extend_from_slice(COVERS.magic);
    entry.extend_from_slice(&u32::try_from(bytes.len())?.to_le_bytes());
    entry.extend_from_slice(&bytes);
    if let Some(image) = image {
        let rgb = image::DynamicImage::ImageRgba8(image.clone()).into_rgb8();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut entry, 90).encode_image(&rgb)?;
    }
    disk_cache::publish(&COVERS.file(directory, &bytes), stop, |w| Ok(w.write_all(&entry)?))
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
            let policy = disk_cache::Policy { directory: cache.clone(), days: 0, mb: 0 };
            assert_eq!(disk_cache::maintain(&policy, false)?.count, 2);
            // A cancelled read writes nothing.
            stop.store(true, std::sync::atomic::Ordering::Relaxed);
            cached_album_art(&track, Some(&cover), 96, &cache, &stop);
            assert_eq!(disk_cache::maintain(&policy, false)?.count, 2);
            assert_eq!(disk_cache::maintain(&policy, true)?.count, 0);
            Ok(())
        })();
        let _ = fs::remove_dir_all(&root);
        result
    }
}
