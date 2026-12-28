//! Background work for the view: a thread whose results are picked up on the
//! view's ticks (or at once, with a [`Waker`]), a queue of files waiting for
//! one, and a reader for what rows on screen show.

use parking_lot::Mutex;
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, TryRecvError};

/// Has the view look at once whether its workers have something for it, rather
/// than on its next tick (see `PlayerView::on_woken`).
#[derive(Clone, Default)]
pub(super) struct Waker(Option<futures::channel::mpsc::UnboundedSender<()>>);

impl Waker {
    pub fn new(wake: futures::channel::mpsc::UnboundedSender<()>) -> Self {
        Self(Some(wake))
    }

    pub fn wake(&self) {
        if let Some(wake) = &self.0 {
            let _ = wake.unbounded_send(());
        }
    }
}

/// A thread working for the view. Dropping this asks it to stop.
pub(super) struct Worker<T> {
    stop: Arc<AtomicBool>,
    results: Receiver<T>,
}

/// What a worker has for the view.
pub(super) enum Poll<T> {
    /// Nothing yet.
    Working,
    Result(T),
    /// The thread has ended, and everything it sent has been taken.
    Ended,
}

/// The thread's end of a [`Worker`].
pub(super) struct Outlet<T> {
    stop: Arc<AtomicBool>,
    results: Sender<T>,
}

impl<T> Outlet<T> {
    /// Set once the result isn't wanted any more.
    pub fn stop(&self) -> &AtomicBool {
        &self.stop
    }

    pub fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    /// Returns whether anyone is still listening.
    pub fn send(&self, result: T) -> bool {
        self.results.send(result).is_ok()
    }
}

impl<T: Send + 'static> Worker<T> {
    pub fn spawn(name: &str, run: impl FnOnce(Outlet<T>) + Send + 'static) -> std::io::Result<Self> {
        let (worker, outlet) = Self::pair();
        std::thread::Builder::new().name(name.into()).spawn(move || run(outlet))?;
        Ok(worker)
    }

    /// A worker and the thread's end of it.
    pub fn pair() -> (Self, Outlet<T>) {
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, rx) = std::sync::mpsc::channel();
        (Self { stop: stop.clone(), results: rx }, Outlet { stop, results: tx })
    }
}

impl<T> Worker<T> {
    pub fn poll(&self) -> Poll<T> {
        match self.results.try_recv() {
            Ok(result) => Poll::Result(result),
            Err(TryRecvError::Empty) => Poll::Working,
            Err(TryRecvError::Disconnected) => Poll::Ended,
        }
    }

    /// Asks the thread to stop. It is still there until it says it ended (or
    /// sends what it had). Returns whether this is the first time.
    pub fn stop(&self) -> bool {
        !self.stop.swap(true, Ordering::Relaxed)
    }

    pub fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }
}

impl<T> Drop for Worker<T> {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Reads something for each row on screen, on a thread that lasts while there
/// is anything to read. What is wanted can change at any time: the thread
/// always goes on with what is wanted most then. Every result wakes the view.
pub(super) struct Reader<K, V> {
    waker: Waker,
    wanted: Arc<Mutex<Wanted<K>>>,
    worker: Option<Worker<(K, V)>>,
}

struct Wanted<K> {
    /// Most wanted first.
    keys: VecDeque<K>,
    /// The one being read, or read last.
    reading: Option<K>,
    /// The thread will look at `keys` again.
    running: bool,
}

impl<K, V> Default for Reader<K, V> {
    fn default() -> Self {
        Self::new(Waker::default())
    }
}

impl<K, V> Reader<K, V> {
    pub fn new(waker: Waker) -> Self {
        let wanted = Wanted { keys: VecDeque::new(), reading: None, running: false };
        Self { waker, wanted: Arc::new(Mutex::new(wanted)), worker: None }
    }

