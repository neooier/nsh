//! Indexed animation playback. A picture owns the timetable and completed
//! frames. Each view has its own cursor, mailbox and decoder lifetime.
use std::{
    sync::{Condvar, Mutex, MutexGuard},
    time::Duration,
};

use super::{
    budget::{USAGE, Usage, release},
    *,
};

/// End times in thousandths of a container tick. This represents a repaired
/// zero delay (1 ms) exactly even if the timescale isn't a multiple of 1000.
pub(super) struct Schedule {
    pub(super) scale: u128,
    pub(super) ends: Vec<u128>,
    pub(super) plays: u32,
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Position {
    lap: u128,
    index: usize,
}

impl Schedule {
    fn at(&self, elapsed: Duration) -> (Position, Option<Duration>) {
        // Container timescales are u32, elapsed time is monotonic.
        let now = elapsed.as_nanos() * self.scale;
        let period = self.ends[self.ends.len() - 1] * 1_000_000;
        let lap = now / period;
        if self.plays != 0 && lap >= u128::from(self.plays) {
            return (
                Position {
                    lap: u128::from(self.plays - 1),
                    index: self.ends.len() - 1,
                },
                None,
            );
        }
        let offset = now % period;
        let index = self.ends.partition_point(|&end| end * 1_000_000 <= offset);
        let ns = (self.ends[index] * 1_000_000 - offset).div_ceil(self.scale);
        (
            Position { lap, index },
            Some(Duration::from_nanos(ns as u64)),
        )
    }
}

struct Resource<F> {
    source: Source<F>,
    schedule: Schedule,
    working: usize,
    // Reserve the slots at load time, but fill them only during playback.
    // Large sequences keep only frame zero here.
    capacity: usize,
    cache: Mutex<Vec<Option<F>>>,
}

impl<F: Clone> Resource<F> {
    fn cached(&self, index: usize) -> Option<F> {
        self.cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(index)
            .cloned()
            .flatten()
    }
}

pub(super) struct Indexed<F> {
    resource: Arc<Resource<F>>,
    // Only for callers of the older single-cursor Animation::frame API.
    default: Mutex<Option<Playback<F>>>,
}

impl<F: Clone + Send + 'static> Indexed<F> {
    pub(super) fn new(
        source: Source<F>,
        schedule: Schedule,
        working: usize,
        keep: bool,
        first: F,
    ) -> Self {
        let mut cache = vec![None; if keep { source.len } else { 1 }];
        cache[0] = Some(first);
        Self {
            resource: Arc::new(Resource {
                source,
                schedule,
                working,
                capacity: cache.len(),
                cache: Mutex::new(cache),
            }),
            default: Mutex::new(None),
        }
    }

    pub(super) fn other_bytes(&self) -> usize {
        self.resource.source.bytes.len() + self.resource.working
    }

    pub(super) fn held_frames(&self) -> usize {
        self.resource.capacity
    }

    pub(super) fn frame(&self, index: usize) -> F {
        let mut cursor = self.default.lock().unwrap_or_else(|e| e.into_inner());
        let p = cursor.get_or_insert_with(|| Playback::new(self.resource.clone(), Arc::new(|| {})));
        let lap = p.target.lap + u128::from(index < p.target.index);
        p.request(Position { lap, index });
        p.frame()
    }
}

impl<F: Clone + Send + 'static> Animation<F> {
    /// Creates a view-local cursor for an indexed sequence. The callback
    /// posts a redraw to the owning UI thread when a requested frame arrives.
    pub fn playback(&self, ready: impl Fn() + Send + Sync + 'static) -> Option<Playback<F>> {
        let Store::Indexed(indexed) = &self.frames else {
            return None;
        };
        Some(Playback::new(indexed.resource.clone(), Arc::new(ready)))
    }
}

type Notify = Arc<dyn Fn() + Send + Sync>;

/// One view's indexed animation. Dropping or pausing cancels pending work.
/// The native decoder never crosses the worker thread boundary.
pub struct Playback<F> {
    resource: Arc<Resource<F>>,
    notify: Notify,
    worker: Option<Arc<Worker<F>>>,
    target: Position,
    shown: (Position, F),
    failed: bool,
}

