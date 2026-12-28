//! The whole engine playing small files, without a window or a sound card.

use super::*;
use std::time::{Duration, Instant};

const FPS: usize = 25;

/// A file that is deleted when the test is done with it.
struct Clip(PathBuf);

impl Drop for Clip {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Writes a video of `frames` pictures without sound, each a single shade
/// that tells which one it is (see [`Film::shade`]).
fn write_video(name: &str, frames: usize) -> Clip {
    let path = std::env::temp_dir().join(format!("mavplayer-engine-{}-{name}", std::process::id()));
    let mut data = format!("YUV4MPEG2 W64 H48 F{FPS}:1 Ip A1:1 C420jpeg\n").into_bytes();
    for i in 0..frames {
        data.extend_from_slice(b"FRAME\n");
        data.extend(std::iter::repeat_n(Film::shade(i), 64 * 48));
        data.extend(std::iter::repeat_n(128u8, 64 * 48 / 2));
    }
    std::fs::write(&path, data).unwrap();
    Clip(path)
}

/// A player and what it has shown.
struct Film {
    player: Player,
    events: Vec<PlayerEvent>,
    /// The pictures shown, by number.
    shown: Vec<usize>,
    /// When the last of them came up, and how long the one before was up.
    shown_at: Instant,
    previous_lasted: Duration,
}

impl Film {
    fn open(clip: &Clip, opts: LoadOptions) -> Self {
        // No GPU device for pictures this small.
        let cfg = EngineConfig { hwdec: HwDecode::Off, ..EngineConfig::default() };
        let mut player = Player::new(cfg, || {});
        player.target_size_setter()(64, 48);
        player.load(MediaSource::File(clip.0.clone()), opts);
        Self {
            player,
            events: Vec::new(),
            shown: Vec::new(),
            shown_at: Instant::now(),
            previous_lasted: Duration::ZERO,
        }
    }

    fn shade(i: usize) -> u8 {
        20 + 4 * i as u8
    }