    /// Stops reading; what is being read now is dropped.
    pub fn cancel(&mut self) {
        if self.worker.is_some() {
            *self = Self::new(self.waker.clone());
        }
    }

    /// What was read since the last call.
    pub fn take(&mut self) -> Vec<(K, V)> {
        let mut results = Vec::new();
        while let Some(worker) = &self.worker {
            match worker.poll() {
                Poll::Result(result) => results.push(result),
                Poll::Working => break,
                Poll::Ended => self.worker = None,
            }
        }
        results
    }
}

impl<K: Clone + PartialEq + Send + 'static, V: Default + Send + 'static> Reader<K, V> {
    /// Reads `keys`, the first one first, instead of what was still waiting.
    /// Call `take` first: what it has yet to return would be read again.
    /// `start` is called for a new thread, and gives what reads a key.
    pub fn want<R>(&mut self, name: &str, keys: Vec<K>, start: impl FnOnce() -> R)
    where
        R: FnMut(&K, &AtomicBool) -> V + Send + 'static,
    {
        let mut wanted = self.wanted.lock();
        wanted.keys = keys.into();
        if wanted.running {
            let Wanted { keys, reading, .. } = &mut *wanted;
            keys.retain(|key| Some(key) != reading.as_ref());
        }
        if wanted.keys.is_empty() || (wanted.running && self.worker.is_some()) {
            return;
        }
        wanted.running = true;
        drop(wanted);
        let (mut read, wanted, waker) = (start(), self.wanted.clone(), self.waker.clone());
        let worker = Worker::spawn(name, move |out| {
            loop {
                let mut w = wanted.lock();
                let next = if out.stopped() { None } else { w.keys.pop_front() };
                w.reading = next.clone();
                w.running = next.is_some();
                drop(w);
                let Some(key) = next else { break };
                // (A file that makes a decoder panic counts as unreadable.)
                let read = std::panic::AssertUnwindSafe(|| read(&key, out.stop()));
                let value = std::panic::catch_unwind(read).unwrap_or_default();
                out.send((key, value));
                waker.wake();
            }
        });
        match worker {
            Ok(worker) => self.worker = Some(worker),
            Err(err) => {
                self.wanted.lock().running = false;
                log::debug!("could not start {name}: {err}");
            }
        }
    }
}

/// Something to do for one file.
pub(super) trait FileJob {
    fn path(&self) -> &Path;
}

/// Jobs waiting for a worker, in order. It knows which files it has jobs for,
/// so that adding a big folder doesn't compare every file with all the others.
pub(super) struct JobQueue<J> {
    jobs: VecDeque<J>,
    /// How many jobs each file has.
    files: HashMap<PathBuf, usize>,
}

impl<J> Default for JobQueue<J> {
    fn default() -> Self {
        Self { jobs: VecDeque::new(), files: HashMap::new() }
    }
}

impl<J: FileJob> JobQueue<J> {
    pub fn len(&self) -> usize {
        self.jobs.len()
    }

