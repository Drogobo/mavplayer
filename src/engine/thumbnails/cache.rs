//! The disk cache of thumbnail sets: JPEGs with an index, so that one picture
//! can be read without the others.
use super::{GenerationProgress, Thumbnail, ThumbnailSpec, generate};
use crate::engine::EngineConfig;
use crate::engine::disk_cache::{self, SourceId, THUMBNAILS};
use image::ImageFormat;
use serde::Serialize;
use std::fs;
use std::io::{BufReader, Cursor, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

const MAX_BYTES: u64 = 80 * 1024 * 1024;

#[derive(Debug, PartialEq, Serialize)]
struct Key {
    revision: u32,
    #[serde(flatten)]
    source: SourceId,
    stream: usize,
    count: u32,
    width: u32,
    height: u32,
}

impl Key {
    fn new(path: &Path, spec: ThumbnailSpec) -> anyhow::Result<Self> {
        let ThumbnailSpec { stream, count, width, height } = spec;
        Ok(Self { revision: 3, source: SourceId::of(path)?, stream, count, width, height })
    }

    fn file(&self, directory: &Path) -> anyhow::Result<PathBuf> {
        Ok(THUMBNAILS.file(directory, &serde_json::to_vec(self)?))
    }
}

pub struct GenerationControl<'a> {
    pub stop: &'a AtomicBool,
    pub generating: &'a AtomicBool,
    pub progress: &'a GenerationProgress,
}

/// Blocking operation: call on a dedicated worker. Cache errors do not prevent
/// playback or extraction. A changed source is never published to the cache.
pub fn load_or_generate(
    path: &Path,
    cfg: &EngineConfig,
    spec: ThumbnailSpec,
    directory: &Path,
    force: bool,
    control: GenerationControl<'_>,
) -> anyhow::Result<Vec<Thumbnail>> {
    let GenerationControl { stop, generating, progress } = control;
    spec.validate()?;
    super::cancelled(stop)?;
    let key = Key::new(path, spec).ok();
    if !force && let Ok(thumbnails) = load_cached(path, spec, directory, None) {
        super::cancelled(stop)?;
        return Ok(thumbnails);
    }
    generating.store(true, Ordering::Relaxed);
    let thumbnails = generate(path, cfg, spec, stop, progress)?;
    super::cancelled(stop)?;
    if let Some(key) = &key {
        anyhow::ensure!(Key::new(path, spec).ok().as_ref() == Some(key), "source changed during thumbnail generation");
        if let Err(err) = key.file(directory).and_then(|file| save(&file, key, &thumbnails, stop)) {
            log::debug!("thumbnail cache: {err}");
        }
    }
    super::cancelled(stop)?;
    Ok(thumbnails)
}

fn read_u32(r: &mut impl Read) -> anyhow::Result<u32> {
    let mut b = [0; 4];
    r.read_exact(&mut b)?;
    Ok(u32::from_le_bytes(b))
}

fn read_blob(r: &mut impl Read, max: u32) -> anyhow::Result<Vec<u8>> {
    let len = read_u32(r)?;
    anyhow::ensure!(len <= max, "invalid cache record size");
    let mut bytes = vec![0; len as usize];
    r.read_exact(&mut bytes)?;
    Ok(bytes)
}

/// A cache-only lookup: never opens the media with FFmpeg. A representative
/// lookup decodes only the nearest JPEG, not the entire set.
pub fn load_cached(
    path: &Path,
    spec: ThumbnailSpec,
    directory: &Path,
    target: Option<f64>,
) -> anyhow::Result<Vec<Thumbnail>> {
    spec.validate()?;
    let key = Key::new(path, spec)?;
    let file = key.file(directory)?;
    let result = load_selected(&file, &key, target)?;
    anyhow::ensure!(Key::new(path, spec)? == key, "source changed during cache read");
    disk_cache::touch(&file);
    Ok(result)
}

/// Whether there is an entry, without decoding any JPEGs. Asking counts as
/// using it.
pub fn cached(path: &Path, spec: ThumbnailSpec, directory: &Path) -> bool {
    (|| -> anyhow::Result<()> {
        spec.validate()?;
        let key = Key::new(path, spec)?;
        let file = key.file(directory)?;
        read_index(&mut BufReader::new(fs::File::open(&file)?), &key)?;
        disk_cache::touch(&file);
        Ok(())
    })()
    .is_ok()
}

fn decode_jpeg(jpeg: Vec<u8>, key: &Key, time: f64) -> anyhow::Result<Thumbnail> {
    let mut reader = image::ImageReader::with_format(Cursor::new(jpeg), ImageFormat::Jpeg);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(key.width);
    limits.max_image_height = Some(key.height);
    limits.max_alloc = Some(16 * 1024 * 1024);
    reader.limits(limits);
    let image = reader.decode()?.into_rgba8();
    anyhow::ensure!(image.width() <= key.width && image.height() <= key.height, "invalid cached dimensions");
    Ok(Thumbnail { time, image })
}

