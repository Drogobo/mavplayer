//! The play queue: ordering, shuffle/repeat, folder expansion and
//! M3U / PLS import & export.

pub(crate) mod session;

use crate::engine::MediaSource;
use crate::engine::disc;
use crate::settings::RepeatMode;
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};

pub const VIDEO_EXTS: &[&str] = &[
    "mkv", "mp4", "m4v", "avi", "mov", "webm", "wmv", "flv", "mpg", "mpeg", "m2v", "ts", "m2ts", "mts", "vob", "ogv",
    "3gp", "3g2", "asf", "divx", "f4v", "rm", "rmvb", "mxf", "y4m", "dv", "nut", "ivf", "hevc", "h264", "264", "265",
    "av1", "obu", "evo", "mk3d", "bik", "gif", "wtv", "dvr-ms",
];
pub const AUDIO_EXTS: &[&str] = &[
    "mp3", "flac", "ogg", "oga", "opus", "m4a", "aac", "wav", "wma", "ape", "wv", "mka", "ac3", "eac3", "dts", "aiff",
    "aif", "alac", "mpc", "tta", "amr", "au", "caf", "spx", "mid", "midi", "mod", "xm", "it", "s3m", "dsf", "dff",
    "w64", "voc", "mp2", "m4b", "thd", "mlp", "tak", "shn",
];
pub const PLAYLIST_EXTS: &[&str] = &["m3u", "m3u8", "pls"];

fn extension(p: &Path) -> String {
    p.extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default()
}

/// Whether the name says it is music.
pub fn is_audio_path(p: &Path) -> bool {
    AUDIO_EXTS.contains(&extension(p).as_str())
}

pub fn is_media_path(p: &Path) -> bool {
    let ext = extension(p);
    VIDEO_EXTS.contains(&ext.as_str()) || AUDIO_EXTS.contains(&ext.as_str()) || ext == "iso"
}

#[derive(Clone, Debug)]
pub struct PlaylistItem {
    /// Stays with the item while it moves in the playlist.
    pub id: u64,
    pub source: MediaSource,
    pub title: Option<String>,
    pub artist: Option<String>,
    pub duration: Option<f64>,
    pub video_stream: Option<usize>,
    pub audio_stream: Option<usize>,
    pub has_subtitles: bool,
    pub probed: bool,
    pub failed: bool,
}

impl PlaylistItem {
    pub fn display_title(&self) -> String {
        match (&self.title, &self.artist) {
            (Some(t), Some(a)) => format!("{a} – {t}"),
            (Some(t), None) => t.clone(),
            _ => self.source.display_name(),
        }
    }

    pub fn file(&self) -> Option<&Path> {
        match &self.source {
            MediaSource::File(path) => Some(path),
            _ => None,
        }
    }

    /// A file with video, or one that may turn out to have some.
    pub fn may_have_video(&self) -> bool {
        self.may_have(self.video_stream)
    }

    pub fn may_have_audio(&self) -> bool {
        self.may_have(self.audio_stream)
    }

    fn may_have(&self, stream: Option<usize>) -> bool {
        let known = self.probed && self.duration.is_some();
        self.file().is_some() && (stream.is_some() || !known)
    }
}

#[derive(Default)]
pub struct Selection {
    ids: HashSet<u64>,
    anchor: Option<u64>,
    lead: Option<u64>,
}

impl Selection {
    pub fn clear(&mut self) {
        self.ids.clear();
        self.anchor = None;
        self.lead = None;
    }
    pub fn lead(&self) -> Option<u64> {
        self.lead
    }
    pub fn contains(&self, id: u64) -> bool {
        self.ids.contains(&id)
    }
    /// The selected ones of `items`, in their order.
    pub fn items<'a>(&'a self, items: &'a [PlaylistItem]) -> impl Iterator<Item = &'a PlaylistItem> {
        items.iter().filter(|it| self.contains(it.id))
    }
    pub fn ids(&self, items: &[PlaylistItem]) -> Vec<u64> {
        self.items(items).map(|it| it.id).collect()
    }
    pub fn single(&mut self, id: u64) {
        self.ids.clear();
        self.ids.insert(id);
        self.anchor = Some(id);
        self.lead = Some(id);
    }
    pub fn select_if_empty(&mut self, items: &[PlaylistItem], index: usize) {
        if !items.iter().any(|it| self.contains(it.id))
            && let Some(it) = items.get(index)
        {
            self.single(it.id);
        }
    }
    pub fn click(&mut self, items: &[PlaylistItem], index: usize, control: bool, shift: bool) {
        let Some(item) = items.get(index) else {
            return;
        };
        if shift {
            let anchor = self.anchor.and_then(|id| items.iter().position(|it| it.id == id)).unwrap_or(index);
            if !control {
                self.ids.clear();
            }
            self.ids.extend(items[anchor.min(index)..=anchor.max(index)].iter().map(|it| it.id));
            self.anchor = Some(items[anchor].id);
        } else if control {
            if !self.ids.remove(&item.id) {
                self.ids.insert(item.id);
            }
            self.anchor = Some(item.id);
        } else {
            self.single(item.id);
        }
        self.lead = Some(item.id);
    }
    /// A range in a filtered playlist includes only the displayed rows.
    pub fn click_visible(
        &mut self,
        items: &[PlaylistItem],
        visible: &[usize],
        index: usize,
        control: bool,
        shift: bool,
    ) {
        if !shift || visible.len() == items.len() {
            self.click(items, index, control, shift);
            return;
        }
        let Some(end) = visible.iter().position(|&i| i == index) else {
            return;
        };
        let start = self.anchor.and_then(|id| visible.iter().position(|&i| items[i].id == id)).unwrap_or(end);
        if !control {
            self.ids.clear();
        }
        self.ids.extend(visible[start.min(end)..=start.max(end)].iter().map(|&i| items[i].id));
        self.anchor = Some(items[visible[start]].id);
        self.lead = Some(items[index].id);
    }
    pub fn remove(&mut self, ids: &HashSet<u64>) {
        self.ids.retain(|id| !ids.contains(id));
        if self.anchor.is_some_and(|id| ids.contains(&id)) {
            self.anchor = None;
        }
        if self.lead.is_some_and(|id| ids.contains(&id)) {
            self.lead = None;
        }
    }
}

pub struct Playlist {
    pub items: Vec<PlaylistItem>,
    pub current: Option<usize>,
    pub repeat: RepeatMode,
    shuffle: bool,
    order: Vec<usize>,
    next_id: u64,
    rng: u64,
}

impl Playlist {
    pub fn new(repeat: RepeatMode, shuffle: bool) -> Self {
        let seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(42);
        Self { items: vec![], current: None, repeat, shuffle, order: vec![], next_id: 1, rng: seed | 1 }
    }

