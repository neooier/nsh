//! Per-stream worker, lookahead and idle shutdown.
use std::{
    collections::VecDeque,
    sync::{Arc, Condvar, Mutex, MutexGuard},
    time::Duration,
};

use image::{ImageFormat, RgbaImage};

use super::{
    budget::{AHEAD, release, reserve},
    decoder::read,
};

/// A stream asked for no frame this long ends.
pub(super) const IDLE: Duration = Duration::from_secs(2);

/// What a stream decodes.
pub(super) struct Source<F> {
    pub(super) bytes: Arc<[u8]>,
    pub(super) format: ImageFormat,
    pub(super) longest: u32,
    /// Its frames (what [`super::decode`] read).
    pub(super) len: usize,
    pub(super) convert: fn(RgbaImage) -> F,
}

/// The frames of a stream ahead of the one showing, decoded by a worker
/// while it plays.
pub(super) struct Stream<F> {
    shared: Arc<Shared<F>>,
}

struct Shared<F> {
    source: Source<F>,
    /// Its share of [`super::MAX_STREAMING_BYTES`] while its worker runs.
    working: usize,
    state: Mutex<State<F>>,
    /// Wakes the worker: a frame was asked for, or the stream dropped.
    wake: Condvar,
}

struct State<F> {
    /// The frame showing (asked for last).
    wanted: usize,
    /// Decoded frames from `wanted` on, in playing order.
    ready: VecDeque<(usize, F)>,
    /// The frame handed out last, shown until the next one is decoded.
    shown: (usize, F),
    /// A worker runs, holding its share of the working memory.
    running: bool,
    /// A frame was asked for since the worker last waited.
    asked: bool,
    /// Decoding failed: it keeps the frame it shows.
    failed: bool,
    /// The animation is gone: its worker ends.
    dropped: bool,
}

/// How many frames `to` comes after `from`, in playing order.
fn ahead(from: usize, to: usize, len: usize) -> usize {
    (to + len - from) % len
}

impl<F> State<F> {
    /// The frame the worker decodes next.
    fn next(&self, len: usize) -> usize {
        match self.ready.back() {
            Some(&(last, _)) => (last + 1) % len,
            None if self.shown.0 == self.wanted => (self.wanted + 1) % len,
            None => self.wanted,
        }
    }
}

impl<F: Clone + Send + 'static> Stream<F> {
    pub(super) fn new(source: Source<F>, working: usize, first: F) -> Stream<F> {
        Stream {
            shared: Arc::new(Shared {
                source,
                working,
                state: Mutex::new(State {
                    wanted: 0,
                    ready: VecDeque::new(),
                    shown: (0, first),
                    running: false,
                    asked: false,
                    failed: false,
                    dropped: false,
                }),
                wake: Condvar::new(),
            }),
        }
    }

    pub(super) fn other_bytes(&self) -> usize {
        self.shared.source.bytes.len() + self.shared.working
    }

    pub(super) fn frame(&self, index: usize) -> F {
        let shared = &self.shared;
        let len = shared.source.len;
        let mut s = shared.lock();
        s.wanted = index;
        s.asked = true;
        // Frames the timeline passed (it skips frames when behind) go; the
        // one asked for shows once decoded.
        while let Some(&(at, _)) = s.ready.front() {
            if at == index {
                s.shown = s.ready.pop_front().expect("front");
                break;
            }
            if ahead(index, at, len) <= AHEAD {
                break;
            }
            s.ready.pop_front();
        }
        if !s.running && !s.failed && reserve(shared.working) {
            s.running = true;
            let worker = shared.clone();
            let spawned = std::thread::Builder::new()
                .name("nsh-animation".into())
                .spawn(move || run(Running(worker)));
            if spawned.is_err() {
                s.running = false;
                release(shared.working);
            }
        }
        shared.wake.notify_one();
        s.shown.1.clone()
    }
}

impl<F> Drop for Stream<F> {
    fn drop(&mut self) {
        self.shared.lock().dropped = true;
        self.shared.wake.notify_one();
    }
}

impl<F> Shared<F> {
    fn lock(&self) -> MutexGuard<'_, State<F>> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// A stream's worker while it runs: ending (a panic too) frees its share.
struct Running<F>(Arc<Shared<F>>);

impl<F> Drop for Running<F> {
    fn drop(&mut self) {
        self.0.lock().running = false;
        release(self.0.working);
    }
}

/// Decodes the frames ahead of the one showing until the stream drops or
/// idles for [`IDLE`].
fn run<F: Clone + Send + 'static>(running: Running<F>) {
    let shared = &running.0;
    let source = &shared.source;
    // The decoder and the index of the frame it reads next.
    let mut decoder: Option<(image::Frames<'static>, usize)> = None;
    loop {
        let next = {
            let mut s = shared.lock();
            loop {
                if s.dropped {
                    return;
                }
                let next = s.next(source.len);
                if ahead(s.wanted, next, source.len) <= AHEAD
                    && s.ready.len() <= AHEAD
                    && s.ready.iter().all(|&(at, _)| at != next)
                    && s.shown.0 != next
                {
                    break next;
                }
                s.asked = false;
                let (guard, wait) = shared
                    .wake
                    .wait_timeout(s, IDLE)
                    .unwrap_or_else(|e| e.into_inner());
                s = guard;
                if wait.timed_out() && !s.asked {
                    return;
                }
            }
        };
        let frame = match read(&mut decoder, source, next) {
            Ok(frame) => frame,
            Err(e) => {
                log::debug!("image: animation stream ended: {e}");
                shared.lock().failed = true;
                return;
            }
        };
        let mut s = shared.lock();
        // Kept unless the timeline moved past it meanwhile.
        if s.next(source.len) == next && ahead(s.wanted, next, source.len) <= AHEAD {
            s.ready.push_back((next, frame));
        }
    }
}