#[derive(Clone, Copy)]
struct IndexEntry {
    time: f64,
    offset: u64,
    size: u32,
}

fn read_index(r: &mut BufReader<fs::File>, key: &Key) -> anyhow::Result<Vec<IndexEntry>> {
    let file_len = r.get_ref().metadata()?.len();
    anyhow::ensure!(file_len <= MAX_BYTES, "oversized cache file");
    let mut magic = [0; 8];
    r.read_exact(&mut magic)?;
    anyhow::ensure!(&magic == THUMBNAILS.magic, "unsupported cache format");
    anyhow::ensure!(read_blob(r, 1024 * 1024)? == serde_json::to_vec(key)?, "stale cache");
    let count = read_u32(r)?;
    anyhow::ensure!(count > 0 && count <= super::MAX_THUMBNAILS, "invalid cache count");
    let mut index: Vec<IndexEntry> = Vec::with_capacity(count as usize);
    let mut end = r.stream_position()? + u64::from(count) * 20;
    for _ in 0..count {
        let mut b = [0; 8];
        r.read_exact(&mut b)?;
        let time = f64::from_le_bytes(b);
        anyhow::ensure!(
            time.is_finite() && time >= 0.0 && index.last().is_none_or(|p| p.time < time),
            "invalid cached timestamp"
        );
        r.read_exact(&mut b)?;
        let offset = u64::from_le_bytes(b);
        let size = read_u32(r)?;
        anyhow::ensure!(
            size > 0
                && size <= 2 * 1024 * 1024
                && offset >= end
                && offset.checked_add(u64::from(size)).is_some_and(|e| e <= file_len),
            "invalid cache index"
        );
        end = offset + u64::from(size);
        index.push(IndexEntry { time, offset, size });
    }
    Ok(index)
}

fn jpeg_at(r: &mut BufReader<fs::File>, entry: IndexEntry) -> anyhow::Result<Vec<u8>> {
    r.seek(SeekFrom::Start(entry.offset))?;
    let mut jpeg = vec![0; entry.size as usize];
    r.read_exact(&mut jpeg)?;
    Ok(jpeg)
}

fn nearest_index(index: &[IndexEntry], target: f64) -> usize {
    let i = index.partition_point(|e| e.time < target);
    if i == 0 {
        0
    } else if i == index.len() || target - index[i - 1].time <= index[i].time - target {
        i - 1
    } else {
        i
    }
}

fn load_selected(file: &Path, key: &Key, target: Option<f64>) -> anyhow::Result<Vec<Thumbnail>> {
    let mut r = BufReader::new(fs::File::open(file)?);
    let index = read_index(&mut r, key)?;
    let result = if let Some(target) = target {
        let e = index[nearest_index(&index, target)];
        vec![decode_jpeg(jpeg_at(&mut r, e)?, key, e.time)?]
    } else {
        index.iter().map(|e| decode_jpeg(jpeg_at(&mut r, *e)?, key, e.time)).collect::<anyhow::Result<Vec<_>>>()?
    };
    Ok(result)
}

/// Deliver the requested image first, then the rest, without reopening the file.
/// The desired time can change while prefetching; the next image follows it.
pub fn stream_cached(
    path: &Path,
    spec: ThumbnailSpec,
    directory: &Path,
    desired: &AtomicU64,
    stop: &AtomicBool,
    mut publish: impl FnMut(Thumbnail) -> bool,
) -> anyhow::Result<()> {
    spec.validate()?;
    let key = Key::new(path, spec)?;
    let file = key.file(directory)?;
    let mut r = BufReader::new(fs::File::open(&file)?);
    let index = read_index(&mut r, &key)?;
    let mut done = vec![false; index.len()];
    for n in 0..index.len() {
        super::cancelled(stop)?;
        let target = nearest_index(&index, f64::from_bits(desired.load(Ordering::Relaxed)));
        let i = (0..index.len()).filter(|i| !done[*i]).min_by_key(|i| i.abs_diff(target)).expect("remaining thumbnail");
        let e = index[i];
        let thumb = decode_jpeg(jpeg_at(&mut r, e)?, &key, e.time)?;
        if n == 0 {
            anyhow::ensure!(Key::new(path, spec)? == key, "source changed during cache read");
        }
        if !publish(thumb) {
            return Ok(());
        }
        done[i] = true;
    }
    anyhow::ensure!(Key::new(path, spec)? == key, "source changed during cache read");
    disk_cache::touch(&file);
    Ok(())
}

