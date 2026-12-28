//! Seeks asked for and under way.
//!
//! The UI may ask as often as it likes (dragging the progress bar does with
//! every move of the pointer). The demuxer takes the newest one, but only once
//! the one before has a picture on screen: getting to an exact place takes
//! decoding everything from the keyframe before it, and starting over all the
//! time would show nothing.

use parking_lot::Mutex;
use std::time::{Duration, Instant};

/// When a newer seek waits, one that takes longer than this makes do with the
/// picture decoding has got to.
const PATIENCE: Duration = Duration::from_millis(500);
/// A seek without any picture for this long (a slow drive or network, a
/// damaged file) doesn't hold up a newer one.
const GIVE_UP: Duration = Duration::from_millis(1000);

/// A seek for the demuxer to carry out.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SeekRequest {
    /// Seconds from the start of the media.
    pub target: f64,
    /// How far off it may be: a keyframe that near will do, which saves
    /// decoding up to the target. 0 for exactly there.
    pub slack: f64,
}

/// How far the latest seek is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Progress {
    /// None is wanted or under way.
    Done,
    /// The queues and clocks are still those from before it.
    Asked,
    /// Reading goes on at the target, but no picture from there is out yet.
    Landing,
}

struct UnderWay {
    target: f64,
    since: Instant,
    /// The video queue's serial it started. `None` until it has. Once the
    /// queue has another one (the track was switched), it is off.
    serial: Option<i32>,
}

struct Inner {
    /// Not taken yet. A newer one replaces it.
    wanted: Option<SeekRequest>,
    under_way: Option<UnderWay>,
    /// Where playback was last sent.
    place: f64,
}

/// The seeks of one session. `serial`: the video queue's, now.
pub struct Seeks(Mutex<Inner>);

impl Seeks {
    pub fn new() -> Self {
        Self(Mutex::new(Inner { wanted: None, under_way: None, place: 0.0 }))
    }

    pub fn ask(&self, req: SeekRequest) {
        let mut s = self.0.lock();
        s.place = req.target;
        s.wanted = Some(req);
    }

    /// The seek to carry out now, if any. It ends with `landed` or `end`.
    pub fn take(&self, serial: i32) -> Option<SeekRequest> {
        let mut s = self.0.lock();
        if !s.may_start(serial) {
            return None;
        }
        let req = s.wanted.take()?;
        s.under_way = Some(UnderWay { target: req.target, since: Instant::now(), serial: None });
        Some(req)
    }

    /// Whether `take` has one.
    pub fn ready(&self, serial: i32) -> bool {
        let s = self.0.lock();
        s.wanted.is_some() && s.may_start(serial)
    }

    /// Whether one waits to be taken.
    pub fn waiting(&self) -> bool {
        self.0.lock().wanted.is_some()
    }

    /// The seek taken has flushed the queues, which gave video this serial.
    pub fn started(&self, serial: i32) {
        if let Some(u) = &mut self.0.lock().under_way {
            u.serial = Some(serial);
        }
    }

    /// A picture of `serial` is on screen, or will never come. Says whether
    /// the next seek can start because of that.
    pub fn landed(&self, serial: i32) -> bool {
        let mut s = self.0.lock();
        s.under_way.take_if(|u| u.serial == Some(serial)).is_some() && s.wanted.is_some()
    }

    /// The seek under way failed, or has no picture to wait for.
    pub fn end(&self) {
        self.0.lock().under_way = None;
    }

    /// Whether the seek under way should show a picture `off` seconds before
    /// its target. If the next one goes further than that from there (the
    /// pointer has moved on), the picture on the target would be no better.
    pub fn good_enough(&self, off: f64) -> bool {
        let s = self.0.lock();
        let (Some(next), Some(u)) = (&s.wanted, &s.under_way) else { return false };
        (next.target - u.target).abs() > off || u.since.elapsed() > PATIENCE
    }

    pub fn progress(&self, serial: i32) -> Progress {
        let s = self.0.lock();
        match &s.under_way {
            _ if s.wanted.is_some() => Progress::Asked,
            Some(u) if u.serial.is_none() => Progress::Asked,
            Some(u) if u.serial == Some(serial) => Progress::Landing,
            _ => Progress::Done,
        }
    }

    /// Where playback was last sent: its position while no clock runs.
    pub fn place(&self) -> f64 {
        self.0.lock().place
    }

    /// Playback is at `place` without a seek.
    pub fn set_place(&self, place: f64) {
        self.0.lock().place = place;
    }
}

impl Inner {
    fn may_start(&self, serial: i32) -> bool {
        self.under_way.as_ref().is_none_or(|u| u.serial.is_some_and(|of| of != serial) || u.since.elapsed() > GIVE_UP)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn to(target: f64) -> SeekRequest {
        SeekRequest { target, slack: 0.0 }
    }

    #[test]
    fn the_newest_seek_waits_for_the_picture_of_the_one_before() {
        let s = Seeks::new();
        assert_eq!((s.take(0), s.progress(0)), (None, Progress::Done));
        s.ask(to(1.0));
        assert_eq!((s.take(0), s.progress(0)), (Some(to(1.0)), Progress::Asked));
        // Pictures from before it don't end it.
        assert!(!s.landed(0));
        s.started(1);
        assert_eq!(s.progress(1), Progress::Landing);
        assert!(!s.landed(0));
        s.ask(to(2.0));
        s.ask(to(3.0));
        assert_eq!((s.ready(1), s.take(1), s.place()), (false, None, 3.0));
        assert!(s.landed(1), "the next one can start");
        assert_eq!((s.progress(1), s.take(1)), (Progress::Asked, Some(to(3.0))));
        s.started(2);
        assert!(!s.landed(2), "nothing waits");
        assert_eq!(s.progress(2), Progress::Done);
    }

    #[test]
    fn a_picture_on_the_way_will_do_once_the_next_goes_further_away() {
        let s = Seeks::new();
        s.ask(to(50.0));
        s.take(0);
        s.started(1);
        s.ask(to(50.5));
        assert!(s.good_enough(0.4) && !s.good_enough(3.0));
        s.ask(to(46.0));
        assert!(s.good_enough(3.0) && !s.good_enough(5.0));
    }

    #[test]
    fn a_seek_that_will_not_land_does_not_hold_up_the_next() {
        let s = Seeks::new();
        s.ask(to(1.0));
        s.take(0);
        s.started(1);
        s.ask(to(2.0));
        // The video track was switched: its queue has a new serial.
        assert_eq!(s.take(2), Some(to(2.0)));
        s.started(3);
        assert!(!s.good_enough(0.1), "nothing else is wanted");
        s.ask(to(4.0));
        let long_ago = |by| s.0.lock().under_way.as_mut().unwrap().since = Instant::now() - by;
        long_ago((PATIENCE + GIVE_UP) / 2);
        assert_eq!((s.good_enough(9.0), s.take(3)), (true, None));
        long_ago(GIVE_UP * 2);
        assert_eq!(s.take(3), Some(to(4.0)));
        s.end();
        assert_eq!(s.progress(3), Progress::Done);
    }
}
