//! What the caches on disk share. Thumbnails, waveforms, timeline barcodes
//! and album art each keep one file per entry, in a folder of their own
//! inside the cache folder: this names, writes, dates and prunes them. What is
//! in a file is up to each cache, but it starts with the kind's magic bytes
//! and holds the whole key, which every read checks.

use anyhow::Context;
use serde::{Serialize, Serializer};
use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

/// One kind of entry. Changing either makes every existing entry unused.
pub struct Kind {
    folder: &'static str,
    pub magic: &'static [u8; 8],
}

pub const THUMBNAILS: Kind = Kind { folder: "v3", magic: b"MAVTHM03" };
pub const WAVEFORMS: Kind = Kind { folder: "waveform-v1", magic: b"MAVWAV01" };
pub const BARCODES: Kind = Kind { folder: "barcode-v1", magic: b"MAVBAR01" };
pub const COVERS: Kind = Kind { folder: "cover-v1", magic: b"MAVART01" };
/// All of them, for `maintain`.
const KINDS: [&Kind; 4] = [&THUMBNAILS, &WAVEFORMS, &BARCODES, &COVERS];

/// Held while entries are published or removed, so that nothing cancelled
/// comes back after the cache was cleared.
static LOCK: Mutex<()> = Mutex::new(());
static TEMP_ID: AtomicU64 = AtomicU64::new(0);
const TEMP_PREFIX: &str = ".tmp-";
/// A temporary file this old was left by a process that ended while writing.
const TEMP_EXPIRES: Duration = Duration::from_secs(3600);
/// Entries used again within this time aren't dated anew.
const TOUCH_INTERVAL: Duration = Duration::from_secs(3600);

impl Kind {
    /// The file of the entry for `key`.
    pub fn file(&self, cache: &Path, key: &[u8]) -> PathBuf {
        cache.join(self.folder).join(format!("{:016x}.bin", fnv1a(key)))
    }
}

/// A hash that stays the same between versions and platforms.
pub fn fnv1a(bytes: &[u8]) -> u64 {
    fnv1a_more(0xcbf29ce484222325, bytes)
}

/// `hash` of what came before, continued with `bytes`.
pub fn fnv1a_more(hash: u64, bytes: &[u8]) -> u64 {
    bytes.iter().fold(hash, |h, b| (h ^ u64::from(*b)).wrapping_mul(0x100000001b3))
}

/// A file entries are made from, as it is now: once it changes, they are for
/// another key.
#[derive(Debug, PartialEq, Serialize)]
pub struct SourceId {
    pub path: KeyPath,
    size: u64,
    modified: SystemTime,
}

impl SourceId {
    pub fn of(path: &Path) -> anyhow::Result<Self> {
        let path = path.canonicalize()?;
        let meta = path.metadata()?;
        anyhow::ensure!(meta.is_file(), "not a regular file");
        Ok(Self { path: KeyPath(path), size: meta.len(), modified: meta.modified()? })
    }
}

/// A path in a key. Serde refuses names that aren't UTF-8: they are written
/// as their bytes instead.
#[derive(Debug, PartialEq)]
pub struct KeyPath(pub PathBuf);

impl Serialize for KeyPath {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.0.to_str() {
            Some(path) => serializer.serialize_str(path),
            None => serializer.collect_seq(self.0.as_os_str().as_encoded_bytes()),
        }
    }
}

/// Dates an entry that was used: the ones unused the longest are pruned first.
/// (The file system may not keep access times.)
pub fn touch(file: &Path) {
    let now = SystemTime::now();
    let recent = fs::metadata(file)
        .and_then(|meta| meta.modified())
        .is_ok_and(|at| now.duration_since(at).is_ok_and(|age| age < TOUCH_INTERVAL));
    if !recent && let Ok(handle) = OpenOptions::new().write(true).open(file) {
        let _ = handle.set_modified(now);
    }
}

fn ensure_running(stop: &AtomicBool) -> anyhow::Result<()> {
    anyhow::ensure!(!stop.load(Ordering::Relaxed), "cancelled");
    Ok(())
}