impl<F: Clone + Send + 'static> Playback<F> {
    fn new(resource: Arc<Resource<F>>, notify: Notify) -> Self {
        let first = resource.cached(0).expect("indexed first frame");
        Self {
            resource,
            notify,
            worker: None,
            target: Position::default(),
            shown: (Position::default(), first),
            failed: false,
        }
    }

    /// The last complete frame. Drawing never starts or waits for a decode.
    pub fn frame(&self) -> F {
        self.shown.1.clone()
    }

    /// Selects a frame at this view's elapsed visible time. Returns the
    /// time until the next boundary. At the end a late last frame is
    /// delivered by the callback, without polling the timer.
    pub fn advance(&mut self, elapsed: Duration) -> Option<Duration> {
        let (target, next) = self.resource.schedule.at(elapsed);
        self.request(target);
        if self.failed || (next.is_none() && self.shown.0 == target) {
            self.pause();
            return None;
        }
        next
    }

    /// Releases this view's decoder, retaining the displayed frame.
    pub fn pause(&mut self) {
        if let Some(worker) = self.worker.take() {
            worker.stop();
        }
    }

    fn request(&mut self, target: Position) {
        if self.failed {
            return;
        }
        self.target = target;
        let worker = self.worker.get_or_insert_with(|| {
            Arc::new(Worker {
                resource: self.resource.clone(),
                notify: self.notify.clone(),
                state: Mutex::new(Mailbox::default()),
                wake: Condvar::new(),
            })
        });
        let mut state = worker.lock();
        if let Some((at, frame)) = state.ready.take()
            && at.lap == target.lap
            && at > self.shown.0
            && at <= target
        {
            self.shown = (at, frame);
        }
        if state.failed {
            self.failed = true;
            return;
        }
        if self.shown.0 != target
            && let Some(frame) = self.resource.cached(target.index)
        {
            self.shown = (target, frame);
        }
        state.wanted = (self.shown.0 != target).then_some(target);
        state.target = target;
        if worker.next(&state).is_some() {
            if state.running {
                worker.wake.notify_one();
            } else {
                state.running = true;
                drop(state);
                enqueue(worker.clone());
            }
        }
    }
}

impl<F> Drop for Playback<F> {
    fn drop(&mut self) {
        if let Some(worker) = self.worker.take() {
            worker.stop();
        }
    }
}

struct Mailbox<F> {
    target: Position,
    wanted: Option<Position>,
    ready: Option<(Position, F)>,
    running: bool,
    failed: bool,
    stopped: bool,
}

impl<F> Default for Mailbox<F> {
    fn default() -> Self {
        Self {
            target: Position::default(),
            wanted: None,
            ready: None,
            running: false,
            failed: false,
            stopped: false,
        }
    }
}

struct Worker<F> {
    resource: Arc<Resource<F>>,
    notify: Notify,
    state: Mutex<Mailbox<F>>,
    wake: Condvar,
}

impl<F> Worker<F> {
    fn lock(&self) -> MutexGuard<'_, Mailbox<F>> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn stop(&self) {
        self.lock().stopped = true;
        self.wake.notify_one();
    }

    fn next(&self, state: &Mailbox<F>) -> Option<Position> {
        if let Some(wanted) = state.wanted {
            return Some(wanted);
        }
        let cache = self
            .resource
            .cache
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let Position { lap, index } = state.target;
        (index + 1..=(index + AHEAD).min(cache.len() - 1))
            .find(|&i| cache[i].is_none())
            .map(|index| Position { lap, index })
    }
}

// The existing stream budget also admits indexed workers. A queued view
// holds no thread or decoder. Dropping its cursor invalidates its weak job.
pub(super) trait Job: Send + Sync {
    fn bytes(&self) -> usize;
    fn start(self: Arc<Self>);
}

fn enqueue(job: Arc<dyn Job>) {
    let mut usage = USAGE.lock().unwrap_or_else(|e| e.into_inner());
    usage.waiting.retain(|w| w.strong_count() != 0);
    usage.waiting.push_back(Arc::downgrade(&job));
    dispatch(usage);
}

pub(super) fn dispatch(mut usage: MutexGuard<'_, Usage>) {
    while usage.streams < MAX_STREAMS {
        let Some(weak) = usage.waiting.front() else {
            break;
        };
        let Some(job) = weak.upgrade() else {
            usage.waiting.pop_front();
            continue;
        };
        if usage.bytes + job.bytes() > MAX_STREAMING_BYTES {
            break;
        }
        usage.waiting.pop_front();
        usage.bytes += job.bytes();
        usage.streams += 1;
        drop(usage);
        job.start();
        usage = USAGE.lock().unwrap_or_else(|e| e.into_inner());
    }
}

struct Permit(usize);
impl Drop for Permit {
    fn drop(&mut self) {
        release(self.0);
    }
}

impl<F: Clone + Send + 'static> Job for Worker<F> {
    fn bytes(&self) -> usize {
        self.resource.working
    }

    fn start(self: Arc<Self>) {
        let worker = self.clone();
        let permit = Permit(self.bytes());
        if let Err(e) = std::thread::Builder::new()
            .name("nsh-indexed".into())
            .spawn(move || {
                let _permit = permit;
                worker.run();
            })
        {
            self.fail(e.to_string());
        }
    }
}