    pub fn is_empty(&self) -> bool {
        self.jobs.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = &J> {
        self.jobs.iter()
    }

    pub fn push(&mut self, job: J) {
        *self.files.entry(job.path().to_path_buf()).or_default() += 1;
        self.jobs.push_back(job);
    }

    /// The first job for `path` that passes `test`.
    pub fn position(&self, path: &Path, test: impl Fn(&J) -> bool) -> Option<usize> {
        self.files.get(path)?;
        self.jobs.iter().position(|job| job.path() == path && test(job))
    }

    /// Like `position`, to change the job.
    pub fn find(&mut self, path: &Path, test: impl Fn(&J) -> bool) -> Option<&mut J> {
        let index = self.position(path, test)?;
        self.jobs.get_mut(index)
    }

    pub fn remove(&mut self, index: usize) -> Option<J> {
        let job = self.jobs.remove(index)?;
        self.forget(job.path().to_path_buf());
        Some(job)
    }

    /// Drops the jobs that don't pass `keep`. Returns whether any did.
    pub fn retain(&mut self, keep: impl Fn(&J) -> bool) -> bool {
        let gone: Vec<PathBuf> = self.jobs.iter().filter(|job| !keep(job)).map(|job| job.path().into()).collect();
        if gone.is_empty() {
            return false;
        }
        self.jobs.retain(keep);
        gone.into_iter().for_each(|path| self.forget(path));
        true
    }

    pub fn clear(&mut self) {
        *self = Self::default();
    }

    fn forget(&mut self, path: PathBuf) {
        if let std::collections::hash_map::Entry::Occupied(mut count) = self.files.entry(path) {
            *count.get_mut() -= 1;
            if *count.get() == 0 {
                count.remove();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn results_arrive_before_the_end() {
        let worker = Worker::spawn("test", |out| {
            out.send(1);
        })
        .unwrap();
        let next = || loop {
            match worker.poll() {
                Poll::Working => std::thread::yield_now(),
                Poll::Result(n) => return Some(n),
                Poll::Ended => return None,
            }
        };
        assert_eq!((next(), next()), (Some(1), None));
    }

    #[test]
    fn dropping_a_worker_stops_it() {
        let (worker, outlet) = Worker::<()>::pair();
        assert!(!outlet.stopped());
        drop(worker);
        assert!(outlet.stopped() && !outlet.send(()));
    }

    #[test]
    fn reader_goes_on_with_what_is_wanted_now() {
        // It reads one key at a time, each when the test lets it.
        let (go, gate) = std::sync::mpsc::channel::<()>();
        let (began, begins) = std::sync::mpsc::channel::<i32>();
        let mut reader = Reader::<i32, i32>::default();
        reader.want("test", vec![1, 2, 3], move || {
            move |key: &i32, _: &AtomicBool| {
                began.send(*key).unwrap();
                gate.recv().unwrap();
                assert_ne!(*key, 13, "unreadable");
                key * 10
            }
        });
        assert_eq!(begins.recv(), Ok(1));
        // Scrolled on: 2 isn't wanted any more, and 1 is being read already.
        let again = || -> fn(&i32, &AtomicBool) -> i32 { unreachable!("there is a thread") };
        reader.want("test", vec![13, 1, 4], again);
        let mut results = Vec::new();
        for next in [Some(13), Some(4), None] {
            go.send(()).unwrap();
            assert_eq!(begins.recv().ok(), next);
            results.extend(reader.take());
        }
        while reader.worker.is_some() {
            results.extend(reader.take());
        }
        // (The one that panicked has an empty result.)
        assert_eq!(results, [(1, 10), (13, 0), (4, 40)]);
        // The thread has ended: another one is started.
        reader.want("test", vec![5], || |key: &i32, _: &AtomicBool| *key);
        while results.len() < 4 {
            results.extend(reader.take());
        }
        assert_eq!(results.last(), Some(&(5, 5)));
    }

    #[test]
    fn queue_finds_jobs_by_file() {
        #[derive(Debug, PartialEq)]
        struct Job(PathBuf, u32);
        impl FileJob for Job {
            fn path(&self) -> &Path {
                &self.0
            }
        }
        let job = |name: &str, n| Job(name.into(), n);
        let mut queue = JobQueue::default();
        for j in [job("a", 1), job("b", 2), job("a", 3)] {
            queue.push(j);
        }
        assert_eq!(queue.position(Path::new("a"), |j| j.1 > 1), Some(2));
        assert_eq!(queue.remove(0), Some(job("a", 1)));
        assert_eq!(queue.position(Path::new("a"), |_| true), Some(1));
        assert!(queue.retain(|j| j.1 != 3) && !queue.retain(|_| true));
        assert_eq!(queue.position(Path::new("a"), |_| true), None);
        assert_eq!(queue.iter().collect::<Vec<_>>(), [&job("b", 2)]);
    }
}