    fn rand(&mut self) -> u64 {
        // xorshift64*
        self.rng ^= self.rng >> 12;
        self.rng ^= self.rng << 25;
        self.rng ^= self.rng >> 27;
        self.rng.wrapping_mul(0x2545F4914F6CDD1D)
    }

    /// One of `len` items, by chance.
    pub fn any_index(len: usize) -> usize {
        (Self::new(RepeatMode::Off, true).rand() % len.max(1) as u64) as usize
    }

    /// Where the item with this id is now (its index changes, its id doesn't).
    pub fn index_of(&self, id: u64) -> Option<usize> {
        self.items.iter().position(|it| it.id == id)
    }

    pub fn shuffle(&self) -> bool {
        self.shuffle
    }

    pub fn set_shuffle(&mut self, on: bool) {
        self.shuffle = on;
        self.rebuild_order();
    }

    /// Makes `idx` current because it was picked, not reached by playing on.
    /// Shuffled, it moves to right after the item before it, so that what
    /// hasn't played yet is all still to come.
    pub fn choose(&mut self, idx: usize) {
        if idx >= self.items.len() || self.current == Some(idx) {
            return;
        }
        if self.shuffle {
            self.order.retain(|&i| i != idx);
            let at = self.current.and_then(|c| self.order.iter().position(|&i| i == c)).map_or(0, |p| p + 1);
            self.order.insert(at, idx);
        }
        self.current = Some(idx);
    }

    fn rebuild_order(&mut self) {
        let n = self.items.len();
        self.order = (0..n).collect();
        if self.shuffle {
            for i in (1..n).rev() {
                let j = (self.rand() % (i as u64 + 1)) as usize;
                self.order.swap(i, j);
            }
            // Keep the current item first so "next" continues through the rest.
            if let Some(c) = self.current
                && let Some(pos) = self.order.iter().position(|&x| x == c)
            {
                self.order.remove(pos);
                self.order.insert(0, c);
            }
        }
    }

    fn new_item(&mut self, source: MediaSource) -> PlaylistItem {
        let id = self.next_id;
        self.next_id += 1;
        PlaylistItem {
            id,
            source,
            title: None,
            artist: None,
            duration: None,
            video_stream: None,
            audio_stream: None,
            has_subtitles: false,
            probed: false,
            failed: false,
        }
    }

    pub fn add(&mut self, sources: Vec<MediaSource>) -> std::ops::Range<usize> {
        self.insert(self.items.len(), sources)
    }

    /// Inserts `sources` before index `at` (clamped to the end) and returns
    /// the indices they now occupy.
    pub fn insert(&mut self, at: usize, sources: Vec<MediaSource>) -> std::ops::Range<usize> {
        let start = at.min(self.items.len());
        let new: Vec<PlaylistItem> = sources.into_iter().map(|source| self.new_item(source)).collect();
        let n = new.len();
        let end = start + n;
        self.items.splice(start..start, new);
        let shift = |i: usize| if i >= start { i + n } else { i };
        self.current = self.current.map(shift);
        if self.shuffle {
            for x in self.order.iter_mut() {
                *x = shift(*x);
            }
            // Insert the new items at random positions after the current one.
            let cur_pos =
                self.current.and_then(|c| self.order.iter().position(|&x| x == c)).map(|p| p + 1).unwrap_or(0);
            for i in start..end {
                let span = (self.order.len() - cur_pos + 1) as u64;
                let at = cur_pos + (self.rand() % span) as usize;
                self.order.insert(at.min(self.order.len()), i);
            }
        } else {
            self.order = (0..self.items.len()).collect();
        }
        start..end
    }

    /// Makes the playlist `sources` (another window saved a new version),
    /// keeping the items still in it, with their ids and what was probed, and
    /// `current` on the same item. Returns whether anything changed.
    pub fn replace_sources(&mut self, sources: Vec<MediaSource>) -> bool {
        if self.items.len() == sources.len() && self.items.iter().zip(&sources).all(|(it, s)| it.source == *s) {
            return false;
        }
        let current_id = self.current.and_then(|c| self.items.get(c)).map(|it| it.id);
        let mut old: HashMap<MediaSource, VecDeque<PlaylistItem>> = HashMap::new();
        for it in std::mem::take(&mut self.items) {
            old.entry(it.source.clone()).or_default().push_back(it);
        }
        for source in sources {
            let item = match old.get_mut(&source).and_then(VecDeque::pop_front) {
                Some(item) => item,
                None => self.new_item(source),
            };
            self.items.push(item);
        }
        self.current = current_id.and_then(|id| self.index_of(id));
        self.rebuild_order();
        true
    }

    pub fn clear(&mut self) {
        self.items.clear();
        self.order.clear();
        self.current = None;
    }

    pub fn remove(&mut self, idx: usize) {
        if idx >= self.items.len() {
            return;
        }
        self.items.remove(idx);
        self.current = match self.current {
            Some(c) if c == idx => None,
            Some(c) if c > idx => Some(c - 1),
            c => c,
        };
        self.order.retain(|&x| x != idx);
        for x in self.order.iter_mut() {
            if *x > idx {
                *x -= 1;
            }
        }
    }

    /// Removes every item whose id is in `ids` in one pass (removing them one
    /// by one is quadratic on long playlists). Same rules as `remove`.
    pub fn remove_ids(&mut self, ids: &HashSet<u64>) {
        let mut next = 0;
        let map: Vec<Option<usize>> = self
            .items
            .iter()
            .map(|it| {
                if ids.contains(&it.id) {
                    None
                } else {
                    next += 1;
                    Some(next - 1)
                }
            })
            .collect();
        if next == self.items.len() {
            return;
        }
        self.items.retain(|it| !ids.contains(&it.id));
        self.current = self.current.and_then(|c| map.get(c).copied().flatten());
        self.order = self.order.iter().filter_map(|&x| map.get(x).copied().flatten()).collect();
    }

    /// Puts the items in the order of `ids`, which must hold every item's id
    /// once, keeping `current` and the shuffle order on the same items.
    fn reorder(&mut self, ids: &[u64]) {
        let n = self.items.len();
        if ids.len() != n {
            return;
        }
        let from: std::collections::HashMap<u64, usize> =
            self.items.iter().enumerate().map(|(i, it)| (it.id, i)).collect();
        let mut map = vec![usize::MAX; n];
        for (to, id) in ids.iter().enumerate() {
            match from.get(id) {
                Some(&i) if map[i] == usize::MAX => map[i] = to,
                _ => return,
            }
        }
        let mut old: Vec<Option<PlaylistItem>> = std::mem::take(&mut self.items).into_iter().map(Some).collect();
        self.items = ids.iter().filter_map(|id| old[from[id]].take()).collect();
        self.current = self.current.map(|c| map[c]);
        if self.shuffle {
            for x in &mut self.order {
                *x = map[*x];
            }
        } else {
            self.order = (0..n).collect();
        }
    }

