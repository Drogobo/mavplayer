//! The window's text fields: what each is for, and what typing in it and
//! Enter do. The field itself is `text_input::TextInput`.

use super::dialogs::Dialog;
use super::player::PlayerView;
use super::subtitle_fonts;
use super::text_input::{InputColors, InputEvent, TextInput};
use super::widgets::parse_time;
use crate::playlist;
use crate::settings::DEFAULT_SUB_FONT_FAMILY;
use gpui::{AnyElement, App, Context, Entity, Focusable, Window, div, prelude::*, px};

/// A text field. Each is made when it is first shown, and kept.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Field {
    Url,
    PlaylistName,
    JumpTo,
    Volume,
    PlaylistFilter,
    ShortcutSearch,
    AudioLangs,
    SubLangs,
    SubCharset,
    SubFont,
}

impl Field {
    fn placeholder(self) -> &'static str {
        match self {
            Field::Url => "https://… or a file path",
            Field::PlaylistName => "Playlist name",
            Field::JumpTo => "h:mm:ss, mm:ss, seconds or 1h2m3s",
            Field::Volume => "%",
            Field::PlaylistFilter => "Filter playlist…",
            Field::ShortcutSearch => "Search commands or keys",
            Field::AudioLangs => "e.g. en, ja",
            Field::SubLangs => "e.g. en, fr",
            Field::SubCharset => "auto (e.g. CP1251, Shift_JIS)",
            Field::SubFont => DEFAULT_SUB_FONT_FAMILY,
        }
    }
}

impl PlayerView {
    pub fn input(&mut self, field: Field, window: &mut Window, cx: &mut Context<Self>) -> Entity<TextInput> {
        if let Some(input) = self.inputs.get(&field) {
            return input.clone();
        }
        let colors = self.input_colors();
        let input = cx.new(|cx| TextInput::new(cx, field.placeholder(), colors));
        self._subs.push(cx.subscribe_in(&input, window, move |this, _, ev: &InputEvent, window, cx| match ev {
            InputEvent::Submit => this.on_input_submit(field, window, cx),
            InputEvent::Cancel => this.on_input_cancel(field, window, cx),
            InputEvent::Changed => this.on_input_changed(field, cx),
        }));
        if field == Field::PlaylistFilter {
            let focus = input.focus_handle(cx);
            self._subs.push(cx.on_focus(&focus, window, |_, _, cx| cx.notify()));
            self._subs.push(cx.on_blur(&focus, window, |_, _, cx| cx.notify()));
        }
        self.inputs.insert(field, input.clone());
        input
    }

    fn input_colors(&self) -> InputColors {
        let t = self.theme;
        InputColors { text: t.text, placeholder: t.text_disabled, selection: t.accent_soft, cursor: t.accent }
    }

    /// Gives every text field the theme's colours (it may have changed).
    pub(super) fn theme_inputs(&self, cx: &mut Context<Self>) {
        let colors = self.input_colors();
        for input in self.inputs.values() {
            input.update(cx, |input, _| input.colors = colors);
        }
    }

    /// What is typed in `field` (nothing if it was never shown).
    pub(super) fn input_text(&self, field: Field, cx: &App) -> String {
        self.inputs.get(&field).map(|input| input.read(cx).text()).unwrap_or_default()
    }

    /// Fills `field` in and starts typing there.
    pub(super) fn edit_input(&mut self, field: Field, text: String, window: &mut Window, cx: &mut Context<Self>) {
        let input = self.input(field, window, cx);
        input.update(cx, |input, cx| input.set_text(text, cx));
        window.focus(&input.focus_handle(cx));
    }

    pub fn on_input_submit(&mut self, field: Field, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.input_text(field, cx).trim().to_owned();
        match field {
            Field::Url => {
                if !text.is_empty() {
                    self.close_dialog(window, cx);
                    self.open_arg(text, window, cx);
                }
            }
            Field::PlaylistName => match self.dialog {
                Some(Dialog::NamePlaylist(rename)) => self.name_playlist_workspace(text, rename, window, cx),
                Some(Dialog::DuplicatePlaylist) => self.duplicate_playlist_workspace(text, window, cx),
                _ => {}
            },
            Field::JumpTo => match parse_time(&text) {
                Some(secs) => {
                    self.close_dialog(window, cx);
                    self.player.seek_to(secs);
                }
                None => self.osd("Couldn't understand that time", cx),
            },
            Field::Volume => self.finish_volume_edit(true, window, cx),
            Field::PlaylistFilter => self.playlist_focus_list(window, cx),
            // Valid names were already applied as they were typed.
            Field::SubFont => cx.notify(),
            Field::ShortcutSearch => {}
            // Applied while typing: Enter is done with Preferences.
            Field::AudioLangs | Field::SubLangs | Field::SubCharset => self.close_dialog(window, cx),
        }
    }

