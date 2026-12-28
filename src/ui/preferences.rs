//! The Preferences window. Each page covers one part of the player, and each
//! option has one place: look for where its effect shows, not for how it works.
//! An option that needs another one is indented under it, and only listed while
//! that one is on.

use super::dialogs::{Dialog, Tabs};
use super::menu::MenuItem as M;
use super::player::PlayerView;
use super::widgets::icon;
use crate::engine::{self, Anime4KMode, Anime4KQuality, ChannelMode, Deinterlace, HwDecode, ScaleQuality, Upscaler};
use crate::icons::Icon;
use crate::settings::{
    BUNDLED_SUB_FONT_FAMILY, BarControl, DEFAULT_SUB_FONT_FAMILY, IconTheme, OpenMode, PlaylistThumbnails, RunningMode,
    ScrollAction, SeekDragMode, Settings, SubPosition, SubStyle, ThemeMode,
};
use gpui::{
    AnyElement, Bounds, ClickEvent, Context, CursorStyle, DragMoveEvent, MouseButton, Pixels, SharedString, Window,
    div, prelude::*, px,
};

/// A page of the Preferences window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Page {
    General,
    Playback,
    Video,
    Audio,
    Subtitles,
    Appearance,
    ControlBar,
    Timeline,
    Playlist,
    Thumbnails,
    Mouse,
    Shortcuts,
    Storage,
}

impl Page {
    /// Every page in the order they are listed, with its name.
    const ALL: [(Page, &'static str); 13] = [
        // Playing media…
        (Page::General, "General"),
        (Page::Playback, "Playback"),
        (Page::Video, "Video"),
        (Page::Audio, "Audio"),
        (Page::Subtitles, "Subtitles"),
        // …what the window shows…
        (Page::Appearance, "Appearance"),
        (Page::ControlBar, "Control Bar"),
        (Page::Timeline, "Timeline"),
        (Page::Playlist, "Playlist"),
        (Page::Thumbnails, "Thumbnails"),
        // …how it is controlled…
        (Page::Mouse, "Mouse"),
        (Page::Shortcuts, "Keyboard Shortcuts"),
        // …and what is kept on disk.
        (Page::Storage, "Storage"),
    ];
    /// The pages that start a new group in the list.
    const GROUPS: [Page; 3] = [Page::Appearance, Page::Mouse, Page::Storage];
}

/// A bottom bar control being dragged to another place in the list. It lives
/// as long as the drag, and draws nothing: the row itself follows the pointer.
#[derive(Clone, Copy)]
pub struct BarDrag {
    control: BarControl,
    /// The rows of its side of the title, where they were last seen.
    list: Bounds<Pixels>,
}

impl Render for BarDrag {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        gpui::Empty
    }
}

/// Moves `c` to place `to` among the shown controls on its side of the title
/// (the last place if there are fewer). Returns whether anything changed.
fn place_bar_control(list: &mut [BarControl], c: BarControl, to: usize) -> bool {
    // Where in `list` the controls on that side are; the others stay put.
    let slots: Vec<usize> = (0..list.len()).filter(|&i| list[i].on_left() == c.on_left()).collect();
    let Some(from) = slots.iter().position(|&i| list[i] == c) else { return false };
    let to = to.min(slots.len() - 1);
    let mut side: Vec<BarControl> = slots.iter().map(|&i| list[i]).collect();
    side.remove(from);
    side.insert(to, c);
    for (i, x) in slots.into_iter().zip(side) {
        list[i] = x;
    }
    from != to
}

/// One column of options.
type Column = gpui::Div;

impl PlayerView {
    pub(super) fn settings_dialog(&mut self, page: Page, cx: &mut Context<Self>) -> AnyElement {
        const TITLE: &str = "Preferences";
        const MIN_SIZE: (f32, f32) = (820., 520.);
        let names = Page::ALL.map(|(_, name)| name);
        let groups = Page::GROUPS.map(|g| Page::ALL.iter().position(|(p, _)| *p == g).unwrap_or(0));
        let tabs = Tabs {
            names: &names,
            groups: &groups,
            current: Page::ALL.iter().position(|(p, _)| *p == page).unwrap_or(0),
            make: |i| Dialog::Settings(Page::ALL[i].0),
        };
        let s = self.settings.clone();
        let c = div().flex_1().min_w_0().px_5().pb_4().flex().flex_col();
        let c = match page {
            Page::General => self.general_page(c, &s, cx),
            Page::Playback => self.playback_page(c, &s, cx),
            Page::Video => self.video_page(c, &s, cx),
            Page::Audio => self.audio_page(c, &s, cx),
            Page::Subtitles => self.subtitles_page(c, &s, cx),
            Page::Appearance => self.appearance_page(c, &s, cx),
            Page::ControlBar => self.control_bar_page(c, &s, cx),
            Page::Timeline => self.timeline_page(c, &s, cx),
            Page::Playlist => self.playlist_page(c, &s, cx),
            Page::Thumbnails => self.thumbnails_page(c, &s, cx),
            Page::Mouse => self.mouse_page(c, &s, cx),
            Page::Shortcuts => {
                let pane = self.shortcuts_pane(cx);
                return self.tabbed_pane(TITLE, MIN_SIZE.0, MIN_SIZE.1, tabs, pane, cx);
            }
            Page::Storage => self.storage_page(c, &s, cx),
        };
        self.tabbed_modal(TITLE, MIN_SIZE.0, MIN_SIZE.1, tabs, c, cx)
    }

    // ───────────────────────── building blocks ─────────────────────────

    /// An option that belongs to the one above it.
    fn sub_row(&self, label: &str, desc: Option<&str>, control: AnyElement) -> AnyElement {
        self.option_row(label, desc, control, true)
    }