impl<F: Clone + Send + 'static> Worker<F> {
    fn fail(&self, error: String) {
        let mut state = self.lock();
        if state.stopped {
            return;
        }
        state.failed = true;
        drop(state);
        log::warn!("image: animation stopped: {error}");
        (self.notify)();
    }

    fn run(self: Arc<Self>) {
        let mut decoder = None;
        let source = &self.resource.source;
        let mut read = |index| -> Result<F, String> {
            let d = match &mut decoder {
                Some(d) => d,
                None => decoder.insert(codecs::open_indexed(
                    source.bytes.clone(),
                    source.format,
                    source.longest,
                )?),
            };
            let frame = d.frame_at(index)?;
            Ok((source.convert)(frame.pixels))
        };
        let mut decoded = false;
        loop {
            let next = {
                let mut state = self.lock();
                if state.stopped {
                    return;
                }
                // Yield the decoder after one operation if another view
                // needs a slot. Never hold a native decoder while queued.
                if decoded
                    && !USAGE
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .waiting
                        .is_empty()
                {
                    if state.wanted.is_some() {
                        drop(state);
                        drop(decoder);
                        enqueue(self);
                    } else {
                        state.running = false;
                    }
                    return;
                }
                if let Some(next) = self.next(&state) {
                    next
                } else {
                    let (mut state, wait) = self
                        .wake
                        .wait_timeout(state, Duration::from_millis(100))
                        .unwrap_or_else(|e| e.into_inner());
                    if wait.timed_out() && self.next(&state).is_none() {
                        state.running = false;
                        return;
                    }
                    continue;
                }
            };
            let frame = match self.resource.cached(next.index) {
                Some(frame) => frame,
                None => match read(next.index) {
                    Ok(frame) => frame,
                    Err(e) => return self.fail(e),
                },
            };
            decoded = true;
            let mut state = self.lock();
            if state.stopped {
                return;
            }
            if let Some(slot) = self
                .resource
                .cache
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get_mut(next.index)
            {
                slot.get_or_insert_with(|| frame.clone());
            }
            if let Some(wanted) = state.wanted
                && next.lap == wanted.lap
                && next.index <= wanted.index
            {
                if next == wanted {
                    state.wanted = None;
                }
                let wake = state.ready.is_none();
                state.ready = Some((next, frame));
                drop(state);
                if wake {
                    (self.notify)();
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use super::*;

    #[test]
    fn queued_views_resume_in_order_and_dropped_views_are_skipped() {
        // Hold permits without launching native decoders. Other tests may
        // already own slots, so wait for each grant via the normal queue.
        struct Hold(usize, mpsc::Sender<(usize, Permit)>);
        impl Job for Hold {
            fn bytes(&self) -> usize {
                1
            }
            fn start(self: Arc<Self>) {
                self.1.send((self.0, Permit(1))).unwrap();
            }
        }

        let (tx, rx) = mpsc::channel();
        let jobs: Vec<_> = (0..MAX_STREAMS + 2)
            .map(|i| Arc::new(Hold(i, tx.clone())))
            .collect();
        for job in &jobs[..MAX_STREAMS] {
            enqueue(job.clone());
        }
        let mut permits = Vec::new();
        for _ in 0..MAX_STREAMS {
            permits.push(rx.recv_timeout(Duration::from_secs(10)).unwrap().1);
        }
        enqueue(Arc::new(Hold(99, tx)));
        enqueue(jobs[MAX_STREAMS].clone());
        enqueue(jobs[MAX_STREAMS + 1].clone());
        assert!(rx.try_recv().is_err());
        drop(permits.pop());
        let (first, slot) = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(first, MAX_STREAMS);
        drop(slot);
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(5)).unwrap().0,
            MAX_STREAMS + 1
        );
    }

    #[test]
    fn exact_boundaries_across_many_plays() {
        let mut clock = Schedule {
            scale: 120,
            ends: vec![1000, 3000, 4000],
            plays: 0,
        };
        let at = |ns| clock.at(Duration::from_nanos(ns)).0;
        assert_eq!(at(8_333_333).index, 0);
        assert_eq!(at(8_333_334).index, 1);
        assert_eq!(at(25_000_000).index, 2);
        assert_eq!(at(3_333_333_333), Position { lap: 99, index: 2 });
        assert_eq!(at(3_333_333_334), Position { lap: 100, index: 0 });
        clock.plays = 100;
        assert_eq!(
            clock.at(Duration::from_secs(900)),
            (Position { lap: 99, index: 2 }, None)
        );
    }

    #[test]
    fn independent_views_reuse_completed_frames_and_wake_for_the_end() {
        let data = include_bytes!("fixtures/sequence.avif");
        let mut animation = codecs::avif::decode(data, 0, true, Arc::new)
            .unwrap()
            .animation
            .unwrap();
        let Store::Indexed(indexed) = &mut animation.frames else {
            panic!()
        };
        Arc::get_mut(&mut indexed.resource).unwrap().schedule.plays = 1;
        let (tx, rx) = mpsc::channel();
        let mut early = animation.playback(move || tx.send(()).unwrap()).unwrap();
        let mut late = animation.playback(|| {}).unwrap();
        let first = late.frame();
        // A skipped terminal frame has no next timer to pick it up.
        assert_eq!(early.advance(Duration::from_secs(1)), None);
        assert!(Arc::ptr_eq(&first, &early.frame()));
        rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(early.advance(Duration::from_secs(1)), None);
        let last = early.frame();
        assert_ne!(last, first);
        assert!(Arc::ptr_eq(&first, &late.frame()));
        late.advance(Duration::ZERO);
        late.pause();
        assert!(Arc::ptr_eq(&last, &early.frame()));
        late.advance(Duration::from_millis(175));
        assert!(Arc::ptr_eq(&last, &late.frame()));
        assert!(rx.try_recv().is_err());
    }
}