    /// Translate the complete selection without compressing gaps between rows.
    pub fn can_move_selected(&self, ids: &[u64], up: bool) -> bool {
        let ids: HashSet<u64> = ids.iter().copied().collect();
        if up {
            self.items.iter().position(|it| ids.contains(&it.id)).is_some_and(|i| i > 0)
        } else {
            self.items.iter().rposition(|it| ids.contains(&it.id)).is_some_and(|i| i + 1 < self.items.len())
        }
    }

    pub fn move_selected(&mut self, ids: &[u64], up: bool) {
        self.translate_selected(ids, if up { -1 } else { 1 });
    }

    fn translate_selected(&mut self, ids: &[u64], delta: isize) {
        let ids: HashSet<u64> = ids.iter().copied().collect();
        let Some(first) = self.items.iter().position(|it| ids.contains(&it.id)) else {
            return;
        };
        let last = self.items.iter().rposition(|it| ids.contains(&it.id)).unwrap();
        let delta = delta.clamp(-(first as isize), (self.items.len() - 1 - last) as isize);
        if delta == 0 {
            return;
        }
        let mut order = vec![None; self.items.len()];
        for (i, item) in self.items.iter().enumerate() {
            if ids.contains(&item.id) {
                order[(i as isize + delta) as usize] = Some(item.id);
            }
        }
        let mut others = self.items.iter().filter(|it| !ids.contains(&it.id)).map(|it| it.id);
        let order: Vec<_> = order.into_iter().map(|id| id.unwrap_or_else(|| others.next().unwrap())).collect();
        self.reorder(&order);
    }

    /// Drop a selected group at an insertion point in the original list.
    /// Translate the grabbed row's displacement to the leading edge of the group.
    pub fn group_drop_gap(&self, ids: &[u64], anchor: u64, target_row: usize) -> Option<usize> {
        let ids: HashSet<u64> = ids.iter().copied().collect();
        let from = self.index_of(anchor)?;
        let first = self.items.iter().position(|it| ids.contains(&it.id))?;
        let last = self.items.iter().rposition(|it| ids.contains(&it.id))?;
        let target_row = target_row.min(self.items.len().saturating_sub(1));
        match target_row.cmp(&from) {
            std::cmp::Ordering::Less if first > 0 => Some(first.saturating_sub(from - target_row)),
            std::cmp::Ordering::Greater if last + 1 < self.items.len() => {
                Some((last + 1).saturating_add(target_row - from).min(self.items.len()))
            }
            _ => None,
        }
    }

    pub fn drop_selected(&mut self, ids: &[u64], at: usize) {
        let ids_slice = ids;
        let ids: HashSet<u64> = ids.iter().copied().collect();
        if ids.len() > 1 {
            let Some(first) = self.items.iter().position(|it| ids.contains(&it.id)) else {
                return;
            };
            let last = self.items.iter().rposition(|it| ids.contains(&it.id)).unwrap();
            let delta = if at < first {
                at as isize - first as isize
            } else if at > last + 1 {
                (at - last - 1) as isize
            } else {
                0
            };
            self.translate_selected(ids_slice, delta);
            return;
        }
        let at = at.min(self.items.len());
        let before = self.items[..at].iter().filter(|it| !ids.contains(&it.id)).count();
        let mut order: Vec<_> = self.items.iter().filter(|it| !ids.contains(&it.id)).map(|it| it.id).collect();
        order.splice(before..before, self.items.iter().filter(|it| ids.contains(&it.id)).map(|it| it.id));
        self.reorder(&order);
    }

    #[cfg(test)]
    pub fn move_item(&mut self, from: usize, to: usize) {
        if from >= self.items.len() || to >= self.items.len() || from == to {
            return;
        }
        let item = self.items.remove(from);
        self.items.insert(to, item);
        let map = |i: usize| -> usize {
            if i == from {
                to
            } else if from < to && i > from && i <= to {
                i - 1
            } else if from > to && i >= to && i < from {
                i + 1
            } else {
                i
            }
        };
        self.current = self.current.map(map);
        if self.shuffle {
            for x in self.order.iter_mut() {
                *x = map(*x);
            }
        } else {
            self.order = (0..self.items.len()).collect();
        }
    }

    /// Index of the item after the current one. `user` = explicit "next".
    pub fn next_index(&self, user: bool) -> Option<usize> {
        if self.items.is_empty() {
            return None;
        }
        if self.repeat == RepeatMode::One && !user {
            return self.current;
        }
        let pos = self.current.and_then(|c| self.order.iter().position(|&x| x == c));
        match pos {
            None => self.order.first().copied(),
            Some(p) if p + 1 < self.order.len() => Some(self.order[p + 1]),
            Some(_) if self.repeat != RepeatMode::Off => self.order.first().copied(),
            Some(_) => None,
        }
    }

    pub fn prev_index(&self) -> Option<usize> {
        let pos = self.current.and_then(|c| self.order.iter().position(|&x| x == c))?;
        if pos > 0 {
            Some(self.order[pos - 1])
        } else if self.repeat != RepeatMode::Off {
            self.order.last().copied()
        } else {
            Some(self.order[0])
        }
    }

    pub fn save_m3u(&self, path: &Path, modes: PlayModes) -> std::io::Result<()> {
        let entries: Vec<M3uEntry> = self
            .items
            .iter()
            .map(|it| {
                let dur = it.duration.map(|d| d.round() as i64).unwrap_or(-1);
                M3uEntry { source: it.source.clone(), extinf: Some(format!("#EXTINF:{dur},{}", it.display_title())) }
            })
            .collect();
        crate::settings::write_atomic(path, m3u_text(&entries, modes, None).as_bytes(), false)
    }
}

/// One entry of an M3U playlist, with the `#EXTINF` line that came with it.
#[derive(Clone, Debug, PartialEq)]
pub struct M3uEntry {
    pub source: MediaSource,
    pub extinf: Option<String>,
}

/// A playlist file as read from disk.
pub struct PlaylistFile {
    pub entries: Vec<M3uEntry>,
    /// The play modes MavPlayer saved in it.
    pub modes: PlayModes,
    /// The file isn't UTF-8 and was decoded lossily: writing it back would
    /// mangle its names, so it must stay read-only.
    pub lossy: bool,
}

/// How a playlist plays. Each is None until chosen for that playlist: the
/// window's general one counts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PlayModes {
    pub repeat: Option<RepeatMode>,
    pub shuffle: Option<bool>,
    pub loop_file: Option<bool>,
}

impl PlayModes {
    /// These, and `other`'s where there is none.
    pub fn or(self, other: Self) -> Self {
        Self {
            repeat: self.repeat.or(other.repeat),
            shuffle: self.shuffle.or(other.shuffle),
            loop_file: self.loop_file.or(other.loop_file),
        }
    }

