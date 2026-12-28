//! Queues, clocks and values shared between the engine threads.
//!
//! The design follows ffplay: every flush (seek) bumps a queue's *serial*.
//! Packets, frames and clocks carry the serial they were produced under, so
//! stale data from before a seek is recognised and discarded downstream.

use super::av::{Frame, Packet};
use parking_lot::{Condvar, Mutex};
use std::collections::VecDeque;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Monotonic time in seconds.
pub fn now() -> f64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_secs_f64()
}

/// An `f64` that several threads read and write.
pub struct AtomicF64(AtomicU64);

impl AtomicF64 {
    pub fn new(v: f64) -> Self {
        Self(AtomicU64::new(v.to_bits()))
    }
    pub fn get(&self) -> f64 {
        f64::from_bits(self.0.load(Ordering::Acquire))
    }
    pub fn set(&self, v: f64) {
        self.0.store(v.to_bits(), Ordering::Release)
    }
}

/// A width and height that several threads read and write as one value.
pub struct AtomicSize(AtomicU64);

impl AtomicSize {
    pub fn new(size: (u32, u32)) -> Self {
        Self(AtomicU64::new(Self::pack(size)))
    }
    pub fn get(&self) -> (u32, u32) {
        Self::unpack(self.0.load(Ordering::Relaxed))
    }
    pub fn set(&self, size: (u32, u32)) {
        self.0.store(Self::pack(size), Ordering::Relaxed);
    }
    /// Sets the size and returns the one before.
    pub fn swap(&self, size: (u32, u32)) -> (u32, u32) {
        Self::unpack(self.0.swap(Self::pack(size), Ordering::Relaxed))
    }
    fn pack((w, h): (u32, u32)) -> u64 {
        ((w as u64) << 32) | h as u64
    }
    fn unpack(v: u64) -> (u32, u32) {
        ((v >> 32) as u32, v as u32)
    }
}

/// A setting the UI changes while the engine's threads use it. A thread that
/// uses it all the time keeps a [`Followed`] copy, which costs one atomic
/// load to keep up to date.
pub struct Versioned<T> {
    value: Mutex<T>,
    /// Counts the changes.
    version: AtomicU64,
}

impl<T: Clone + PartialEq> Versioned<T> {
    pub fn new(value: T) -> Self {
        Self { value: Mutex::new(value), version: AtomicU64::new(0) }
    }

    /// Changes the value. Returns the old one, or `None` if it was the same.
    pub fn set(&self, value: T) -> Option<T> {
        let mut v = self.value.lock();
        if *v == value {
            return None;
        }
        self.version.fetch_add(1, Ordering::Release);
        Some(std::mem::replace(&mut *v, value))
    }

    pub fn get(&self) -> T {
        self.value.lock().clone()
    }

    pub fn with<R>(&self, f: impl FnOnce(&T) -> R) -> R {
        f(&self.value.lock())
    }

    pub fn follow(&self) -> Followed<T> {
        let v = self.value.lock();
        Followed { value: v.clone(), version: self.version.load(Ordering::Acquire) }
    }
}

/// One thread's copy of a [`Versioned`] setting.
pub struct Followed<T> {
    value: T,
    version: u64,
}

impl<T: Clone + PartialEq> Followed<T> {
    /// Takes in a change made since the last look.
    pub fn refresh(&mut self, from: &Versioned<T>) {
        if from.version.load(Ordering::Acquire) != self.version {
            *self = from.follow();
        }
    }

    /// Differs after every change.
    pub fn version(&self) -> u64 {
        self.version
    }
}

impl<T> std::ops::Deref for Followed<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.value
    }
}

/// A value someone else changes, and since when it has been what it is: for
/// what should wait until it has settled.
pub struct Steady<T> {
    value: T,
    since: Instant,
}

impl<T: PartialEq> Steady<T> {
    pub fn new(value: T) -> Self {
        Self { value, since: Instant::now() }
    }

