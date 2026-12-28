//! Modal dialogs (Preferences' pages are in `preferences.rs`): effects, media info, open URL / disc, etc.

use super::keymap::{self, Command};
use super::menu::MenuItem as M;
use super::player::{ModalDragOrigin, PlayerView};
use super::preferences::Page;
use super::widgets::{SCROLLBAR_W, format_size, format_time, icon, parse_time, scrollbar};
use crate::engine::{self, AudioFx, EQ_BANDS, TrackKind, VideoAdjust, disc};
use crate::icons::Icon;
use crate::playlist;
use crate::settings::{BUNDLED_SUB_FONT_FAMILY, DEFAULT_SUB_FONT_FAMILY};
use gpui::{
    AnyElement, ClickEvent, Context, CursorStyle, Focusable, ImageSource, MouseButton, MouseDownEvent, MouseMoveEvent,
    Resource, SharedString, Window, canvas, deferred, div, img, prelude::*, px, relative,
};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Dialog {
    Settings(Page),
    Effects(usize),
    MediaInfo,
    OpenUrl,
    NamePlaylist(bool),
    DuplicatePlaylist,
    DeletePlaylist,
    OpenDisc,
    JumpTo,
    About,
    SubtitleFontLicense,
    Integrate,
}

const EFFECT_TABS: &[&str] = &["Equalizer", "Audio Effects", "Picture", "Synchronization"];

/// The category list of a tabbed dialog.
pub(super) struct Tabs<'a> {
    pub names: &'a [&'a str],
    /// The categories with a line above them.
    pub groups: &'a [usize],
    pub current: usize,
    /// The dialog that shows a category.
    pub make: fn(usize) -> Dialog,
}

pub const EQ_PRESETS: &[(&str, [f32; 10])] = &[
    ("Flat", [0.0; 10]),
    ("Bass Boost", [7.0, 6.0, 5.0, 3.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0]),
    ("Treble Boost", [0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 3.0, 5.0, 6.0, 7.0]),
    ("Rock", [5.0, 4.0, 3.0, 1.0, -1.0, -1.0, 1.0, 3.0, 4.0, 5.0]),
    ("Pop", [-1.0, 1.0, 3.0, 4.0, 3.0, 1.0, -1.0, -1.0, -1.0, -1.0]),
    ("Jazz", [3.0, 2.0, 1.0, 2.0, -1.0, -1.0, 0.0, 1.0, 2.0, 3.0]),
    ("Classical", [4.0, 3.0, 2.0, 1.0, -1.0, -1.0, 0.0, 2.0, 3.0, 4.0]),
    ("Dance", [6.0, 5.0, 2.0, 0.0, 0.0, -2.0, -3.0, -3.0, 0.0, 0.0]),
    ("Vocal", [-2.0, -3.0, -3.0, 1.0, 4.0, 4.0, 3.0, 1.0, 0.0, -2.0]),
    ("Full Bass & Treble", [6.0, 5.0, 0.0, -4.0, -3.0, 1.0, 5.0, 7.0, 8.0, 8.0]),
    ("Headphones", [4.0, 8.0, 4.0, -2.0, -1.0, 1.0, 4.0, 7.0, 9.0, 10.0]),
    ("Large Hall", [8.0, 8.0, 4.0, 4.0, 0.0, -3.0, -3.0, -3.0, 0.0, 0.0]),
    ("Soft", [3.0, 1.0, 0.0, -1.0, 0.0, 2.0, 5.0, 6.0, 7.0, 8.0]),
    ("Live", [-4.0, 0.0, 3.0, 4.0, 4.0, 4.0, 3.0, 2.0, 2.0, 2.0]),
];

impl PlayerView {
    pub fn show_dialog(&mut self, d: Dialog, window: &mut Window, cx: &mut Context<Self>) {
        // Preserve the position when switching Preferences tabs.
        if self.dialog.is_none() {
            self.modal_offset = (0.0, 0.0);
            self.tabs_scroll.set_offset(gpui::Point::default());
        }
        self.modal_drag_origin = None;
        self.menu = None;
        self.dialog = Some(d);
        // Every dialog (and settings tab) opens scrolled to the top.
        self.modal_scroll.set_offset(gpui::Point::default());
        self.options_scroll.set_offset(gpui::Point::default());
        match d {
            Dialog::OpenUrl => {
                let input = self.input("url", "https://… or a file path", window, cx);
                let clip =
                    cx.read_from_clipboard().and_then(|c| c.text()).filter(|t| t.contains("://") && !t.contains('\n'));
                input.update(cx, |i, cx| i.set_text(clip.unwrap_or_default(), cx));
                window.focus(&input.focus_handle(cx));
            }
            Dialog::NamePlaylist(rename) => {
                let input = self.input("playlist_name", "Playlist name", window, cx);
                let name = if rename {
                    self.playlist_library.name().to_owned()
                } else {
                    self.playlist_library.suggested_name("Playlist")
                };
                input.update(cx, |i, cx| i.set_text(name, cx));
                window.focus(&input.focus_handle(cx));
            }
            Dialog::DuplicatePlaylist => {
                let input = self.input("playlist_name", "Playlist name", window, cx);
                let name = self.playlist_library.suggested_name(&format!("{} copy", self.playlist_library.name()));
                input.update(cx, |i, cx| i.set_text(name, cx));
                window.focus(&input.focus_handle(cx));
            }
            Dialog::JumpTo => {
                let input = self.input("jump", "h:mm:ss, mm:ss, seconds or 1h2m3s", window, cx);
                let now = format_time(self.player.position());
                input.update(cx, |i, cx| i.set_text(now, cx));
                window.focus(&input.focus_handle(cx));
            }
            Dialog::Settings(page) => {
                for (k, v, ph) in [
                    ("audio_langs", self.settings.audio_langs.clone(), "e.g. en, ja"),
                    ("sub_langs", self.settings.sub_langs.clone(), "e.g. en, fr"),
                    ("sub_charset", self.settings.sub_charset.clone(), "auto (e.g. CP1251, Shift_JIS)"),
                    ("sub_font_family", self.settings.sub_font_family.clone(), DEFAULT_SUB_FONT_FAMILY),
                ] {
                    let i = self.input(k, ph, window, cx);
                    i.update(cx, |i, cx| i.set_text(v, cx));
                }
                self.refresh_audio_devices(cx);
                self.capturing_key = None;
                if page == Page::Shortcuts {
                    let input = self.input("shortcut_search", "Search commands or keys", window, cx);
                    input.update(cx, |i, cx| i.set_text(String::new(), cx));
                    self.shortcut_note = None;
                    window.focus(&input.focus_handle(cx));
                } else {
                    window.focus(&self.focus);
                }
            }
            Dialog::OpenDisc => {
                // Read the first drive (again: the disc may have changed).
                if let Some(d) = disc::optical_drives().first() {
                    self.scan_disc(d.path.clone(), cx);
                }
                window.focus(&self.focus);
            }
            _ => window.focus(&self.focus),
        }
        cx.notify();
    }

    pub fn refresh_audio_devices(&mut self, cx: &mut Context<Self>) {
        let task = cx.background_executor().spawn(async { engine::audio_devices() });
        cx.spawn(async move |this, cx| {
            let devs = task.await;
            let _ = this.update(cx, |v, cx| {
                v.audio_devices = devs;
                cx.notify();
            });
        })
        .detach();
    }

