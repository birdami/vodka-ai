//! What the engine creates during play is compiled at once (`docs/PC_RENDER.md`, "Pipelines before play").
//!
//! The engine creates nearly all of its pipelines while it starts. One it creates later it is about to draw with: it leaves the draws out until its own
//! thread has the object, some frames at the most, and then a draw stood still until the driver had compiled it, one pipeline after the other. So these
//! go to the threads that make pipelines when they are created, all at the same time.
use std::sync::{Arc, Condvar, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

/// `0`: a pipeline the engine creates during play is compiled when a draw wants it, like any other.
const ASKED: &str = "LARP_PC_PIPELINES_SOON";
/// `1`, to try: the engine's call that creates one during play lasts until it is compiled. The engine leaves out what it draws with it meanwhile, as it does
/// where the driver compiles in that call. Not proven for what it draws once and keeps, so it is off.
const STAYS: &str = "LARP_PC_PIPELINES_IN_CALL";

/// With more than this in one stretch the engine loads: it creates thousands then, and draws with few of them.
const MOST: usize = 64;
const STRETCH: Duration = Duration::from_secs(1);

pub(super) fn on() -> bool {
    !std::env::var(ASKED).is_ok_and(|v| v.trim() == "0")
}

fn in_call() -> bool {
    std::env::var(STAYS).is_ok_and(|v| v.trim() == "1")
}

enum Mode {
    Disabled,
    Async,
    InCall(Box<dyn Fn(&[u8]) + Send + Sync>),
}

#[derive(Default)]
pub(super) struct Soon {
    mode: OnceLock<Mode>,
    of: Mutex<Of>,
    told: Condvar,
}

#[derive(Default)]
struct Of {
    /// When this stretch began, how many were created in it, and whether there were too many in it or the one before.
    since: Option<Instant>,
    count: usize,
    loads: bool,
    waiting: Vec<Arc<[u8]>>,
}

impl Of {
    /// One is created. Whether it is during play.
    fn one(&mut self, now: Instant) -> bool {
        let over = self.since.map(|since| now.saturating_duration_since(since)).filter(|&t| t < STRETCH);
        if over.is_none() {
            // (The first of all are the start's. Behind a stretch with too many comes one that is waited out, unless there was a pause.)
            let paused = self.since.is_some_and(|since| now.saturating_duration_since(since) >= 2 * STRETCH);
            self.loads = !paused && (self.since.is_none() || self.count > MOST);
            (self.since, self.count) = (Some(now), 0);
        }
        self.count += 1;
        if self.count > MOST {
            self.loads = true;
            self.waiting.clear();
        }
        !self.loads
    }
}

impl Soon {
    /// Select one consumer before installing the device hooks. Only Async needs a worker.
    pub(super) fn install(&self, collect_only: bool, wait: impl Fn(&[u8]) + Send + Sync + 'static) -> bool {
        self.configure(on(), collect_only, in_call(), wait)
    }

    fn configure(&self, enabled: bool, collect_only: bool, in_call: bool, wait: impl Fn(&[u8]) + Send + Sync + 'static) -> bool {
        let mode = if !enabled || collect_only {
            Mode::Disabled
        } else if in_call {
            tracing::info!("PC renderer: the engine's call that creates a pipeline during play lasts until it is compiled (LARP_PC_PIPELINES_IN_CALL)");
            Mode::InCall(Box::new(wait))
        } else {
            Mode::Async
        };
        let worker = matches!(mode, Mode::Async);
        assert!(self.mode.set(mode).is_ok(), "SOON already installed");
        worker
    }

    pub(super) fn created(&self, words: &Arc<[u8]>, clock: impl FnOnce() -> Instant) {
        let Some(mode) = self.mode.get().filter(|mode| !matches!(mode, Mode::Disabled)) else { return };
        let mut of = self.of.lock().unwrap_or_else(PoisonError::into_inner);
        if !of.one(clock()) {
            return;
        }
        if let Mode::InCall(wait) = mode {
            drop(of);
            wait(words);
        } else {
            of.waiting.push(words.clone());
            drop(of);
            self.told.notify_one();
        }
    }

    /// Those created since the last call; waits for one.
    pub(super) fn next(&self) -> Vec<Arc<[u8]>> {
        let of = self.of.lock().unwrap_or_else(PoisonError::into_inner);
        let mut of = self.told.wait_while(of, |of| of.waiting.is_empty()).unwrap_or_else(PoisonError::into_inner);
        std::mem::take(&mut of.waiting)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_created_during_play_is_told_from_what_a_start_creates() {
        let (mut of, start) = (Of::default(), Instant::now());
        let at = |ms: u64| start + Duration::from_millis(ms);
        // A start: thousands, for some seconds.
        assert!((0..4000).all(|ms| !of.one(at(ms))));
        // What comes right behind belongs to it; later ones do not, and there may be some at once.
        assert!(!of.one(at(4100)));
        assert!((0..10).all(|n| of.one(at(9000 + n))));
        assert!(of.one(at(10_500)) && of.one(at(11_600)));
        // The world is loaded anew: the first few cannot be told from the others, and what still waits of them is dropped.
        let soon = (0..3000).filter(|n| of.one(at(60_000 + n))).count();
        assert_eq!(soon, MOST);
        assert!(of.waiting.is_empty() && of.one(at(90_000)));
    }

    #[test]
    fn a_collector_keeps_the_list_without_starting_early_compilation() {
        use super::super::{met::Met, pack::tests::pack};
        let there = Arc::new(pack("early", &[(7, 3, 0, Vec::new(), Vec::new())]));
        for early in [false, true] {
            let met = Met::new(there.clone(), true, early);
            if early {
                assert!(met.soon.configure(true, false, false, |_| ()));
            }
            let words: Arc<[u8]> = vec![1, 2].into();
            met.soon.of.lock().unwrap().since = Some(Instant::now() - 3 * STRETCH);
            met.pipeline(&words);
            assert_eq!(met.created(), 1);
            assert_eq!(Arc::strong_count(&words), if early { 3 } else { 2 });
            assert_eq!(met.soon.of.lock().unwrap().waiting.len(), usize::from(early));
        }
    }

    #[test]
    fn whoever_waits_gets_all_that_came() {
        let soon = Soon::default();
        let words: Arc<[u8]> = vec![1u8, 2].into();
        let start = Instant::now();
        assert!(soon.configure(true, false, false, |_| unreachable!()));
        soon.created(&words, || start);
        assert!(soon.of.lock().unwrap().waiting.is_empty());
        std::thread::scope(|s| {
            let got = s.spawn(|| soon.next());
            soon.created(&words, || start + 3 * STRETCH);
            let batch = got.join().unwrap();
            assert_eq!(batch.len(), 1);
            assert!(Arc::ptr_eq(&batch[0], &words));
        });
    }

    #[test]
    fn disabled_and_collection_only_skip_the_producer_even_with_in_call() {
        let words: Arc<[u8]> = vec![1, 5].into();
        for (enabled, collect_only) in [(false, false), (true, true)] {
            for in_call in [true, false] {
                let soon = Soon::default();
                assert!(!soon.configure(enabled, collect_only, in_call, |_| unreachable!()));
                let start = Instant::now();
                for second in 0..=600 {
                    soon.created(&words, || start + STRETCH * second);
                }
                let of = soon.of.lock().unwrap();
                assert!(of.since.is_none() && of.waiting.is_empty());
                assert_eq!(Arc::strong_count(&words), 1);
            }
        }
    }

    #[test]
    fn a_creation_goes_to_only_one_consumer_and_a_burst_discards_pending_words() {
        use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
        let words: Arc<[u8]> = vec![1, 5, 7, 0, 0, 0, 0, 0, 0, 0, 0].into();
        let start = Instant::now();
        for in_call in [true, false] {
            let soon = Soon::default();
            let called = Arc::new(AtomicUsize::new(0));
            let count = called.clone();
            assert_eq!(soon.configure(true, false, in_call, move |bytes| {
                assert!(super::super::created::pipeline(bytes).is_ok());
                count.fetch_add(1, Relaxed);
            }), !in_call);
            soon.created(&words, || start);
            for n in 1..=MOST {
                soon.created(&words, || start + 2 * STRETCH);
                assert_eq!(called.load(Relaxed), if in_call { n } else { 0 });
                assert_eq!(soon.of.lock().unwrap().waiting.len(), if in_call { 0 } else { n });
            }
            soon.created(&words, || start + 2 * STRETCH);
            assert!(soon.of.lock().unwrap().waiting.is_empty());
            assert_eq!(Arc::strong_count(&words), 1);
            assert_eq!(called.load(Relaxed), if in_call { MOST } else { 0 });
        }
    }
}