/// Writes an entry, all of it or nothing: readers never see half a file, and
/// nothing is left if `write` fails or `stop` is set meanwhile.
pub fn publish(
    file: &Path,
    stop: &AtomicBool,
    write: impl FnOnce(&mut BufWriter<File>) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    ensure_running(stop)?;
    let folder = file.parent().context("invalid cache path")?;
    create_private_dir(folder)?;
    let id = TEMP_ID.fetch_add(1, Ordering::Relaxed);
    let temp = folder.join(format!("{TEMP_PREFIX}{}-{id}", std::process::id()));
    // (Failing here leaves the file alone: another process has it.)
    let mut w = BufWriter::new(OpenOptions::new().write(true).create_new(true).open(&temp)?);
    let result = (|| {
        write(&mut w)?;
        w.flush()?;
        drop(w);
        ensure_running(stop)?;
        fs::rename(&temp, file)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

/// Creates a cache folder (and any missing parents) readable only by the
/// user: the entries hold pictures from their media and its full paths.
/// Folders that already exist keep their permissions.
fn create_private_dir(path: &Path) -> std::io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(path)
}

/// What to keep (0: no limit).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Policy {
    pub directory: PathBuf,
    pub days: u32,
    pub mb: u32,
}

#[derive(Clone, Copy, Default)]
pub struct Stats {
    pub bytes: u64,
    pub count: usize,
}

/// Removes entries `policy` doesn't keep (all of them with `clear`), and
/// returns what is left. Only ever touches files the caches wrote.
pub fn maintain(policy: &Policy, clear: bool) -> anyhow::Result<Stats> {
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let now = SystemTime::now();
    let age = |modified: SystemTime| now.duration_since(modified).unwrap_or_default();
    let mut entries = Vec::new();
    for kind in KINDS {
        let folder = policy.directory.join(kind.folder);
        match fs::symlink_metadata(&folder) {
            Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {}
            Ok(_) => continue,
            Err(err) if err.kind() == ErrorKind::NotFound => continue,
            Err(err) => return Err(err.into()),
        }
        for entry in fs::read_dir(folder)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(name) = name.to_str().filter(|_| entry.file_type().is_ok_and(|t| t.is_file())) else {
                continue;
            };
            if name.starts_with(TEMP_PREFIX) {
                if entry.metadata().and_then(|m| m.modified()).is_ok_and(|at| age(at) >= TEMP_EXPIRES) {
                    let _ = fs::remove_file(entry.path());
                }
                continue;
            }
            let hash = name.strip_suffix(".bin").unwrap_or_default();
            if hash.len() != 16 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
                continue;
            }
            let Ok(mut file) = File::open(entry.path()) else { continue };
            let mut magic = [0; 8];
            if file.read_exact(&mut magic).is_err() || &magic != kind.magic {
                continue;
            }
            let meta = file.metadata()?;
            entries.push((meta.modified()?, meta.len(), entry.path()));
        }
    }
    entries.sort_by_key(|e| e.0);
    let mut stats = Stats { bytes: entries.iter().map(|e| e.1).sum(), count: entries.len() };
    for (modified, bytes, path) in entries {
        let expired = policy.days != 0 && age(modified) >= Duration::from_secs(u64::from(policy.days) * 86400);
        let oversized = policy.mb != 0 && stats.bytes > u64::from(policy.mb) * 1024 * 1024;
        if clear || expired || oversized {
            match fs::remove_file(&path) {
                Ok(()) => {}
                Err(err) if err.kind() == ErrorKind::NotFound => {}
                Err(err) => return Err(err.into()),
            }
            stats.bytes = stats.bytes.saturating_sub(bytes);
            stats.count -= 1;
        }
    }
    Ok(stats)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Runs `test` in a scratch folder.
    pub(crate) fn in_scratch(test: impl FnOnce(&Path) -> anyhow::Result<()>) -> anyhow::Result<()> {
        let id = TEMP_ID.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("mavplayer-cache-test-{}-{id}", std::process::id()));
        fs::create_dir_all(&root)?;
        let result = test(&root);
        let _ = fs::remove_dir_all(root);
        result
    }

    fn age_by(file: &Path, seconds: u64) -> anyhow::Result<()> {
        let at = SystemTime::now() - Duration::from_secs(seconds);
        Ok(OpenOptions::new().write(true).open(file)?.set_modified(at)?)
    }

    #[test]
    fn cleanup_preserves_unrelated_files_and_expires_old_records() -> anyhow::Result<()> {
        in_scratch(|root| {
            let dir = root.join("v3");
            fs::create_dir_all(&dir)?;
            let old = dir.join("0000000000000001.bin");
            let recent = dir.join("0000000000000002.bin");
            let unrelated = dir.join("0000000000000003.bin");
            let (abandoned, being_written) = (dir.join(".tmp-1-1"), dir.join(".tmp-1-2"));
            fs::write(&old, THUMBNAILS.magic)?;
            fs::write(&recent, THUMBNAILS.magic)?;
            for file in [&unrelated, &abandoned, &being_written] {
                fs::write(file, b"unrelated")?;
            }
            age_by(&old, 8 * 86400)?;
            age_by(&abandoned, 2 * 3600)?;
            let policy = Policy { directory: root.to_path_buf(), days: 7, mb: 0 };
            assert_eq!(maintain(&policy, false)?.count, 1);
            assert!(!old.exists() && !abandoned.exists());
            assert!(recent.exists() && unrelated.exists() && being_written.exists());
            assert_eq!(maintain(&policy, true)?.count, 0);
            assert!(!recent.exists());
            assert!(unrelated.exists());
            Ok(())
        })
    }

    #[test]
    fn a_failed_or_cancelled_write_leaves_nothing() -> anyhow::Result<()> {
        in_scratch(|root| {
            let file = WAVEFORMS.file(root, b"key");
            let stop = AtomicBool::new(false);
            assert!(publish(&file, &stop, |_| anyhow::bail!("no")).is_err());
            let cancelled = publish(&file, &stop, |_| {
                stop.store(true, Ordering::Relaxed);
                Ok(())
            });
            assert!(cancelled.is_err());
            assert_eq!(fs::read_dir(file.parent().unwrap())?.count(), 0);
            stop.store(false, Ordering::Relaxed);
            publish(&file, &stop, |w| Ok(w.write_all(b"entry")?))?;
            assert_eq!(fs::read(&file)?, b"entry");
            Ok(())
        })
    }

    #[test]
    fn touching_dates_entries_that_werent_used_lately() -> anyhow::Result<()> {
        in_scratch(|root| {
            let file = root.join("entry");
            fs::write(&file, b"")?;
            age_by(&file, 86400)?;
            touch(&file);
            assert!(fs::metadata(&file)?.modified()?.elapsed()? < Duration::from_secs(60));
            Ok(())
        })
    }

    /// Entries are found by the hash of these bytes: another layout would
    /// orphan every cache there is.
    #[test]
    fn keys_keep_their_layout() -> anyhow::Result<()> {
        let modified = SystemTime::UNIX_EPOCH + Duration::new(5, 7);
        let id = |path: PathBuf| SourceId { path: KeyPath(path), size: 3, modified };
        assert_eq!(
            serde_json::to_string(&id("/a/ü.mp3".into()))?,
            r#"{"path":"/a/ü.mp3","size":3,"modified":{"secs_since_epoch":5,"nanos_since_epoch":7}}"#
        );
        assert_eq!(fnv1a(b"a"), 0xaf63dc4c8601ec8c);
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let latin1 = |name: &[u8]| id(PathBuf::from(std::ffi::OsStr::from_bytes(name)));
            let (a, b) = (serde_json::to_vec(&latin1(b"\xe4.mp3"))?, serde_json::to_vec(&latin1(b"\xe5.mp3"))?);
            assert_ne!(a, b);
        }
        Ok(())
    }
}