    fn scan_disc(&mut self, path: String, cx: &mut Context<Self>) {
        if self.disc_scan.as_ref().is_some_and(|(p, c)| *p == path && c.is_none()) {
            return; // already reading it
        }
        self.disc_scan = Some((path.clone(), None));
        let cfg = self.settings.engine_config();
        let p = path.clone();
        let task = cx.background_executor().spawn(async move { disc::read_disc(&p, &cfg) });
        cx.spawn(async move |this, cx| {
            let content = task.await;
            let _ = this.update(cx, |v, cx| {
                if v.disc_scan.as_ref().is_none_or(|(p, _)| *p != path) {
                    return; // another drive was chosen meanwhile
                }
                if let disc::DiscContent::Dvd(titles) = &content {
                    v.dvd_titles = Some((path.clone(), titles.clone()));
                }
                v.disc_scan = Some((path, Some(content)));
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Plays a whole DVD from the dialog: from its menu, or its main feature.
    fn play_disc_dvd(&mut self, path: String, menus: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.close_dialog(window, cx);
        if menus {
            self.replace_playlist();
            self.playlist.add(vec![engine::MediaSource::Dvd { path, title: 0, angle: 1 }]);
            self.play_index(0, window, cx);
            return;
        }
        self.replace_playlist();
        match self.dvd_titles.as_ref().filter(|(p, _)| *p == path).and_then(|(_, t)| disc::main_title(t)) {
            Some(n) => self.play_dvd_title(path, n, window, cx),
            None => self.open_dvd_auto(path, window, cx),
        }
    }

    pub fn on_input_submit(&mut self, key: &'static str, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.inputs.get(key).map(|i| i.read(cx).text()).unwrap_or_default();
        match key {
            "url" => {
                let t = text.trim().to_string();
                if !t.is_empty() {
                    self.close_dialog(window, cx);
                    self.open_sources(playlist::sources_for_arg(&t), window, cx);
                }
            }
            "playlist_name" => {
                if let Some(Dialog::NamePlaylist(rename)) = self.dialog {
                    self.name_playlist_workspace(text.trim().to_owned(), rename, window, cx);
                } else if self.dialog == Some(Dialog::DuplicatePlaylist) {
                    self.duplicate_playlist_workspace(text.trim().to_owned(), window, cx);
                }
            }
            "jump" => match parse_time(&text) {
                Some(secs) => {
                    self.close_dialog(window, cx);
                    self.player.seek(secs, false, true);
                }
                None => self.osd("Couldn't understand that time", cx),
            },
            "volume" => self.finish_volume_edit(true, window, cx),
            // Enter in a subtitle font field commits it without closing Preferences.
            "sub_font_family" => {
                // Valid values were already applied by on_input_changed.
                cx.notify();
            }
            "playlist_filter" => self.playlist_focus_list(window, cx),
            "shortcut_search" => {}
            _ => self.close_dialog(window, cx),
        }
    }

    pub fn on_input_changed(&mut self, key: &'static str, cx: &mut Context<Self>) {
        let text = self.inputs.get(key).map(|i| i.read(cx).text()).unwrap_or_default();
        match key {
            "playlist_filter" => {
                self.pl_scroll.0.borrow().base_handle.set_offset(gpui::Point::default());
                self.playlist_previews.hover = None;
                self.refresh_playlist_hover(cx);
                cx.notify();
                return;
            }
            "shortcut_search" => {
                self.modal_scroll.set_offset(gpui::Point::default());
                cx.notify();
                return;
            }
            "audio_langs" => self.settings.audio_langs = text,
            "sub_langs" => self.settings.sub_langs = text,
            "sub_charset" => self.settings.sub_charset = text,
            "sub_font_family" => {
                // An incomplete name is only a draft: don't replace the active font
                // or write settings.json on every keystroke.
                let family = text.trim();
                // An empty field explicitly selects the default subtitle font.
                // Only complete installed family names (or empty input) are saved.
                if (family.is_empty() || super::render::installed_subtitle_font(family, cx))
                    && self.settings.sub_font_family != family
                {
                    self.settings.sub_font_family = family.to_owned();
                    self.settings.sub_font_weight =
                        super::render::subtitle_weight_supported(family, self.settings.sub_font_weight);
                    self.apply_settings(cx);
                } else {
                    // Refresh the inline validation message without saving.
                    cx.notify();
                }
                return;
            }
            _ => return,
        }
        self.player.set_config(self.engine_config());
    }

    // ───────────────────────── building blocks ─────────────────────────

    fn modal(
        &self,
        title: &str,
        width: f32,
        body: AnyElement,
        footer: Option<AnyElement>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        self.modal_impl(title, width, body, footer, false, cx)
    }

    /// A modal with a category list on the left and that category's options on
    /// the right. The two columns scroll independently: GPUI scrolls every
    /// scroll container under the pointer at once, so the body must not sit
    /// inside the modal's own scroll area.
    pub(super) fn tabbed_modal(
        &self,
        title: &str,
        width: f32,
        height: f32,
        tabs: Tabs,
        content: gpui::Div,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let pane = div()
            .relative()
            .flex_1()
            .min_w_0()
            .flex()
            .child(
                div()
                    .id(SharedString::from(format!("{title}-options")))
                    .flex_1()
                    .min_w_0()
                    .overflow_y_scroll()
                    .track_scroll(&self.options_scroll)
                    .child(content),
            )
            .child(scrollbar("options-bar", &self.options_scroll, self.theme))
            .into_any_element();
        self.tabbed_pane(title, width, height, tabs, pane, cx)
    }

    /// A tabbed modal whose right-hand side lays itself out (and scrolls
    /// whatever part of it should scroll).
    pub(super) fn tabbed_pane(
        &self,
        title: &str,
        width: f32,
        height: f32,
        tabs: Tabs,
        pane: AnyElement,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (width, height) = self.tabbed_size(width, height);
        let body = div().flex().h(px(height)).min_h_0().child(self.tabs(tabs, cx)).child(pane).into_any_element();
        self.modal_impl(title, width, body, None, true, cx)
    }

    /// A tabbed dialog takes most of the window (three quarters of its width,
    /// most of its height), never less than `min` and never wider than lines
    /// of settings stay readable. `modal_impl` still keeps it inside the window.
    fn tabbed_size(&self, min_width: f32, min_height: f32) -> (f32, f32) {
        const TITLE_H: f32 = 46.;
        let view = self.dialog_viewport;
        let (vw, vh) = (f32::from(view.width), f32::from(view.height));
        if vw <= 0. || vh <= 0. {
            return (min_width, min_height);
        }
        let width = (vw * 0.75).clamp(min_width, 1180.);
        let height = (vh * 0.85 - TITLE_H).max(min_height).min(vh * 0.9 - TITLE_H);
        (width, height)
    }

    /// `self_scrolling`: the body handles its own scrolling, and shrinks to fit
    /// instead of the modal scrolling it as a whole.
    fn modal_impl(
        &self,
        title: &str,
        width: f32,
        body: AnyElement,
        footer: Option<AnyElement>,
        self_scrolling: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let t = self.theme;
        let (offset_x, offset_y) = self.modal_offset;
        let bounds_cell = self.modal_bounds.clone();
        let moving = self.modal_drag_origin.is_some();
        deferred(
            div()
                .id("modal-backdrop")
                .absolute()
                .inset_0()
                .bg(t.backdrop)
                .flex()
                .items_center()
                .justify_center()
                // Nothing behind a dialog reacts to the mouse: no hover,
                // tooltips, right-click menus or wheel.
                .occlude()
                .on_mouse_down(MouseButton::Left, cx.listener(|this, _, w, cx| this.close_dialog(w, cx)))
                .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, window, cx| {
                    if this.handle_drag_move(ev, window, cx) {
                        cx.stop_propagation();
                        return;
                    }
                    let Some(ModalDragOrigin { start, initial, limits: (min_x, max_x, min_y, max_y) }) =
                        this.modal_drag_origin
                    else {
                        return;
                    };
                    if ev.pressed_button != Some(MouseButton::Left) {
                        this.modal_drag_origin = None;
                        cx.notify();
                        return;
                    }
                    // The bounds are snapshotted at mouse-down. Using the live,
                    // moved bounds here creates a feedback loop near the edges.
                    let dx = f32::from(ev.position.x - start.x);
                    let dy = f32::from(ev.position.y - start.y);
                    this.modal_offset = ((initial.0 + dx).clamp(min_x, max_x), (initial.1 + dy).clamp(min_y, max_y));
                    cx.notify();
                    cx.stop_propagation();
                }))
                .on_mouse_up(
                    MouseButton::Left,
                    cx.listener(|this, _, window, cx| {
                        if this.drag.is_some() {
                            this.end_drag(window, cx);
                            cx.stop_propagation();
                        }
                        if this.modal_drag_origin.take().is_some() {
                            cx.notify();
                        }
                    }),
                )
                .on_scroll_wheel(|_, _, cx| cx.stop_propagation())
                .child(
                    div()
                        .id("modal")
                        .relative()
                        .left(px(offset_x))
                        .top(px(offset_y))
                        .w(px(width))
                        .max_w(relative(0.95))
                        .max_h(relative(0.9))
                        .flex()
                        .flex_col()
                        .bg(t.surface)
                        .text_color(t.text)
                        .rounded(px(12.))
                        .border_1()
                        .border_color(t.border)
                        .shadow_lg()
                        .overflow_hidden()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .child(
                            canvas(
                                move |bounds, _, _| {
                                    bounds_cell.set(bounds);
                                    bounds
                                },
                                // Wherever the pointer gets to while it holds the dialog.
                                move |_, _, window, _| {
                                    if moving {
                                        window.set_window_cursor_style(CursorStyle::ClosedHand);
                                    }
                                },
                            )
                            .absolute()
                            .size_full(),
                        )
                        .child(
                            div()
                                .id("modal-titlebar")
                                .flex()
                                .items_center()
                                .h(px(46.))
                                .cursor_grab()
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, ev: &MouseDownEvent, window, cx| {
                                        let bounds = this.modal_bounds.get();
                                        let viewport = window.viewport_size();
                                        let center_x = f32::from(bounds.origin.x) - this.modal_offset.0;
                                        let center_y = f32::from(bounds.origin.y) - this.modal_offset.1;
                                        let limit_x =
                                            f32::from(viewport.width) - center_x - f32::from(bounds.size.width);
                                        let limit_y =
                                            f32::from(viewport.height) - center_y - f32::from(bounds.size.height);
                                        let limits = (
                                            (-center_x).min(limit_x),
                                            (-center_x).max(limit_x),
                                            (-center_y).min(limit_y),
                                            (-center_y).max(limit_y),
                                        );
                                        this.modal_drag_origin = Some(ModalDragOrigin {
                                            start: ev.position,
                                            initial: this.modal_offset,
                                            limits,
                                        });
                                        cx.notify();
                                        cx.stop_propagation();
                                    }),
                                )
                                .px_4()
                                .border_b_1()
                                .border_color(t.border)
                                .child(
                                    div()
                                        .flex_1()
                                        .text_size(px(15.))
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .child(title.to_string()),
                                )
                                .child(self.icon_button(
                                    "modal-close",
                                    Icon::WindowClose,
                                    "Close (Esc)",
                                    t,
                                    |this, _, w, cx| this.close_dialog(w, cx),
                                    cx,
                                )),
                        )
                        .child(if self_scrolling {
                            div().id("modal-body").flex_1().min_h_0().flex().flex_col().child(body).into_any_element()
                        } else {
                            div()
                                .relative()
                                .flex_1()
                                .min_h_0()
                                .flex()
                                .flex_col()
                                .child(
                                    div()
                                        .id("modal-body")
                                        .flex_1()
                                        .min_h_0()
                                        .overflow_y_scroll()
                                        .track_scroll(&self.modal_scroll)
                                        .child(body),
                                )
                                .child(scrollbar("modal-bar", &self.modal_scroll, t))
                                .into_any_element()
                        })
                        .when_some(footer, |d, f| {
                            d.child(
                                div()
                                    .flex()
                                    .justify_end()
                                    .gap_2()
                                    .px_4()
                                    .py_3()
                                    .border_t_1()
                                    .border_color(t.border)
                                    .child(f),
                            )
                        }),
                ),
        )
        .with_priority(5)
        .into_any_element()
    }

    pub(super) fn section(&self, title: &str) -> AnyElement {
        div()
            .pt_4()
            .pb_1()
            .text_size(px(11.))
            .font_weight(gpui::FontWeight::SEMIBOLD)
            .text_color(self.theme.accent)
            .child(title.to_uppercase())
            .into_any_element()
    }

    pub(super) fn row(&self, label: &str, desc: Option<&str>, control: AnyElement) -> AnyElement {
        self.option_row(label, desc, control, false)
    }

    /// A settings row; a nested one is indented under the option it depends on.
    pub(super) fn option_row(&self, label: &str, desc: Option<&str>, control: AnyElement, nested: bool) -> AnyElement {
        let t = self.theme;
        // No explicit width: a percentage width turns off the column's stretch,
        // and inside the scroll area it can resolve to the content width.
        div()
            .flex()
            .items_center()
            .gap_4()
            .py_2()
            .when(nested, |d| d.pl_5())
            .border_b_1()
            .border_color(t.border.opacity(0.5))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(div().text_size(px(13.)).child(label.to_string()))
                    .when_some(desc, |d, s| {
                        d.child(div().text_size(px(11.)).text_color(t.text_dim).child(s.to_string()))
                    }),
            )
            .child(div().flex_none().child(control))
            .into_any_element()
    }

