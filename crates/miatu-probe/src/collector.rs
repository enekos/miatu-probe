//! The `miatu-probe` thread: empties the sample buffer, counts identical
//! stacks, and hands a window to the uploader every period. It never blocks on
//! symbolisation or the network, so the buffer keeps draining while those run.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender};
use std::time::{Duration, Instant, SystemTime};

use crate::pprof::{Stack, Window};
use crate::ring::{self, MAX_DEPTH};
use crate::sampler::{self, Clock, Sampler};
use crate::stackmap;
use crate::stats::{Counters, bump};

/// Frame words one window may hold across its distinct stacks (4 MiB).
const MAX_WINDOW_WORDS: usize = 512 * 1024;
const MAX_WINDOW_STACKS: usize = 50_000;
const STACK_MAP_INTERVAL: Duration = Duration::from_secs(1);
const STACK_MAP_MIN_INTERVAL: Duration = Duration::from_millis(100);
/// How far above the configured period a measured one is still believed.
const MAX_PERIOD_STRETCH: u64 = 64;
/// Shortest wait between drains of the sample buffer.
const MIN_TICK: Duration = Duration::from_millis(5);
/// How often wall-clock mode looks for threads that started or ended.
const THREAD_REFRESH_INTERVAL: Duration = Duration::from_millis(100);

/// Nanoseconds of CPU one sample of a window stands for.
///
/// The timer is asked for one tick per `nominal` nanoseconds of process CPU
/// time, but kernels deliver fewer: macOS falls behind as the rate goes up,
/// and Linux cannot tick faster than its scheduler. Counting each sample as
/// `nominal` would under-report, so the window's measured CPU time is spread
/// over the ticks it actually got. Never below `nominal` (the timer cannot
/// run fast), and capped so that a window with almost no ticks is not blown
/// up into one enormous sample.
/// The wait between drains: `base`, shortened in wall-clock mode so that
/// `threads` timers ticking at `hz` fill at most half the sample buffer
/// between two drains. Every timed thread ticks, idle or not, so a process
/// with a hundred threads at 99 Hz fills the buffer in about 40 ms.
pub(crate) fn drain_interval(base: Duration, clock: Clock, threads: usize, hz: u32) -> Duration {
    let per_second = threads.saturating_mul(usize::try_from(hz).unwrap_or(usize::MAX));
    if clock == Clock::Cpu || per_second == 0 {
        return base;
    }
    let budget = u64::try_from(ring::SLOTS / 2).unwrap_or(u64::MAX);
    let per_second = u64::try_from(per_second).unwrap_or(u64::MAX);
    let micros = budget.saturating_mul(1_000_000) / per_second;
    Duration::from_micros(micros).clamp(MIN_TICK, base.max(MIN_TICK))
}

pub(crate) fn effective_period(nominal: u64, cpu_nanos: Option<u64>, ticks: u64) -> u64 {
    match cpu_nanos {
        Some(cpu_nanos) if ticks > 0 => {
            (cpu_nanos / ticks).clamp(nominal, nominal.saturating_mul(MAX_PERIOD_STRETCH))
        }
        _ => nominal,
    }
}

/// Distinct stacks of a window, per operation label (0: none).
#[derive(Debug, Default)]
pub(crate) struct Aggregator {
    stacks: HashMap<u64, HashMap<Box<[usize]>, u64>>,
    distinct: usize,
    words: usize,
}

impl Aggregator {
    /// Counts one sample; `false` when the window is full and the stack is new.
    pub(crate) fn add(&mut self, frames: &[usize], operation: u64) -> bool {
        let full =
            self.distinct >= MAX_WINDOW_STACKS || self.words + frames.len() > MAX_WINDOW_WORDS;
        let stacks = self.stacks.entry(operation).or_default();
        if let Some(count) = stacks.get_mut(frames) {
            *count += 1;
            return true;
        }
        if full {
            return false;
        }
        self.words += frames.len();
        self.distinct += 1;
        stacks.insert(frames.into(), 1);
        true
    }

    pub(crate) fn take(&mut self) -> Vec<Stack> {
        self.words = 0;
        self.distinct = 0;
        self.stacks
            .drain()
            .flat_map(|(operation, stacks)| {
                stacks.into_iter().map(move |(frames, count)| Stack {
                    frames,
                    operation,
                    count,
                })
            })
            .collect()
    }
}

pub(crate) struct Collector {
    pub(crate) sampler: Sampler,
    pub(crate) stop: Receiver<()>,
    pub(crate) windows: SyncSender<Window>,
    pub(crate) counters: Arc<Counters>,
    pub(crate) period: Duration,
    pub(crate) period_nanos: u64,
    pub(crate) clock: Clock,
    pub(crate) hz: u32,
    pub(crate) tick: Duration,
    pub(crate) keep_empty_windows: bool,
}