    fn sub_toggle(
        &self,
        id: &str,
        label: &str,
        desc: Option<&str>,
        on: bool,
        f: impl Fn(&mut Self, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        self.sub_row(label, desc, self.toggle(format!("tg-{id}"), on, f, cx))
    }

    /// Says that what this page needs is turned off on the Thumbnails page.
    fn turned_off_row(&self, id: &'static str, label: &str, desc: &str, cx: &mut Context<Self>) -> AnyElement {
        let open = self.text_button(
            id,
            "Open Thumbnails",
            false,
            |this, _, w, cx| this.show_dialog(Dialog::Settings(Page::Thumbnails), w, cx),
            cx,
        );
        self.row(label, Some(desc), open.into_any_element())
    }

    // ───────────────────────── playing media ─────────────────────────

    fn general_page(&self, c: Column, s: &Settings, cx: &mut Context<Self>) -> Column {
        let c = c
            .child(self.section("Opening files"))
            .child(self.row(
                "Files you open",
                None,
                self.choice(
                    "openmode",
                    vec![
                        ("Replace the playlist".into(), OpenMode::Replace),
                        ("Are added to the playlist".into(), OpenMode::Append),
                    ],
                    s.open_mode,
                    |t, v, _| t.settings.open_mode = v,
                    cx,
                ),
            ))
            .child(self.row(
                "When MavPlayer is already open",
                Some("For files opened from a file manager or the command line"),
                self.choice(
                    "whenrunning",
                    vec![
                        ("Open a new window".into(), RunningMode::NewWindow),
                        ("Add to playlist and play".into(), RunningMode::PlayNow),
                        ("Add to playlist".into(), RunningMode::Enqueue),
                        ("Replace playlist and play".into(), RunningMode::Replace),
                    ],
                    s.when_running,
                    |t, v, _| t.settings.when_running = v,
                    cx,
                ),
            ))
            .child(self.section("Closing the window"))
            .child(self.toggle_row(
                "tray",
                "Keep running in the system tray",
                Some("Files open almost instantly. Quit from the tray icon's menu"),
                s.keep_in_tray,
                |t, cx| {
                    t.settings.keep_in_tray = !t.settings.keep_in_tray;
                    super::shell::set_tray(&t.settings, t.settings.keep_in_tray, cx);
                },
                cx,
            ))
            .child(self.toggle_row(
                "trayplay",
                "Play in the background",
                Some("What is playing goes on, controlled from the tray icon's menu"),
                s.tray_playback,
                |t, cx| {
                    t.settings.tray_playback = !t.settings.tray_playback;
                    super::shell::set_tray(&t.settings, t.settings.tray_playback, cx);
                },
                cx,
            ));
        #[cfg(target_os = "linux")]
        if crate::integration::is_appimage() {
            return c.child(self.section("Desktop integration")).child(self.integration_row(cx));
        }
        c
    }

    #[cfg(target_os = "linux")]
    fn integration_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let integrated = crate::integration::is_integrated();
        let label =
            if integrated { "MavPlayer is in your application menu" } else { "Add MavPlayer to your application menu" };
        let button = self.text_button(
            "integrate",
            if integrated { "Remove" } else { "Integrate" },
            !integrated,
            move |this, _, _, cx| {
                let r = if integrated {
                    crate::integration::unintegrate().map(|_| "Integration removed".to_string())
                } else {
                    crate::integration::integrate().map(|p| format!("Added {}", p.display()))
                };
                match r {
                    Ok(m) => this.osd(m, cx),
                    Err(e) => this.osd(format!("Failed: {e}"), cx),
                }
                cx.notify();
            },
            cx,
        );
        self.row(label, Some("Creates or removes a launcher for this AppImage"), button.into_any_element())
    }

    fn playback_page(&self, c: Column, s: &Settings, cx: &mut Context<Self>) -> Column {
        c.child(self.section("Starting and finishing"))
            .child(self.toggle_row(
                "resume",
                "Resume where you left off",
                Some("Remembers the position of files you didn't finish"),
                s.resume_playback,
                |t, _| t.settings.resume_playback = !t.settings.resume_playback,
                cx,
            ))
            .child(self.toggle_row(
                "startpaused",
                "Start files paused",
                Some("Files you open wait for Play"),
                s.start_paused,
                |t, _| t.settings.start_paused = !t.settings.start_paused,
                cx,
            ))
            .child(self.toggle_row(
                "autonext",
                "Play next item automatically",
                None,
                s.auto_play_next,
                |t, _| t.settings.auto_play_next = !t.settings.auto_play_next,
                cx,
            ))
            .child(self.section("Seeking"))
            .child(self.row(
                "Short seek",
                Some("Left / Right"),
                self.stepper(
                    "seek",
                    format!("{} s", s.seek_step),
                    |t, d, _| t.settings.seek_step = (t.settings.seek_step + d as f64).clamp(1.0, 60.0),
                    cx,
                ),
            ))
            .child(self.row(
                "Long seek",
                Some("Ctrl + Left / Right"),
                self.stepper(
                    "seekl",
                    format!("{} s", s.seek_step_large),
                    |t, d, _| {
                        t.settings.seek_step_large = (t.settings.seek_step_large + d as f64 * 10.0).clamp(10.0, 600.0)
                    },
                    cx,
                ),
            ))
            .child(self.toggle_row(
                "exact",
                "Exact seeking",
                Some("Land on the exact frame instead of the nearest keyframe"),
                s.exact_seeks,
                |t, _| t.settings.exact_seeks = !t.settings.exact_seeks,
                cx,
            ))
            .child(self.row(
                "While dragging the progress bar",
                None,
                self.choice(
                    "seekdrag",
                    vec![
                        ("Keep playing".into(), SeekDragMode::KeepPlaying),
                        ("Pause until released".into(), SeekDragMode::Pause),
                    ],
                    s.seek_drag,
                    |t, v, _| t.settings.seek_drag = v,
                    cx,
                ),
            ))
            .child(self.section("Streams and discs"))
            .child(self.row(
                "Read-ahead cache",
                Some("How much of a stream to buffer"),
                self.stepper(
                    "cache",
                    format!("{:.0} s", s.network_cache_secs),
                    |t, d, _| {
                        t.settings.network_cache_secs =
                            (t.settings.network_cache_secs + d as f64 * 5.0).clamp(2.0, 300.0)
                    },
                    cx,
                ),
            ))
            .child(
                self.row(
                    "DVD region",
                    Some("Only needed for region-locked discs"),
                    self.choice(
                        "region",
                        (0..=8)
                            .map(|r| (if r == 0 { "Automatic".to_string() } else { format!("Region {r}") }, r))
                            .collect(),
                        s.dvd_region,
                        |t, v, _| t.settings.dvd_region = v,
                        cx,
                    ),
                ),
            )
    }

    fn video_page(&self, c: Column, s: &Settings, cx: &mut Context<Self>) -> Column {
        c.child(self.section("Decoding"))
            .child(self.row(
                "Hardware decoding",
                Some("Uses the GPU's video decoder, and software where it can't"),
                self.choice(
                    "hwdec",
                    vec![
                        ("Automatic (above 1080p)".into(), HwDecode::Auto),
                        ("Always".into(), HwDecode::Always),
                        ("Off".into(), HwDecode::Off),
                    ],
                    s.hwdec,
                    |t, v, cx| {
                        t.settings.hwdec = v;
                        t.apply_settings(cx);
                        t.reload_current(cx);
                    },
                    cx,
                ),
            ))
            .child(self.row(
                "Decoder threads",
                None,
                self.stepper(
                    "threads",
                    if s.decoder_threads == 0 { "Automatic".into() } else { s.decoder_threads.to_string() },
                    |t, d, _| t.settings.decoder_threads = (t.settings.decoder_threads as i32 + d).clamp(0, 64) as u32,
                    cx,
                ),
            ))
            .child(self.section("Picture"))
            .child(self.row(
                "Deinterlacing",
                Some("Automatic only processes interlaced material (DVDs, TV)"),
                self.choice(
                    "deint",
                    vec![
                        ("Automatic".into(), Deinterlace::Auto),
                        ("Always".into(), Deinterlace::On),
                        ("Off".into(), Deinterlace::Off),
                    ],
                    s.deinterlace,
                    |t, v, _| t.settings.deinterlace = v,
                    cx,
                ),
            ))
            .child(self.toggle_row(
                "tonemap",
                "HDR tone mapping",
                Some("Converts HDR10/HLG to standard range so it doesn't look washed out"),
                s.tone_map_hdr,
                |t, _| t.settings.tone_map_hdr = !t.settings.tone_map_hdr,
                cx,
            ))
            .child(self.section("Scaling"))
            .child(self.row(
                "Downscaling",
                Some("For pictures larger than the window"),
                self.choice(
                    "scale",
                    vec![
                        ("Nearest neighbor".into(), ScaleQuality::Nearest),
                        ("Linear".into(), ScaleQuality::Linear),
                        ("Good (bicubic)".into(), ScaleQuality::Good),
                        ("Best (Lanczos)".into(), ScaleQuality::Best),
                    ],
                    s.scale_quality,
                    |t, v, _| t.settings.scale_quality = v,
                    cx,
                ),
            ))
            .children(self.upscaling_rows(cx))
            .child(self.section("Screenshots"))
            .child(self.screenshot_folder_row(s, cx))
    }