    fn on_input_cancel(&mut self, field: Field, window: &mut Window, cx: &mut Context<Self>) {
        match field {
            Field::Volume => self.finish_volume_edit(false, window, cx),
            Field::PlaylistFilter => {
                self.playlist_filter_open = false;
                window.focus(&self.playlist_focus);
                cx.notify();
            }
            _ => self.close_dialog(window, cx),
        }
    }

    fn on_input_changed(&mut self, field: Field, cx: &mut Context<Self>) {
        let text = self.input_text(field, cx);
        match field {
            Field::PlaylistFilter => {
                self.pl_scroll.0.borrow().base_handle.set_offset(gpui::Point::default());
                self.playlist_previews.hover = None;
                self.refresh_playlist_hover(cx);
                cx.notify();
            }
            Field::ShortcutSearch => {
                self.modal_scroll.set_offset(gpui::Point::default());
                cx.notify();
            }
            Field::AudioLangs => self.settings.audio_langs = text,
            Field::SubLangs => self.settings.sub_langs = text,
            Field::SubCharset => self.settings.sub_charset = text,
            Field::SubFont => {
                // An incomplete name is only a draft: don't replace the active
                // font or write settings.json on every keystroke. Empty means
                // the default font.
                let family = text.trim();
                if family.is_empty() || subtitle_fonts::has_family(family) {
                    self.set_subtitle_font(family, cx);
                }
                // Refresh the inline validation message.
                cx.notify();
            }
            Field::Url | Field::PlaylistName | Field::JumpTo | Field::Volume => {}
        }
        if matches!(field, Field::AudioLangs | Field::SubLangs | Field::SubCharset) {
            self.player.set_config(self.engine_config());
        }
    }

    /// Opens what was typed or sent as text: a URL, a path or a `file://` URI.
    pub(super) fn open_arg(&mut self, arg: String, window: &mut Window, cx: &mut Context<Self>) {
        self.open_media(move || playlist::sources_for_arg(&arg), Vec::new(), window, cx);
    }

    /// `field` in a box, as dialogs show it.
    pub(super) fn input_box(&self, field: Field) -> AnyElement {
        let t = self.theme;
        div()
            .w(px(220.))
            .h(px(30.))
            .px_2()
            .flex()
            .items_center()
            .rounded(px(7.))
            .bg(t.surface_alt)
            .border_1()
            .border_color(t.border)
            .children(self.inputs.get(&field).cloned())
            .into_any_element()
    }

    /// The volume as its field shows it, in percent.
    fn volume_text(&self) -> String {
        format!("{:.0}", self.player.volume() * 100.0)
    }

    /// Swaps the volume percentage for a text field (click on it).
    pub fn start_volume_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.edit_input(Field::Volume, self.volume_text(), window, cx);
        let input = self.input(Field::Volume, window, cx);
        self.editing_volume = true;
        // Clicking elsewhere applies what was typed.
        let focus = input.focus_handle(cx);
        self.volume_blur =
            Some(cx.on_blur(&focus, window, |this, window, cx| this.finish_volume_edit(true, window, cx)));
        cx.notify();
    }

    /// Ends volume editing; `apply` sets the typed percentage (Enter / blur),
    /// otherwise it is discarded (Escape). A typed volume may go above the
    /// maximum in Preferences, up to `engine::MAX_VOLUME`.
    pub fn finish_volume_edit(&mut self, apply: bool, window: &mut Window, cx: &mut Context<Self>) {
        if !self.editing_volume {
            return;
        }
        self.editing_volume = false;
        self.volume_blur = None;
        if apply {
            let text = self.input_text(Field::Volume, cx);
            match parse_volume(&text) {
                // Left as it was: don't round the volume or unmute.
                Some(_) if text == self.volume_text() => {}
                Some(pct) => self.apply_volume(pct / 100.0, cx),
                None => self.osd("Type a volume like 80 or 80%", cx),
            }
        }
        window.focus(&self.focus);
        cx.notify();
    }
}

/// Parses a typed volume percentage: "80", "80%", " 72.5 % ".
fn parse_volume(text: &str) -> Option<f64> {
    let n: f64 = text.trim().trim_end_matches('%').trim().parse().ok()?;
    (n.is_finite() && n >= 0.0).then_some(n)
}

#[cfg(test)]
mod tests {
    use super::parse_volume;

    #[test]
    fn volume_parsing() {
        assert_eq!(parse_volume("80"), Some(80.0));
        assert_eq!(parse_volume(" 72.5 % "), Some(72.5));
        assert_eq!(parse_volume("120%"), Some(120.0));
        assert_eq!(parse_volume("-5"), None);
        assert_eq!(parse_volume("loud"), None);
        assert_eq!(parse_volume(""), None);
    }
}