    pub(super) fn toggle(
        &self,
        id: impl Into<SharedString>,
        on: bool,
        f: impl Fn(&mut Self, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let t = self.theme;
        div()
            .id(id.into())
            .w(px(40.))
            .h(px(22.))
            .rounded_full()
            .p(px(3.))
            .flex()
            .cursor_pointer()
            .bg(if on { t.accent } else { t.track })
            .when(on, |d| d.justify_end())
            .child(div().size(px(16.)).rounded_full().bg(gpui::white()).shadow_sm())
            .on_click(cx.listener(move |this, _, _, cx| {
                f(this, cx);
                this.apply_settings(cx);
            }))
            .into_any_element()
    }

    pub(super) fn toggle_row(
        &self,
        id: &str,
        label: &str,
        desc: Option<&str>,
        on: bool,
        f: impl Fn(&mut Self, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        self.row(label, desc, self.toggle(format!("tg-{id}"), on, f, cx))
    }

    /// A dropdown button; choosing an option calls `f(index)`.
    pub(super) fn choice<T: Clone + PartialEq + 'static>(
        &self,
        id: &str,
        options: Vec<(String, T)>,
        current: T,
        f: impl Fn(&mut Self, T, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let t = self.theme;
        let label = options.iter().find(|(_, v)| *v == current).map(|(l, _)| l.clone()).unwrap_or_else(|| "—".into());
        let f = std::rc::Rc::new(f);
        div()
            .id(SharedString::from(format!("ch-{id}")))
            .min_w(px(170.))
            .h(px(30.))
            .px_3()
            .gap_2()
            .flex()
            .items_center()
            .rounded(px(7.))
            .bg(t.surface_alt)
            .border_1()
            .border_color(t.border)
            .cursor_pointer()
            .hover(|s| s.bg(t.hover))
            .child(div().flex_1().truncate().text_size(px(13.)).child(label))
            .child(icon(Icon::DropDown, px(12.), t.text_dim))
            .on_click(cx.listener(move |this, ev: &ClickEvent, _, cx| {
                let items: Vec<M> = options
                    .iter()
                    .map(|(l, v)| {
                        let (v2, f2) = (v.clone(), f.clone());
                        M::action(l.clone(), move |this, _, cx| {
                            f2(this, v2.clone(), cx);
                            this.apply_settings(cx);
                        })
                        .selected(*v == current)
                    })
                    .collect();
                let p = ev.position();
                this.open_menu(items, gpui::point(p.x - px(20.), p.y + px(12.)), None, cx);
                cx.stop_propagation();
            }))
            .into_any_element()
    }

    pub(super) fn stepper(
        &self,
        id: &str,
        text: String,
        f: impl Fn(&mut Self, i32, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let t = self.theme;
        let f = std::rc::Rc::new(f);
        let (f1, f2) = (f.clone(), f);
        let btn = |sid: String, label: &'static str| {
            div()
                .id(SharedString::from(sid))
                .size(px(28.))
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(6.))
                .bg(t.surface_alt)
                .border_1()
                .border_color(t.border)
                .cursor_pointer()
                .hover(|s| s.bg(t.hover))
                .child(label)
        };
        div()
            .flex()
            .items_center()
            .gap_2()
            .child(btn(format!("st-{id}-m"), "−").on_click(cx.listener(move |this, _, _, cx| {
                f1(this, -1, cx);
                this.apply_settings(cx);
            })))
            .child(div().min_w(px(70.)).flex().justify_center().text_size(px(13.)).child(text))
            .child(btn(format!("st-{id}-p"), "+").on_click(cx.listener(move |this, _, _, cx| {
                f2(this, 1, cx);
                this.apply_settings(cx);
            })))
            .into_any_element()
    }

    pub(super) fn input_box(&self, key: &'static str) -> AnyElement {
        self.input_box_width(key, 220.)
    }

    fn input_box_width(&self, key: &'static str, width: f32) -> AnyElement {
        let t = self.theme;
        let Some(e) = self.inputs.get(key).cloned() else { return div().into_any_element() };
        div()
            .w(px(width))
            .h(px(30.))
            .px_2()
            .flex()
            .items_center()
            .rounded(px(7.))
            .bg(t.surface_alt)
            .border_1()
            .border_color(t.border)
            .child(e)
            .into_any_element()
    }

    fn tabs(&self, Tabs { names, groups, current, make }: Tabs, cx: &mut Context<Self>) -> AnyElement {
        let t = self.theme;
        let mut col = div()
            .id("dialog-tabs")
            .size_full()
            .overflow_y_scroll()
            .track_scroll(&self.tabs_scroll)
            .flex()
            .flex_col()
            .gap(px(2.))
            .p_2()
            .bg(t.surface_alt)
            .border_r_1()
            .border_color(t.border);
        for (i, n) in names.iter().enumerate() {
            if groups.contains(&i) {
                col = col.child(div().flex_none().h(px(1.)).mx_3().my(px(5.)).bg(t.border));
            }
            col = col.child(
                div()
                    .id(SharedString::from(format!("tab-{n}")))
                    .px_3()
                    .h(px(32.))
                    // Keep full height in a short window; the list scrolls instead.
                    .flex_none()
                    .flex()
                    .items_center()
                    .rounded(px(7.))
                    .cursor_pointer()
                    .text_size(px(13.))
                    .when(i == current, |d| d.bg(t.accent_soft).text_color(t.accent))
                    .when(i != current, |d| d.hover(|s| s.bg(t.hover)))
                    .child(n.to_string())
                    .on_click(cx.listener(move |this, _, w, cx| this.show_dialog(make(i), w, cx))),
            );
        }
        // The list is longer than a small window is high.
        div()
            .relative()
            .flex_none()
            .w(px(170.))
            .child(col)
            .child(scrollbar("tabs-bar", &self.tabs_scroll, t))
            .into_any_element()
    }

    // ───────────────────────── dialogs ─────────────────────────

    pub fn render_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let d = self.dialog?;
        self.dialog_viewport = window.viewport_size();
        // Keep text input colours in sync with the theme.
        let t = self.theme;
        for e in self.inputs.values() {
            e.update(cx, |i, _| i.colors = (t.text, t.text_disabled, t.accent_soft, t.accent));
        }
        Some(match d {
            Dialog::Settings(page) => self.settings_dialog(page, cx),
            Dialog::Effects(tab) => self.effects_dialog(tab, cx),
            Dialog::MediaInfo => self.media_info_dialog(cx),
            Dialog::OpenUrl => {
                let body = div()
                    .p_4()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .text_size(px(13.))
                            .text_color(t.text_dim)
                            .child("Network stream or file path (HTTP, HTTPS, HLS, RTSP, RTMP, SRT, FTP, …):"),
                    )
                    .child(div().w_full().child(self.input_box("url")).child(div()))
                    .into_any_element();
                let footer = div()
                    .flex()
                    .gap_2()
                    .child(self.text_button(
                        "url-add",
                        "Add to Playlist",
                        false,
                        |this, _, w, cx| {
                            let t = this.inputs.get("url").map(|i| i.read(cx).text()).unwrap_or_default();
                            if !t.trim().is_empty() {
                                this.close_dialog(w, cx);
                                this.enqueue(vec![playlist::source_for_arg(t.trim())], w, cx);
                            }
                        },
                        cx,
                    ))
                    .child(self.text_button(
                        "url-open",
                        "Play",
                        true,
                        |this, _, w, cx| this.on_input_submit("url", w, cx),
                        cx,
                    ))
                    .into_any_element();
                self.modal("Open URL", 560., body, Some(footer), cx)
            }
            Dialog::NamePlaylist(rename) => {
                let body = div().p_4().child(self.input_box("playlist_name")).into_any_element();
                let footer = self
                    .text_button(
                        "playlist-name-confirm",
                        if rename { "Rename" } else { "Create" },
                        true,
                        |this, _, w, cx| this.on_input_submit("playlist_name", w, cx),
                        cx,
                    )
                    .into_any_element();
                self.modal(if rename { "Rename playlist" } else { "New playlist" }, 380., body, Some(footer), cx)
            }
            Dialog::DuplicatePlaylist => {
                let body = div().p_4().child(self.input_box("playlist_name")).into_any_element();
                let footer = self
                    .text_button(
                        "playlist-duplicate-confirm",
                        "Duplicate",
                        true,
                        |this, _, w, cx| this.on_input_submit("playlist_name", w, cx),
                        cx,
                    )
                    .into_any_element();
                self.modal("Duplicate playlist as…", 380., body, Some(footer), cx)
            }
            Dialog::DeletePlaylist => {
                let link = self.playlist_library.active_slot().link.clone();
                let text = match &link {
                    Some(path) => format!(
                        "Remove ‘{}’ from the playlist list? The file {} stays where it is.",
                        self.playlist_library.name(),
                        path.display()
                    ),
                    None => format!(
                        "Delete the saved playlist ‘{}’? This does not delete any media files.",
                        self.playlist_library.name()
                    ),
                };
                let (title, button) =
                    if link.is_some() { ("Remove playlist", "Remove") } else { ("Delete playlist", "Delete") };
                let body = div().p_4().child(text).into_any_element();
                let footer = div()
                    .flex()
                    .gap_2()
                    .child(self.text_button(
                        "playlist-delete-cancel",
                        "Cancel",
                        false,
                        |this, _, w, cx| this.close_dialog(w, cx),
                        cx,
                    ))
                    .child(self.text_button(
                        "playlist-delete-confirm",
                        button,
                        true,
                        |this, _, w, cx| this.delete_playlist_workspace(w, cx),
                        cx,
                    ))
                    .into_any_element();
                self.modal(title, 420., body, Some(footer), cx)
            }
            Dialog::JumpTo => {
                let dur = self.player.duration();
                let body = div()
                    .p_4()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .text_size(px(13.))
                            .text_color(t.text_dim)
                            .child(format!("Duration: {}", format_time(dur))),
                    )
                    .child(self.input_box("jump"))
                    .into_any_element();
                let footer = self
                    .text_button("jump-go", "Go", true, |this, _, w, cx| this.on_input_submit("jump", w, cx), cx)
                    .into_any_element();
                self.modal("Jump to Time", 380., body, Some(footer), cx)
            }
            Dialog::OpenDisc => self.disc_dialog(cx),
            Dialog::About => {
                let body = div()
                    .p_6()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap_2()
                    .text_center()
                    .child(img(ImageSource::Resource(Resource::Embedded("app-icon.svg".into()))).size(px(80.)))
                    .child(div().text_size(px(22.)).font_weight(gpui::FontWeight::SEMIBOLD).child("MavPlayer"))
                    .child(div().text_color(t.text_dim).child(format!("Version {}", env!("CARGO_PKG_VERSION"))))
                    .child(
                        div().mt_2().text_size(px(13.)).child("A fast, native media player for video, music and DVDs."),
                    )
                    .child(div().mt_3().text_size(px(12.)).text_color(t.text_dim).child(format!(
                        "Playback engine: FFmpeg {} (libavcodec, libavformat, libavfilter, libswscale, libswresample)",
                        ffmpeg_version()
                    )))
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(t.text_dim)
                            .child("User interface: GPUI · Audio output: cpal"),
                    )
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(t.text_dim)
                            .child("Icons: Papirus by the Papirus Development Team (GPL-3.0), or your desktop theme"),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_center()
                            .gap_1()
                            .text_size(px(12.))
                            .text_color(t.text_dim)
                            .child(format!(
                                "Bundled subtitle font: {} · © 2020 The Open Sans Project Authors ·",
                                BUNDLED_SUB_FONT_FAMILY
                            ))
                            .child(
                                div()
                                    .id("subtitle-font-license")
                                    .text_color(t.accent)
                                    .cursor_pointer()
                                    .hover(|s| s.text_color(t.text))
                                    .child("SIL OFL 1.1")
                                    .on_click(cx.listener(|this, _, w, cx| {
                                        this.show_dialog(Dialog::SubtitleFontLicense, w, cx);
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .mt_2()
                            .text_size(px(12.))
                            .text_color(t.text_dim)
                            .child("Licensed under the GNU General Public License v3 or later"),
                    )
                    .into_any_element();
                self.modal("About MavPlayer", 520., body, None, cx)
            }
            Dialog::SubtitleFontLicense => {
                let mut body = div().p_4().flex().flex_col().gap_1();
                for line in include_str!("../../assets/fonts/OFL.txt").lines() {
                    body = body.child(div().text_size(px(12.)).child(line.to_owned()));
                }
                let back = self
                    .text_button(
                        "font-license-back",
                        "Back to About",
                        false,
                        |this, _, w, cx| this.show_dialog(Dialog::About, w, cx),
                        cx,
                    )
                    .into_any_element();
                self.modal(
                    &format!("{BUNDLED_SUB_FONT_FAMILY} — SIL Open Font License 1.1"),
                    650.,
                    body.into_any_element(),
                    Some(back),
                    cx,
                )
            }
            Dialog::Integrate => {
                let body = div()
                    .p_4()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .text_size(px(13.))
                    .child("Add MavPlayer to your application menu and to “Open With” for video, audio and disc files?")
                    .child(div().text_color(t.text_dim).child(
                        "This creates a launcher in ~/.local/share/applications that points at this AppImage. You can remove it later from the Media menu or with --remove-integration.",
                    ))
                    .into_any_element();
                let footer = div()
                    .flex()
                    .gap_2()
                    .child(self.text_button("int-no", "Not Now", false, |this, _, w, cx| this.close_dialog(w, cx), cx))
                    .child(self.text_button(
                        "int-yes",
                        "Integrate",
                        true,
                        |this, _, w, cx| {
                            match crate::integration::integrate() {
                                Ok(p) => this.osd(format!("Added to the application menu ({})", p.display()), cx),
                                Err(e) => this.osd(format!("Integration failed: {e}"), cx),
                            }
                            this.close_dialog(w, cx);
                        },
                        cx,
                    ))
                    .into_any_element();
                let _ = window;
                self.modal("Desktop Integration", 480., body, Some(footer), cx)
            }
        })
    }