    /// Takes in the value as it is now. Returns how long it has been that.
    pub fn see(&mut self, value: T) -> Duration {
        if value != self.value {
            *self = Self::new(value);
        }
        self.since.elapsed()
    }
}

pub struct QueuedPacket {
    pub pkt: Packet,
    pub serial: i32,
}

struct PqInner {
    pkts: VecDeque<QueuedPacket>,
    bytes: usize,
    /// Sum of packet durations in stream time base units.
    duration: i64,
    /// Where the furthest packet put since the last flush ends, in stream
    /// time base units (`i64::MIN` when none had a timestamp).
    end: i64,
}

pub struct PacketQueue {
    inner: Mutex<PqInner>,
    cv: Condvar,
    serial: AtomicI32,
    abort: AtomicBool,
    /// See [`PacketQueue::from`].
    from: AtomicF64,
}

impl PacketQueue {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(PqInner { pkts: VecDeque::new(), bytes: 0, duration: 0, end: i64::MIN }),
            cv: Condvar::new(),
            serial: AtomicI32::new(0),
            abort: AtomicBool::new(false),
            from: AtomicF64::new(f64::NAN),
        }
    }

    pub fn serial(&self) -> i32 {
        self.serial.load(Ordering::Acquire)
    }

    /// The stream time (seconds) an exact seek went to: what comes before it
    /// is decoded, as later pictures need it, but not played. NaN (which
    /// nothing is before) otherwise.
    pub fn from(&self) -> f64 {
        self.from.get()
    }

    pub fn put(&self, pkt: Packet) {
        if self.abort.load(Ordering::Acquire) {
            return;
        }
        let mut g = self.inner.lock();
        g.bytes += pkt.size() + std::mem::size_of::<QueuedPacket>();
        g.duration += pkt.duration().max(0);
        let ts = if pkt.pts() != super::av::NOPTS { pkt.pts() } else { pkt.dts() };
        if ts != super::av::NOPTS {
            g.end = g.end.max(ts.saturating_add(pkt.duration().max(0)));
        }
        g.pkts.push_back(QueuedPacket { pkt, serial: self.serial() });
        drop(g);
        self.cv.notify_one();
    }

    /// Puts an empty packet, which makes the decoder drain.
    pub fn put_drain(&self) {
        self.put(Packet::new());
    }

    /// Discards everything and starts a new serial.
    pub fn flush(&self) {
        self.flush_to(None);
    }

    /// Like `flush`, for an exact seek to `from` (see [`PacketQueue::from`]).
    pub fn flush_to(&self, from: Option<f64>) {
        let mut g = self.inner.lock();
        self.from.set(from.unwrap_or(f64::NAN));
        g.pkts.clear();
        g.bytes = 0;
        g.duration = 0;
        g.end = i64::MIN;
        self.serial.fetch_add(1, Ordering::AcqRel);
        drop(g);
        self.cv.notify_all();
    }

    pub fn abort(&self) {
        self.abort.store(true, Ordering::Release);
        let _g = self.inner.lock();
        self.cv.notify_all();
    }

    pub fn is_aborted(&self) -> bool {
        self.abort.load(Ordering::Acquire)
    }

    /// Blocking get. Returns `None` once the queue is aborted or `cancel` is set.
    pub fn get(&self, cancel: &AtomicBool) -> Option<QueuedPacket> {
        self.get_until(cancel, None)
    }

    /// Like `get`, but gives up (`None`) at `deadline`.
    pub fn get_until(&self, cancel: &AtomicBool, deadline: Option<std::time::Instant>) -> Option<QueuedPacket> {
        let mut g = self.inner.lock();
        loop {
            if self.is_aborted() || cancel.load(Ordering::Acquire) {
                return None;
            }
            if deadline.is_some_and(|d| std::time::Instant::now() >= d) {
                return None;
            }
            if let Some(p) = g.pkts.pop_front() {
                g.bytes = g.bytes.saturating_sub(p.pkt.size() + std::mem::size_of::<QueuedPacket>());
                g.duration -= p.pkt.duration().max(0);
                return Some(p);
            }
            self.cv.wait_for(&mut g, Duration::from_millis(100));
        }
    }

    pub fn len(&self) -> usize {
        self.inner.lock().pkts.len()
    }

    pub fn bytes(&self) -> usize {
        self.inner.lock().bytes
    }

    pub fn duration_ts(&self) -> i64 {
        self.inner.lock().duration
    }

    /// See `PqInner::end`.
    pub fn end_ts(&self) -> Option<i64> {
        Some(self.inner.lock().end).filter(|&e| e != i64::MIN)
    }
}

