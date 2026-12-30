//! Collects [Notify](notify)'s events into batches, for programs that do something when files change.
//!
//! [`batches`] gives an event handler for any watcher, and the other end, where the program takes one batch after
//! the other. A batch begins with a change, and ends when nothing has happened for a while, or when it has
//! taken too long. While the program works on a batch, the next one collects.
//!
//! The handler never waits, so that the system's own queue doesn't overflow. Only the last event of each kind is
//! kept for the same paths, so memory depends on how many files change, not on how often.
//!
//! This doesn't try to say what happened in the end, as `notify-debouncer-full` does. The events are the
//! backend's own, in their order.

use notify::{Error, Event, EventHandler, EventKind, Result, event::Flag};
use std::{
    collections::{HashMap, VecDeque},
    path::PathBuf,
    sync::{Arc, Condvar, Mutex, MutexGuard},
    time::{Duration, Instant},
};

/// When a batch is complete.
#[derive(Clone, Copy, Debug)]
pub struct Timing {
    /// After nothing has happened for this long.
    pub quiet: Duration,
    /// At the latest, counted from its first event.
    pub longest: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            quiet: Duration::from_millis(50),
            longest: Duration::from_secs(1),
        }
    }
}

/// What happened since the batch before.
#[derive(Debug, Default)]
pub struct Batch {
    /// In order, but if something happened several times, only the last time.
    pub events: Vec<Event>,
    /// Where events were lost, so that it has to be read again.
    pub rescan: Rescan,
    pub errors: Vec<Error>,
}

/// Where to look again.
#[derive(Debug, Default, PartialEq, Eq)]
pub enum Rescan {
    #[default]
    Nothing,
    /// At these paths, and everything below them.
    Below(Vec<PathBuf>),
    Everything,
}

impl Rescan {
    fn add(&mut self, mut paths: Vec<PathBuf>) {
        match self {
            Self::Everything => return,
            _ if paths.is_empty() => {
                *self = Self::Everything;
                return;
            }
            Self::Below(known) => paths.append(known),
            Self::Nothing => {}
        }
        paths.sort();
        paths.dedup_by(|path, above| path.starts_with(above));
        *self = Self::Below(paths);
    }
}

#[derive(Default)]
struct Collected {
    /// None for those that came again later.
    events: VecDeque<Option<Event>>,
    replaced: usize,
    latest: HashMap<(EventKind, Vec<PathBuf>), usize>,
    rescan: Rescan,
    errors: Vec<Error>,
    /// The first and the last event.
    times: Option<(Instant, Instant)>,
    is_closed: bool,
}

type Shared = Arc<(Mutex<Collected>, Condvar)>;

/// Give this to a watcher.
pub struct Handler(Shared);

/// Takes the batches. The iterator ends when the watcher is dropped.
pub struct Batches {
    shared: Shared,
    timing: Timing,
}

/// The two ends.
pub fn batches(timing: Timing) -> (Handler, Batches) {
    let shared = Shared::default();
    let handler = Handler(shared.clone());
    (handler, Batches { shared, timing })
}

impl Collected {
    fn push(&mut self, event: Event) {
        // The number that pairs the two halves of a rename is part of what happened.
        if event.tracker().is_none() {
            let key = (event.kind, event.paths.clone());
            if let Some(index) = self.latest.insert(key, self.events.len()) {
                self.events[index] = None;
                self.replaced += 1;
            }
        }
        self.events.push_back(Some(event));
        if self.replaced > 64 && self.replaced > self.events.len() / 2 {
            self.replaced = 0;
            self.latest.clear();
            for event in std::mem::take(&mut self.events).into_iter().flatten() {
                self.push(event);
            }
        }
    }
}

impl EventHandler for Handler {
    fn handle_event(&mut self, event: Result<Event>) {
        let (collected, changed) = &*self.0;
        let mut collected = collected.lock().unwrap();
        let now = Instant::now();
        let is_first = collected.times.is_none();
        let first = collected.times.map_or(now, |(first, _)| first);
        collected.times = Some((first, now));
        match event {
            Ok(event) if event.flag() == Some(Flag::Rescan) => collected.rescan.add(event.paths),
            Ok(event) => collected.push(event),
            Err(error) => collected.errors.push(error),
        }
        // Later ones only make it wait longer, which it finds out by itself.
        if is_first {
            changed.notify_one();
        }
    }
}

impl Drop for Handler {
    fn drop(&mut self) {
        let (collected, changed) = &*self.0;
        if let Ok(mut collected) = collected.lock() {
            collected.is_closed = true;
        }
        changed.notify_one();
    }
}

impl Batches {
    /// Waits for the next batch. None if there won't be one, as the watcher is gone.
    pub fn next_batch(&self) -> Option<Batch> {
        self.wait(None)
    }

    /// The same, but gives up when nothing has begun until then. If a batch has begun, it's completed.
    pub fn next_batch_before(&self, deadline: Instant) -> Option<Batch> {
        self.wait(Some(deadline))
    }

    fn wait(&self, deadline: Option<Instant>) -> Option<Batch> {
        let (collected, changed) = &*self.shared;
        let mut collected: MutexGuard<Collected> = collected.lock().unwrap();
        loop {
            let now = Instant::now();
            let Some((first, last)) = collected.times else {
                if collected.is_closed {
                    return None;
                }
                collected = match deadline.map(|deadline| deadline.checked_duration_since(now)) {
                    None => changed.wait(collected).unwrap(),
                    Some(Some(left)) if !left.is_zero() => {
                        changed.wait_timeout(collected, left).unwrap().0
                    }
                    Some(_) => return None,
                };
                continue;
            };
            let end = (last + self.timing.quiet).min(first + self.timing.longest);
            match end.checked_duration_since(now) {
                Some(left) if !left.is_zero() && !collected.is_closed => {
                    collected = changed.wait_timeout(collected, left).unwrap().0;
                }
                _ => {
                    let is_closed = collected.is_closed;
                    let done = std::mem::take(&mut *collected);
                    collected.is_closed = is_closed;
                    return Some(Batch {
                        events: done.events.into_iter().flatten().collect(),
                        rescan: done.rescan,
                        errors: done.errors,
                    });
                }
            }
        }
    }
}

impl Iterator for Batches {
    type Item = Batch;

    fn next(&mut self) -> Option<Batch> {
        self.next_batch()
    }
}
