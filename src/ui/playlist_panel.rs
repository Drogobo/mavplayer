//! The playlist panel: its header, the rows with their previews, drag and
//! drop, the preview beside it, and its menus. What the actions do is in
//! `player.rs`; previews are read in `playlist_thumbnails.rs`.

use super::cache_badges::{Availability, Entry};
use super::dialogs::Dialog;
use super::menu::MenuItem as M;
use super::player::{Drag, PlayerView};
use super::playlist_thumbnails::{Hover, Key, Make};
use super::render::frac_in;
use super::theme::Theme;
use super::thumbnails::Preview;
use super::widgets::{SCROLLBAR_W, format_time, icon, scrollbar};
use super::{album_art::AlbumArt, fields::Field, menu};
use crate::engine::{MediaSource, Status, thumbnails::representative_fraction, waveform::Peaks};
use crate::icons::Icon;
use crate::playlist::{PlaylistItem, is_audio_path};
use crate::settings::PlaylistThumbnails;
use gpui::{
    AnyElement, AvailableSpace, Bounds, ClickEvent, Context, CursorStyle, Div, DragMoveEvent, ExternalPaths, Focusable,
    Hsla, MouseButton, MouseDownEvent, MouseMoveEvent, Pixels, Point, ScrollWheelEvent, SharedString, Stateful,
    UniformList, Window, canvas, deferred, div, point, prelude::*, px, relative, rgba, size,
};
use std::cell::Cell;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

/// Height of a row, without and with a picture.
const ROW_H: f32 = 34.0;
const PICTURE_ROW_H: f32 = 52.0;
/// Rows on each side of the ones on screen that have their pictures read
/// ahead, so that they are there when scrolled to.
const READ_AHEAD: usize = 10;
/// The list's vertical padding (`py_1`).
const LIST_PAD: f32 = 4.0;
/// Size of a row's picture.
const PICTURE: (f32, f32) = (72.0, 44.0);
/// The panel is at least this wide, and leaves the video at least as much.
const MIN_WIDTH: f32 = 120.0;

/// A playlist row or selected group being dragged to a new position.
pub struct PlaylistDrag {
    ids: Rc<[u64]>,
    anchor: u64,
    title: SharedString,
}

/// What follows the pointer while a playlist row is dragged.
struct PlaylistDragPreview {
    title: SharedString,
    theme: Theme,
    /// Where the row was grabbed, relative to its top-left corner. GPUI draws
    /// the preview at `pointer - grab`, so the tag is pushed out by this much
    /// to sit just below and to the right of the pointer.
    grab: Point<Pixels>,
}

impl Render for PlaylistDragPreview {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme;
        div().pl(self.grab.x + px(14.)).pt(self.grab.y + px(12.)).child(
            div()
                .max_w(px(280.))
                .px_3()
                .py_1()
                .rounded(px(6.))
                .bg(t.surface)
                .border_1()
                .border_color(t.accent)
                .shadow_md()
                .text_size(px(13.))
                .text_color(t.text)
                .truncate()
                .child(self.title.clone()),
        )
    }
}

/// What a row shows in its picture slot.
enum RowPicture {
    Image(Preview),
    Waveform(Arc<Peaks>),
    Icon(Icon),
}

/// How one row looks now.
struct RowLook {
    title: SharedString,
    /// `None` when rows don't have pictures.
    picture: Option<RowPicture>,
    /// The filmstrip the row scrubs through.
    key: Option<Key>,
    /// Which previews of it are in the cache.
    cached: Availability,
    is_current: bool,
    hovered: bool,
}

/// What the rows of one list render have in common.
struct RowContext {
    /// The selected items, in playlist order: what dragging one of them moves.
    selected: Rc<[u64]>,
    /// Something is being dragged (hover effects wait).
    dragging: bool,
    /// Rows can be dragged, which needs every row to be listed.
    can_drag: bool,
}

/// The icon a row shows in place of a picture or waveform it doesn't have:
/// what the file holds once probed, otherwise a guess from the source.
fn media_icon(it: &PlaylistItem) -> Icon {
    let audio = match &it.source {
        _ if it.video_stream.is_some() => false,
        _ if it.audio_stream.is_some() => true,
        MediaSource::Cd { .. } => true,
        MediaSource::File(path) => is_audio_path(path),
        _ => false,
    };
    if audio { Icon::Audio } else { Icon::Video }
}

/// Says that an item's waveform is in the cache.
fn waveform_badge(color: Hsla) -> impl IntoElement {
    canvas(
        |_, _, _| (),
        move |bounds, _, window, _| {
            for (i, h) in [3.0, 7.0, 11.0, 5.0, 8.0].into_iter().enumerate() {
                let origin = point(bounds.origin.x + px(i as f32 * 2.4), bounds.origin.y + px((12.0 - h) * 0.5));
                window.paint_quad(gpui::fill(Bounds::new(origin, size(px(1.5), px(h))), color));
            }
        },
    )
    .size(px(12.))
}

/// The waveform of an item without video, in place of a picture.
fn waveform_picture(peaks: Arc<Peaks>, color: Hsla) -> impl IntoElement {
    canvas(
        |_, _, _| (),
        move |bounds, _, window, _| {
            if peaks.is_empty() {
                return;
            }
            let (w, h) = (f32::from(bounds.size.width), f32::from(bounds.size.height));
            if w <= 0.0 || h <= 0.0 {
                return;
            }
            let columns = (w.ceil() as usize).clamp(1, 256);
            for x in 0..columns {
                let from = x * peaks.len() / columns;
                let to = ((x + 1) * peaks.len() / columns).max(from + 1).min(peaks.len());
                let slice = &peaks[from..to];
                let lo = slice.iter().map(|p| p[0]).min().unwrap_or(0) as f32 / 32768.0;
                let hi = slice.iter().map(|p| p[1]).max().unwrap_or(0) as f32 / 32768.0;
                let top = (h * (1.0 - hi) * 0.5).clamp(0.0, h);
                let bottom = (h * (1.0 - lo) * 0.5).clamp(top, h);
                window.paint_quad(gpui::fill(
                    Bounds::new(
                        point(bounds.origin.x + px(x as f32 * w / columns as f32), bounds.origin.y + px(top)),
                        size(px((w / columns as f32).max(1.0)), px((bottom - top).max(1.0))),
                    ),
                    color,
                ));
            }
        },
    )
    .w(px(PICTURE.0))
    .h(px(PICTURE.1))
    .flex_none()
}