/// A decoded (and filtered) video frame waiting to be shown.
pub struct VideoFrame {
    pub frame: Frame,
    pub pts: f64,
    pub duration: f64,
    pub serial: i32,
    /// Sample aspect ratio (pixel width / pixel height).
    pub sar: f64,
    /// Set when the picture was resized on the GPU: the size and pixel
    /// aspect it was decoded at (what bitmap subtitles are positioned on,
    /// and what a picture for another window size is resized from).
    pub source: Option<(i32, i32, f64)>,
    /// Set when filters fitted the picture to the window (tone mapping, GPU
    /// upscaling): the window size they did it for.
    pub fitted: Option<(u32, u32)>,
}

impl VideoFrame {
    /// The same picture again (not copied).
    pub fn clone_ref(&self) -> Option<VideoFrame> {
        Some(VideoFrame { frame: self.frame.clone_ref()?, ..*self })
    }
}

pub struct FrameQueue {
    inner: Mutex<VecDeque<VideoFrame>>,
    cv: Condvar,
    cap: usize,
    abort: AtomicBool,
}

impl FrameQueue {
    pub fn new(cap: usize) -> Self {
        Self { inner: Mutex::new(VecDeque::new()), cv: Condvar::new(), cap, abort: AtomicBool::new(false) }
    }

    /// Blocks while the queue is full. Returns false if aborted, or if
    /// `stale()` reports the frame is no longer wanted (seek happened).
    pub fn push(&self, f: VideoFrame, stale: impl Fn(i32) -> bool) -> bool {
        let mut g = self.inner.lock();
        while g.len() >= self.cap {
            if self.abort.load(Ordering::Acquire) || stale(f.serial) {
                return false;
            }
            // `kick` ends the wait after a seek; the timeout is for a stopped
            // decoder, which nothing announces.
            self.cv.wait_for(&mut g, Duration::from_millis(50));
        }
        if self.abort.load(Ordering::Acquire) {
            return false;
        }
        g.push_back(f);
        drop(g);
        self.cv.notify_all();
        true
    }

    pub fn with_front<R>(&self, f: impl FnOnce(Option<&VideoFrame>, Option<&VideoFrame>) -> R) -> R {
        let g = self.inner.lock();
        f(g.front(), g.get(1))
    }

    pub fn pop(&self) -> Option<VideoFrame> {
        let mut g = self.inner.lock();
        let f = g.pop_front();
        drop(g);
        self.cv.notify_all();
        f
    }

    pub fn len(&self) -> usize {
        self.inner.lock().len()
    }

    /// Waits up to `timeout` for a frame to arrive.
    pub fn wait(&self, timeout: Duration) {
        let mut g = self.inner.lock();
        if g.is_empty() && !self.abort.load(Ordering::Acquire) {
            self.cv.wait_for(&mut g, timeout);
        }
    }

    /// Waits up to `timeout` for anything to happen to the queue, or `kick`,
    /// unless `ready` already holds.
    pub fn idle(&self, timeout: Duration, ready: impl Fn() -> bool) {
        let mut g = self.inner.lock();
        if !ready() && !self.abort.load(Ordering::Acquire) {
            self.cv.wait_for(&mut g, timeout);
        }
    }