    /// Runs until `done` holds.
    fn until(&mut self, what: &str, done: impl Fn(&Self) -> bool) {
        let t0 = Instant::now();
        loop {
            self.events.extend(self.player.drain_events());
            if let Some(f) = self.player.take_frame() {
                let middle = (f.height + 2 * f.pad) as usize / 2 * (f.width + 2 * f.pad) as usize + 10;
                // Limited-range luma to full-range grey, and back.
                let luma = f.bgra[middle * 4] as f64 * 219.0 / 255.0 + 16.0;
                self.shown.push(((luma - 20.0) / 4.0).round() as usize);
                self.previous_lasted = self.shown_at.elapsed();
                self.shown_at = Instant::now();
            }
            if done(self) {
                return;
            }
            let state = self.player.state();
            assert!(!matches!(state.status, Status::Error(_)), "{what}: {:?}", state.status);
            assert!(t0.elapsed() < Duration::from_secs(20), "waited too long: {what}; shown {:?}", self.shown);
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    fn until_shown(&mut self, i: usize) {
        self.until(&format!("picture {i}"), |f| f.shown.last() == Some(&i));
    }

    fn ended(&self) -> bool {
        self.events.iter().any(|e| matches!(e, PlayerEvent::EndOfFile))
    }
}

#[test]
fn plays_to_the_end_and_starts_again() {
    let clip = write_video("end.y4m", 20);
    let mut film = Film::open(&clip, LoadOptions::default());
    let t0 = Instant::now();
    film.until("the end", Film::ended);
    // 0.8 s of video, in order. (A busy machine may skip some.)
    assert!(t0.elapsed() >= Duration::from_millis(700), "{:?}", t0.elapsed());
    assert!(film.shown.is_sorted() && film.shown.last() == Some(&19), "{:?}", film.shown);
    assert_eq!(film.player.state().status, Status::Ended);

    film.shown.clear();
    film.events.clear();
    film.player.toggle_pause();
    film.until("the end again", Film::ended);
    assert!(film.shown[0] < 10 && film.shown.last() == Some(&19), "{:?}", film.shown);
}

#[test]
fn seeks_exactly_and_steps_while_paused() {
    let opts = LoadOptions { start_paused: true, ..LoadOptions::default() };
    let clip = write_video("seek.y4m", 50);
    let mut film = Film::open(&clip, opts);
    film.until_shown(0);
    film.player.seek_to(1.2);
    film.until_shown(30);
    assert!((film.player.position() - 1.2).abs() < 0.03, "{}", film.player.position());
    film.player.seek_by(-0.4, false);
    film.until_shown(20);
    film.player.frame_step(true);
    film.until_shown(21);
    film.player.frame_step(false);
    film.until_shown(20);
    // Nothing moves by itself, and only what was asked for showed.
    std::thread::sleep(Duration::from_millis(150));
    film.until("nothing", |_| true);
    assert_eq!(film.shown, [0, 30, 20, 21, 20]);
    assert_eq!(film.player.state().status, Status::Paused);
}

#[test]
fn quick_jumps_add_up() {
    let clip = write_video("jumps.y4m", 50);
    let mut film = Film::open(&clip, LoadOptions { start_paused: true, ..LoadOptions::default() });
    film.until_shown(0);
    // Faster than pictures come up.
    for _ in 0..5 {
        film.player.seek_by(0.24, false);
    }
    film.until_shown(30);
    film.player.seek_by(0.4, false);
    film.player.seek_by(-0.8, false);
    film.until_shown(20);

    // Playing, a picture from before a jump mustn't pass for its end: the
    // next jump would start from there.
    for _ in 0..20 {
        film.player.seek_to(0.4);
        film.player.set_paused(false);
        film.until("playing", |f| !f.player.session.as_ref().unwrap().ctx.seeking());
        film.player.seek_by(0.4, false);
        let at = film.player.position();
        std::thread::sleep(Duration::from_millis(1));
        film.player.seek_by(0.4, false);
        let both = film.player.position() - at;
        assert!((0.39..0.45).contains(&both), "{both}");
        film.player.set_paused(true);
    }
}

#[test]
fn a_drag_shows_pictures_on_its_way_and_ends_where_it_stops() {
    let clip = write_video("drag.y4m", 50);
    let mut film = Film::open(&clip, LoadOptions { start_paused: true, ..LoadOptions::default() });
    film.until_shown(0);
    for i in 1..=200 {
        film.player.seek_to(i as f64 / 100.0 * 0.9);
        film.until("a move", |_| true);
        std::thread::sleep(Duration::from_millis(1));
    }
    film.until_shown(45);
    film.until("the end of it", |f| !f.player.session.as_ref().unwrap().ctx.seeking());
    assert!((film.player.position() - 1.8).abs() < 0.001, "{}", film.player.position());
    assert!(film.shown.is_sorted() && film.shown.len() > 10, "{:?}", film.shown);
}

#[test]
fn new_filters_and_settings_reach_a_paused_picture() {
    let opts = LoadOptions { start_at: Some(0.6), start_paused: true, ..LoadOptions::default() };
    let clip = write_video("filter.y4m", 50);
    let mut film = Film::open(&clip, opts);
    film.until_shown(15);
    film.shown.clear();
    film.player.set_video_adjust(VideoAdjust { negate: true, ..VideoAdjust::default() });
    // The same picture, inverted: 255 less its luma of 80.
    let inverted = ((255.0 - 80.0 - 20.0) / 4.0f64).round() as usize;
    film.until("the inverted picture", |f| f.shown.last().is_some_and(|s| s.abs_diff(inverted) <= 1));
    film.player.set_video_adjust(VideoAdjust::default());
    film.until_shown(15);
}

#[test]
fn next_item_follows_without_a_gap() {
    let clip = write_video("first.y4m", 15);
    let mut film = Film::open(&clip, LoadOptions::default());
    let clip2 = write_video("second.y4m", 10);
    let second = MediaSource::File(clip2.0.clone());
    film.player.set_next(Some((second.clone(), LoadOptions::default())));
    film.until("the second file", |f| f.events.iter().any(|e| matches!(e, PlayerEvent::Advanced(s) if *s == second)));
    assert!(!film.ended(), "reported an end between them");
    film.until("its first picture", |f| f.shown.last().is_some_and(|&s| s < 10));
    // The last picture of the first isn't cut short. (A busy machine may
    // have been too slow to see it here.)
    if film.shown.contains(&14) {
        assert!(film.previous_lasted >= Duration::from_millis(25), "{:?}", film.previous_lasted);
    }
    film.until("the end", Film::ended);
    assert_eq!(film.player.state().source, Some(second));
    assert_eq!(film.shown.last(), Some(&9), "{:?}", film.shown);
}