    /// `new`, with what was changed here since `old` kept.
    pub fn rebase(self, old: Self, new: Self) -> Self {
        fn pick<T: PartialEq>(mine: T, old: T, new: T) -> T {
            if mine != old { mine } else { new }
        }
        Self {
            repeat: pick(self.repeat, old.repeat, new.repeat),
            shuffle: pick(self.shuffle, old.shuffle, new.shuffle),
            loop_file: pick(self.loop_file, old.loop_file, new.loop_file),
        }
    }

    /// The lines that keep the modes in an M3U. To other players they are
    /// comments, which they skip.
    fn m3u_lines(self) -> String {
        let on_off = |on| if on { "on" } else { "off" };
        let repeat = self.repeat.map(|mode| match mode {
            RepeatMode::Off => "off",
            RepeatMode::All => "all",
            RepeatMode::One => "one",
        });
        [(REPEAT_TAG, repeat), (SHUFFLE_TAG, self.shuffle.map(on_off)), (LOOP_FILE_TAG, self.loop_file.map(on_off))]
            .into_iter()
            .filter_map(|(tag, value)| Some(format!("{tag}{}\n", value?)))
            .collect()
    }

    /// Takes in one line of an M3U, if it is one of these.
    fn read_line(&mut self, line: &str) {
        let value = |tag: &str| {
            let (start, value) = line.split_at_checked(tag.len())?;
            start.eq_ignore_ascii_case(tag).then(|| value.trim().to_ascii_lowercase())
        };
        let on_off = |value: String| match value.as_str() {
            "on" => Some(true),
            "off" => Some(false),
            _ => None,
        };
        if let Some(v) = value(REPEAT_TAG) {
            self.repeat = match v.as_str() {
                "off" => Some(RepeatMode::Off),
                "all" => Some(RepeatMode::All),
                "one" => Some(RepeatMode::One),
                _ => None,
            };
        } else if let Some(v) = value(SHUFFLE_TAG) {
            self.shuffle = on_off(v);
        } else if let Some(v) = value(LOOP_FILE_TAG) {
            self.loop_file = on_off(v);
        }
    }
}

const REPEAT_TAG: &str = "#MAVPLAYER-REPEAT:";
const SHUFFLE_TAG: &str = "#MAVPLAYER-SHUFFLE:";
const LOOP_FILE_TAG: &str = "#MAVPLAYER-LOOP-FILE:";

/// The text of an extended M3U. Files inside `base` (the playlist's own
/// folder) are written relative to it, so the playlist keeps working when the
/// folder moves; everything else is absolute.
pub fn m3u_text(entries: &[M3uEntry], modes: PlayModes, base: Option<&Path>) -> String {
    // Titles come from file metadata: a line break in one would start
    // a bogus entry when the playlist is read back.
    let one_line = |t: &str| t.replace(['\r', '\n'], " ");
    let mut s = String::from("#EXTM3U\n");
    s.push_str(&modes.m3u_lines());
    for e in entries {
        let entry = m3u_entry(&e.source, base);
        if entry.contains(['\r', '\n']) {
            continue; // can't be represented in M3U
        }
        if let Some(extinf) = &e.extinf {
            s.push_str(&one_line(extinf));
            s.push('\n');
        }
        s.push_str(&entry);
        s.push('\n');
    }
    s
}

fn m3u_entry(source: &MediaSource, base: Option<&Path>) -> String {
    match source {
        MediaSource::File(p) => base
            .and_then(|b| p.strip_prefix(b).ok())
            .map(|r| r.display().to_string())
            // A relative name starting with '#' would read back as a comment.
            .filter(|r| !r.is_empty() && !r.starts_with('#'))
            .unwrap_or_else(|| p.display().to_string()),
        MediaSource::Url(u) => u.clone(),
        MediaSource::Dvd { path, title, angle } if *angle > 1 => format!("dvd://{title}/{path}#angle={angle}"),
        MediaSource::Dvd { path, title, .. } => format!("dvd://{title}/{path}"),
        MediaSource::Cd { device, track } => format!("cdda://{track}/{device}"),
    }
}

fn natural_cmp(a: &str, b: &str) -> Ordering {
    let (mut ai, mut bi) = (a.chars().peekable(), b.chars().peekable());
    loop {
        match (ai.peek().copied(), bi.peek().copied()) {
            (None, None) => return Ordering::Equal,
            (None, _) => return Ordering::Less,
            (_, None) => return Ordering::Greater,
            (Some(x), Some(y)) if x.is_ascii_digit() && y.is_ascii_digit() => {
                let mut na = String::new();
                while let Some(c) = ai.peek().copied().filter(|c| c.is_ascii_digit()) {
                    na.push(c);
                    ai.next();
                }
                let mut nb = String::new();
                while let Some(c) = bi.peek().copied().filter(|c| c.is_ascii_digit()) {
                    nb.push(c);
                    bi.next();
                }
                let (ta, tb) = (na.trim_start_matches('0'), nb.trim_start_matches('0'));
                let o = ta.len().cmp(&tb.len()).then_with(|| ta.cmp(tb));
                if o != Ordering::Equal {
                    return o;
                }
            }
            (Some(x), Some(y)) => {
                let o = x.to_lowercase().cmp(y.to_lowercase());
                if o != Ordering::Equal {
                    return o;
                }
                ai.next();
                bi.next();
            }
        }
    }
}

fn scan_dir(dir: &Path, out: &mut Vec<MediaSource>, depth: u32, seen: &mut HashSet<PathBuf>) {
    // A symlink back up the tree would otherwise add everything again at
    // every level down to the depth limit.
    if !seen.insert(std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf())) {
        return;
    }
    if let Some(dvd) = disc::is_disc_source(dir) {
        out.push(dvd);
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    // Listing the folder also says what is a folder, except for links.
    let is_dir = |e: &std::fs::DirEntry| match e.file_type() {
        Ok(t) if !t.is_symlink() => t.is_dir(),
        _ => e.path().is_dir(),
    };
    let mut entries: Vec<(PathBuf, bool)> = rd
        .flatten()
        .filter(|e| !e.file_name().to_string_lossy().starts_with('.'))
        .map(|e| (e.path(), is_dir(&e)))
        .collect();
    entries.sort_by(|(a, _), (b, _)| natural_cmp(&a.to_string_lossy(), &b.to_string_lossy()));
    for (p, is_dir) in entries {
        if is_dir {
            if depth < 8 {
                scan_dir(&p, out, depth + 1, seen);
            }
        } else if is_media_path(&p) {
            out.push(source_for_path(&p));
        } else if crate::engine::cdda::is_cue(&p)
            && let Some(cd) = disc::is_disc_source(&p)
        {
            out.push(cd);
        }
    }
}