    /// Wakes whoever waits on the queue, to look at everything again.
    pub fn kick(&self) {
        // Holding the lock, so nobody is between looking and waiting.
        let _g = self.inner.lock();
        self.cv.notify_all();
    }

    pub fn clear(&self) {
        self.inner.lock().clear();
        self.cv.notify_all();
    }

    pub fn abort(&self) {
        self.abort.store(true, Ordering::Release);
        let _g = self.inner.lock();
        self.cv.notify_all();
    }
}

struct ClockInner {
    /// Media time at `at`.
    pts: f64,
    /// When `pts` was right ([`now`] time).
    at: f64,
    speed: f64,
    serial: i32,
    paused: bool,
}

impl ClockInner {
    fn value(&self, t: f64) -> f64 {
        if self.paused { self.pts } else { self.pts + (t - self.at) * self.speed }
    }

    /// Restarts from the current value, for a change to how the clock runs.
    fn rebase(&mut self) {
        let t = now();
        self.pts = self.value(t);
        self.at = t;
    }
}

/// A media clock that advances in real time (scaled by `speed`) between updates.
pub struct Clock {
    inner: Mutex<ClockInner>,
}

impl Clock {
    pub fn new() -> Self {
        Self { inner: Mutex::new(ClockInner { pts: f64::NAN, at: now(), speed: 1.0, serial: -1, paused: false }) }
    }

    /// Current value, or NaN if the clock belongs to an obsolete serial.
    pub fn get(&self, queue_serial: i32) -> f64 {
        let c = self.inner.lock();
        if c.serial == queue_serial { c.value(now()) } else { f64::NAN }
    }

    /// Sets the clock to have been at `pts` at `time`.
    pub fn set_at(&self, pts: f64, serial: i32, time: f64) {
        let mut c = self.inner.lock();
        c.pts = pts;
        c.at = time;
        c.serial = serial;
    }

    pub fn set(&self, pts: f64, serial: i32) {
        self.set_at(pts, serial, now());
    }

    pub fn set_speed(&self, speed: f64) {
        let mut c = self.inner.lock();
        c.rebase();
        c.speed = speed;
    }

    pub fn set_paused(&self, paused: bool) {
        let mut c = self.inner.lock();
        if c.paused != paused {
            c.rebase();
            c.paused = paused;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clock_keeps_its_place_when_speed_or_pause_changes() {
        let c = Clock::new();
        assert!(c.get(-1).is_nan() && c.get(0).is_nan());
        // Ten seconds ago it was at 100 s.
        c.set_at(100.0, 3, now() - 10.0);
        let near = |want: f64| {
            let v = c.get(3);
            assert!((v - want).abs() < 0.2, "{v} instead of {want}");
        };
        near(110.0);
        assert!(c.get(2).is_nan(), "another serial's time");
        c.set_speed(2.0);
        near(110.0);
        c.set_at(100.0, 3, now() - 10.0);
        near(120.0);
        c.set_paused(true);
        near(120.0);
        c.inner.lock().at -= 5.0; // five seconds pass
        near(120.0);
        c.set_paused(false);
        near(120.0);
    }

    #[test]
    fn followed_settings_see_changes_only() {
        let v = Versioned::new(1);
        let mut f = v.follow();
        assert_eq!(v.set(1), None);
        let before = f.version();
        f.refresh(&v);
        assert_eq!((*f, f.version()), (1, before));
        assert_eq!(v.set(2), Some(1));
        assert_eq!(*f, 1);
        f.refresh(&v);
        assert_eq!(*f, 2);
        assert_ne!(f.version(), before);
    }

    #[test]
    fn size_survives_packing() {
        let s = AtomicSize::new((3840, 2160));
        assert_eq!(s.swap((1, u32::MAX)), (3840, 2160));
        assert_eq!(s.get(), (1, u32::MAX));
    }
}
