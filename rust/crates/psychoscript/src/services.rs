//! The clock and random numbers a run reads, which its host provides: `Date` and `console.time` read a
//! [`ClockService`], and `Math.random()` a [`RandomService`] or the run's own generator, seeded at random unless
//! [`ProgramOptions::random_seed`](crate::ProgramOptions::random_seed) seeds it. Live by default; a test fixes or
//! steps them for runs that repeat exactly.

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

/// What a run's `Date` and `console.time` read the current time from, in milliseconds since the Unix epoch. Given
/// with [`Runtime::clock`](crate::Runtime::clock) or [`ProgramOptions::clock`](crate::ProgramOptions::clock); a
/// resumed run reads the runtime's.
pub trait ClockService: Send + Sync {
    fn now_ms(&self) -> i64;
}

impl fmt::Debug for dyn ClockService {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ClockService")
    }
}

/// The system clock, which a run reads by default.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LiveClock;

impl ClockService for LiveClock {
    fn now_ms(&self) -> i64 {
        crate::time::SystemTime::now()
            .duration_since(crate::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0)
    }
}

/// A clock that always reads the same time.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FixedClock(pub i64);

impl ClockService for FixedClock {
    fn now_ms(&self) -> i64 {
        self.0
    }
}

/// A clock that moves only when the host moves it, with [`TestClock::set`] or [`TestClock::adjust`]: from a host
/// function, between awaits, or from another thread. A clone is the same clock.
#[derive(Clone, Debug)]
pub struct TestClock {
    now: Arc<AtomicI64>,
}

impl TestClock {
    /// A clock reading `start_ms`.
    pub fn new(start_ms: i64) -> Self {
        Self {
            now: Arc::new(AtomicI64::new(start_ms)),
        }
    }

    /// Sets the time it reads.
    pub fn set(&self, ms: i64) {
        self.now.store(ms, Ordering::Relaxed);
    }

    /// Moves the time it reads by `delta_ms`, back when negative.
    pub fn adjust(&self, delta_ms: i64) {
        self.now.fetch_add(delta_ms, Ordering::Relaxed);
    }
}

impl ClockService for TestClock {
    fn now_ms(&self) -> i64 {
        self.now.load(Ordering::Relaxed)
    }
}

/// What a run's `Math.random()` reads instead of its own generator: a number in `[0, 1)` each call. Given with
/// [`Runtime::random`](crate::Runtime::random) or [`ProgramOptions::random`](crate::ProgramOptions::random); a
/// resumed run reads the runtime's.
pub trait RandomService: Send + Sync {
    fn next_f64(&self) -> f64;
}

impl fmt::Debug for dyn RandomService {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("RandomService")
    }
}

/// What `Math.random()` reads, as a program's options choose it.
#[derive(Clone, Debug)]
pub(crate) enum Random {
    /// The run's own generator, from this seed.
    Seed(u64),
    Service(Arc<dyn RandomService>),
}

/// The state of the run's own generator (xorshift64, never 0) for a seed: one SplitMix64 step, so nearby seeds start
/// far apart.
pub(crate) fn seeded(seed: u64) -> u64 {
    let mut z = seed.wrapping_add(0x9e37_79b9_7f4a_7c15);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    (z ^ (z >> 31)) | 1
}