pub fn source_for_path(p: &Path) -> MediaSource {
    // The name of a media file settles it, without a look at the disk (a disc
    // image may be of a DVD).
    if is_media_path(p) && extension(p) != "iso" {
        return MediaSource::File(p.to_path_buf());
    }
    disc::is_disc_source(p).unwrap_or_else(|| MediaSource::File(p.to_path_buf()))
}

/// Parses a string the user typed or passed on the command line.
pub fn source_for_arg(arg: &str) -> MediaSource {
    let lower = arg.to_ascii_lowercase();
    if lower.starts_with("dvd://") {
        let rest = &arg[6..];
        // Playlists write an angle other than the first as `#angle=N`.
        let (rest, angle) = match rest.rsplit_once("#angle=") {
            Some((r, a)) if !a.is_empty() && a.chars().all(|c| c.is_ascii_digit()) => {
                (r, a.parse::<u32>().unwrap_or(1).max(1))
            }
            _ => (rest, 1),
        };
        let (title, path) = match rest.split_once('/') {
            Some((t, p)) if t.chars().all(|c| c.is_ascii_digit()) => (t.parse().unwrap_or(0), p.to_string()),
            _ if rest.chars().all(|c| c.is_ascii_digit()) => (rest.parse().unwrap_or(0), default_dvd_device()),
            _ => (0, rest.to_string()),
        };
        let path = if path.is_empty() {
            default_dvd_device()
        } else if cfg!(unix) && !path.starts_with('/') {
            format!("/{path}")
        } else {
            path
        };
        return MediaSource::Dvd { path, title, angle };
    }
    if lower.starts_with("cdda://") {
        return cdda_source(&arg[7..]);
    }
    if let Some(p) = file_uri_path(arg) {
        return source_for_path(&p);
    }
    if lower.contains("://") {
        return MediaSource::Url(arg.to_string());
    }
    source_for_path(Path::new(arg))
}

/// What an argument or a URL from the desktop stands for. A folder or a
/// playlist given as `file://…` opens like one given by its path.
pub fn sources_for_arg(arg: &str) -> Opened {
    match file_uri_path(arg) {
        Some(p) => open_paths(&[p]),
        None if !arg.contains("://") => open_paths(&[PathBuf::from(arg)]),
        None => vec![source_for_arg(arg)].into(),
    }
}

/// `cdda://[TRACK][/DEVICE]` (track 0 or none: the whole disc), plus the
/// desktop's `cdda://sr0/…` form (GIO), which names the drive first.
fn cdda_source(rest: &str) -> MediaSource {
    let rest = crate::engine::percent_decode(rest);
    let (head, tail) = rest.split_once('/').unwrap_or((&rest, ""));
    let is_drive_name = |h: &str| h.starts_with("sr") && h.len() > 2 && h[2..].chars().all(|c| c.is_ascii_digit());
    let (track, device) = if head.chars().all(|c| c.is_ascii_digit()) {
        (head.parse().unwrap_or(0), tail.to_string())
    } else if is_drive_name(head) {
        // "Track 3.wav" → 3
        let n: String = tail.chars().filter(|c| c.is_ascii_digit()).collect();
        (n.parse().unwrap_or(0), format!("/dev/{head}"))
    } else {
        (0, rest.to_string())
    };
    let device = if device.is_empty() {
        default_dvd_device()
    } else if cfg!(unix) && !device.starts_with('/') {
        format!("/{device}")
    } else {
        device
    };
    MediaSource::Cd { device, track }
}

pub fn default_dvd_device() -> String {
    disc::optical_drives().first().map(|d| d.path.clone()).unwrap_or_else(|| {
        if cfg!(windows) {
            "D:".into()
        } else if cfg!(target_os = "macos") {
            "/dev/rdisk1".into()
        } else {
            "/dev/sr0".into()
        }
    })
}

/// The local path in a `file://` URI (`file:///x`, `file://localhost/x`),
/// percent-decoded and without any query or fragment.
fn file_uri_path(uri: &str) -> Option<PathBuf> {
    let rest = uri.get(..7).filter(|p| p.eq_ignore_ascii_case("file://")).map(|_| &uri[7..])?;
    let rest = rest.split(['?', '#']).next().unwrap_or(rest);
    let rest = match rest.get(..9) {
        Some(h) if h.eq_ignore_ascii_case("localhost") => &rest[9..],
        _ => rest,
    };
    let path = crate::engine::types::percent_decode(rest);
    // file:///C:/Videos/x.mkv on Windows.
    #[cfg(windows)]
    let path = match path.as_bytes() {
        [b'/', d, b':', ..] if d.is_ascii_alphabetic() => path[1..].to_string(),
        _ => path,
    };
    Some(PathBuf::from(path))
}

pub(crate) fn is_hls(path: &Path) -> bool {
    std::fs::read_to_string(path).map(|s| s.contains("#EXT-X-")).unwrap_or(false)
}

fn parse_playlist_file(path: &Path) -> Vec<MediaSource> {
    read_playlist_file(path).map(|f| f.entries.into_iter().map(|e| e.source).collect()).unwrap_or_default()
}

/// Reads an M3U or PLS playlist. Text that isn't UTF-8 (old Latin-1 `.m3u`
/// files) is decoded lossily and flagged, so its names still mostly play.
pub fn read_playlist_file(path: &Path) -> std::io::Result<PlaylistFile> {
    let data = std::fs::read(path)?;
    let data = data.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&data);
    let (text, lossy) = match std::str::from_utf8(data) {
        Ok(t) => (std::borrow::Cow::Borrowed(t), false),
        Err(_) => (String::from_utf8_lossy(data), true),
    };
    let base = path.parent().unwrap_or(Path::new("."));
    let resolve = |entry: &str| -> MediaSource {
        let e = entry.trim();
        if e.contains("://") {
            source_for_arg(e)
        } else {
            let full = |e: &str| {
                let p = Path::new(e);
                if p.is_absolute() { p.to_path_buf() } else { base.join(p) }
            };
            let path = full(e);
            // Written elsewhere: with Windows' separators, or as a URL
            // reference (`My%20Song.mp3`). Only if there is no such file.
            if e.contains(['\\', '%']) && !path.exists() {
                let slashes = if cfg!(windows) { e.to_string() } else { e.replace('\\', "/") };
                let decoded = crate::engine::percent_decode(&slashes);
                if let Some(found) = [slashes, decoded].iter().map(|e| full(e)).find(|p| p.exists()) {
                    return source_for_path(&found);
                }
            }
            source_for_path(&path)
        }
    };
    let ext = path.extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
    let mut modes = PlayModes::default();
    let entries = if ext == "pls" {
        text.lines()
            .filter_map(|l| l.trim().split_once('='))
            .filter(|(k, _)| k.to_ascii_lowercase().starts_with("file"))
            .map(|(_, v)| M3uEntry { source: resolve(v), extinf: None })
            .collect()
    } else {
        let mut entries = Vec::new();
        let mut extinf = None;
        for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
            if line.get(..8).is_some_and(|h| h.eq_ignore_ascii_case("#EXTINF:")) {
                extinf = Some(line.to_string());
            } else if line.starts_with('#') {
                modes.read_line(line);
            } else {
                entries.push(M3uEntry { source: resolve(line), extinf: extinf.take() });
            }
        }
        entries
    };
    Ok(PlaylistFile { entries, modes, lossy })
}