    // ───────────────────────── keyboard shortcuts ─────────────────────────

    /// The Keyboard Shortcuts category: a search box over every command,
    /// with its keys to remove, add or reset.
    pub(super) fn shortcuts_pane(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let t = self.theme;
        let query = self.inputs.get("shortcut_search").map(|i| i.read(cx).text()).unwrap_or_default();
        let q = query.trim().to_lowercase();
        let overrides = self.settings.key_bindings.clone();
        let mut list = div().flex().flex_col().px_4().pb_3();
        let mut group = "";
        let mut shown = 0;
        for c in keymap::COMMANDS {
            let keys = keymap::keys_for(c, &overrides);
            let hit = q.is_empty()
                || c.label.to_lowercase().contains(&q)
                || c.group.to_lowercase().contains(&q)
                || keys.iter().any(|k| keymap::shortcut(k).to_lowercase().contains(&q) || k.to_lowercase() == q);
            if !hit {
                continue;
            }
            if c.group != group {
                group = c.group;
                list = list.child(self.section(group));
            }
            shown += 1;
            list = list.child(self.shortcut_row(c, keys, overrides.contains_key(c.id), cx));
        }
        if shown == 0 {
            list = list.child(
                div()
                    .py_8()
                    .flex()
                    .justify_center()
                    .text_color(t.text_dim)
                    .child(format!("Nothing matches “{}”", query.trim())),
            );
        }
        let header = div()
            .flex()
            .flex_none()
            .items_center()
            .gap_2()
            .px_4()
            .py_3()
            .border_b_1()
            .border_color(t.border)
            .child(
                div()
                    .flex_1()
                    .h(px(30.))
                    .px_2()
                    .flex()
                    .items_center()
                    .gap_2()
                    .rounded(px(7.))
                    .bg(t.surface_alt)
                    .border_1()
                    .border_color(t.border)
                    .children(self.inputs.get("shortcut_search").cloned().map(|e| div().flex_1().child(e))),
            )
            .when(!overrides.is_empty(), |d| {
                d.child(self.text_button(
                    "keys-reset-all",
                    "Reset All",
                    false,
                    |this, _, _, cx| {
                        this.settings.key_bindings.clear();
                        this.keymap_changed(Some("All shortcuts are back to their defaults".into()), cx);
                    },
                    cx,
                ))
            });
        let footer_text = match (&self.shortcut_note, self.capturing_key) {
            (_, Some(_)) => "Press the new key combination, or Esc to cancel".to_string(),
            (Some(n), None) => n.clone(),
            (None, None) => "+ adds a key, × removes one. Double-click the video for fullscreen.".to_string(),
        };
        div()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            .child(header)
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .child(
                        div()
                            .id("shortcut-list")
                            .flex_1()
                            .min_w_0()
                            .overflow_y_scroll()
                            .track_scroll(&self.modal_scroll)
                            .child(list),
                    )
                    .child(scrollbar("shortcut-bar", &self.modal_scroll, t)),
            )
            .child(
                div()
                    .flex_none()
                    .px_4()
                    .py_2()
                    .border_t_1()
                    .border_color(t.border)
                    .text_size(px(12.))
                    .text_color(if self.capturing_key.is_some() { t.accent } else { t.text_dim })
                    .child(footer_text),
            )
            .into_any_element()
    }

    fn shortcut_row(
        &self,
        c: &'static Command,
        keys: Vec<String>,
        changed: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let t = self.theme;
        let capturing = self.capturing_key == Some(c.id);
        let small_btn = |id: String, ic: Icon, size: f32| {
            div()
                .id(SharedString::from(id))
                .size(px(size))
                .flex()
                .flex_none()
                .items_center()
                .justify_center()
                .rounded(px(4.))
                .cursor_pointer()
                .hover(|s| s.bg(t.hover))
                .child(icon(ic, px(size * 0.6), t.text_dim))
        };
        let mut chips = div().flex().flex_wrap().items_center().justify_end().gap_1();
        for k in keys {
            let label = keymap::shortcut(&k);
            let k2 = k.clone();
            chips = chips.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(2.))
                    .h(px(24.))
                    .pl_2()
                    .pr(px(2.))
                    .rounded(px(5.))
                    .bg(t.surface_alt)
                    .border_1()
                    .border_color(t.border)
                    .text_size(px(12.))
                    .child(label)
                    .child(
                        small_btn(format!("key-rm-{}-{k}", c.id), Icon::WindowClose, 18.)
                            .tooltip(super::widgets::tooltip("Remove this shortcut", t))
                            .on_click(cx.listener(move |this, _, _, cx| this.remove_key(c, &k2, cx))),
                    ),
            );
        }
        if capturing {
            chips = chips.child(
                div()
                    .h(px(24.))
                    .px_2()
                    .flex()
                    .items_center()
                    .rounded(px(5.))
                    .border_1()
                    .border_color(t.accent)
                    .bg(t.accent_soft)
                    .text_color(t.accent)
                    .text_size(px(12.))
                    .child("Press a key…"),
            );
        } else {
            chips = chips.child(
                small_btn(format!("key-add-{}", c.id), Icon::Add, 24.)
                    .tooltip(super::widgets::tooltip("Add a shortcut", t))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.capturing_key = Some(c.id);
                        this.shortcut_note = None;
                        cx.notify();
                    })),
            );
        }
        div()
            .flex()
            .items_center()
            .gap_3()
            .py(px(4.))
            .pr(px(SCROLLBAR_W))
            .border_b_1()
            .border_color(t.border.opacity(0.4))
            .when(capturing, |d| d.bg(t.accent_soft.opacity(0.5)))
            .child(div().flex_1().min_w_0().text_size(px(13.)).child(c.label))
            .child(chips)
            .child(div().w(px(24.)).flex_none().when(changed, |d| {
                d.child(
                    small_btn(format!("key-reset-{}", c.id), Icon::Reset, 24.)
                        .tooltip(super::widgets::tooltip("Back to the default", t))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.settings.key_bindings.remove(c.id);
                            let k = c.keys.iter().map(|k| keymap::shortcut(k)).collect::<Vec<_>>().join(", ");
                            let k = if k.is_empty() { "no keys".to_string() } else { k };
                            this.keymap_changed(Some(format!("“{}” is back to {k}", c.label)), cx);
                        })),
                )
            }))
            .into_any_element()
    }

    fn remove_key(&mut self, c: &'static Command, key: &str, cx: &mut Context<Self>) {
        let mut keys = keymap::keys_for(c, &self.settings.key_bindings);
        keys.retain(|k| k != key);
        keymap::set_keys(c, keys, &mut self.settings.key_bindings);
        self.keymap_changed(Some(format!("Removed {} from “{}”", keymap::shortcut(key), c.label)), cx);
    }

    /// The keystroke recorded for the command the dialog is waiting on. The
    /// key moves there from any command that had it.
    pub fn capture_keystroke(&mut self, ks: &gpui::Keystroke, cx: &mut Context<Self>) {
        let Some(c) = self.capturing_key.take().and_then(keymap::command) else { return };
        let m = &ks.modifiers;
        if ks.key == "escape" && !(m.control || m.alt || m.shift || m.platform) {
            self.shortcut_note = None;
            cx.notify();
            return;
        }
        let key = ks.unparse();
        let mut moved_from = Vec::new();
        for other in keymap::COMMANDS.iter().filter(|o| o.id != c.id) {
            let mut keys = keymap::keys_for(other, &self.settings.key_bindings);
            let before = keys.len();
            keys.retain(|k| !keymap::same_keys(k, &key));
            if keys.len() != before {
                keymap::set_keys(other, keys, &mut self.settings.key_bindings);
                moved_from.push(format!("“{}”", other.label));
            }
        }
        let mut keys = keymap::keys_for(c, &self.settings.key_bindings);
        if !keys.iter().any(|k| keymap::same_keys(k, &key)) {
            keys.push(key.clone());
        }
        keymap::set_keys(c, keys, &mut self.settings.key_bindings);
        let mut note = format!("{} now does “{}”", keymap::shortcut(&key), c.label);
        if !moved_from.is_empty() {
            note.push_str(&format!(" (taken from {})", moved_from.join(", ")));
        }
        self.keymap_changed(Some(note), cx);
    }

    fn keymap_changed(&mut self, note: Option<String>, cx: &mut Context<Self>) {
        keymap::apply(cx, &self.settings.key_bindings);
        // The native menu reads its key equivalents when it is built.
        #[cfg(target_os = "macos")]
        super::actions::set_native_menus(cx);
        self.settings.save();
        self.shortcut_note = note;
        cx.notify();
    }

    fn effects_dialog(&mut self, tab: usize, cx: &mut Context<Self>) -> AnyElement {
        let t = self.theme;
        let fx = self.settings.audio_fx.clone();
        let mut c = div().flex_1().min_w_0().px_5().pb_4().flex().flex_col();
        let set_fx = |this: &mut Self, f: &dyn Fn(&mut AudioFx), cx: &mut Context<Self>| {
            f(&mut this.settings.audio_fx);
            this.player.set_audio_fx(this.settings.audio_fx.clone());
            cx.notify();
        };
        let _ = set_fx;
        match tab {
            0 => {
                let current_preset =
                    EQ_PRESETS.iter().position(|(_, g)| *g == fx.eq_db).map(|i| i as i32).unwrap_or(-1);
                let mut presets: Vec<(String, i32)> =
                    EQ_PRESETS.iter().enumerate().map(|(i, (n, _))| (n.to_string(), i as i32)).collect();
                if current_preset < 0 {
                    presets.insert(0, ("Custom".into(), -1));
                }
                let mut bands = div().flex().gap_1().h(px(220.)).mt_3();
                for (i, f) in EQ_BANDS.iter().enumerate() {
                    let g = fx.eq_db[i];
                    let label = if *f >= 1000.0 { format!("{}k", f / 1000.0) } else { format!("{f}") };
                    bands = bands.child(
                        div()
                            .flex_1()
                            .flex()
                            .flex_col()
                            .items_center()
                            .gap_1()
                            .child(div().text_size(px(10.)).text_color(t.text_dim).child(format!("{g:+.0}")))
                            .child(
                                div().flex_1().w_full().flex().flex_col().items_center().child(
                                    self.slider(
                                        SharedString::from(format!("eq-{i}")),
                                        (g + 12.0) / 24.0,
                                        true,
                                        t,
                                        move |this, v, _, cx| {
                                            this.settings.audio_fx.eq_db[i] = ((v * 24.0 - 12.0) * 2.0).round() / 2.0;
                                            this.settings.audio_fx.eq_enabled = true;
                                            this.player.set_audio_fx(this.settings.audio_fx.clone());
                                            cx.notify();
                                        },
                                        cx,
                                    )
                                    .h_auto()
                                    .flex_1(),
                                ),
                            )
                            .child(div().text_size(px(10.)).text_color(t.text_dim).child(label)),
                    );
                }
                c = c
                    .child(self.toggle_row(
                        "eqon",
                        "Enable equalizer",
                        None,
                        fx.eq_enabled,
                        |this, _| {
                            this.settings.audio_fx.eq_enabled = !this.settings.audio_fx.eq_enabled;
                            this.player.set_audio_fx(this.settings.audio_fx.clone());
                        },
                        cx,
                    ))
                    .child(self.row(
                        "Preset",
                        None,
                        self.choice(
                            "eqpreset",
                            presets,
                            current_preset,
                            |this, v, _| {
                                if v >= 0 {
                                    this.settings.audio_fx.eq_db = EQ_PRESETS[v as usize].1;
                                    this.settings.audio_fx.eq_enabled = true;
                                    this.player.set_audio_fx(this.settings.audio_fx.clone());
                                }
                            },
                            cx,
                        ),
                    ))
                    .child(
                        self.row(
                            &format!("Preamp  {:+.1} dB", fx.preamp_db),
                            None,
                            div()
                                .w(px(220.))
                                .child(self.slider(
                                    "preamp",
                                    (fx.preamp_db + 12.0) / 24.0,
                                    false,
                                    t,
                                    |this, v, _, cx| {
                                        this.settings.audio_fx.preamp_db = ((v * 24.0 - 12.0) * 2.0).round() / 2.0;
                                        this.player.set_audio_fx(this.settings.audio_fx.clone());
                                        cx.notify();
                                    },
                                    cx,
                                ))
                                .into_any_element(),
                        ),
                    )
                    .child(bands);
            }
            1 => {
                c = c
                    .child(self.section("Dynamics"))
                    .child(self.toggle_row(
                        "fxnorm",
                        "Normalize volume",
                        Some("Smooths out loudness differences"),
                        fx.normalize,
                        |this, _| {
                            this.settings.audio_fx.normalize = !this.settings.audio_fx.normalize;
                            this.player.set_audio_fx(this.settings.audio_fx.clone());
                        },
                        cx,
                    ))
                    .child(self.toggle_row(
                        "fxnight",
                        "Night mode",
                        Some("Compresses loud effects so dialogue stays audible"),
                        fx.night_mode,
                        |this, _| {
                            this.settings.audio_fx.night_mode = !this.settings.audio_fx.night_mode;
                            this.player.set_audio_fx(this.settings.audio_fx.clone());
                        },
                        cx,
                    ))
                    .child(self.section("Stereo"))
                    .child(self.toggle_row(
                        "fxwide",
                        "Widen stereo",
                        None,
                        fx.stereo_widen,
                        |this, _| {
                            this.settings.audio_fx.stereo_widen = !this.settings.audio_fx.stereo_widen;
                            this.player.set_audio_fx(this.settings.audio_fx.clone());
                        },
                        cx,
                    ))
                    .child(self.toggle_row(
                        "fxswap",
                        "Swap left and right",
                        None,
                        fx.swap_channels,
                        |this, _| {
                            this.settings.audio_fx.swap_channels = !this.settings.audio_fx.swap_channels;
                            this.player.set_audio_fx(this.settings.audio_fx.clone());
                        },
                        cx,
                    ))
                    .child(self.toggle_row(
                        "fxkaraoke",
                        "Karaoke (reduce centred vocals)",
                        None,
                        fx.karaoke,
                        |this, _| {
                            this.settings.audio_fx.karaoke = !this.settings.audio_fx.karaoke;
                            this.player.set_audio_fx(this.settings.audio_fx.clone());
                        },
                        cx,
                    ));
            }
            2 => {
                let a = self.video_adjust.clone();
                let adj_slider = |this: &Self,
                                  id: &'static str,
                                  label: &str,
                                  value: f32,
                                  lo: f32,
                                  hi: f32,
                                  set: fn(&mut VideoAdjust, f32),
                                  cx: &mut Context<Self>| {
                    this.row(
                        &format!("{label}  {value:.2}"),
                        None,
                        div()
                            .w(px(260.))
                            .child(this.slider(
                                id,
                                (value - lo) / (hi - lo),
                                false,
                                this.theme,
                                move |this, v, _, cx| {
                                    let mut adj = this.video_adjust.clone();
                                    set(&mut adj, ((lo + v * (hi - lo)) * 100.0).round() / 100.0);
                                    this.set_video_adjust(adj, cx);
                                },
                                cx,
                            ))
                            .into_any_element(),
                    )
                };
                c = c
                    .child(self.section("Colour"))
                    .child(adj_slider(
                        self,
                        "brightness",
                        "Brightness",
                        a.brightness,
                        -1.0,
                        1.0,
                        |a, v| a.brightness = v,
                        cx,
                    ))
                    .child(adj_slider(self, "contrast", "Contrast", a.contrast, 0.0, 2.0, |a, v| a.contrast = v, cx))
                    .child(adj_slider(
                        self,
                        "saturation",
                        "Saturation",
                        a.saturation,
                        0.0,
                        3.0,
                        |a, v| a.saturation = v,
                        cx,
                    ))
                    .child(adj_slider(self, "gamma", "Gamma", a.gamma, 0.1, 3.0, |a, v| a.gamma = v, cx))
                    .child(adj_slider(self, "hue", "Hue (°)", a.hue, -180.0, 180.0, |a, v| a.hue = v, cx))
                    .child(self.section("Enhancement"))
                    .child(adj_slider(self, "sharpen", "Sharpen", a.sharpen, 0.0, 2.0, |a, v| a.sharpen = v, cx))
                    .child(self.toggle_row(
                        "denoise",
                        "Reduce noise",
                        None,
                        a.denoise,
                        |this, cx| {
                            let mut adj = this.video_adjust.clone();
                            adj.denoise = !adj.denoise;
                            this.set_video_adjust(adj, cx)
                        },
                        cx,
                    ))
                    .child(self.toggle_row(
                        "gray",
                        "Grayscale",
                        None,
                        a.grayscale,
                        |this, cx| {
                            let mut adj = this.video_adjust.clone();
                            adj.grayscale = !adj.grayscale;
                            this.set_video_adjust(adj, cx)
                        },
                        cx,
                    ))
                    .child(self.toggle_row(
                        "negate",
                        "Invert colours",
                        None,
                        a.negate,
                        |this, cx| {
                            let mut adj = this.video_adjust.clone();
                            adj.negate = !adj.negate;
                            this.set_video_adjust(adj, cx)
                        },
                        cx,
                    ))
                    .child(div().pt_3().child(self.text_button(
                        "adj-reset",
                        "Reset picture",
                        false,
                        |this, _, _, cx| {
                            let keep = this.video_adjust.clone();
                            this.set_video_adjust(
                                VideoAdjust {
                                    rotation: keep.rotation,
                                    hflip: keep.hflip,
                                    vflip: keep.vflip,
                                    crop: keep.crop,
                                    ..Default::default()
                                },
                                cx,
                            );
                        },
                        cx,
                    )));
            }
            _ => {
                let ad = self.player.audio_delay();
                let sd = self.sub_delay;
                let sp = self.player.speed();
                c = c
                    .child(self.section("Synchronization"))
                    .child(self.row(
                        "Audio delay",
                        Some("Positive = audio later"),
                        self.stepper(
                            "adelay",
                            format!("{:+.0} ms", ad * 1000.0),
                            |this, d, _| {
                                let v = this.player.audio_delay() + d as f64 * 0.05;
                                this.player.set_audio_delay(v);
                            },
                            cx,
                        ),
                    ))
                    .child(self.row(
                        "Subtitle delay",
                        Some("Positive = subtitles later"),
                        self.stepper(
                            "sdelay",
                            format!("{:+.0} ms", sd * 1000.0),
                            |this, d, _| this.sub_delay += d as f64 * 0.05,
                            cx,
                        ),
                    ))
                    .child(self.row(
                        "Playback speed",
                        Some("Pitch is preserved"),
                        self.stepper(
                            "speed",
                            format!("{sp:.2}×"),
                            |this, d, _| {
                                let v = ((this.player.speed() + d as f64 * 0.05) * 100.0).round() / 100.0;
                                this.player.set_speed(v);
                            },
                            cx,
                        ),
                    ));
            }
        }
        let tabs = Tabs { names: EFFECT_TABS, groups: &[], current: tab, make: Dialog::Effects };
        self.tabbed_modal("Effects & Filters", 760., 480., tabs, c, cx)
    }

    fn media_info_dialog(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let t = self.theme;
        let st = self.player.state();
        let kv = |k: &str, v: String| {
            div()
                .flex()
                .py(px(3.))
                .child(div().w(px(160.)).flex_none().text_size(px(12.)).text_color(t.text_dim).child(k.to_string()))
                .child(div().flex_1().min_w_0().text_size(px(13.)).child(v))
                .into_any_element()
        };
        let mut c = div().p_4().flex().flex_col();
        let Some(m) = st.media.clone() else {
            return self.modal(
                "Media Information",
                640.,
                div().p_4().child("Nothing is playing.").into_any_element(),
                None,
                cx,
            );
        };
        c = c.child(self.section("General"));
        if let Some(src) = &st.source {
            c = c.child(kv(
                "Source",
                match src {
                    engine::MediaSource::File(p) => p.display().to_string(),
                    engine::MediaSource::Url(u) => u.clone(),
                    engine::MediaSource::Dvd { path, title: 0, .. } => format!("DVD {path} (with menus)"),
                    engine::MediaSource::Dvd { path, title, .. } => format!("DVD {path}, title {title}"),
                    engine::MediaSource::Cd { device, track } => format!("Audio CD {device}, track {track}"),
                },
            ));
        }
        c = c.child(kv("Container", format!("{} ({})", m.format_long_name, m.format_name)));
        if m.duration > 0.0 {
            c = c.child(kv("Duration", format_time(m.duration)));
        }
        if let Some(sz) = m.file_size {
            c = c.child(kv("Size", format_size(sz)));
        }
        if m.bitrate > 0 {
            c = c.child(kv("Overall bitrate", format!("{:.0} kb/s", m.bitrate as f64 / 1000.0)));
        }
        if !m.chapters.is_empty() {
            c = c.child(kv("Chapters", m.chapters.len().to_string()));
        }
        for kind in [TrackKind::Video, TrackKind::Audio, TrackKind::Subtitle] {
            let tracks: Vec<_> = m.tracks_of(kind).collect();
            if tracks.is_empty() {
                continue;
            }
            c = c.child(self.section(match kind {
                TrackKind::Video => "Video",
                TrackKind::Audio => "Audio",
                TrackKind::Subtitle => "Subtitles",
            }));
            for (n, tr) in tracks.iter().enumerate() {
                let mut desc = vec![tr.codec.clone()];
                if tr.width > 0 {
                    desc.push(format!("{}×{}", tr.width, tr.height));
                }
                if tr.fps > 0.0 && !tr.is_cover_art {
                    desc.push(format!("{:.3} fps", tr.fps));
                }
                if tr.channels > 0 {
                    desc.push(tr.channel_layout.clone());
                }
                if tr.sample_rate > 0 {
                    desc.push(format!("{} Hz", tr.sample_rate));
                }
                if tr.bitrate > 0 {
                    desc.push(format!("{:.0} kb/s", tr.bitrate as f64 / 1000.0));
                }
                if let Some(l) = &tr.language {
                    desc.push(engine::language_name(l));
                }
                if tr.is_cover_art {
                    desc.push("cover art".into());
                }
                let label = tr.title.clone().unwrap_or_else(|| format!("Track {}", n + 1));
                c = c.child(kv(&label, desc.join(" · ")));
            }
        }
        c = c.child(self.section("Playback"));
        if let Some(v) = &st.video {
            c = c.child(kv(
                "Video decoder",
                format!(
                    "{}{}",
                    v.decoder,
                    v.hwdec.as_ref().map(|h| format!(" (hardware: {h})")).unwrap_or_else(|| " (software)".into())
                ),
            ));
            if !v.pix_fmt.is_empty() {
                let mut pf = vec![v.pix_fmt.clone()];
                if !v.color.is_empty() {
                    pf.push(v.color.clone());
                }
                if v.hdr {
                    pf.push("HDR".into());
                }
                c = c.child(kv("Pixel format", pf.join(" · ")));
            }
            c = c.child(kv(
                "Displayed size",
                format!("{}×{} (aspect {:.3})", self.frame_size.0, self.frame_size.1, v.display_aspect),
            ));
        }
        if let Some(a) = &st.audio {
            c = c.child(kv(
                "Audio decoder",
                format!("{} · {} Hz {} {}", a.decoder, a.in_rate, a.in_layout, a.in_format),
            ));
            c = c.child(kv("Audio output", format!("{} · {} Hz · {} ch", a.device, a.out_rate, a.out_channels)));
        }
        c = c
            .child(kv("Frames", format!("{} decoded, {} dropped", st.decoded_frames, st.dropped_frames)))
            .child(kv("Buffered", format!("{:.1} s", st.cache_secs)));
        if !m.metadata.is_empty() {
            c = c.child(self.section("Tags"));
            for (k, v) in m.metadata.iter().take(40) {
                c = c.child(kv(k, v.clone()));
            }
        }
        self.modal("Media Information", 680., c.into_any_element(), None, cx)
    }

    fn disc_dialog(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let t = self.theme;
        let drives = disc::optical_drives();
        let selected = self.disc_scan.as_ref().map(|(p, _)| p.clone());
        let mut c = div().p_4().flex().flex_col().gap_2();
        c = c.child(self.section("Source"));
        if drives.is_empty() {
            c = c.child(div().text_size(px(13.)).text_color(t.text_dim).child(
                "No disc drives were found. You can open a DVD folder (VIDEO_TS), a DVD ISO image or an audio CD image (.cue) instead.",
            ));
        }
        for d in drives {
            let p = d.path.clone();
            let sel = selected.as_deref() == Some(d.path.as_str());
            c = c.child(
                div()
                    .id(SharedString::from(format!("drive-{}", d.path)))
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_3()
                    .h(px(36.))
                    .rounded(px(7.))
                    .cursor_pointer()
                    .border_1()
                    .border_color(if sel { t.accent } else { t.border })
                    .when(sel, |d| d.bg(t.accent_soft))
                    .hover(|s| s.bg(t.hover))
                    .child(icon(Icon::Disc, px(18.), t.text))
                    .child(div().flex_1().text_size(px(13.)).child(d.label.clone()))
                    .on_click(cx.listener(move |this, _, _, cx| this.scan_disc(p.clone(), cx))),
            );
        }
        c = c.child(
            div()
                .flex()
                .gap_2()
                .child(self.text_button(
                    "disc-folder",
                    "Open DVD Folder…",
                    false,
                    |this, _, w, cx| this.pick_disc(true, w, cx),
                    cx,
                ))
                .child(self.text_button(
                    "disc-iso",
                    "Open Disc Image…",
                    false,
                    |this, _, w, cx| this.pick_disc(false, w, cx),
                    cx,
                )),
        );
        let note = |text: String, color| div().text_size(px(13.)).text_color(color).child(text);
        let row = |id: String| {
            div()
                .id(SharedString::from(id))
                .flex()
                .items_center()
                .gap_3()
                .px_3()
                .h(px(34.))
                .flex_none()
                .rounded(px(7.))
                .cursor_pointer()
                .hover(|s| s.bg(t.hover))
        };
        let mut footer = div().flex().gap_2();
        match self.disc_scan.clone() {
            None => {}
            Some((path, None)) => {
                c = c.child(self.section(&format!("On {path}"))).child(note("Reading disc…".into(), t.text_dim));
            }
            Some((path, Some(disc::DiscContent::Unreadable))) => {
                c = c.child(self.section(&format!("On {path}"))).child(note(
                    "No DVD or audio CD could be read. Is there a disc in the drive? Encrypted DVDs need libdvdcss."
                        .into(),
                    t.danger,
                ));
            }
            Some((path, Some(disc::DiscContent::Dvd(titles)))) => {
                c = c.child(self.section(&format!("DVD titles on {path}")));
                let main = disc::main_title(&titles);
                for tt in titles {
                    let (p, n) = (path.clone(), tt.number);
                    c = c.child(
                        row(format!("title-{n}"))
                            .child(div().w(px(70.)).text_size(px(13.)).child(format!("Title {n}")))
                            .child(div().w(px(70.)).text_size(px(13.)).child(format_time(tt.duration)))
                            .child(
                                div()
                                    .w(px(90.))
                                    .text_size(px(12.))
                                    .text_color(t.text_dim)
                                    .child(format!("{} chapters", tt.chapters)),
                            )
                            .child(div().flex_1().truncate().text_size(px(12.)).text_color(t.text_dim).child({
                                let mut d = tt.audio.join(", ");
                                if !tt.subtitles.is_empty() {
                                    d.push_str(&format!(" · subtitles: {}", tt.subtitles.join(", ")));
                                }
                                d
                            }))
                            .when(main == Some(n), |d| {
                                d.child(
                                    div()
                                        .px_2()
                                        .rounded(px(4.))
                                        .bg(t.accent_soft)
                                        .text_color(t.accent)
                                        .text_size(px(11.))
                                        .child("Main feature"),
                                )
                            })
                            .on_click(cx.listener(move |this, _, w, cx| {
                                this.close_dialog(w, cx);
                                this.replace_playlist();
                                this.play_dvd_title(p.clone(), n, w, cx);
                            })),
                    );
                }
                let menus = engine::dvd_menus_available();
                if menus {
                    let p = path.clone();
                    footer = footer.child(self.text_button(
                        "disc-menus",
                        "Play from Disc Menu",
                        true,
                        move |this, _, w, cx| this.play_disc_dvd(p.clone(), true, w, cx),
                        cx,
                    ));
                }
                footer = footer.child(self.text_button(
                    "disc-play",
                    "Play Main Feature",
                    !menus,
                    move |this, _, w, cx| this.play_disc_dvd(path.clone(), false, w, cx),
                    cx,
                ));
            }
            Some((path, Some(disc::DiscContent::AudioCd(toc)))) => {
                let mut head = "Audio CD".to_string();
                match (&toc.artist, &toc.album) {
                    (Some(a), Some(t)) => head = format!("{a} – {t}"),
                    (None, Some(t)) => head = t.clone(),
                    _ => {}
                }
                c = c.child(self.section(&head));
                let total: f64 = toc.tracks.iter().map(|t| t.duration()).sum();
                c = c.child(note(format!("{} tracks, {}", toc.tracks.len(), format_time(total)), t.text_dim));
                for (k, tr) in toc.tracks.iter().enumerate() {
                    let (p, toc2) = (path.clone(), toc.clone());
                    let name = tr.title.clone().unwrap_or_else(|| format!("Track {}", tr.number));
                    let artist = tr.artist.clone().filter(|a| Some(a) != toc.artist.as_ref());
                    c = c.child(
                        row(format!("track-{}", tr.number))
                            .child(
                                div()
                                    .w(px(28.))
                                    .text_size(px(12.))
                                    .text_color(t.text_dim)
                                    .child(format!("{}", tr.number)),
                            )
                            .child(div().flex_1().truncate().text_size(px(13.)).child(match artist {
                                Some(a) => format!("{name} – {a}"),
                                None => name,
                            }))
                            .child(div().text_size(px(12.)).text_color(t.text_dim).child(format_time(tr.duration())))
                            .on_click(cx.listener(move |this, _, w, cx| {
                                this.close_dialog(w, cx);
                                this.play_cd_tracks(p.clone(), &toc2, None, k, false, w, cx);
                            })),
                    );
                }
                footer = footer.child(self.text_button(
                    "disc-cd",
                    "Play CD",
                    true,
                    move |this, _, w, cx| {
                        this.close_dialog(w, cx);
                        this.play_cd_tracks(path.clone(), &toc, None, 0, false, w, cx);
                    },
                    cx,
                ));
            }
            Some((path, Some(disc::DiscContent::MountedCd(files)))) => {
                c = c.child(self.section(&format!("Audio CD ({path})")));
                for f in &files {
                    c = c.child(note(
                        f.file_stem().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
                        t.text,
                    ));
                }
                footer = footer.child(self.text_button(
                    "disc-cd",
                    "Play CD",
                    true,
                    move |this, _, w, cx| {
                        this.close_dialog(w, cx);
                        this.replace_playlist();
                        let sources: Vec<_> = files.iter().map(|f| engine::MediaSource::File(f.clone())).collect();
                        this.open_sources(sources, w, cx);
                    },
                    cx,
                ));
            }
        }
        self.modal("Play Disc", 640., c.into_any_element(), Some(footer.into_any_element()), cx)
    }

    fn pick_disc(&mut self, folder: bool, window: &mut Window, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: !folder,
            directories: folder,
            multiple: false,
            prompt: Some("Open".into()),
            filters: super::file_types::discs(),
        });
        cx.spawn_in(window, async move |this, cx| {
            if let Ok(Ok(Some(p))) = rx.await
                && let Some(p) = p.into_iter().next()
            {
                let _ = this.update(cx, |v, cx| {
                    if engine::cdda::is_cue(&p) {
                        v.scan_disc(p.display().to_string(), cx);
                        return;
                    }
                    match disc::dvd_root(&p) {
                        Some(root) => v.scan_disc(root, cx),
                        None => v.osd("That doesn't look like a DVD (no VIDEO_TS found) or an audio CD image", cx),
                    }
                });
            }
        })
        .detach();
    }
}

fn ffmpeg_version() -> String {
    unsafe { crate::engine::av::from_cstr(crate::engine::av::ff::av_version_info()).unwrap_or_else(|| "?".into()) }
}