impl Collector {
    pub(crate) fn run(mut self) {
        let mut aggregator = Aggregator::default();
        let mut scratch = Vec::with_capacity(MAX_DEPTH);
        let mut window_start = (SystemTime::now(), Instant::now());
        let mut window_cpu = sampler::process_cpu_nanos();
        let mut window_ticks = 0;
        let mut stack_map_read = Instant::now();
        let mut threads_read = Instant::now();

        loop {
            // A message and a dropped sender both mean "stop".
            let stopping = !matches!(
                self.stop.recv_timeout(drain_interval(
                    self.tick,
                    self.clock,
                    self.sampler.timed_threads(),
                    self.hz,
                )),
                Err(RecvTimeoutError::Timeout)
            );
            if stopping {
                self.sampler.halt();
            }

            let mut overflow = 0;
            self.sampler.drain(&mut scratch, |frames, operation| {
                if !aggregator.add(frames, operation) {
                    overflow += 1;
                }
            });
            bump(&self.counters.window_full, overflow);
            let ticks = self.publish_counts();

            let elapsed = window_start.1.elapsed();
            if stopping || elapsed >= self.period {
                let stacks = aggregator.take();
                let cpu = sampler::process_cpu_nanos();
                let used = cpu
                    .zip(window_cpu)
                    .map(|(now, then)| now.saturating_sub(then));
                // A wall-clock tick is exactly one period of one thread's time.
                let period_nanos = match self.clock {
                    Clock::Cpu => effective_period(
                        self.period_nanos,
                        used,
                        ticks.saturating_sub(window_ticks),
                    ),
                    Clock::Wall => self.period_nanos,
                };
                window_cpu = cpu;
                window_ticks = ticks;
                if !stacks.is_empty() || self.keep_empty_windows {
                    let window = Window {
                        start: window_start.0,
                        duration: elapsed,
                        period_nanos,
                        clock: self.clock,
                        stacks,
                    };
                    // Never wait for the uploader: a full queue costs this window.
                    if self.windows.try_send(window).is_err() {
                        bump(&self.counters.batches_dropped, 1);
                    }
                }
                window_start = (SystemTime::now(), Instant::now());
            }
            if stopping {
                return;
            }
            if threads_read.elapsed() >= THREAD_REFRESH_INTERVAL {
                self.sampler.refresh_threads();
                threads_read = Instant::now();
            }

            let age = stack_map_read.elapsed();
            let missed = self.sampler.take_stack_miss();
            if age >= STACK_MAP_INTERVAL || (missed && age >= STACK_MAP_MIN_INTERVAL) {
                // An unreadable map keeps the previous snapshot; samples on
                // stacks it lacks are recorded without frames and counted.
                let _: Option<usize> = stackmap::refresh();
                stack_map_read = Instant::now();
            }
        }
    }

    /// Copies the handler's counters out; returns the ticks seen so far,
    /// recorded or not.
    fn publish_counts(&self) -> u64 {
        use std::sync::atomic::Ordering::Relaxed;
        let counts = self.sampler.counts();
        self.counters.taken.store(counts.taken, Relaxed);
        self.counters.buffer_full.store(counts.dropped, Relaxed);
        self.counters.pc_only.store(counts.pc_only, Relaxed);
        self.counters
            .depth_capped
            .store(counts.depth_capped, Relaxed);
        counts.taken + counts.dropped
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wall_clock_drains_often_enough_for_its_threads() {
        let base = Duration::from_millis(100);
        assert_eq!(drain_interval(base, Clock::Cpu, 500, 99), base);
        assert_eq!(drain_interval(base, Clock::Wall, 0, 99), base);
        assert_eq!(drain_interval(base, Clock::Wall, 2, 99), base);
        for threads in [10, 50, 120, 300, 512] {
            let tick = drain_interval(base, Clock::Wall, threads, 99);
            assert!(tick >= MIN_TICK && tick <= base, "{threads}: {tick:?}");
            let per_tick = tick.as_secs_f64() * threads as f64 * 99.0;
            assert!(
                per_tick <= (ring::SLOTS / 2) as f64 + 1.0,
                "{threads}: {per_tick}"
            );
        }
        assert_eq!(drain_interval(base, Clock::Wall, 512, 1000), MIN_TICK);
    }

    #[test]
    fn period_follows_measured_cpu_time_within_limits() {
        let nominal = 10_000_000;
        assert_eq!(effective_period(nominal, None, 50), nominal);
        assert_eq!(effective_period(nominal, Some(1_000_000_000), 0), nominal);
        assert_eq!(effective_period(nominal, Some(1_000_000_000), 100), nominal);
        assert_eq!(
            effective_period(nominal, Some(1_000_000_000), 80),
            12_500_000
        );
        assert_eq!(effective_period(nominal, Some(1_000_000_000), 200), nominal);
        assert_eq!(
            effective_period(nominal, Some(u64::MAX), 1),
            nominal * MAX_PERIOD_STRETCH
        );
    }

    #[test]
    fn identical_stacks_are_counted_together() {
        let mut aggregator = Aggregator::default();
        assert!(aggregator.add(&[1, 2, 3], 0));
        assert!(aggregator.add(&[1, 2, 3], 0));
        assert!(aggregator.add(&[1, 2], 0));
        assert!(aggregator.add(&[1, 2], 7));
        let mut stacks: Vec<(u64, Vec<usize>, u64)> = aggregator
            .take()
            .into_iter()
            .map(|s| (s.operation, s.frames.into_vec(), s.count))
            .collect();
        stacks.sort();
        assert_eq!(
            stacks,
            vec![
                (0, vec![1, 2], 1),
                (0, vec![1, 2, 3], 2),
                (7, vec![1, 2], 1)
            ]
        );
        assert!(aggregator.take().is_empty());
    }

    #[test]
    fn a_full_window_refuses_new_stacks_but_still_counts_known_ones() {
        let mut aggregator = Aggregator::default();
        let deep = vec![7usize; MAX_DEPTH];
        let mut accepted = 0usize;
        for i in 0..MAX_WINDOW_WORDS {
            let mut stack = deep.clone();
            stack[0] = i;
            if !aggregator.add(&stack, 0) {
                break;
            }
            accepted += 1;
        }
        assert_eq!(accepted, MAX_WINDOW_WORDS / MAX_DEPTH);
        let mut known = deep.clone();
        known[0] = 0;
        assert!(aggregator.add(&known, 0));
        assert!(!aggregator.add(&[usize::MAX], 0));
        assert_eq!(aggregator.take().len(), accepted);
        assert!(aggregator.add(&[usize::MAX], 0));
    }
}