/// Media to open, and the play modes it came with: a playlist file opened by
/// itself brings the ones saved in it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Opened {
    pub sources: Vec<MediaSource>,
    pub modes: PlayModes,
}

impl From<Vec<MediaSource>> for Opened {
    fn from(sources: Vec<MediaSource>) -> Self {
        Self { sources, modes: PlayModes::default() }
    }
}

impl Opened {
    /// Adds more media: together they are no longer one playlist.
    pub fn extend(&mut self, more: Self) {
        if self.sources.is_empty() {
            *self = more;
        } else if !more.sources.is_empty() {
            self.sources.extend(more.sources);
            self.modes = PlayModes::default();
        }
    }
}

/// `expand_paths` for media about to be opened.
pub fn open_paths(paths: &[PathBuf]) -> Opened {
    if let [path] = paths
        && is_playlist_file(path)
    {
        let file = read_playlist_file(path).ok();
        let modes = file.as_ref().map(|f| f.modes).unwrap_or_default();
        let sources = file.into_iter().flat_map(|f| f.entries).map(|e| e.source).collect();
        return Opened { sources, modes };
    }
    expand_paths(paths).into()
}

fn is_playlist_file(path: &Path) -> bool {
    let ext = path.extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
    PLAYLIST_EXTS.contains(&ext.as_str()) && !path.is_dir() && !(ext == "m3u8" && is_hls(path))
}

/// Expands files, folders and playlist files into playable sources.
pub fn expand_paths(paths: &[PathBuf]) -> Vec<MediaSource> {
    let mut out = Vec::new();
    for p in paths {
        if p.is_dir() {
            scan_dir(p, &mut out, 0, &mut HashSet::new());
        } else if is_playlist_file(p) {
            out.extend(parse_playlist_file(p));
        } else {
            out.push(source_for_path(p));
        }
    }
    out
}