fn write_blob(w: &mut impl Write, bytes: &[u8]) -> anyhow::Result<()> {
    w.write_all(&u32::try_from(bytes.len())?.to_le_bytes())?;
    w.write_all(bytes)?;
    Ok(())
}

fn save(file: &Path, key: &Key, thumbnails: &[Thumbnail], stop: &AtomicBool) -> anyhow::Result<()> {
    let mut records = Vec::with_capacity(thumbnails.len());
    for thumb in thumbnails {
        super::cancelled(stop)?;
        let rgb = image::DynamicImage::ImageRgba8(thumb.image.clone()).into_rgb8();
        let mut jpeg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 85).encode_image(&rgb)?;
        records.push((thumb.time, jpeg));
    }
    write_indexed(file, key, &records, stop)
}

fn write_indexed(file: &Path, key: &Key, records: &[(f64, Vec<u8>)], stop: &AtomicBool) -> anyhow::Result<()> {
    let metadata = serde_json::to_vec(key)?;
    let mut offset = 16 + metadata.len() as u64 + records.len() as u64 * 20;
    anyhow::ensure!(
        offset + records.iter().map(|(_, jpeg)| jpeg.len() as u64).sum::<u64>() <= MAX_BYTES,
        "cache entry too large"
    );
    disk_cache::publish(file, stop, |w| {
        w.write_all(THUMBNAILS.magic)?;
        write_blob(w, &metadata)?;
        w.write_all(&u32::try_from(records.len())?.to_le_bytes())?;
        for (time, jpeg) in records {
            w.write_all(&time.to_le_bytes())?;
            w.write_all(&offset.to_le_bytes())?;
            w.write_all(&u32::try_from(jpeg.len())?.to_le_bytes())?;
            offset += jpeg.len() as u64;
        }
        for (_, jpeg) in records {
            super::cancelled(stop)?;
            w.write_all(jpeg)?;
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::disk_cache::tests::in_scratch;

    fn pictures() -> Vec<Thumbnail> {
        let image = image::RgbaImage::from_pixel(8, 8, image::Rgba([30, 50, 70, 255]));
        [0., 10., 20.].map(|time| Thumbnail { time, image: image.clone() }).into()
    }

    #[test]
    fn cache_only_lookup_selects_representative_and_rejects_changed_source() -> anyhow::Result<()> {
        in_scratch(|root| {
            let source = root.join("test.mp4");
            fs::write(&source, b"test media fingerprint")?;
            let spec = ThumbnailSpec { stream: 0, count: 20, width: 8, height: 8 };
            let key = Key::new(&source, spec)?;
            save(&key.file(root)?, &key, &pictures(), &AtomicBool::new(false))?;
            assert!(cached(&source, spec, root));
            let representative = load_cached(&source, spec, root, Some(8.))?;
            assert_eq!(representative.len(), 1);
            assert_eq!(representative[0].time, 10.);
            assert_eq!(load_cached(&source, spec, root, Some(0.))?[0].time, 0.);
            assert_eq!(load_cached(&source, spec, root, Some(19.))?[0].time, 20.);
            assert_eq!(load_cached(&source, spec, root, None)?.len(), 3);
            fs::write(&source, b"new contents of a different size")?;
            assert!(!cached(&source, spec, root));
            assert!(load_cached(&source, spec, root, None).is_err());
            Ok(())
        })
    }

    #[test]
    fn indexed_cache_streams_requested_image_first_and_rejects_invalid_index() -> anyhow::Result<()> {
        in_scratch(|root| {
            let source = root.join("test.mp4");
            fs::write(&source, b"media")?;
            let spec = ThumbnailSpec { stream: 0, count: 20, width: 8, height: 8 };
            let key = Key::new(&source, spec)?;
            let file = key.file(root)?;
            let stop = AtomicBool::new(false);
            save(&file, &key, &pictures(), &stop)?;
            let desired = AtomicU64::new(19.0f64.to_bits());
            let mut times = Vec::new();
            stream_cached(&source, spec, root, &desired, &stop, |thumb| {
                times.push(thumb.time);
                desired.store(0.0f64.to_bits(), Ordering::Relaxed);
                true
            })?;
            assert_eq!(times, vec![20., 0., 10.]);
            let mut r = BufReader::new(fs::File::open(&file)?);
            let index = read_index(&mut r, &key)?;
            assert_eq!(index.len(), 3);
            let index_offset = 16 + serde_json::to_vec(&key)?.len() as u64;
            drop(r);
            let mut w = fs::OpenOptions::new().write(true).open(&file)?;
            w.seek(SeekFrom::Start(index_offset + 8))?;
            w.write_all(&u64::MAX.to_le_bytes())?;
            drop(w);
            assert!(load_cached(&source, spec, root, Some(10.)).is_err());
            Ok(())
        })
    }
}