    fn screenshot_folder_row(&self, s: &Settings, cx: &mut Context<Self>) -> AnyElement {
        let choose = self.text_button(
            "shotdir",
            "Choose…",
            false,
            |_this, _, w, cx| {
                let rx = cx.prompt_for_paths(gpui::PathPromptOptions {
                    files: false,
                    directories: true,
                    multiple: false,
                    prompt: Some("Choose".into()),
                    filters: Vec::new(),
                });
                cx.spawn_in(w, async move |this, cx| {
                    if let Ok(Ok(Some(p))) = rx.await
                        && let Some(p) = p.into_iter().next()
                    {
                        let _ = this.update(cx, |v, cx| {
                            v.settings.screenshot_dir = Some(p);
                            v.apply_settings(cx);
                        });
                    }
                })
                .detach();
            },
            cx,
        );
        self.row("Save screenshots to", Some(&s.screenshot_dir().display().to_string()), choose.into_any_element())
    }

    /// Settings rows for enlarging video: the upscaler, and the options of
    /// the chosen one.
    fn upscaling_rows(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let s = &self.settings;
        let available = engine::gpu_upscaling_available();
        let gpu = available && s.shader_upscalers;
        let options: Vec<(String, Upscaler)> =
            Upscaler::ALL.into_iter().filter(|u| gpu || !u.needs_libplacebo()).map(|u| (u.label().into(), u)).collect();
        let mut rows = vec![self.row(
            "Upscaling",
            Some("For pictures smaller than the window"),
            self.choice("upscale", options, s.upscaler, |t, v, _| t.settings.upscaler = v, cx),
        )];
        if gpu && s.upscaler.needs_libplacebo() {
            self.shader_rows(&mut rows, cx);
        }
        let label = "Offer shader upscalers";
        rows.push(if available {
            self.toggle_row(
                "shader-upscalers",
                label,
                Some("EWA Lanczos, FSRCNNX, Anime4K… They run on the GPU (Vulkan)"),
                gpu,
                |t, _| {
                    t.settings.shader_upscalers = !t.settings.shader_upscalers;
                    if !t.settings.shader_upscalers && t.settings.upscaler.needs_libplacebo() {
                        t.settings.upscaler = Upscaler::Bilinear;
                    }
                },
                cx,
            )
        } else {
            let note = div().text_size(px(13.)).text_color(self.theme.text_dim).child("Not available");
            self.row(label, Some("Needs FFmpeg built with libplacebo"), note.into_any_element())
        });
        rows
    }

    /// The options of the chosen shader upscaler.
    fn shader_rows(&self, rows: &mut Vec<AnyElement>, cx: &mut Context<Self>) {
        let s = &self.settings;
        match s.upscaler {
            Upscaler::Anime4K => {
                let modes = Anime4KMode::ALL
                    .into_iter()
                    .map(|m| {
                        let what = match m {
                            Anime4KMode::A => "blurry, 1080p sources",
                            Anime4KMode::B => "720p, aliasing or ringing",
                            Anime4KMode::C => "480p and SD",
                            Anime4KMode::AA => "stronger A",
                            Anime4KMode::BB => "stronger B",
                            Anime4KMode::CA => "C, then A",
                        };
                        (format!("{} ({what})", m.name()), m)
                    })
                    .collect();
                rows.push(self.sub_row(
                    "Anime4K mode",
                    Some("Try A first; pick whichever looks best for the show"),
                    self.choice("a4kmode", modes, s.anime4k_mode, |t, v, _| t.settings.anime4k_mode = v, cx),
                ));
                rows.push(self.sub_row(
                    "Anime4K quality",
                    Some("Fast suits laptops and integrated graphics"),
                    self.choice(
                        "a4kq",
                        vec![("High".into(), Anime4KQuality::High), ("Fast".into(), Anime4KQuality::Fast)],
                        s.anime4k_quality,
                        |t, v, _| t.settings.anime4k_quality = v,
                        cx,
                    ),
                ));
            }
            Upscaler::CustomShader => {
                let file = s.custom_shader.as_ref().map(|p| p.display().to_string());
                rows.push(
                    self.sub_row(
                        "Shader file",
                        Some(
                            file.as_deref()
                                .unwrap_or("An mpv-style .glsl or .hook file (FSRCNNX, NNEDI3, SSimSuperRes, ...)"),
                        ),
                        self.text_button(
                            "shaderfile",
                            "Choose…",
                            false,
                            |_this, _, w, cx| {
                                let rx = cx.prompt_for_paths(gpui::PathPromptOptions {
                                    files: true,
                                    directories: false,
                                    multiple: false,
                                    prompt: Some("Choose".into()),
                                    filters: super::file_types::shaders(),
                                });
                                cx.spawn_in(w, async move |this, cx| {
                                    if let Ok(Ok(Some(p))) = rx.await
                                        && let Some(p) = p.into_iter().next()
                                    {
                                        let _ = this.update(cx, |v, cx| {
                                            v.settings.custom_shader = Some(p);
                                            v.apply_settings(cx);
                                        });
                                    }
                                })
                                .detach();
                            },
                            cx,
                        )
                        .into_any_element(),
                    ),
                );
            }
            _ => {}
        }
        rows.push(self.sub_toggle(
            "krig",
            "Better chroma (KrigBilateral)",
            Some("Sharper colour edges, using the brightness detail"),
            s.shader_chroma,
            |t, _| t.settings.shader_chroma = !t.settings.shader_chroma,
            cx,
        ));
        rows.push(self.sub_toggle(
            "cas",
            "Sharpen (AMD CAS)",
            Some("Contrast-adaptive sharpening after upscaling"),
            s.shader_sharpen,
            |t, _| t.settings.shader_sharpen = !t.settings.shader_sharpen,
            cx,
        ));
    }