/// Playlist additions accept media, folders and playlist files, but not subtitles
/// or unrelated documents. Opening a subtitle on the video remains separate.
pub fn expand_playlist_paths(paths: &[PathBuf]) -> Vec<MediaSource> {
    expand_paths(paths)
        .into_iter()
        .filter(|source| match source {
            MediaSource::File(path) => {
                is_media_path(path) || path.extension().is_some_and(|e| e.eq_ignore_ascii_case("m3u8"))
            }
            _ => true,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pl(names: &[&str]) -> Playlist {
        let mut p = Playlist::new(RepeatMode::Off, false);
        p.add(names.iter().map(|n| MediaSource::File(PathBuf::from(n))).collect());
        p
    }

    fn names(p: &Playlist) -> Vec<String> {
        p.items.iter().map(|i| i.source.display_name()).collect()
    }

    #[test]
    fn shuffle_plays_everything_from_the_item_picked() {
        for seed in 1..40 {
            let mut p = Playlist::new(RepeatMode::Off, true);
            p.rng = seed;
            p.add((0..12).map(|n| MediaSource::File(PathBuf::from(format!("{n}")))).collect());
            p.choose(0);
            let mut heard = HashSet::from([0]);
            // Halfway through, another one is picked.
            for step in 0.. {
                if step == 5 {
                    let pick = (0..12).find(|i| !heard.contains(i)).unwrap();
                    let before = p.current;
                    p.choose(pick);
                    assert!(heard.insert(pick));
                    assert_eq!(p.prev_index(), before);
                }
                let Some(n) = p.next_index(false) else { break };
                assert!(heard.insert(n), "{n} played twice");
                p.current = Some(n);
            }
            assert_eq!(heard.len(), 12);
        }
    }

    #[test]
    fn playlists_from_other_systems_find_their_files() {
        let dir = std::env::temp_dir().join(format!("mavplayer-other-m3u-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("Music")).unwrap();
        for f in ["Music/a song.mp3", "100%25.mp3", "b.mp3"] {
            std::fs::write(dir.join(f), b"x").unwrap();
        }
        let list = dir.join("l.m3u");
        std::fs::write(&list, "Music\\a song.mp3\nMusic/a%20song.mp3\n100%25.mp3\nb.mp3\ngone%20.mp3\n").unwrap();
        let want: Vec<_> = ["Music/a song.mp3", "Music/a song.mp3", "100%25.mp3", "b.mp3", "gone%20.mp3"]
            .iter()
            .map(|f| MediaSource::File(dir.join(f)))
            .collect();
        #[cfg(unix)]
        assert_eq!(parse_playlist_file(&list), want);
        // The same playlist as a URL from the desktop.
        #[cfg(unix)]
        assert_eq!(sources_for_arg(&format!("file://{}", list.display())).sources, want);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn replacing_sources_keeps_items_and_the_current_one() {
        let mut p = pl(&["a", "b", "c"]);
        p.items[1].probed = true;
        p.current = Some(1);
        let (a, b) = (p.items[0].id, p.items[1].id);
        let src = |names: &[&str]| names.iter().map(|n| MediaSource::File(PathBuf::from(n))).collect::<Vec<_>>();
        assert!(!p.replace_sources(src(&["a", "b", "c"])));
        // Another window removed "c", added "d" first and moved "a" last.
        assert!(p.replace_sources(src(&["d", "b", "a"])));
        assert_eq!(names(&p), ["d", "b", "a"]);
        assert_eq!(p.current, Some(1));
        assert!(p.items[1].probed && p.items[1].id == b && p.items[2].id == a);
        assert!(!p.items[0].probed && ![a, b].contains(&p.items[0].id));
        // The current item removed: nothing is current.
        assert!(p.replace_sources(src(&["d", "a"])));
        assert_eq!(p.current, None);
    }

    #[test]
    fn playlist_filtered_range_tracks_lead_without_selecting_hidden_rows() {
        let p = pl(&["a", "b", "c", "d", "e"]);
        let visible = [0, 2, 4];
        let mut selection = Selection::default();
        selection.click_visible(&p.items, &visible, 0, false, false);
        selection.click_visible(&p.items, &visible, 4, false, true);
        assert_eq!(selection.ids(&p.items), vec![p.items[0].id, p.items[2].id, p.items[4].id]);
        assert_eq!(selection.lead(), Some(p.items[4].id));
        selection.click_visible(&p.items, &visible, 2, false, true);
        assert_eq!(selection.ids(&p.items), vec![p.items[0].id, p.items[2].id]);
        assert_eq!(selection.lead(), Some(p.items[2].id));
        selection.remove(&HashSet::from([p.items[2].id]));
        assert_eq!(selection.lead(), None);
    }

    #[test]
    fn playlist_multi_selection_survives_group_move() {
        let mut p = pl(&["a", "b", "c", "d", "e"]);
        let mut selection = Selection::default();
        selection.click(&p.items, 1, false, false);
        selection.click(&p.items, 2, false, true);
        selection.click(&p.items, 4, true, false);
        let ids = selection.ids(&p.items);
        assert_eq!(ids, vec![p.items[1].id, p.items[2].id, p.items[4].id]);
        p.current = Some(2);
        p.move_selected(&ids, true);
        assert_eq!(names(&p), ["b", "c", "a", "e", "d"]);
        assert_eq!(p.current, Some(1));
        assert_eq!(selection.ids(&p.items), ids);
        p.move_selected(&ids, false);
        assert_eq!(names(&p), ["a", "b", "c", "d", "e"]);
        assert_eq!(p.current, Some(2));
        selection.click(&p.items, 1, true, false);
        assert!(!selection.contains(p.items[1].id));
    }

    #[test]
    fn playlist_group_drag_moves_relative_to_grabbed_row() {
        for grabbed in 4..8 {
            let mut p = pl(&["a", "b", "c", "d", "e", "f", "g", "h"]);
            p.current = Some(7);
            let ids: Vec<_> = p.items[4..].iter().map(|it| it.id).collect();
            let anchor = p.items[grabbed].id;
            assert_eq!(p.group_drop_gap(&ids, anchor, grabbed), None);
            let at = p.group_drop_gap(&ids, anchor, grabbed - 1).unwrap();
            p.drop_selected(&ids, at);
            assert_eq!(names(&p), ["a", "b", "c", "e", "f", "g", "h", "d"]);
            assert_eq!(p.current, Some(6));
            let at = p.group_drop_gap(&ids, anchor, grabbed).unwrap();
            p.drop_selected(&ids, at);
            assert_eq!(names(&p), ["a", "b", "c", "d", "e", "f", "g", "h"]);
            assert_eq!(p.current, Some(7));
        }
    }

    #[test]
    fn removing_many_ids_matches_removing_one_by_one() {
        for shuffle in [false, true] {
            for current in [None, Some(0), Some(3), Some(5)] {
                let mut a = pl(&["a", "b", "c", "d", "e", "f", "g"]);
                a.set_shuffle(shuffle);
                a.current = current;
                let mut b = Playlist {
                    items: a.items.clone(),
                    current: a.current,
                    repeat: a.repeat,
                    shuffle,
                    order: a.order.clone(),
                    next_id: a.next_id,
                    rng: a.rng,
                };
                let gone: HashSet<u64> = [1, 3, 5].iter().map(|&i| a.items[i].id).collect();
                a.remove_ids(&gone);
                for i in (0..b.items.len()).rev() {
                    if gone.contains(&b.items[i].id) {
                        b.remove(i);
                    }
                }
                assert_eq!(names(&a), names(&b));
                assert_eq!(a.current, b.current);
                assert_eq!(a.order, b.order);
            }
        }
    }

    #[test]
    fn playlist_noncontiguous_selection_preserves_gaps() {
        let mut p = pl(&["a", "b", "c", "d", "e"]);
        let ids = [p.items[0].id, p.items[2].id, p.items[3].id];
        p.current = Some(3);
        let at = p.group_drop_gap(&ids, ids[2], 4).unwrap();
        p.drop_selected(&ids, at);
        assert_eq!(names(&p), ["b", "a", "e", "c", "d"]);
        assert_eq!(p.current, Some(4));
        p.move_selected(&ids, true);
        assert_eq!(names(&p), ["a", "b", "c", "d", "e"]);
        assert_eq!(p.current, Some(3));
    }

    #[test]
    fn playlist_group_drop_keeps_relative_order_and_current() {
        let mut p = pl(&["a", "b", "c", "d", "e"]);
        p.set_shuffle(true);
        p.current = Some(3);
        let ids = [p.items[1].id, p.items[3].id];
        let play_order: Vec<_> = p.order.iter().map(|&i| p.items[i].id).collect();
        p.drop_selected(&ids, 5);
        assert_eq!(names(&p), ["a", "c", "b", "e", "d"]);
        assert_eq!(p.current, Some(4));
        assert_eq!(p.order.iter().map(|&i| p.items[i].id).collect::<Vec<_>>(), play_order);
    }

    #[test]
    fn playlist_additions_reject_subtitle_and_document_files() {
        let paths = ["movie.mp4", "subtitle.SRT", "notes.txt", "audio.flac", "subtitle.ass"].map(PathBuf::from);
        let sources = expand_playlist_paths(&paths);
        assert_eq!(sources, vec![MediaSource::File("movie.mp4".into()), MediaSource::File("audio.flac".into())]);
    }

    #[test]
    fn cdda_urls() {
        let cd = |a: &str| match source_for_arg(a) {
            MediaSource::Cd { device, track } => (device, track),
            other => panic!("{other:?}"),
        };
        assert_eq!(cd("cdda://3/dev/sr1"), ("/dev/sr1".into(), 3));
        assert_eq!(cd("cdda:///dev/sr1"), ("/dev/sr1".into(), 0));
        assert_eq!(cd("cdda://sr0/"), ("/dev/sr0".into(), 0));
        assert_eq!(cd("cdda://sr0/Track%207.wav"), ("/dev/sr0".into(), 7));
        assert_eq!(cd("cdda://2").1, 2);
    }

    #[test]
    fn insert_in_the_middle_keeps_current() {
        let mut p = pl(&["a", "b", "c"]);
        p.current = Some(2);
        let r = p.insert(1, vec![MediaSource::File("x".into()), MediaSource::File("y".into())]);
        assert_eq!(r, 1..3);
        assert_eq!(names(&p), ["a", "x", "y", "b", "c"]);
        assert_eq!(p.current, Some(4));
        assert_eq!(p.next_index(true), None);
        p.current = Some(0);
        assert_eq!(p.next_index(true), Some(1));
    }

    #[test]
    fn insert_past_the_end_appends() {
        let mut p = pl(&["a"]);
        assert_eq!(p.insert(9, vec![MediaSource::File("b".into())]), 1..2);
        assert_eq!(names(&p), ["a", "b"]);
    }

    #[test]
    fn shuffled_insert_keeps_order_consistent() {
        let mut p = pl(&["a", "b", "c", "d"]);
        p.set_shuffle(true);
        p.current = Some(3);
        p.insert(0, vec![MediaSource::File("x".into()), MediaSource::File("y".into())]);
        assert_eq!(p.current, Some(5));
        let mut order = p.order.clone();
        order.sort();
        assert_eq!(order, (0..6).collect::<Vec<_>>());
    }

    #[test]
    fn file_uris() {
        let path = |s: &str| match source_for_arg(s) {
            MediaSource::File(p) => p,
            other => panic!("{other:?}"),
        };
        assert_eq!(path("file:///tmp/a%20b.mkv"), PathBuf::from("/tmp/a b.mkv"));
        assert_eq!(path("FILE:///tmp/x.mkv"), PathBuf::from("/tmp/x.mkv"));
        assert_eq!(path("file://localhost/tmp/x.mkv"), PathBuf::from("/tmp/x.mkv"));
        assert_eq!(path("file:///tmp/%E2%9C%93.mkv"), PathBuf::from("/tmp/✓.mkv"));
        // A stray % before a multi-byte character used to panic.
        assert_eq!(path("file:///tmp/%aé%"), PathBuf::from("/tmp/%aé%"));
        assert_eq!(MediaSource::Url("http://h/%zé%4".into()).display_name(), "%zé%4");
    }

    #[test]
    fn m3u_export_keeps_one_entry_per_line() {
        let mut p = pl(&["/m/a.mkv"]);
        p.items[0].title = Some("evil\n/etc/passwd".into());
        let f = std::env::temp_dir().join(format!("mavplayer-test-{}.m3u", std::process::id()));
        p.save_m3u(&f, PlayModes::default()).unwrap();
        let back = parse_playlist_file(&f);
        let _ = std::fs::remove_file(&f);
        assert_eq!(back, vec![MediaSource::File("/m/a.mkv".into())]);
    }

    #[cfg(unix)]
    #[test]
    fn m3u_round_trip_keeps_titles_relative_paths_and_dvd_angles() {
        let d = std::env::temp_dir().join(format!("mavplayer-m3u-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let f = d.join("list.m3u");
        let entries = vec![
            M3uEntry {
                source: MediaSource::File(d.join("sub/a.flac")),
                extinf: Some("#EXTINF:240,Artist – Song".into()),
            },
            M3uEntry { source: MediaSource::File(d.join("#hash.mp3")), extinf: None },
            M3uEntry { source: MediaSource::File("/elsewhere/b.mkv".into()), extinf: None },
            M3uEntry { source: MediaSource::Dvd { path: "/dev/sr0".into(), title: 3, angle: 2 }, extinf: None },
            M3uEntry { source: MediaSource::Dvd { path: "/dev/sr0".into(), title: 1, angle: 1 }, extinf: None },
        ];
        let text = m3u_text(&entries, PlayModes::default(), Some(&d));
        assert!(text.contains("\nsub/a.flac\n"), "{text}");
        assert!(text.contains(&format!("\n{}\n", d.join("#hash.mp3").display())), "{text}");
        std::fs::write(&f, &text).unwrap();
        let back = read_playlist_file(&f).unwrap();
        let _ = std::fs::remove_dir_all(&d);
        assert!(!back.lossy);
        assert_eq!(back.entries, entries);
    }

    #[test]
    fn play_modes_are_kept_in_the_playlist_file() {
        let f = std::env::temp_dir().join(format!("mavplayer-modes-{}.m3u", std::process::id()));
        let p = pl(&["/m/a.mkv", "/m/b.mkv"]);
        for modes in [
            PlayModes::default(),
            PlayModes { repeat: Some(RepeatMode::Off), shuffle: Some(true), loop_file: Some(false) },
            PlayModes { repeat: Some(RepeatMode::All), shuffle: Some(false), loop_file: None },
            PlayModes { repeat: Some(RepeatMode::One), shuffle: None, loop_file: Some(true) },
        ] {
            p.save_m3u(&f, modes).unwrap();
            // Every line MavPlayer adds is a comment to other players.
            let text = std::fs::read_to_string(&f).unwrap();
            assert_eq!(text.lines().filter(|l| !l.starts_with('#')).collect::<Vec<_>>(), ["/m/a.mkv", "/m/b.mkv"]);
            let one = open_paths(std::slice::from_ref(&f));
            assert_eq!((one.sources.len(), one.modes), (2, modes));
            // Opened with something else, it isn't that playlist any more.
            assert_eq!(open_paths(&[f.clone(), "/m/c.mkv".into()]).modes, PlayModes::default());
            let mut both = one;
            both.extend(vec![MediaSource::File("/m/c.mkv".into())].into());
            assert_eq!((both.sources.len(), both.modes), (3, PlayModes::default()));
        }
        let read = |text: &str| {
            std::fs::write(&f, text).unwrap();
            let file = read_playlist_file(&f).unwrap();
            (file.entries.len(), file.modes)
        };
        let loose = read("#EXTM3U\n#mavplayer-repeat: ALL\n#mavplayer-shuffle: On\n/m/a.mkv\n");
        let unknown = read("#EXTM3U\n#MAVPLAYER-REPEAT:sometimes\n#MAVPLAYER-LOOP-FILE:\n#é\n/m/a.mkv\n");
        let _ = std::fs::remove_file(&f);
        assert_eq!(loose, (1, PlayModes { repeat: Some(RepeatMode::All), shuffle: Some(true), loop_file: None }));
        assert_eq!(unknown, (1, PlayModes::default()));
    }

    #[test]
    fn non_utf8_playlists_are_read_lossily() {
        let f = std::env::temp_dir().join(format!("mavplayer-latin1-{}.m3u", std::process::id()));
        std::fs::write(&f, b"/m/caf\xe9.mp3\n/m/b.mp3\n").unwrap();
        let back = read_playlist_file(&f).unwrap();
        let _ = std::fs::remove_file(&f);
        assert!(back.lossy);
        assert_eq!(back.entries.len(), 2);
    }

    #[cfg(unix)]
    #[test]
    fn folder_scan_survives_symlink_loops() {
        let d = std::env::temp_dir().join(format!("mavplayer-scan-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("sub")).unwrap();
        std::fs::write(d.join("sub/x.mkv"), b"").unwrap();
        std::os::unix::fs::symlink(&d, d.join("sub/loop")).unwrap();
        let found = expand_paths(std::slice::from_ref(&d));
        let _ = std::fs::remove_dir_all(&d);
        assert_eq!(found.len(), 1, "{found:?}");
    }

    #[test]
    fn move_item_follows_current() {
        let mut p = pl(&["a", "b", "c", "d"]);
        p.current = Some(1);
        p.move_item(1, 3);
        assert_eq!(names(&p), ["a", "c", "d", "b"]);
        assert_eq!(p.current, Some(3));
        p.move_item(3, 0);
        assert_eq!(names(&p), ["b", "a", "c", "d"]);
        assert_eq!(p.current, Some(0));
    }
}
