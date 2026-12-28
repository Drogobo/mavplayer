//! Subtitles over the picture: pictures (PGS, DVD, DVB) where the file puts
//! them, and text, which is laid out here.

use super::player::PlayerView;
use super::subtitle_bitmap::{self, Outlined};
use super::{subtitle_fonts, subtitle_style};
use crate::engine::SubContent;
use crate::settings::SubStyle;
use gpui::{
    AnyElement, Bounds, Context, Corners, FontWeight, ImageId, Pixels, RenderImage, SharedString, canvas, div, point,
    prelude::*, px, rgba, size,
};
use std::collections::HashMap;
use std::sync::Arc;

/// Images are kept for this many renders of the window after they were last
/// shown.
const KEEP: u32 = 30;

/// The images made for subtitles, each with its age in renders.
#[derive(Default)]
pub(super) struct SubtitleImages {
    pictures: HashMap<u64, (Arc<RenderImage>, u32)>,
    outlined: HashMap<u64, (Outlined, u32)>,
}

impl SubtitleImages {
    /// Counts a render, and forgets images that weren't shown for a while.
    /// Returns their textures, to free.
    pub fn age(&mut self) -> Vec<ImageId> {
        let mut stale = Vec::new();
        let mut keep = |image: &Arc<RenderImage>, age: &mut u32| {
            *age += 1;
            if *age > KEEP {
                stale.push(image.id);
            }
            *age <= KEEP
        };
        self.pictures.retain(|_, (image, age)| keep(image, age));
        self.outlined.retain(|_, (line, age)| keep(&line.image, age));
        stale
    }
}

/// A picture subtitle, and where it goes as fractions of the video's picture.
pub(super) struct PlacedPicture {
    image: Arc<RenderImage>,
    x: f32,
    y: f32,
    width: f32,
    height: f32,
}

impl PlacedPicture {
    /// Paints it over the video, drawn at `video`.
    pub fn paint(self, video: Bounds<Pixels>, window: &mut gpui::Window) {
        let (w, h) = (video.size.width, video.size.height);
        let at = Bounds::new(
            point(video.origin.x + w * self.x, video.origin.y + h * self.y),
            size(w * self.width, h * self.height),
        );
        let _ = window.paint_image(at, Corners::default(), self.image, 0, false);
    }
}

/// Where text subtitles go.
#[derive(Clone, Copy)]
pub(super) struct SubtitleArea {
    /// The video's picture, which sizes the text.
    pub video: Bounds<Pixels>,
    /// The part of the window it is shown in.
    pub area: Bounds<Pixels>,
    /// The fullscreen controls cover the bottom of it.
    pub controls: bool,
    /// Device pixels per logical one.
    pub scale: f32,
}

/// How the text of one render is set.
struct TextStyle {
    family: String,
    weight: u16,
    size: f32,
    /// Lines wrap at this width.
    width: f32,
}

impl PlayerView {
    /// The subtitles showing now: pictures, and lines of text.
    pub(super) fn current_subtitles(&mut self) -> (Vec<PlacedPicture>, Vec<SharedString>) {
        self.refresh_subs();
        let canvas = self.player.subtitle_canvas();
        let video = self.player.with_state(|s| s.video.as_ref().map(|v| (v.width as u32, v.height as u32)));
        let (video_w, video_h) = video.unwrap_or(self.frame_size);
        let (mut pictures, mut lines) = (Vec::new(), Vec::new());
        for event in &self.subs {
            match &event.content {
                SubContent::Text(text) => {
                    lines.extend(text.lines().filter(|l| !l.trim().is_empty()).map(|l| l.to_owned().into()));
                }
                SubContent::Bitmap(bitmaps) => {
                    for b in bitmaps.iter() {
                        let (image, age) = self.sub_images.pictures.entry(b.id).or_insert_with(|| {
                            let pixels = image::RgbaImage::from_raw(b.w, b.h, b.bgra.clone()).unwrap_or_default();
                            (Arc::new(RenderImage::new(smallvec::smallvec![image::Frame::new(pixels)])), 0)
                        });
                        *age = 0;
                        // They are placed on a canvas of their own, or the video's.
                        let (w, h) = match (b.canvas_w, canvas.0) {
                            (1.., _) => (b.canvas_w, b.canvas_h),
                            (0, 1..) => canvas,
                            (0, 0) => (video_w.max(1), video_h.max(1)),
                        };
                        pictures.push(PlacedPicture {
                            image: image.clone(),
                            x: b.x as f32 / w as f32,
                            y: b.y as f32 / h as f32,
                            width: b.w as f32 / w as f32,
                            height: b.h as f32 / h as f32,
                        });
                    }
                }
            }
        }
        (pictures, lines)
    }