    fn audio_page(&self, c: Column, s: &Settings, cx: &mut Context<Self>) -> Column {
        let mut devs: Vec<(String, Option<String>)> = vec![("System default".into(), None)];
        devs.extend(self.audio_devices.iter().map(|d| (d.clone(), Some(d.clone()))));
        c.child(self.section("Output"))
            .child(self.row(
                "Audio device",
                None,
                self.choice(
                    "adev",
                    devs,
                    s.audio_device.clone(),
                    |t, v, cx| {
                        t.settings.audio_device = v;
                        t.apply_settings(cx);
                        t.reload_current(cx);
                    },
                    cx,
                ),
            ))
            .child(self.row(
                "Channels",
                Some("Auto sends surround sound to surround devices and downmixes otherwise"),
                self.choice(
                    "chan",
                    vec![
                        ("Auto".into(), ChannelMode::Auto),
                        ("Stereo".into(), ChannelMode::Stereo),
                        ("Mono".into(), ChannelMode::Mono),
                        ("5.1".into(), ChannelMode::Surround51),
                        ("7.1".into(), ChannelMode::Surround71),
                    ],
                    s.channels,
                    |t, v, cx| {
                        t.settings.channels = v;
                        t.apply_settings(cx);
                        t.reload_current(cx);
                    },
                    cx,
                ),
            ))
            .child(self.section("Volume"))
            .child(self.toggle_row(
                "norm",
                "Normalize volume",
                Some("Evens out loud and quiet passages"),
                s.audio_fx.normalize,
                |t, _| {
                    t.settings.audio_fx.normalize = !t.settings.audio_fx.normalize;
                    t.player.set_audio_fx(t.settings.audio_fx.clone());
                },
                cx,
            ))
            .child(self.row(
                "Volume step",
                Some("How much one key press or wheel notch changes it"),
                self.stepper(
                    "vstep",
                    format!("{} %", s.volume_step),
                    |t, d, _| t.settings.volume_step = (t.settings.volume_step + d as f64).clamp(1.0, 20.0),
                    cx,
                ),
            ))
            .child(self.row(
                "Maximum volume",
                Some("Above 100 % amplifies quiet media. Click the volume to type a higher one"),
                self.stepper(
                    "vmax",
                    format!("{} %", s.max_volume),
                    |t, d, _| t.settings.max_volume = (t.settings.max_volume as i32 + d * 10).clamp(100, 150) as u32,
                    cx,
                ),
            ))
            .child(self.section("Language"))
            .child(self.row(
                "Preferred audio languages",
                Some("Comma separated, most preferred first"),
                self.input_box("audio_langs"),
            ))
    }

    fn subtitles_page(&self, c: Column, s: &Settings, cx: &mut Context<Self>) -> Column {
        let system: Vec<String> = engine::system_languages().iter().map(|l| engine::language_name(l)).collect();
        let sub_langs_hint = format!(
            "Most preferred first, then your system's ({}). Shown by themselves when the audio is in another language",
            if system.is_empty() { "none found".to_string() } else { system.join(", ") }
        );
        c.child(self.section("Tracks"))
            .child(self.toggle_row(
                "subdef",
                "Show subtitles",
                Some("The same as the subtitle button. Remembered for later videos"),
                s.show_subtitles,
                |t, _| t.set_show_subtitles(!t.settings.show_subtitles),
                cx,
            ))
            .child(self.row("Preferred subtitle languages", Some(&sub_langs_hint), self.input_box("sub_langs")))
            .child(self.section("Subtitle files"))
            .child(self.toggle_row(
                "subauto",
                "Load matching subtitle files",
                Some("movie.srt, movie.en.srt, Subs/movie.srt …"),
                s.auto_load_subs,
                |t, _| t.settings.auto_load_subs = !t.settings.auto_load_subs,
                cx,
            ))
            .child(self.row(
                "Text encoding",
                Some("For old subtitle files that aren't UTF-8"),
                self.input_box("sub_charset"),
            ))
            .child(self.section("Text"))
            .child(self.font_family_row(cx))
            .child(self.font_weight_row(s, cx))
            .child(self.row(
                "Size",
                None,
                self.stepper(
                    "subsize",
                    format!("{:.0} %", s.sub_scale * 100.0),
                    |t, d, _| t.settings.sub_scale = (t.settings.sub_scale + d as f32 * 0.1).clamp(0.3, 3.0),
                    cx,
                ),
            ))
            .child(self.row(
                "Style",
                None,
                self.choice(
                    "substyle",
                    vec![("Outlined text".into(), SubStyle::Outline), ("Text on dark box".into(), SubStyle::Box)],
                    s.sub_style,
                    |t, v, _| t.settings.sub_style = v,
                    cx,
                ),
            ))
            .child(self.section("Position"))
            .child(self.row(
                "Place at the bottom of",
                Some("Automatic uses the black bar when possible"),
                self.choice(
                    "subposition",
                    vec![
                        ("Automatic".into(), SubPosition::Automatic),
                        ("Video picture".into(), SubPosition::VideoPicture),
                        ("Player window".into(), SubPosition::PlayerWindow),
                    ],
                    s.sub_position,
                    |t, v, _| t.settings.sub_position = v,
                    cx,
                ),
            ))
            .child(self.row(
                "Distance from bottom",
                Some("Percentage of video picture height"),
                self.stepper(
                    "submargin",
                    format!("{:.0} %", s.sub_margin * 100.0),
                    |t, d, _| t.settings.sub_margin = (t.settings.sub_margin + d as f32 * 0.01).clamp(0.0, 0.4),
                    cx,
                ),
            ))
    }

    fn font_family_row(&self, cx: &mut Context<Self>) -> AnyElement {
        use super::render::DefaultFontSource;
        let entered = self.inputs.get("sub_font_family").map(|i| i.read(cx).text()).unwrap_or_default();
        let candidate = entered.trim();
        let status = if candidate.is_empty() {
            let source = super::render::default_subtitle_font_source(cx);
            let message = match source {
                DefaultFontSource::System => format!("Default: {DEFAULT_SUB_FONT_FAMILY}"),
                DefaultFontSource::Bundled => {
                    format!("Default: {DEFAULT_SUB_FONT_FAMILY} (using bundled {BUNDLED_SUB_FONT_FAMILY})")
                }
                DefaultFontSource::Unavailable => format!("Default: {DEFAULT_SUB_FONT_FAMILY} (font unavailable)"),
            };
            Some((message, source != DefaultFontSource::System))
        } else if super::render::subtitle_available_weights(candidate).is_empty() {
            let replacement = if super::render::subtitle_available_weights("").is_empty() {
                format!("bundled {BUNDLED_SUB_FONT_FAMILY}")
            } else {
                DEFAULT_SUB_FONT_FAMILY.to_owned()
            };
            Some((format!("Font not available (using {replacement})"), true))
        } else {
            None
        };
        let control = div().flex().flex_col().gap_1().child(self.font_family_picker(cx)).when_some(
            status,
            |d, (message, warning)| {
                d.child(
                    div()
                        .text_size(px(11.))
                        .text_color(if warning { self.theme.danger } else { self.theme.text_dim })
                        .child(message),
                )
            },
        );
        self.row(
            "Font family",
            Some("Leave empty for the default font; unknown names are not saved"),
            control.into_any_element(),
        )
    }

    fn font_weight_row(&self, s: &Settings, cx: &mut Context<Self>) -> AnyElement {
        let mut weights = super::render::subtitle_available_weights(&s.sub_font_family);
        // A variable font may expose hundreds of valid numeric weights. Offer
        // standard steps and the current value so the menu remains manageable.
        if weights.len() > 40 {
            weights.retain(|w| w % 100 == 0 || *w == s.sub_font_weight);
        }
        let options = weights
            .into_iter()
            .map(|weight| {
                let name = match weight {
                    100 => "Thin",
                    200 => "Extra Light",
                    300 => "Light",
                    400 => "Regular",
                    500 => "Medium",
                    600 => "Semibold",
                    700 => "Bold",
                    800 => "Extra Bold",
                    900 => "Black",
                    _ => "Weight",
                };
                (format!("{name} ({weight})"), weight)
            })
            .collect();
        self.row(
            "Font weight",
            Some("The weights the chosen font has"),
            self.choice(
                "subweight",
                options,
                s.sub_font_weight,
                |this, weight, _| this.settings.sub_font_weight = weight,
                cx,
            ),
        )
    }

