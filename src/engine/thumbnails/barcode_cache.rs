//! Versioned, lossless cache of timeline barcode images (BGRA bytes).
use super::Thumbnail;
use crate::engine::disk_cache::{self, BARCODES, fnv1a, fnv1a_more};
use image::RgbaImage;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

/// Hash the actual analysis input, not cache timestamps (which change on reads).
/// Call on a worker; reuse the result for all modes of the same sample set.
pub fn fingerprint(samples: &[Thumbnail]) -> u64 {
    let mut h = fnv1a(&(samples.len() as u64).to_le_bytes());
    for sample in samples {
        h = fnv1a_more(h, &sample.time.to_bits().to_le_bytes());
        h = fnv1a_more(h, &sample.image.width().to_le_bytes());
        h = fnv1a_more(h, &sample.image.height().to_le_bytes());
        h = fnv1a_more(h, sample.image.as_raw());
    }
    h
}

pub struct Key {
    bytes: [u8; 25],
    width: u32,
    height: u32,
}

impl Key {
    pub fn new(samples: u64, duration: f64, mode: u8, width: u32, height: u32) -> Self {
        let mut bytes = [0; 25];
        bytes[..8].copy_from_slice(&samples.to_le_bytes());
        bytes[8..16].copy_from_slice(&duration.to_bits().to_le_bytes());
        bytes[16] = mode;
        bytes[17..21].copy_from_slice(&width.to_le_bytes());
        bytes[21..25].copy_from_slice(&height.to_le_bytes());
        Self { bytes, width, height }
    }

    fn file(&self, directory: &Path) -> PathBuf {
        BARCODES.file(directory, &self.bytes)
    }

    fn byte_len(&self) -> anyhow::Result<usize> {
        anyhow::ensure!(
            (1..=480).contains(&self.width) && (1..=32).contains(&self.height),
            "invalid barcode dimensions"
        );
        Ok((self.width * self.height * 4) as usize)
    }
}

pub fn load(directory: &Path, key: &Key) -> anyhow::Result<RgbaImage> {
    let file = key.file(directory);
    let mut r = fs::File::open(&file)?;
    let len = key.byte_len()?;
    anyhow::ensure!(r.metadata()?.len() == (8 + 25 + 8 + len) as u64, "invalid barcode length");
    let mut magic = [0; 8];
    r.read_exact(&mut magic)?;
    anyhow::ensure!(&magic == BARCODES.magic, "invalid barcode format");
    let mut stored = [0; 25];
    r.read_exact(&mut stored)?;
    anyhow::ensure!(stored == key.bytes, "stale barcode");
    let mut checksum = [0; 8];
    r.read_exact(&mut checksum)?;
    let mut pixels = vec![0; len];
    r.read_exact(&mut pixels)?;
    anyhow::ensure!(fnv1a(&pixels) == u64::from_le_bytes(checksum), "damaged barcode");
    let image =
        RgbaImage::from_raw(key.width, key.height, pixels).ok_or_else(|| anyhow::anyhow!("invalid barcode pixels"))?;
    disk_cache::touch(&file);
    Ok(image)
}

pub fn save(directory: &Path, key: &Key, image: &RgbaImage, stop: &AtomicBool) -> anyhow::Result<()> {
    anyhow::ensure!(
        image.dimensions() == (key.width, key.height) && image.as_raw().len() == key.byte_len()?,
        "invalid barcode image"
    );
    disk_cache::publish(&key.file(directory), stop, |w| {
        w.write_all(BARCODES.magic)?;
        w.write_all(&key.bytes)?;
        w.write_all(&fnv1a(image.as_raw()).to_le_bytes())?;
        w.write_all(image.as_raw())?;
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::disk_cache::{Policy, maintain, tests::in_scratch};
    use std::sync::atomic::Ordering;

    #[test]
    fn cache_roundtrip_invalidation_and_clear() -> anyhow::Result<()> {
        in_scratch(|root| {
            let stop = AtomicBool::new(false);
            let mut samples =
                [Thumbnail { time: 1.0, image: RgbaImage::from_pixel(2, 2, image::Rgba([1, 2, 3, 255])) }];
            let id = fingerprint(&samples);
            let key = Key::new(id, 10.0, 1, 480, 1);
            let image = RgbaImage::from_pixel(480, 1, image::Rgba([30, 20, 10, 255]));
            save(root, &key, &image, &stop)?;
            assert_eq!(load(root, &key)?, image);
            assert!(load(root, &Key::new(id, 11.0, 1, 480, 1)).is_err());
            assert!(load(root, &Key::new(id, 10.0, 2, 480, 1)).is_err());
            samples[0].image.put_pixel(0, 0, image::Rgba([9, 2, 3, 255]));
            assert_ne!(fingerprint(&samples), id);
            assert!(load(root, &Key::new(fingerprint(&samples), 10.0, 1, 480, 1)).is_err());
            samples[0].image.put_pixel(0, 0, image::Rgba([1, 2, 3, 255]));
            assert_eq!(fingerprint(&samples), id);
            samples[0].time = 2.0;
            assert_ne!(fingerprint(&samples), id);
            let policy = Policy { directory: root.to_path_buf(), days: 0, mb: 0 };
            assert_eq!(maintain(&policy, false)?.count, 1);
            let mut bytes = fs::read(key.file(root))?;
            *bytes.last_mut().unwrap() ^= 1;
            fs::write(key.file(root), bytes)?;
            assert!(load(root, &key).is_err());
            stop.store(true, Ordering::Relaxed);
            assert!(save(root, &key, &image, &stop).is_err());
            assert_eq!(maintain(&policy, true)?.count, 0);
            assert!(load(root, &key).is_err());
            Ok(())
        })
    }
}