    /// Lays `lines` out at the bottom of `place`.
    pub(super) fn text_subtitles(
        &mut self,
        lines: &[SharedString],
        place: SubtitleArea,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let SubtitleArea { video, area, controls, scale } = place;
        let video_h = f32::from(video.size.height).max(100.0);
        let video_w = f32::from(video.size.width);
        let video_left = f32::from(video.origin.x - area.origin.x);
        let video_bottom = f32::from(video.origin.y - area.origin.y) + f32::from(video.size.height);
        let style = TextStyle {
            // (Registers the embedded font only once a text subtitle needs it.)
            family: subtitle_fonts::resolve_family(&self.settings.sub_font_family, cx),
            weight: self.settings.sub_font_weight.clamp(100, 900),
            size: subtitle_style::font_size(video_h, self.settings.sub_scale),
            width: video_w * 0.9,
        };
        let sub_style = self.settings.sub_style;
        // The rows come first: soft wrapping can make several visual lines
        // out of one, and the block is placed by its height.
        let (mut rows, mut height) = (Vec::new(), 0.0);
        for line in lines {
            let (row, row_height) = match sub_style {
                SubStyle::Box => boxed_row(line.clone(), style.size),
                SubStyle::Outline => self.outlined_row(line, &style, scale),
            };
            rows.push(row);
            height += row_height;
        }
        let (gap, overhang) = match sub_style {
            SubStyle::Box => (style.size * subtitle_style::LINE_GAP_FACTOR, 0.0),
            // The stroke of the last line reaches below its row.
            SubStyle::Outline => {
                (style.size * subtitle_style::OUTLINE_LINE_GAP_FACTOR, subtitle_bitmap::stroke_reach(style.size, scale))
            }
        };
        height += gap * lines.len().saturating_sub(1) as f32;
        let distance = video_h * self.settings.sub_margin;
        let margin = subtitle_style::bottom_margin(
            self.settings.sub_position,
            video_bottom,
            f32::from(area.size.height),
            distance,
            height,
        );
        // The fullscreen controls lie over the video: the whole block stays
        // above them, wherever it is placed. In a window they are outside it.
        let controls_height = if controls { self.overlay_controls_height() } else { 0.0 };
        let margin = subtitle_style::margin_above_controls(margin, distance, controls_height) + overhang;
        div()
            .absolute()
            .left(px(video_left + video_w * 0.05))
            .w(px(style.width))
            .bottom(px(margin))
            .flex()
            .flex_col()
            .items_center()
            .gap(px(gap))
            .text_size(px(style.size))
            .line_height(px(subtitle_style::line_height(style.size)))
            .font_weight(FontWeight(f32::from(style.weight)))
            .font_family(style.family)
            .children(rows)
            .into_any_element()
    }

    /// A line in white with a black outline, and its height.
    fn outlined_row(&mut self, line: &SharedString, style: &TextStyle, scale: f32) -> (AnyElement, f32) {
        let TextStyle { family, weight, size: font, width } = style;
        let line_height = subtitle_style::line_height(*font);
        let scale = subtitle_bitmap::raster_scale(scale);
        let key = subtitle_bitmap::cache_key(line, family, *weight, *font, *width, scale);
        let outlined = match self.sub_images.outlined.get_mut(&key) {
            Some((outlined, age)) => {
                *age = 0;
                Some(outlined.clone())
            }
            None => {
                let outlined = subtitle_bitmap::render_line(line, family, *weight, *font, *width, scale);
                if let Some(outlined) = &outlined {
                    self.sub_images.outlined.insert(key, (outlined.clone(), 0));
                }
                outlined
            }
        };
        let Some(Outlined { image, width, height }) = outlined else {
            return (stroked_row(line.clone(), *font), line_height);
        };
        // Fill and stroke are one image. It has room for the stroke all
        // around, which the row's height leaves out: it starts that much
        // above its row.
        let reach = subtitle_bitmap::padding(*font, scale) as f32 / scale;
        let (width, height) = (width as f32 / scale, height as f32 / scale);
        let row_height = (height - 2.0 * reach).max(line_height);
        let picture = canvas(
            |_, _, _| (),
            move |row, _, window, _| {
                let x = row.origin.x + (row.size.width - px(width)) * 0.5;
                let at = Bounds::new(point(x, row.origin.y - px(reach)), size(px(width), px(height)));
                let _ = window.paint_image(at, Corners::default(), image.clone(), 0, false);
            },
        );
        let row = div().relative().w_full().h(px(row_height)).child(picture.absolute().size_full());
        (row.into_any_element(), row_height)
    }
}

/// A line on a dark box, and its height.
fn boxed_row(line: SharedString, font: f32) -> (AnyElement, f32) {
    let pad = font * subtitle_style::BOX_VERTICAL_PADDING_FACTOR;
    let row = div()
        .px(px(font * subtitle_style::BOX_HORIZONTAL_PADDING_FACTOR))
        .py(px(pad))
        .bg(rgba(0x000000b0))
        .rounded(px(4.))
        .text_color(gpui::white())
        .text_center()
        .child(line);
    (row.into_any_element(), subtitle_style::line_height(font) + 2.0 * pad)
}

/// An outlined line drawn by GPUI alone, for when its image can't be made:
/// the text in black, a little off to every side, beneath the white one.
fn stroked_row(line: SharedString, font: f32) -> AnyElement {
    let d = (font / 16.0).max(1.2);
    let sides = [(-d, 0.0), (d, 0.0), (0.0, -d), (0.0, d), (-d, -d), (d, d), (-d, d), (d, -d)];
    div()
        .relative()
        .w_full()
        .h(px(subtitle_style::line_height(font)))
        .text_center()
        .children(sides.map(|(x, y)| {
            let shadow = div().absolute().left(px(x)).top(px(y)).w_full();
            shadow.text_color(rgba(0x000000e6)).child(line.clone())
        }))
        .child(div().absolute().top_0().w_full().text_color(gpui::white()).child(line.clone()))
        .into_any_element()
}