    /// Editable font family field with a menu sourced from the cached fontdb catalog.
    /// The arrow shows all fonts when the field holds the selected family.
    /// A partially typed family filters the menu on the next arrow click.
    fn font_family_picker(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = self.theme;
        let field = self.input_box("sub_font_family");
        let arrow = div()
            .id("subtitle-font-family-menu")
            .size(px(30.))
            .flex_none()
            .rounded(px(7.))
            .border_1()
            .border_color(theme.border)
            .bg(theme.surface_alt)
            .cursor_pointer()
            .flex()
            .items_center()
            .justify_center()
            .hover(|d| d.bg(theme.hover))
            .child(icon(Icon::DropDown, px(13.), theme.text_dim))
            .on_click(cx.listener(|this, ev: &ClickEvent, _, cx| {
                let entered = this.inputs.get("sub_font_family").map(|input| input.read(cx).text()).unwrap_or_default();
                // The input initially contains the selected font, not a search
                // query. On the first click show *all* families. Once the user
                // edits it to an incomplete name, treat that draft as a filter.
                let query = entered.trim();
                let filter = if query.eq_ignore_ascii_case(this.settings.sub_font_family.trim()) { "" } else { query };
                let mut items = vec![
                    M::action(format!("Default ({DEFAULT_SUB_FONT_FAMILY})"), |this, _, cx| {
                        this.select_subtitle_font("", cx)
                    })
                    .selected(this.settings.sub_font_family.is_empty()),
                ];

                // The existing GPUI menu already has a scrolling viewport,
                // so truncating to 80 families made the rest inaccessible.
                let matches = super::render::subtitle_font_families()
                    .iter()
                    .filter(|family| filter.is_empty() || family.to_lowercase().contains(&filter.to_lowercase()));
                for family in matches {
                    let chosen = family.clone();
                    let selected = this.settings.sub_font_family.eq_ignore_ascii_case(family);
                    items.push(
                        M::action(family.clone(), move |this, _, cx| {
                            this.select_subtitle_font(&chosen, cx);
                        })
                        .selected(selected),
                    );
                }
                let pos = ev.position();
                this.open_menu(items, gpui::point(pos.x - px(210.), pos.y + px(12.)), None, cx);
                cx.stop_propagation();
            }));
        div().flex().items_center().gap_1().child(field).child(arrow).into_any_element()
    }

    fn select_subtitle_font(&mut self, family: &str, cx: &mut Context<Self>) {
        if let Some(input) = self.inputs.get("sub_font_family").cloned() {
            // Update the visible field even when the value is unchanged.
            input.update(cx, |input, cx| input.set_text(family.to_owned(), cx));
        }
        if self.settings.sub_font_family != family {
            self.settings.sub_font_family = family.to_owned();
            self.settings.sub_font_weight =
                super::render::subtitle_weight_supported(family, self.settings.sub_font_weight);
            self.apply_settings(cx);
        } else {
            cx.notify();
        }
    }

    // ───────────────────────── what the window shows ─────────────────────────

    fn appearance_page(&self, c: Column, s: &Settings, cx: &mut Context<Self>) -> Column {
        c.child(self.section("Look"))
            .child(self.row(
                "Theme",
                None,
                self.choice(
                    "theme",
                    vec![
                        ("Follow system".into(), ThemeMode::System),
                        ("Dark".into(), ThemeMode::Dark),
                        ("Light".into(), ThemeMode::Light),
                    ],
                    s.theme,
                    |this, v, cx| {
                        this.settings.theme = v;
                        this.theme = super::theme::Theme::of(v, cx.window_appearance());
                        cx.notify();
                    },
                    cx,
                ),
            ))
            .child(self.row(
                "Icons",
                Some("Your desktop's icon theme, or the bundled Papirus icons"),
                self.choice(
                    "icons",
                    vec![("Desktop theme".into(), IconTheme::System), ("Papirus".into(), IconTheme::Papirus)],
                    s.icon_theme,
                    |this, v, _| this.settings.icon_theme = v,
                    cx,
                ),
            ))
            .child(self.toggle_row(
                "menubar",
                "Show menu bar",
                Some("Hidden menus stay reachable with right-click"),
                s.show_menubar,
                |t, _| t.settings.show_menubar = !t.settings.show_menubar,
                cx,
            ))
            .child(self.toggle_row(
                "osd",
                "On-screen messages",
                Some("Volume, seek position, track changes…"),
                s.osd_messages,
                |t, _| t.settings.osd_messages = !t.settings.osd_messages,
                cx,
            ))
            .child(self.section("Window size"))
            .child(self.toggle_row(
                "fit",
                "Resize window to fit video",
                Some("Grows the window for the first video, unless you have resized it"),
                s.fit_window_to_video,
                |t, _| t.settings.fit_window_to_video = !t.settings.fit_window_to_video,
                cx,
            ))
            .child(self.toggle_row(
                "startfs",
                "Start in fullscreen",
                None,
                s.start_fullscreen,
                |t, _| t.settings.start_fullscreen = !t.settings.start_fullscreen,
                cx,
            ))
    }

    fn control_bar_page(&self, c: Column, s: &Settings, cx: &mut Context<Self>) -> Column {
        c.child(self.section("Display"))
            .child(self.row(
                "Hide controls after",
                Some("In fullscreen and while the mouse is idle"),
                self.stepper(
                    "autohide",
                    format!("{:.1} s", s.controls_autohide_secs),
                    |t, d, _| {
                        t.settings.controls_autohide_secs =
                            (t.settings.controls_autohide_secs + d as f64 * 0.5).clamp(0.5, 10.0)
                    },
                    cx,
                ),
            ))
            .child(self.toggle_row(
                "remaining",
                "Show remaining time",
                Some("In place of the total time"),
                s.show_remaining_time,
                |t, _| t.settings.show_remaining_time = !t.settings.show_remaining_time,
                cx,
            ))
            .child(self.bar_controls_section(cx))
    }

    /// Which controls the bottom bar shows, and in what order.
    fn bar_controls_section(&self, cx: &mut Context<Self>) -> AnyElement {
        let t = self.theme;
        let enabled = &self.settings.bar_controls;
        let mut col = div().flex().flex_col().child(self.section("Buttons")).child(
            div().pb_1().text_size(px(11.)).text_color(t.text_dim).child(
                "Drag to reorder. Play/Pause is always shown, and a window too narrow for all of them hides some.",
            ),
        );
        let dragged = self.bar_drag.upgrade().map(|d| d.read(cx).control);
        for left in [true, false] {
            col = col.child(div().pt_2().text_size(px(12.)).text_color(t.text_dim).child(if left {
                "Left of the title"
            } else {
                "Right of the title"
            }));
            // Shown ones in their order, then the hidden ones.
            let on: Vec<BarControl> = enabled.iter().copied().filter(|c| c.on_left() == left).collect();
            let off = BarControl::ALL.into_iter().filter(|c| c.on_left() == left && !on.contains(c));
            let mut list = div().flex().flex_col();
            for (c, shown) in on.iter().map(|&c| (c, true)).chain(off.map(|c| (c, false))) {
                list = list.child(self.bar_control_row(c, shown, dragged == Some(c), cx));
            }
            let list = list.on_drag_move(cx.listener(move |this, ev: &DragMoveEvent<BarControl>, window, cx| {
                if ev.drag(cx).on_left() != left {
                    return;
                }
                cx.set_active_drag_cursor_style(CursorStyle::ClosedHand, window);
                if let Some(drag) = this.bar_drag.upgrade() {
                    drag.update(cx, |d, _| d.list = ev.bounds);
                    this.drag_bar_control(ev.event.position.y, cx);
                }
            }));
            col = col.child(list);
        }
        col.into_any_element()
    }

