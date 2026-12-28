//! Media being looked for: folders to search and playlists to read, on disks
//! that may be slow or gone, so each on a thread of its own. What they find
//! is used in the order it was asked for, however long each takes.

use super::player::PlayerView;
use crate::playlist::{self, Opened};
use crate::settings::OpenMode;
use gpui::{Context, Window};
use std::path::PathBuf;

/// What found media is for.
enum For {
    /// To open, with these subtitle files. `play`: nothing else was asked to
    /// play since.
    Open { subs: Vec<PathBuf>, play: bool },
    /// To add to the playlist, before this item (`None`: at the end).
    Add { before: Option<u64> },
}

struct Find {
    id: u64,
    what: For,
    /// `None` while still looking.
    found: Option<Opened>,
}

#[derive(Default)]
pub(super) struct Finds {
    /// Oldest first.
    pending: Vec<Find>,
    last_id: u64,
}

impl Finds {
    fn start(&mut self, what: For) -> u64 {
        self.last_id += 1;
        self.pending.push(Find { id: self.last_id, what, found: None });
        self.last_id
    }

    /// Something else was asked to play, or nothing at all: what is still
    /// being looked for doesn't any more. `keep`: it is added all the same.
    fn supersede_opens(&mut self, keep: bool) {
        self.pending.retain_mut(|f| match &mut f.what {
            For::Open { play, .. } => {
                *play = false;
                keep
            }
            For::Add { .. } => true,
        });
    }

    /// The next one to use, if it has been found. Media that replaces the
    /// playlist (`replaces`) needn't wait for what was to be added to it.
    fn take_ready(&mut self, replaces: bool) -> Option<(For, Opened)> {
        let i = self.pending.iter().enumerate().position(|(i, f)| {
            f.found.is_some() && (i == 0 || (replaces && matches!(f.what, For::Open { play: true, .. })))
        })?;
        let f = self.pending.remove(i);
        let found = f.found?;
        if replaces && matches!(f.what, For::Open { .. }) && !found.sources.is_empty() {
            self.pending.drain(..i);
        }
        Some((f.what, found))
    }
}

impl PlayerView {
    /// Opens what `find` comes up with, with subtitle files `subs`.
    pub(super) fn open_media(
        &mut self,
        find: impl FnOnce() -> Opened + Send + 'static,
        subs: Vec<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.supersede_opens();
        self.find(For::Open { subs, play: true }, find, window, cx);
    }

    /// Adds files (and what is in folders) to the playlist before index `at`.
    pub(super) fn enqueue_paths_at(
        &mut self,
        at: usize,
        paths: Vec<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if paths.is_empty() {
            return;
        }
        self.remember_dir(paths.first());
        // The item, not the index: the list may change meanwhile.
        let before = self.playlist.items.get(at).map(|it| it.id);
        self.find(For::Add { before }, move || playlist::expand_playlist_paths(&paths).into(), window, cx);
    }

    fn find(
        &mut self,
        what: For,
        find: impl FnOnce() -> Opened + Send + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let id = self.finds.start(what);
        let (tx, rx) = futures::channel::oneshot::channel();
        // (Not on GPUI's few background threads: a disk that doesn't answer
        // would hold one for good.)
        let search = move || {
            let _ = tx.send(find());
        };
        if let Err(e) = std::thread::Builder::new().name("find-media".into()).spawn(search) {
            log::warn!("could not start looking for media: {e}");
        }
        cx.spawn_in(window, async move |this, cx| {
            let found = rx.await.unwrap_or_default();
            let _ = this.update_in(cx, |v, window, cx| v.on_found(id, found, window, cx));
        })
        .detach();
    }

    fn on_found(&mut self, id: u64, found: Opened, window: &mut Window, cx: &mut Context<Self>) {
        let Some(find) = self.finds.pending.iter_mut().find(|f| f.id == id) else { return }; // called off
        find.found = Some(found);
        while let Some((what, media)) = self.finds.take_ready(!self.opens_append()) {
            // Using it mustn't call off what was asked for after it.
            let later = std::mem::take(&mut self.finds.pending);
            let end = self.playlist.items.len();
            match what {
                For::Open { subs, play: true } => {
                    self.next_subs = subs;
                    self.open_sources(media, window, cx);
                }
                For::Open { play: false, .. } => {
                    self.add_sources(end, media.sources, cx);
                }
                For::Add { .. } if media.sources.is_empty() => self.osd("No supported media files", cx),
                For::Add { before } => {
                    let at = before.and_then(|id| self.playlist.index_of(id)).unwrap_or(end);
                    self.enqueue_at(at, media.sources, window, cx);
                }
            }
            self.finds.pending = later;
        }
    }

    /// Opened files go after the ones in the playlist instead of replacing them.
    pub(super) fn opens_append(&self) -> bool {
        self.settings.open_mode == OpenMode::Append
    }

    /// Something else is to play, or nothing: call this when the user says so.
    pub(super) fn supersede_opens(&mut self) {
        self.finds.supersede_opens(self.opens_append());
    }

    /// The playlist is about to be another one: what was being looked for was
    /// for this one. Says whether files were still to be added to it.
    pub(super) fn call_off_finds(&mut self) -> bool {
        self.finds.pending.drain(..).any(|f| matches!(f.what, For::Add { .. }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::MediaSource;

    fn open() -> For {
        For::Open { subs: Vec::new(), play: true }
    }

    fn found(f: &mut Finds, id: u64) {
        let media = vec![MediaSource::Url(format!("{id}"))];
        f.pending.iter_mut().find(|f| f.id == id).unwrap().found = Some(media.into());
    }

    /// The numbers of those that can be used now, and whether each plays.
    fn ready(f: &mut Finds, replaces: bool) -> Vec<(String, bool)> {
        std::iter::from_fn(|| f.take_ready(replaces))
            .map(|(what, m)| {
                let MediaSource::Url(id) = &m.sources[0] else { unreachable!() };
                (id.clone(), matches!(what, For::Open { play: true, .. }))
            })
            .collect()
    }

    fn used(list: &[(&str, bool)]) -> Vec<(String, bool)> {
        list.iter().map(|(id, plays)| (id.to_string(), *plays)).collect()
    }

    #[test]
    fn additions_keep_their_order() {
        let mut f = Finds::default();
        let (a, b) = (f.start(For::Add { before: None }), f.start(For::Add { before: None }));
        found(&mut f, b);
        assert_eq!(ready(&mut f, true), []);
        found(&mut f, a);
        assert_eq!(ready(&mut f, true), used(&[("1", false), ("2", false)]));
    }

    #[test]
    fn the_last_open_plays() {
        // Replacing the playlist: the earlier one is dropped, as is what was
        // to be added to the playlist it replaces; later additions follow.
        let mut f = Finds::default();
        f.start(For::Add { before: None });
        f.start(open());
        f.supersede_opens(false);
        let (b, c) = (f.start(open()), f.start(For::Add { before: None }));
        found(&mut f, c);
        assert_eq!(ready(&mut f, true), []);
        found(&mut f, b);
        assert_eq!(ready(&mut f, true), used(&[("3", true), ("4", false)]));
        assert!(f.pending.is_empty());
    }

    #[test]
    fn appended_opens_all_count_but_only_the_last_plays() {
        let mut f = Finds::default();
        let a = f.start(open());
        f.supersede_opens(true);
        let b = f.start(open());
        found(&mut f, b);
        assert_eq!(ready(&mut f, false), []);
        found(&mut f, a);
        assert_eq!(ready(&mut f, false), used(&[("1", false), ("2", true)]));
    }
}