/// The line that shows where a dragged row would go.
fn drop_marker(t: Theme) -> Div {
    div().absolute().left_1().right_1().h(px(2.)).rounded_full().bg(t.accent)
}

fn max_width(window: &Window) -> f32 {
    (f32::from(window.viewport_size().width) - MIN_WIDTH).max(MIN_WIDTH)
}

/// A menu entry that does something to the playlist items `ids`.
fn on_items(
    label: impl Into<SharedString>,
    ids: &Rc<[u64]>,
    run: impl Fn(&mut PlayerView, &[u64], &mut Window, &mut Context<PlayerView>) + 'static,
) -> M {
    let ids = ids.clone();
    M::action(label, move |this, w, cx| run(this, &ids, w, cx))
}

impl PlayerView {
    pub(super) fn playlist_row_height(&self) -> f32 {
        if self.settings.playlist_thumbnails.inline() { PICTURE_ROW_H } else { ROW_H }
    }

    /// The panel's width: as set, if the window has room for it.
    fn playlist_width(&self, window: &Window) -> f32 {
        self.settings.playlist_width.clamp(MIN_WIDTH, max_width(window))
    }

    pub(super) fn playlist_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let t = self.theme;
        let width = self.playlist_width(window);
        let filter = self.playlist_filter_open.then(|| self.input(Field::PlaylistFilter, window, cx));
        let rows = self.visible_playlist_indices(cx);
        let unsaved = self.playlist_unsaved(self.playlist_library.active);
        let body = if self.playlist.items.is_empty() {
            self.empty_playlist(cx)
        } else if rows.is_empty() {
            div()
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(13.))
                .text_color(t.text_dim)
                .child("No matching playlist items")
                .into_any_element()
        } else {
            let bar = self.pl_scroll.0.borrow().base_handle.clone();
            div()
                .relative()
                .flex_1()
                .min_h_0()
                .flex()
                .flex_col()
                .child(self.playlist_list(rows, cx))
                .child(scrollbar("playlist-bar", &bar, t))
                .into_any_element()
        };

        let panel_bounds = self.playlist_bounds.clone();
        div()
            .id("playlist-panel")
            .child(canvas(move |b, _, _| panel_bounds.set(b), |_, _, _, _| {}).absolute().size_full())
            .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, window, cx| {
                this.playlist_previews.pointer = Some(ev.position);
                this.update_playlist_autohide(window, cx);
            }))
            .relative()
            .w(px(width))
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .bg(t.surface)
            .border_l_1()
            .border_color(t.chrome_border)
            .child(self.playlist_header(unsaved, cx))
            .children(filter.map(|input| div().px_2().py_1().border_b_1().border_color(t.chrome_border).child(input)))
            .child(
                div()
                    .id("playlist-list-focus")
                    .track_focus(&self.playlist_focus)
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .child(body)
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, w, cx| {
                            w.focus(&this.playlist_focus);
                            cx.notify();
                        }),
                    ),
            )
            .when(unsaved, |d| d.child(self.playlist_unsaved_bar(cx)))
            .child(self.playlist_resize_handle(window, cx))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, ev: &MouseDownEvent, _, cx| {
                    let items = this.playlist_panel_menu();
                    this.open_menu(items, ev.position, None, cx);
                    cx.stop_propagation();
                }),
            )
            .on_scroll_wheel(cx.listener(|this, _: &ScrollWheelEvent, _, cx| {
                if this.menu.is_none() && this.playlist_previews.hover.take().is_some() {
                    cx.notify();
                }
            }))
            .into_any_element()
    }

    // ───────────────────────── header, filter, footer ─────────────────────────

    fn playlist_header(&self, unsaved: bool, cx: &mut Context<Self>) -> Div {
        let t = self.theme;
        type Click = fn(&mut PlayerView, &ClickEvent, &mut Window, &mut Context<PlayerView>);
        let buttons: [(&'static str, Icon, &str, Click); 6] = [
            ("pl-open", Icon::PlaylistFile, "Open playlist file", |this, _, w, cx| {
                this.prompt_open_playlist_file(w, cx)
            }),
            ("pl-search", Icon::Search, "Filter playlist", |this, _, w, cx| this.toggle_playlist_filter(w, cx)),
            ("pl-add", Icon::Add, "Add files", |this, _, w, cx| this.prompt_playlist_add(false, w, cx)),
            ("pl-folder", Icon::OpenFolder, "Add folder", |this, _, w, cx| this.prompt_playlist_add(true, w, cx)),
            ("pl-save", Icon::Save, "Export playlist (M3U)", |this, _, w, cx| this.save_playlist(w, cx)),
            ("pl-clear", Icon::Clear, "Clear playlist", |this, _, w, cx| {
                this.call_off_finds();
                this.stop(w, cx);
                this.clear_playlist();
                cx.notify();
            }),
        ];
        div()
            .flex()
            .items_center()
            .gap_1()
            .px_2()
            .h(px(40.))
            .border_b_1()
            .border_color(t.chrome_border)
            .child(self.playlist_switch(unsaved, cx))
            .children(buttons.map(|(id, i, tip, click)| self.icon_button(id, i, tip, t, click, cx)))
    }

    /// The playlist's name and totals; a click lists the other playlists.
    fn playlist_switch(&self, unsaved: bool, cx: &mut Context<Self>) -> Stateful<Div> {
        let t = self.theme;
        let items = &self.playlist.items;
        let total: f64 = items.iter().filter_map(|i| i.duration).sum();
        let selected = self.playlist_selection.items(items).count();
        let mut summary = format!("{} item{}", items.len(), if items.len() == 1 { "" } else { "s" });
        if total > 0.0 {
            summary += &format!(" · {}", format_time(total));
        }
        if selected > 1 {
            summary += &format!(" · {selected} selected");
        }
        let bounds = Rc::new(Cell::new(Bounds::default()));
        let measured = bounds.clone();
        div()
            .id("playlist-switch")
            .relative()
            .flex_1()
            .min_w_0()
            .flex()
            .items_center()
            .gap_1()
            .rounded(px(4.))
            .cursor_pointer()
            .hover(|s| s.bg(t.hover))
            .child(canvas(move |b, _, _| measured.set(b), |_, _, _, _| {}).absolute().size_full())
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .flex()
                            .text_size(px(13.))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child(div().min_w_0().truncate().child(self.playlist_library.name().to_owned()))
                            // Outside the name, so a long one doesn't cut it off.
                            .when(unsaved, |d| d.child(div().flex_none().child("*"))),
                    )
                    .child(div().text_size(px(11.)).text_color(t.text_dim).truncate().child(summary)),
            )
            .child(icon(Icon::DropDown, px(12.), t.text_dim))
            .on_click(cx.listener(move |this, ev: &ClickEvent, _, cx| {
                if ev.is_right_click() {
                    return;
                }
                let items = this.playlist_switch_menu(true);
                this.open_menu(items, menu::below(bounds.get()), None, cx);
                cx.stop_propagation();
            }))
    }

    /// What the playlist is filtered by, if it is.
    pub(super) fn playlist_filter(&self, cx: &gpui::App) -> Option<String> {
        let text = self.input_text(Field::PlaylistFilter, cx).trim().to_lowercase();
        (self.playlist_filter_open && !text.is_empty()).then_some(text)
    }

    /// Typing goes to the filter box.
    pub(super) fn playlist_filter_focused(&self, window: &Window, cx: &gpui::App) -> bool {
        self.inputs.get(&Field::PlaylistFilter).is_some_and(|input| input.focus_handle(cx).is_focused(window))
    }

    fn toggle_playlist_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.playlist_filter_open = !self.playlist_filter_open;
        if self.playlist_filter_open {
            let input = self.input(Field::PlaylistFilter, window, cx);
            window.focus(&input.focus_handle(cx));
        } else {
            window.focus(&self.playlist_focus);
        }
        cx.notify();
    }

    /// Under the playlist while it has changes that aren't saved.
    fn playlist_unsaved_bar(&self, cx: &mut Context<Self>) -> Div {
        let t = self.theme;
        let slot = self.playlist_library.active_slot();
        let (text, can_save) = if slot.missing {
            ("Changes not saved: the file is missing", false)
        } else if slot.read_only {
            ("Changes not saved: the file can't be written", false)
        } else {
            ("Some changes not saved", self.playlist_library.writable)
        };
        div()
            .flex_none()
            .flex()
            .items_center()
            .gap_2()
            .px_2()
            .min_h(px(40.))
            .py_1()
            .border_t_1()
            .border_color(t.chrome_border)
            .bg(t.accent_soft)
            .child(div().flex_1().min_w_0().text_size(px(12.)).text_color(t.accent).child(text))
            .when(can_save, |d| {
                d.child(
                    self.text_button(
                        "playlist-save-changes",
                        "Save",
                        false,
                        |this, _, _, cx| {
                            this.save_playlist_workspace(cx);
                            cx.notify();
                        },
                        cx,
                    )
                    .flex_none()
                    .h(px(26.)),
                )
            })
    }

    /// The panel's left edge, which drags its width.
    fn playlist_resize_handle(&self, window: &Window, cx: &mut Context<Self>) -> Stateful<Div> {
        let viewport = window.viewport_size();
        let (width, max) = (self.playlist_width(window), max_width(window));
        div()
            .id("playlist-resize")
            .absolute()
            .left_0()
            .top_0()
            .bottom_0()
            .w(px(5.))
            .cursor(CursorStyle::ResizeLeftRight)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                    let start_x = f32::from(ev.position.x);
                    this.drag = Some(Drag {
                        bounds: Rc::new(Cell::new(Bounds::new(point(px(0.), px(0.)), viewport))),
                        vertical: false,
                        last: 0.,
                        on_change: Rc::new(move |this, fraction, _, _| {
                            let x = fraction * f32::from(viewport.width);
                            this.settings.playlist_width = (width + start_x - x).clamp(MIN_WIDTH, max);
                        }),
                        on_release: Some(Rc::new(|this, _, _, _| this.settings.save())),
                    });
                    cx.stop_propagation();
                }),
            )
    }

    fn empty_playlist(&self, cx: &mut Context<Self>) -> AnyElement {
        let t = self.theme;
        div()
            .id("empty-playlist-drop")
            .flex_1()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_2()
            .text_color(t.text_dim)
            .text_size(px(13.))
            .child(icon(Icon::Playlist, px(32.), t.text_disabled))
            .child("The playlist is empty")
            .child(div().text_size(px(12.)).child("Drop files here to add them"))
            .on_drop(cx.listener(|this, paths: &ExternalPaths, window, cx| {
                this.dropping = false;
                this.pl_drop = None;
                this.enqueue_paths_at(0, paths.paths().to_vec(), window, cx);
                cx.stop_propagation();
                cx.notify();
            }))
            .drag_over::<ExternalPaths>(|s, _, _, _| s)
            .into_any_element()
    }

    // ───────────────────────── rows ─────────────────────────

    /// The list of `rows` (playlist indices), and what dropping on it does.
    fn playlist_list(&self, rows: Vec<usize>, cx: &mut Context<Self>) -> UniformList {
        gpui::uniform_list(
            "playlist-items",
            rows.len(),
            cx.processor(move |this, range, _, cx| this.playlist_rows(&rows, range, cx)),
        )
        .track_scroll(self.pl_scroll.clone())
        .flex_1()
        .py_1()
        .pl_1()
        .pr(px(SCROLLBAR_W))
        .on_drag_move(cx.listener(|this, ev: &DragMoveEvent<ExternalPaths>, _, cx| {
            if this.playlist_filter(cx).is_none() {
                let at = this.playlist_gap_at(ev.bounds, ev.event.position);
                this.set_playlist_drop(at, cx);
            }
        }))
        .on_drag_move(cx.listener(|this, ev: &DragMoveEvent<PlaylistDrag>, window, cx| {
            cx.set_active_drag_cursor_style(CursorStyle::ClosedHand, window);
            if this.playlist_filter(cx).is_some() {
                return;
            }
            let drag = ev.drag(cx);
            let at = if drag.ids.len() == 1 {
                this.playlist_gap_at(ev.bounds, ev.event.position)
            } else {
                this.playlist_row_at(ev.bounds, ev.event.position)
                    .and_then(|row| this.playlist.group_drop_gap(&drag.ids, drag.anchor, row as usize))
            };
            this.set_playlist_drop(at, cx);
        }))
        .on_drop(cx.listener(|this, paths: &ExternalPaths, window, cx| {
            let gap = if this.playlist_filter(cx).is_none() { this.pl_drop.take() } else { None };
            this.dropping = false;
            let at = gap.unwrap_or(this.playlist.items.len());
            this.enqueue_paths_at(at, paths.paths().to_vec(), window, cx);
            cx.stop_propagation();
            cx.notify();
        }))
        .on_drop(cx.listener(|this, d: &PlaylistDrag, _, cx| {
            let Some(at) = this.pl_drop.take() else {
                return;
            };
            if d.ids.len() == 1 && !this.playlist_selection.contains(d.ids[0]) {
                this.playlist_selection.single(d.ids[0]);
            }
            this.drop_playlist_items(&d.ids, at, cx);
        }))
    }

    /// Where `pos` is over the list, in rows from its top (2.5: the middle of
    /// the third), or `None` outside it.
    fn playlist_row_at(&self, list: Bounds<Pixels>, pos: Point<Pixels>) -> Option<f32> {
        if !list.contains(&pos) {
            return None;
        }
        let scroll = self.pl_scroll.0.borrow().base_handle.offset().y;
        let y = f32::from(pos.y - list.top() - scroll) - LIST_PAD;
        Some((y / self.playlist_row_height()).max(0.0))
    }

    /// The gap between rows nearest to `pos`: where a drop there inserts.
    fn playlist_gap_at(&self, list: Bounds<Pixels>, pos: Point<Pixels>) -> Option<usize> {
        self.playlist_row_at(list, pos).map(|row| (row.round() as usize).min(self.playlist.items.len()))
    }

    fn set_playlist_drop(&mut self, at: Option<usize>, cx: &mut Context<Self>) {
        if at != self.pl_drop {
            self.pl_drop = at;
            cx.notify();
        }
    }

    fn playlist_rows(&mut self, rows: &[usize], range: Range<usize>, cx: &mut Context<Self>) -> Vec<Stateful<Div>> {
        // The list also asks for row 0 alone, to measure it: that isn't what
        // is on screen.
        let measuring = range == (0..1) && rows.len() > 1;
        if !measuring {
            self.want_row_pictures(rows, range.clone());
        }
        let context = RowContext {
            selected: self.playlist_selection.ids(&self.playlist.items).into(),
            dragging: cx.has_active_drag(),
            can_drag: self.playlist_filter(cx).is_none(),
        };
        rows[range].iter().map(|&index| self.playlist_row(index, &context, cx)).collect()
    }

    /// Tells the readers behind badges, thumbnails and covers which of `rows`
    /// are on screen (`range`), and wakes them if any lacks something.
    fn want_row_pictures(&mut self, rows: &[usize], range: Range<usize>) {
        // On screen first, then outwards from there.
        let around = (0..READ_AHEAD).flat_map(|n| [range.end.checked_add(n), range.start.checked_sub(n + 1)]);
        let order = range.clone().chain(around.flatten()).filter_map(|row| rows.get(row).copied());
        let order: Vec<usize> = order.filter(|&index| index < self.playlist.items.len()).collect();
        let items = || order.iter().map(|&index| &self.playlist.items[index]);

        self.cache_badges.set_rows(items().filter_map(Entry::new).collect());
        let mut waiting = self.cache_badges.is_waiting();
        if self.settings.playlist_thumbnails.inline() {
            if self.settings.album_art {
                let retired = self.album_art.set_rows(items().filter_map(AlbumArt::path).map(Into::into).collect());
                waiting |= self.album_art.is_waiting();
                self.retire_images(retired);
            }
            let keys: Vec<(Key, f64)> = order
                .iter()
                .map(|&i| &self.playlist.items[i])
                .filter_map(|it| Some((Key::new(it)?, it.duration?)))
                .collect();
            for (key, duration) in &keys {
                self.representative(key, *duration);
            }
            self.playlist_previews.set_rows(&keys.into_iter().map(|(key, _)| key).collect::<Vec<_>>());
            waiting |= self.playlist_previews.is_waiting();
        }
        if waiting {
            self.waker.wake();
        }
    }

    /// The picture that stands for a video, if it has been read. Otherwise it
    /// will be.
    fn representative(&mut self, key: &Key, duration: f64) -> Option<Preview> {
        let chosen = key.representative_time(&self.settings, duration);
        if let Some(preview) = self.thumbnails.for_playlist(key, chosen) {
            return Some(preview.clone());
        }
        let default = duration * representative_fraction(&key.path);
        self.playlist_previews.inline_pair(key, chosen, default)
    }

    /// The cached picture of a file nearest to `time`.
    fn cached_preview(&self, key: &Key, time: f64) -> Option<&Preview> {
        self.thumbnails.for_playlist(key, time).or_else(|| self.playlist_previews.scrub(key, time))
    }

    /// What row `index` shows in its picture slot.
    fn row_picture(&mut self, index: usize, key: Option<&Key>, entry: Option<&Entry>) -> RowPicture {
        let it = &self.playlist.items[index];
        if self.settings.album_art
            && let Some(cover) = AlbumArt::path(it).and_then(|path| self.album_art.get(path))
        {
            return RowPicture::Image(cover.clone());
        }
        if it.video_stream.is_none()
            && let Some(peaks) = entry.and_then(|entry| self.cache_badges.waveform(entry))
        {
            return RowPicture::Waveform(peaks);
        }
        let fallback = RowPicture::Icon(media_icon(it));
        let Some(key) = key else { return fallback };
        let duration = it.duration.unwrap_or(0.0);
        // The pointer on the row scrubs through the file, right in the row.
        let scrubbed = match &self.playlist_previews.hover {
            Some(h) if h.id == it.id && self.settings.playlist_thumbnails == PlaylistThumbnails::Inline => {
                self.cached_preview(key, h.time()).cloned()
            }
            _ => None,
        };
        scrubbed.or_else(|| self.representative(key, duration)).map_or(fallback, RowPicture::Image)
    }

    fn playlist_row(&mut self, index: usize, context: &RowContext, cx: &mut Context<Self>) -> Stateful<Div> {
        let t = self.theme;
        let mode = self.settings.playlist_thumbnails;
        let it = &self.playlist.items[index];
        let (key, entry) = (Key::new(it), Entry::new(it));
        let picture = mode.inline().then(|| self.row_picture(index, key.as_ref(), entry.as_ref()));
        let it = &self.playlist.items[index];
        let id = it.id;
        let is_current = self.playlist.current == Some(index);
        let selected = self.playlist_selection.contains(id);
        let hovered = self.playlist_hovered == Some(id) && self.menu.is_none() && !context.dragging;
        let title = SharedString::from(it.display_title());
        let drag = PlaylistDrag {
            ids: if selected { context.selected.clone() } else { Rc::new([id]) },
            anchor: id,
            title: if selected && context.selected.len() > 1 {
                format!("{} items", context.selected.len()).into()
            } else {
                title.clone()
            },
        };
        let leading = if hovered || is_current {
            self.row_play_button(id, is_current, cx).into_any_element()
        } else {
            format!("{}", index + 1).into_any_element()
        };
        let cached = entry.map(|entry| self.cache_badges.get(&entry)).unwrap_or_default();
        let look = RowLook { title, picture, key, cached, is_current, hovered };
        let last = index + 1 == self.playlist.items.len();
        let drop_at = self.pl_drop.filter(|_| context.dragging);
        div()
            .id(("pl-row", id))
            .relative()
            .h(px(self.playlist_row_height()))
            .w_full()
            .px_2()
            .flex()
            .items_center()
            .gap_2()
            .rounded(px(6.))
            .when(is_current, |d| d.bg(t.accent_soft))
            .when(selected && !is_current, |d| d.bg(t.pressed))
            .hover(|s| s.bg(t.hover))
            .child(self.row_hover_sync(id, cx))
            // Drawn over the row rather than as its own border, which
            // would push the icon and title over by a pixel.
            .when(selected && is_current, |d| {
                d.child(div().absolute().inset_0().rounded(px(6.)).border_1().border_color(t.accent))
            })
            .on_hover(cx.listener(move |this, over: &bool, _, cx| {
                this.set_row_hovered(id, *over, cx);
                if !*over && this.menu.is_none() && this.playlist_previews.end_hover(id) {
                    cx.notify();
                }
            }))
            .child(
                div()
                    .w(px(22.))
                    .flex_none()
                    .flex()
                    .justify_center()
                    .items_center()
                    .text_size(px(11.))
                    .text_color(t.text_dim)
                    .child(leading),
            )
            .when(mode == PlaylistThumbnails::None && (it.video_stream.is_some() || it.audio_stream.is_some()), |d| {
                d.child(icon(media_icon(it), px(14.), t.text_dim))
            })
            .child(self.row_body(it, look, cx))
            .child(div().w(px(22.)).flex_none().when(hovered, |d| d.child(self.row_remove_button(id, cx))))
            .when(drop_at == Some(index), |d| d.child(drop_marker(t).top(px(-1.))))
            .when(last && drop_at == Some(index + 1), |d| d.child(drop_marker(t).bottom(px(-1.))))
            .when(context.can_drag, |d| {
                d.on_drag(drag, move |d, grab, _, cx| {
                    let title = d.title.clone();
                    cx.new(|_| PlaylistDragPreview { title, theme: t, grab })
                })
            })
            .on_click(cx.listener(move |this, ev: &ClickEvent, w, cx| this.on_row_click(id, ev, w, cx)))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, ev: &MouseDownEvent, w, cx| this.on_row_right_click(id, ev.position, w, cx)),
            )
    }

    /// The part of a row that scrubs through the file: its picture, title,
    /// badges and length.
    fn row_body(&self, it: &PlaylistItem, look: RowLook, cx: &mut Context<Self>) -> Stateful<Div> {
        let RowLook { title, picture, key, cached, is_current, hovered } = look;
        let t = self.theme;
        let mode = self.settings.playlist_thumbnails;
        let id = it.id;
        let is_video = it.video_stream.is_some();
        let inline = picture.is_some();
        let hover = self.playlist_previews.hover.as_ref().filter(|h| h.id == id);
        // Scrubbing reads cached filmstrip samples. Without them a row has
        // nothing to scrub through, so it behaves like a static thumbnail.
        let scrub_key = key.filter(|key| mode.scrubbing() && (cached.video || self.cached_preview(key, 0.0).is_some()));
        let playhead = hover
            .filter(|h| hovered && mode.scrubbing() && self.dialog.is_none() && h.duration > 0.0)
            .and_then(|h| Some((self.cached_preview(&h.key, h.time())?.time / h.duration).clamp(0.0, 1.0) as f32));
        // Scrubbing in the row itself, its length gives way to the position.
        let time = hover.filter(|_| mode == PlaylistThumbnails::Inline).map(Hover::time).or(it.duration);
        let subtitles = is_video && it.has_subtitles;
        let (video_badge, audio_badge) = (!inline && cached.video, !inline && cached.audio);
        div()
            .id(("pl-scrub", id))
            .relative()
            .flex_1()
            .min_w_0()
            .h_full()
            .overflow_hidden()
            .flex()
            .items_center()
            .gap_2()
            .when_some(scrub_key, |d, key| self.scrub_on_hover(d, it, key, cx))
            .when_some(picture, |d, picture| {
                let slot = div().relative().w(px(PICTURE.0)).h(px(PICTURE.1)).flex_none();
                let slot = slot.flex().items_center().justify_center();
                d.child(
                    match picture {
                        RowPicture::Image(p) => slot.child(p.element(PICTURE.0, PICTURE.1)),
                        RowPicture::Waveform(peaks) => slot.child(waveform_picture(peaks, t.accent)),
                        RowPicture::Icon(i) => slot.rounded(px(4.)).bg(t.hover).child(icon(i, px(20.), t.text_dim)),
                    }
                    .when(cached.audio && is_video, |d| {
                        d.child(
                            div()
                                .absolute()
                                .bottom_0()
                                .right_0()
                                .rounded(px(2.))
                                .bg(rgba(0x000000b0))
                                .p(px(2.))
                                .child(waveform_badge(gpui::white())),
                        )
                    }),
                )
            })
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(px(13.))
                    .text_color(if it.failed {
                        t.text_disabled
                    } else if is_current {
                        t.accent
                    } else {
                        t.text
                    })
                    .child(title),
            )
            .when(video_badge || audio_badge || subtitles, |d| {
                d.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(2.))
                        .flex_none()
                        .when(video_badge, |d| d.child(icon(Icon::Video, px(12.), t.text_dim)))
                        .when(audio_badge, |d| d.child(waveform_badge(t.text_dim)))
                        .when(subtitles, |d| d.child(icon(Icon::Subtitles, px(12.), t.text_dim))),
                )
            })
            .child(
                div()
                    .flex_none()
                    .text_size(px(11.))
                    .text_color(t.text_dim)
                    .child(time.map(format_time).unwrap_or_default()),
            )
            .when_some(playhead, |d, f| {
                d.child(
                    div().absolute().left(relative(f)).top_0().bottom_0().w(px(1.)).bg(rgba(0x409cffff)).shadow_sm(),
                )
            })
    }

    /// Makes `body` show the picture at the pointer's place in the file.
    fn scrub_on_hover(
        &self,
        body: Stateful<Div>,
        it: &PlaylistItem,
        key: Key,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let (id, duration) = (it.id, it.duration.unwrap_or(0.0));
        let bounds = Rc::new(Cell::new(Bounds::default()));
        let measured = bounds.clone();
        body.child(canvas(move |b, _, _| measured.set(b), |_, _, _, _| {}).absolute().size_full())
            .on_mouse_move(cx.listener(move |this, ev: &MouseMoveEvent, _, cx| {
                let bounds = bounds.get();
                if cx.has_active_drag()
                    || this.menu.is_some()
                    || this.dialog.is_some()
                    || !bounds.contains(&ev.position)
                    || bounds.size.width <= px(0.)
                {
                    return;
                }
                let fraction = frac_in(bounds, ev.position, false);
                this.playlist_previews.hover = Some(Hover { id, key: key.clone(), duration, fraction, bounds });
                this.refresh_playlist_hover(cx);
                cx.notify();
            }))
            .on_hover(cx.listener(move |this, over: &bool, _, cx| {
                if !*over && this.menu.is_none() && this.playlist_previews.end_hover(id) {
                    this.refresh_playlist_hover(cx);
                    cx.notify();
                }
            }))
    }

    /// GPUI reports hover only when the mouse moves. When a removal slides
    /// another row under a still cursor, this check at paint time makes that
    /// row hovered at once, so its remove button can be clicked right away.
    fn row_hover_sync(&self, id: u64, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let marked = self.playlist_hovered == Some(id);
        let view = cx.entity().downgrade();
        canvas(
            |b, window, _| window.insert_hitbox(b, gpui::HitboxBehavior::Normal),
            move |_, hitbox, window, cx| {
                let over = hitbox.is_hovered(window) && !cx.has_active_drag();
                if over == marked {
                    return;
                }
                cx.defer(move |cx| {
                    view.update(cx, |this, cx| {
                        if this.menu.is_none() {
                            this.set_row_hovered(id, over, cx);
                        }
                    })
                    .ok();
                });
            },
        )
        .absolute()
        .size_full()
    }

    fn set_row_hovered(&mut self, id: u64, over: bool, cx: &mut Context<Self>) {
        if over != (self.playlist_hovered == Some(id)) {
            self.playlist_hovered = over.then_some(id);
            cx.notify();
        }
    }

    fn row_play_button(&self, id: u64, is_current: bool, cx: &mut Context<Self>) -> Stateful<Div> {
        let playing = is_current
            && self.player.is_active()
            && !self.player.paused()
            && self.player.with_state(|s| s.status != Status::Ended);
        self.row_button(
            ("pl-play", id),
            if playing { Icon::Pause } else { Icon::Play },
            if playing { "Pause" } else { "Play" },
            move |this, w, cx| {
                let Some(index) = this.playlist.index_of(id) else { return };
                if this.playlist.current == Some(index) && this.player.is_active() {
                    this.player.toggle_pause();
                } else {
                    this.play_index(index, w, cx);
                }
                cx.notify();
            },
            cx,
        )
    }

    fn row_remove_button(&self, id: u64, cx: &mut Context<Self>) -> Stateful<Div> {
        self.row_button(
            ("pl-remove", id),
            Icon::Delete,
            "Remove from playlist",
            move |this, w, cx| this.remove_playlist_items(&[id], w, cx),
            cx,
        )
    }

    /// A button in a row: a click on it isn't one on the row.
    fn row_button(
        &self,
        id: (&'static str, u64),
        i: Icon,
        tip: &str,
        run: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let on_click = move |this: &mut Self, ev: &ClickEvent, w: &mut Window, cx: &mut Context<Self>| {
            if ev.is_right_click() {
                return;
            }
            cx.stop_propagation();
            w.focus(&this.playlist_focus);
            run(this, w, cx);
        };
        self.icon_button(id, i, tip, self.theme, on_click, cx)
            .size(px(22.))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
    }

    fn on_row_click(&mut self, id: u64, ev: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        if ev.is_right_click() {
            return;
        }
        window.focus(&self.playlist_focus);
        let Some(index) = self.playlist.index_of(id) else { return };
        let modifiers = ev.modifiers();
        let control = modifiers.control || modifiers.platform;
        let visible = self.visible_playlist_indices(cx);
        self.playlist_selection.click_visible(&self.playlist.items, &visible, index, control, modifiers.shift);
        if !control && !modifiers.shift && ev.click_count() == 2 {
            self.play_index(index, window, cx);
        }
        cx.notify();
    }

    fn on_row_right_click(&mut self, id: u64, pos: Point<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.playlist_focus);
        if !self.playlist_selection.contains(id) {
            self.playlist_selection.single(id);
        }
        self.playlist_previews.pointer = Some(pos);
        if self.playlist_previews.hover.as_ref().is_some_and(|h| h.id != id) {
            self.playlist_previews.hover = None;
        }
        let Some(index) = self.playlist.index_of(id) else { return };
        let items = self.playlist_item_menu(index);
        self.open_menu(items, pos, None, cx);
        cx.stop_propagation();
    }

    // ───────────────────────── side preview ─────────────────────────

    /// The picture beside the panel, at the pointer's place in the row under
    /// it. `controls`: the fullscreen controls are showing.
    pub(super) fn playlist_side_preview(
        &self,
        controls: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement + use<>> {
        if !self.playlist_shown()
            || self.dialog.is_some()
            || self.editing_volume
            || cx.has_active_drag()
            || !self.settings.playlist_thumbnails.side()
        {
            return None;
        }
        let h = self.playlist_previews.hover.as_ref()?;
        self.playlist.index_of(h.id)?;
        let preview = self.cached_preview(&h.key, h.time())?.clone();
        let label = SharedString::from(format_time(preview.time));
        let row_top = h.bounds.top();
        let t = self.theme;
        let video_bounds = self.video_bounds.clone();
        let control_bounds = self.control_bounds.clone();
        // An auto-hiding playlist lies over the video instead of beside it.
        let covered = if self.settings.playlist_autohide { px(self.playlist_width(window)) } else { px(0.) };
        // Prepaint after the normal layout so the limit includes the actual
        // visualization height, including adaptive sizing and fullscreen.
        let picture = canvas(
            move |area, window, cx| {
                let video = video_bounds.get();
                let bottom = if controls { control_bounds.get().top() } else { video.bottom() };
                let top = video.top().max(area.top()) + px(4.);
                let right = video.right() - covered - px(6.);
                let width = px(246.).min(right - area.left() - px(4.));
                let height = px(159.).min(bottom - top - px(4.));
                if width < px(60.) || height < px(40.) {
                    return None;
                }
                let y = row_top.clamp(top, bottom - height - px(4.));
                let mut element = div()
                    .w(width)
                    .h(height)
                    .flex()
                    .flex_col()
                    .p(px(3.))
                    .rounded(px(5.))
                    .bg(Hsla { a: 1.0, ..t.popup })
                    .shadow_md()
                    .child(preview.element(f32::from(width - px(6.)), f32::from(height - px(24.))))
                    .child(div().h(px(18.)).text_center().text_size(px(12.)).text_color(t.text).child(label.clone()))
                    .into_any_element();
                element.prepaint_as_root(
                    point(right - width, y),
                    size(AvailableSpace::Definite(width), AvailableSpace::Definite(height)),
                    window,
                    cx,
                );
                Some(element)
            },
            |_, element, window, cx| {
                if let Some(mut element) = element {
                    element.paint(window, cx);
                }
            },
        );
        Some(deferred(picture.absolute().top_0().left_0().size_full()).with_priority(5))
    }

    // ───────────────────────── menus ─────────────────────────

    /// The playlist's name in menus, with an asterisk for unsaved changes.
    fn playlist_menu_label(&self, index: usize) -> String {
        let label = self.playlist_library.slots[index].label();
        if self.playlist_unsaved(index) { label + "*" } else { label }
    }

    /// Entries that switch to another playlist of the library: the listed
    /// (`open`) ones, or the saved ones that aren't.
    fn playlist_switch_menu(&self, open: bool) -> Vec<M> {
        let slots = self.playlist_library.slots.iter().enumerate();
        slots
            .filter(|(_, slot)| slot.open == open)
            .map(|(index, _)| {
                let entry = M::action(self.playlist_menu_label(index), move |this, w, cx| {
                    this.switch_playlist_workspace(index, w, cx)
                });
                if open { entry.selected(index == self.playlist_library.active) } else { entry }
            })
            .collect()
    }

    fn playlist_panel_menu(&self) -> Vec<M> {
        let waveforms = vec![
            M::action("Generate missing waveforms", |this, _, cx| this.generate_playlist_waveforms(None, false, cx)),
            M::action("Regenerate audio waveforms", |this, _, cx| this.generate_playlist_waveforms(None, true, cx)),
        ];
        let library = &self.playlist_library;
        let linked = library.active_slot().link.is_some();
        vec![
            M::submenu("Open saved playlist", self.playlist_switch_menu(false)),
            M::action("New playlist…", |this, w, cx| this.show_dialog(Dialog::NamePlaylist(false), w, cx)),
            M::action("Duplicate playlist as…", |this, w, cx| this.show_dialog(Dialog::DuplicatePlaylist, w, cx))
                .enabled(library.writable),
            M::action("Rename playlist…", |this, w, cx| this.show_dialog(Dialog::NamePlaylist(true), w, cx)),
            M::action(if linked { "Remove from list…" } else { "Delete playlist…" }, |this, w, cx| {
                this.show_dialog(Dialog::DeletePlaylist, w, cx)
            })
            .icon(Icon::Delete)
            .enabled(library.can_delete()),
            M::action("Auto save playlist", |this, _, cx| this.toggle_playlist_autosave(cx))
                .checked(library.autosave())
                .enabled(library.writable),
            M::action("Save playlist state", |this, _, cx| this.save_playlist_workspace(cx))
                .icon(Icon::Save)
                .enabled(library.writable),
            M::Separator,
            M::action("Autohide playlist", |this, _, cx| {
                this.settings.playlist_autohide = !this.settings.playlist_autohide;
                this.playlist_autohide_open = true;
                this.apply_settings(cx);
            })
            .checked(self.settings.playlist_autohide),
            M::submenu("Waveforms", waveforms).enabled(self.settings.timeline_waveform),
        ]
    }

    /// The menu of row `index`, for the whole selection if the row is in it.
    fn playlist_item_menu(&self, index: usize) -> Vec<M> {
        let Some(item) = self.playlist.items.get(index) else {
            return Vec::new();
        };
        let id = item.id;
        let ids: Rc<[u64]> = if self.playlist_selection.contains(id) {
            self.playlist_selection.ids(&self.playlist.items).into()
        } else {
            Rc::new([id])
        };
        let count = ids.len();
        let many = count > 1;
        let any = |test: fn(&PlaylistItem) -> bool| {
            if many { self.playlist_selection.items(&self.playlist.items).any(test) } else { test(item) }
        };

        let mut menu = vec![
            M::action(if many { "Play this item" } else { "Play" }, move |this, w, cx| {
                if let Some(index) = this.playlist.index_of(id) {
                    this.play_index(index, w, cx);
                }
            })
            .icon(Icon::Play),
            on_items("Move Up", &ids, |this, ids, _, cx| this.move_playlist_items(ids, true, cx))
                .icon(Icon::Up)
                .enabled(self.playlist.can_move_selected(&ids, true)),
            on_items("Move Down", &ids, |this, ids, _, cx| this.move_playlist_items(ids, false, cx))
                .icon(Icon::Down)
                .enabled(self.playlist.can_move_selected(&ids, false)),
            on_items(if many { format!("Remove {count} items") } else { "Remove".into() }, &ids, |this, ids, w, cx| {
                this.remove_playlist_items(ids, w, cx)
            })
            .icon(Icon::Remove),
        ];
        if !many && !matches!(item.source, MediaSource::File(_)) {
            return menu;
        }

        menu.push(M::Separator);
        if !many && let MediaSource::File(path) = &item.source {
            let path = path.clone();
            menu.push(M::action("Show in File Manager", move |_, _, cx| cx.reveal_path(&path)).icon(Icon::OpenFolder));
        }
        let any_video = any(PlaylistItem::may_have_video);
        let filmstrips = any_video && self.settings.timeline_thumbnails;
        let waveforms = self.settings.timeline_waveform && any(PlaylistItem::may_have_audio);
        let label = |one: &'static str, several: &'static str| if many { several } else { one };
        menu.extend([
            on_items(
                label("Generate playlist thumbnail", "Generate missing playlist thumbnails for selected items"),
                &ids,
                |this, ids, _, cx| this.generate_playlist_pictures(Some(ids), Make::Representative, false, cx),
            )
            .enabled(any_video),
            on_items(
                label(
                    "Generate missing filmstrip thumbnails",
                    "Generate missing filmstrip thumbnails for selected items",
                ),
                &ids,
                |this, ids, _, cx| this.generate_playlist_pictures(Some(ids), Make::Filmstrip, false, cx),
            )
            .enabled(filmstrips),
            on_items(
                label("Regenerate filmstrip thumbnails", "Regenerate filmstrip thumbnails for selected items"),
                &ids,
                |this, ids, _, cx| this.generate_playlist_pictures(Some(ids), Make::Filmstrip, true, cx),
            )
            .enabled(filmstrips),
            on_items("Generate missing waveforms", &ids, |this, ids, _, cx| {
                this.generate_playlist_waveforms(Some(ids), false, cx)
            })
            .enabled(waveforms),
            on_items(
                label("Regenerate audio waveform", "Regenerate waveforms for selected items"),
                &ids,
                |this, ids, _, cx| this.generate_playlist_waveforms(Some(ids), true, cx),
            )
            .enabled(waveforms),
        ]);
        if !many && let Some(key) = Key::new(item) {
            menu.extend(self.video_thumbnail_menu(id, key));
        }
        menu
    }

    /// Entries that choose which picture stands for a video in the playlist.
    fn video_thumbnail_menu(&self, id: u64, key: Key) -> Vec<M> {
        let selection = key.selection_key();
        let chosen = self.settings.playlist_thumbnail_times.contains_key(&selection);
        // The one under the pointer when the menu was opened.
        let time = self
            .playlist_previews
            .hover
            .as_ref()
            .filter(|h| h.id == id && h.key == key)
            .and_then(|h| self.cached_preview(&key, h.time()))
            .map(|p| p.time);
        let name = selection.clone();
        let mut menu = vec![
            M::action("Set current thumbnail as video thumbnail", move |this, _, cx| {
                let Some(time) = time else { return };
                this.settings.playlist_thumbnail_times.insert(name.clone(), time);
                if let Some(preview) = this.playlist_previews.scrub(&key, time).cloned() {
                    this.playlist_previews.remember_selection(key.clone(), time, preview);
                }
                this.settings.save();
                cx.notify();
            })
            .enabled(time.is_some()),
        ];
        if chosen {
            menu.push(M::action("Reset video thumbnail", move |this, _, cx| {
                this.settings.playlist_thumbnail_times.remove(&selection);
                this.settings.save();
                cx.notify();
            }));
        }
        menu
    }
}