    /// One control in the list. A shown one can be dragged to another place.
    fn bar_control_row(&self, c: BarControl, shown: bool, dragged: bool, cx: &mut Context<Self>) -> AnyElement {
        let t = self.theme;
        let group = SharedString::from(format!("bar-row-{c:?}"));
        let dots = |n: usize| (0..n).map(|_| div().size(px(2.)).rounded(px(1.)));
        let grip = div().flex_none().w(px(7.)).flex().justify_between().when(shown, |d| {
            d.children((0..2).map(|_| {
                div().flex().flex_col().gap(px(3.)).children(dots(3).map(|dot| {
                    dot.bg(if dragged { t.accent } else { t.text_disabled })
                        .when(!dragged, |d| d.group_hover(group.clone(), |s| s.bg(t.text)))
                }))
            }))
        });
        let view = cx.entity().downgrade();
        div()
            .id(group.clone())
            .group(group)
            .relative()
            .flex()
            .items_center()
            .gap_3()
            .py_2()
            .border_b_1()
            .border_color(t.border.opacity(0.5))
            .when(dragged, |d| {
                d.text_color(t.accent).child(
                    div().absolute().top_0().bottom_0().left(px(-8.)).right(px(-8.)).rounded(px(7.)).bg(t.accent_soft),
                )
            })
            .child(grip)
            .child(div().flex_1().min_w_0().text_size(px(13.)).child(c.label()))
            .child(
                // Pressing the switch doesn't pick the row up.
                div()
                    .flex_none()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(self.toggle(format!("tg-bar-{c:?}"), shown, move |this, _| this.toggle_bar_control(c), cx)),
            )
            .when(shown, |d| {
                d.cursor_grab().on_drag(c, move |&control, _, window, cx| {
                    let drag = cx.new(|_| BarDrag { control, list: Bounds::default() });
                    view.update(cx, |this, cx| {
                        this.bar_drag = drag.downgrade();
                        this.scroll_while_dragging(window, cx);
                    })
                    .ok();
                    drag
                })
            })
            .into_any_element()
    }

    /// Puts the dragged control in the row at `y`. The rows change places while
    /// it is dragged, so it doesn't matter where it is let go.
    fn drag_bar_control(&mut self, y: Pixels, cx: &mut Context<Self>) {
        let Some(drag) = self.bar_drag.upgrade() else { return };
        let BarDrag { control, list } = *drag.read(cx);
        if list.size.height <= px(0.) {
            return;
        }
        // The rows, hidden controls included, are all equally high.
        let rows = BarControl::ALL.iter().filter(|c| c.on_left() == control.on_left()).count();
        let row = (y - list.top()) / list.size.height * rows as f32;
        if place_bar_control(&mut self.settings.bar_controls, control, row.max(0.) as usize) {
            self.apply_settings(cx);
        }
    }

    /// Scrolls the page while a control is held near its top or bottom, until
    /// the drag ends.
    fn scroll_while_dragging(&self, window: &Window, cx: &mut Context<Self>) {
        const EDGE: f32 = 36.;
        const FASTEST: f32 = 9.;
        cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor().timer(std::time::Duration::from_millis(16)).await;
                let dragging = this.update_in(cx, |this, window, cx| {
                    let Some(drag) = this.bar_drag.upgrade() else { return false };
                    let y = window.mouse_position().y;
                    let (view, offset) = (this.options_scroll.bounds(), this.options_scroll.offset());
                    // How far into either edge the pointer is, down is positive.
                    let into =
                        (f32::from(y - view.bottom()) + EDGE).max(0.) - (f32::from(view.top() - y) + EDGE).max(0.);
                    let step = px((into / EDGE).clamp(-1., 1.) * FASTEST);
                    let scrolled = (offset.y - step).clamp(-this.options_scroll.max_offset().height, px(0.));
                    if scrolled != offset.y {
                        this.options_scroll.set_offset(gpui::point(offset.x, scrolled));
                        drag.update(cx, |d, _| d.list.origin.y += scrolled - offset.y);
                        this.drag_bar_control(y, cx);
                        cx.notify();
                    }
                    true
                });
                if !matches!(dragging, Ok(true)) {
                    return;
                }
            }
        })
        .detach();
    }

    /// Shows or hides `c` in the bottom bar. A control that comes back goes
    /// to its usual place among the others.
    fn toggle_bar_control(&mut self, c: BarControl) {
        let list = &mut self.settings.bar_controls;
        if let Some(i) = list.iter().position(|&x| x == c) {
            list.remove(i);
        } else {
            let rank = |x: BarControl| BarControl::ALL.iter().position(|&a| a == x).unwrap_or(usize::MAX);
            let at = list.iter().position(|&x| rank(x) > rank(c)).unwrap_or(list.len());
            list.insert(at, c);
        }
    }

    fn timeline_page(&self, c: Column, s: &Settings, cx: &mut Context<Self>) -> Column {
        let separate = !s.fullscreen_timeline_inherits();
        let c = c.when(!s.timeline_thumbnails || !s.timeline_waveform, |c| c.pt_2());
        c.when(!s.timeline_thumbnails, |c| {
            c.child(self.turned_off_row(
                "timeline-no-thumbs",
                "Video thumbnails are turned off",
                "The preview, filmstrip and barcodes are made from them",
                cx,
            ))
        })
        .when(!s.timeline_waveform, |c| {
            c.child(self.turned_off_row(
                "timeline-no-waves",
                "Audio waveforms are turned off",
                "The waveform visualizations need them",
                cx,
            ))
        })
        .children(self.timeline_rows(false, s, cx))
        .child(self.section("Fullscreen"))
        .child(self.toggle_row(
            "timeline-fs-inherit",
            "Same as in a window",
            Some("Turn off to give fullscreen a timeline of its own"),
            !separate,
            |t, _| {
                let inherits = t.settings.fullscreen_timeline_inherits();
                t.settings.set_fullscreen_timeline_inherits(!inherits);
            },
            cx,
        ))
        .when(separate, |c| c.children(self.timeline_rows(true, s, cx)))
    }

    /// The timeline's options, in a window or in fullscreen.
    fn timeline_rows(&self, fullscreen: bool, s: &Settings, cx: &mut Context<Self>) -> Vec<AnyElement> {
        use super::timeline_settings::{BARCODES, MAIN};
        let id = |name: &str| format!("{}-{name}", if fullscreen { "thumb-fs" } else { "thumb" });
        let mut rows = Vec::new();
        if !fullscreen {
            rows.push(self.section("Preview"));
        }
        if s.timeline_thumbnails {
            rows.push(self.toggle_row(
                &id("hover"),
                "Preview on hover",
                Some("The nearest video thumbnail, above the pointer"),
                s.timeline_hover_enabled(fullscreen),
                move |t, _| t.settings.set_timeline_hover(fullscreen, !t.settings.timeline_hover_enabled(fullscreen)),
                cx,
            ));
        }
        let shown = s.visualization_enabled(fullscreen);
        // One line, and not two: it looks the same in a window and in fullscreen.
        if !fullscreen && (shown || s.visualization_enabled(true)) {
            rows.push(self.toggle_row(
                "timeline-hover-playhead",
                "Mark the previewed time",
                Some("A line on the visualization where the previewed frame is"),
                s.timeline_hover_playhead,
                |t, _| t.settings.timeline_hover_playhead = !t.settings.timeline_hover_playhead,
                cx,
            ));
        }
        if !fullscreen {
            if rows.len() == 1 {
                rows.clear(); // no options under the heading
            }
            rows.push(self.section("Visualization"));
        }
        let t = self.theme;
        let current = Some(s.timeline_visualization(fullscreen));
        let small = |text: &'static str| div().text_size(px(11.)).text_color(t.text_dim).child(text);
        rows.push(
            div()
                .flex()
                .flex_col()
                .gap_2()
                .py_2()
                .border_b_1()
                .border_color(t.border.opacity(0.5))
                .child(small("Shown above the seek bar"))
                .child(self.timeline_cards(&MAIN, 4, current, fullscreen, cx))
                .child(small("Barcodes made from the video"))
                .child(self.timeline_cards(&BARCODES, 4, current, fullscreen, cx))
                .into_any_element(),
        );
        if !shown {
            return rows;
        }
        let opacity = s.visualization_opacity(fullscreen);
        rows.push(self.row(
            "Opacity",
            None,
            self.value_slider(
                id("opacity"),
                (opacity, 50, 100),
                "%",
                move |s, n| {
                    if fullscreen {
                        s.timeline_fullscreen_opacity = Some(n);
                    } else {
                        s.timeline_opacity = n;
                    }
                },
                cx,
            ),
        ));
        let height = s.visualization_height(fullscreen);
        rows.push(self.row(
            "Height",
            None,
            self.value_slider(
                id("height"),
                (height, 12, 96),
                " px",
                move |s, n| {
                    if fullscreen {
                        s.timeline_fullscreen_height = Some(n);
                    } else {
                        s.timeline_filmstrip_height = n;
                        s.timeline_filmstrip_min_height = s.timeline_filmstrip_min_height.min(n);
                    }
                },
                cx,
            ),
        ));
        if fullscreen {
            return rows;
        }
        rows.push(self.toggle_row(
            "thumb-adaptive",
            "Lower in narrow windows",
            None,
            s.timeline_adaptive,
            |t, _| t.settings.timeline_adaptive = !t.settings.timeline_adaptive,
            cx,
        ));
        if s.timeline_adaptive && height > 12 {
            rows.push(self.sub_row(
                "Minimum height",
                None,
                self.value_slider(
                    id("min-height"),
                    (s.timeline_filmstrip_min_height.clamp(12, height), 12, height),
                    " px",
                    |s, n| s.timeline_filmstrip_min_height = n,
                    cx,
                ),
            ));
        }
        rows
    }

    /// A slider over whole numbers with its value beside it. The settings are
    /// saved when it is let go (`end_drag`).
    fn value_slider(
        &self,
        id: String,
        (value, min, max): (u32, u32, u32),
        unit: &str,
        set: impl Fn(&mut Settings, u32) + 'static,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let range = (max - min) as f32;
        let slider = self.slider(
            SharedString::from(id),
            (value - min) as f32 / range,
            false,
            self.theme,
            move |t, f, _, _| set(&mut t.settings, min + (f * range).round() as u32),
            cx,
        );
        div()
            .flex()
            .items_center()
            .gap_2()
            .child(div().w(px(170.)).child(slider))
            .child(div().w(px(44.)).flex().justify_end().text_size(px(13.)).child(format!("{value}{unit}")))
            .into_any_element()
    }

    fn playlist_page(&self, c: Column, s: &Settings, cx: &mut Context<Self>) -> Column {
        let mode = s.playlist_thumbnails;
        let desc = match mode {
            PlaylistThumbnails::None => "Only an icon for each item",
            PlaylistThumbnails::StaticInline => "A picture next to each title",
            PlaylistThumbnails::Inline => {
                "A picture next to each title. Moving the pointer across it scrubs through the video"
            }
            PlaylistThumbnails::InlineSide => {
                "A picture next to each title, and a larger one beside the playlist that scrubs through the video"
            }
            PlaylistThumbnails::Hover => "A large picture beside the playlist that scrubs through the video",
        };
        c.child(self.section("Panel"))
            .child(self.toggle_row(
                "playlist-autohide",
                "Automatically hide playlist",
                Some("It comes back at the right edge, over the video"),
                s.playlist_autohide,
                |t, _| {
                    t.settings.playlist_autohide = !t.settings.playlist_autohide;
                    t.playlist_autohide_open = false;
                },
                cx,
            ))
            .child(self.toggle_row(
                "fsplaylist",
                "Hide the playlist in fullscreen",
                Some("Fullscreen starts without it; you can still open it there"),
                s.hide_playlist_in_fullscreen,
                |t, _| t.settings.hide_playlist_in_fullscreen = !t.settings.hide_playlist_in_fullscreen,
                cx,
            ))
            .child(self.section("Pictures"))
            .child(self.row(
                "Thumbnails",
                Some(desc),
                self.choice(
                    "playlist-thumbnails",
                    PlaylistThumbnails::ALL.into_iter().map(|mode| (mode.label().into(), mode)).collect(),
                    mode,
                    |t, v, _| t.settings.playlist_thumbnails = v,
                    cx,
                ),
            ))
            // Videos that get all their thumbnails have this picture already.
            .when(mode.inline() && !(s.timeline_thumbnails && s.filmstrip_auto_video), |c| {
                c.child(self.sub_toggle(
                    "playlist-thumb-auto-video",
                    "Make pictures automatically",
                    Some("One for each video added to the playlist"),
                    s.playlist_thumbnail_auto_video,
                    |t, _| t.settings.playlist_thumbnail_auto_video = !t.settings.playlist_thumbnail_auto_video,
                    cx,
                ))
            })
            .when(mode.inline(), |c| {
                c.child(self.sub_toggle(
                    "album-art",
                    "Album art for music",
                    Some("From the file, or a cover.jpg or folder.jpg beside it, in place of the waveform"),
                    s.album_art,
                    |t, _| {
                        t.settings.album_art = !t.settings.album_art;
                        if !t.settings.album_art {
                            let ids = t.album_art.clear();
                            t.retire_images(ids);
                        }
                    },
                    cx,
                ))
            })
            .when(mode.scrubbing() && !s.timeline_thumbnails, |c| {
                c.child(self.turned_off_row(
                    "playlist-no-thumbs",
                    "Video thumbnails are turned off",
                    "Scrubbing through a video in the playlist needs them",
                    cx,
                ))
            })
    }

    fn thumbnails_page(&self, c: Column, s: &Settings, cx: &mut Context<Self>) -> Column {
        c.child(self.section("Video"))
            .child(self.toggle_row(
                "thumb-enabled",
                "Video thumbnails",
                Some("For the timeline, the playlist and the chapter list"),
                s.timeline_thumbnails,
                |t, _| t.settings.timeline_thumbnails = !t.settings.timeline_thumbnails,
                cx,
            ))
            .when(s.timeline_thumbnails, |c| {
                c.child(self.sub_toggle(
                    "filmstrip-auto-video",
                    "Make automatically",
                    Some(
                        "When a video plays or is added to the playlist. When off, make them from the playlist's right-click menu",
                    ),
                    s.filmstrip_auto_video,
                    |t, _| t.settings.filmstrip_auto_video = !t.settings.filmstrip_auto_video,
                    cx,
                ))
                .child(self.sub_toggle(
                    "chapter-thumbnails",
                    "Show in the chapter list",
                    None,
                    s.chapter_thumbnails,
                    |t, _| t.settings.chapter_thumbnails = !t.settings.chapter_thumbnails,
                    cx,
                ))
            })
            .child(self.section("Audio"))
            .child(self.toggle_row(
                "waveform-enabled",
                "Audio waveforms",
                Some("For the timeline and the playlist"),
                s.timeline_waveform,
                |t, _| t.settings.timeline_waveform = !t.settings.timeline_waveform,
                cx,
            ))
            .when(s.timeline_waveform, |c| {
                c.child(self.sub_toggle(
                    "waveform-auto-audio",
                    "Make automatically for music",
                    Some("When it plays or is added to the playlist. Its timeline then shows the waveform"),
                    s.waveform_auto_audio,
                    |t, _| t.settings.waveform_auto_audio = !t.settings.waveform_auto_audio,
                    cx,
                ))
                .child(self.sub_toggle(
                    "waveform-auto-video",
                    "Make automatically for videos",
                    Some("A timeline that shows a waveform makes the playing video's either way"),
                    s.waveform_auto_video,
                    |t, _| t.settings.waveform_auto_video = !t.settings.waveform_auto_video,
                    cx,
                ))
            })
    }

    // ───────────────────────── control and storage ─────────────────────────

    fn mouse_page(&self, c: Column, s: &Settings, cx: &mut Context<Self>) -> Column {
        c.child(self.section("On the video"))
            .child(self.toggle_row(
                "clickpause",
                "Click to play/pause",
                None,
                s.single_click_pause,
                |t, _| t.settings.single_click_pause = !t.settings.single_click_pause,
                cx,
            ))
            .child(self.toggle_row(
                "dblfs",
                "Double-click for fullscreen",
                None,
                s.double_click_fullscreen,
                |t, _| t.settings.double_click_fullscreen = !t.settings.double_click_fullscreen,
                cx,
            ))
            .child(self.toggle_row(
                "dragvideo",
                "Drag to move the window",
                None,
                s.drag_video_to_move_window,
                |t, _| {
                    t.settings.drag_video_to_move_window = !t.settings.drag_video_to_move_window;
                    t.window_move_origin = None;
                },
                cx,
            ))
            .child(self.row(
                "Mouse wheel",
                None,
                self.choice(
                    "wheel",
                    vec![
                        ("Change volume".into(), ScrollAction::Volume),
                        ("Seek".into(), ScrollAction::Seek),
                        ("Nothing".into(), ScrollAction::Nothing),
                    ],
                    s.scroll_action,
                    |t, v, _| t.settings.scroll_action = v,
                    cx,
                ),
            ))
    }

    fn storage_page(&self, c: Column, s: &Settings, cx: &mut Context<Self>) -> Column {
        let options = |list: &[(&str, u32)]| list.iter().map(|&(label, value)| (label.into(), value)).collect();
        let days = options(&[
            ("7 days", 7),
            ("14 days", 14),
            ("30 days", 30),
            ("90 days", 90),
            ("180 days", 180),
            ("1 year", 365),
            ("Forever", 0),
        ]);
        let sizes = options(&[
            ("256 MB", 256),
            ("512 MB", 512),
            ("1 GB", 1024),
            ("2 GB", 2048),
            ("5 GB", 5120),
            ("10 GB", 10240),
            ("Unlimited", 0),
        ]);
        let clear_cache = self.text_button(
            "cache-clear",
            "Clear cache",
            false,
            |t, _, _, cx| {
                t.playlist_previews.clear();
                t.album_art.cancel();
                t.thumbnails.clear_cache(&t.settings);
                cx.notify();
            },
            cx,
        );
        let open_config = self.text_button(
            "opencfg",
            "Open",
            false,
            |_, _, _, cx| {
                let d = crate::settings::config_dir();
                let _ = std::fs::create_dir_all(&d);
                cx.open_with_system(&d);
            },
            cx,
        );
        let clear_resume = self.text_button(
            "clrresume",
            "Clear",
            false,
            |this, _, _, cx| {
                this.resume.clear();
                this.resume.save();
                this.osd("Resume positions cleared", cx);
            },
            cx,
        );
        let reset = self.text_button(
            "reset",
            "Reset",
            false,
            |this, _, w, cx| {
                let recent = std::mem::take(&mut this.settings.recent);
                let (repeat, shuffle) = (this.settings.repeat, this.settings.shuffle);
                this.settings = Settings { recent, repeat, shuffle, ..Default::default() };
                this.theme = super::theme::Theme::resolve(this.settings.theme, w);
                this.apply_settings(cx);
                // What these pages apply themselves when changed.
                super::keymap::apply(cx, &this.settings.key_bindings);
                this.player.set_audio_fx(this.settings.audio_fx.clone());
                super::shell::set_tray(&this.settings, false, cx);
                this.osd("Preferences reset", cx);
            },
            cx,
        );
        c.child(self.section("Thumbnail cache"))
            .child(self.row("Current size", Some(&self.thumbnails.cache_label()), clear_cache.into_any_element()))
            .child(self.row(
                "Maximum size",
                Some("Video thumbnails, audio waveforms, timeline pictures and album art"),
                self.choice("cache-mb", sizes, s.cache_mb, |t, v, _| t.settings.cache_mb = v, cx),
            ))
            .child(self.row(
                "Keep unused entries for",
                None,
                self.choice("cache-days", days, s.cache_days, |t, v, _| t.settings.cache_days = v, cx),
            ))
            .child(self.section("Your data"))
            .child(self.row("Forget resume positions", None, clear_resume.into_any_element()))
            .child(self.row(
                "Configuration folder",
                Some(&crate::settings::config_dir().display().to_string()),
                open_config.into_any_element(),
            ))
            .child(self.row("Reset all preferences", Some("Keyboard shortcuts too"), reset.into_any_element()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use BarControl::*;

    #[test]
    fn bar_controls_move_within_their_side() {
        let mut l = vec![Stop, Subtitles, Previous, Speed, Next, Volume];
        // Not onto its own place.
        assert!(!place_bar_control(&mut l, Stop, 0));
        // Several places at once; the other side stays as it is.
        assert!(place_bar_control(&mut l, Stop, 2));
        assert_eq!(l, [Previous, Subtitles, Next, Speed, Stop, Volume]);
        assert!(place_bar_control(&mut l, Volume, 0));
        assert_eq!(l, [Previous, Volume, Next, Subtitles, Stop, Speed]);
        // Past the end (over the hidden ones) is the last place.
        assert!(place_bar_control(&mut l, Previous, 9));
        assert_eq!(l, [Next, Volume, Stop, Subtitles, Previous, Speed]);
        // A hidden control has no place.
        assert!(!place_bar_control(&mut l, Shuffle, 1));
    }
}
