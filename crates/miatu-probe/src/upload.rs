//! The `miatu-probe-up` thread: symbolises a window, encodes and compresses
//! it, and delivers it to the sink with the retry rules of the wire contract.

use std::collections::VecDeque;
use std::io::Write;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use flate2::Compression;
use flate2::write::GzEncoder;

use crate::pprof::{self, Window};
use crate::stackmap;
use crate::stats::{Counters, bump};
use crate::symbolize::Symbolizer;

/// The server takes at most 16 MiB after gunzip.
const MAX_PROFILE_BYTES: usize = 16 * 1024 * 1024;
/// Compressed profiles kept for a retry.
const MAX_QUEUED_BYTES: usize = 4 * 1024 * 1024;
const MAX_QUEUED_BATCHES: usize = 16;
const MAX_RETRY_AFTER: Duration = Duration::from_secs(300);

/// What a [`Sink`] did with a profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Delivery {
    /// Taken; the probe forgets the profile.
    Accepted,
    /// Refused for good (bad request, wrong key, too large); the profile is dropped.
    Rejected,
    /// Not taken this time; the profile is kept if memory allows and offered
    /// again after `after`, or after the probe's own backoff when `None`.
    Retry {
        /// The delay the receiver asked for, if it named one.
        after: Option<Duration>,
    },
}

/// Where finished profiles go. The probe calls it from its upload thread only.
pub trait Sink: Send + 'static {
    /// Delivers one gzip-compressed pprof `Profile`, within `timeout`.
    fn deliver(&mut self, profile: &[u8], timeout: Duration) -> Delivery;
}

/// A [`Sink`] that keeps profiles in memory, for tests and for
/// [`crate::profile_for`]. Clones share the same store; it keeps the newest 64.
#[derive(Debug, Clone, Default)]
pub struct MemorySink {
    profiles: Arc<Mutex<VecDeque<Vec<u8>>>>,
}

impl MemorySink {
    const CAPACITY: usize = 64;

    /// An empty store.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Removes and returns the stored profiles, oldest first. Each is a
    /// gzip-compressed pprof `Profile`.
    #[must_use]
    pub fn take(&self) -> Vec<Vec<u8>> {
        self.lock().drain(..).collect()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, VecDeque<Vec<u8>>> {
        // The queue is valid after any panic: recover instead of propagating.
        self.profiles
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl Sink for MemorySink {
    fn deliver(&mut self, profile: &[u8], _timeout: Duration) -> Delivery {
        let mut profiles = self.lock();
        if profiles.len() >= Self::CAPACITY {
            profiles.pop_front();
        }
        profiles.push_back(profile.to_vec());
        Delivery::Accepted
    }
}

/// Profiles waiting for a retry, oldest first, bounded in bytes and count.
#[derive(Debug, Default)]
pub(crate) struct RetryQueue {
    batches: VecDeque<Vec<u8>>,
    bytes: usize,
}

impl RetryQueue {
    /// Queues `batch` and returns how many batches were dropped to make room,
    /// oldest first. A batch larger than the whole budget is itself dropped.
    pub(crate) fn push(&mut self, batch: Vec<u8>) -> u64 {
        if batch.len() > MAX_QUEUED_BYTES {
            return 1;
        }
        self.bytes += batch.len();
        self.batches.push_back(batch);
        let mut dropped = 0;
        while self.bytes > MAX_QUEUED_BYTES || self.batches.len() > MAX_QUEUED_BATCHES {
            match self.batches.pop_front() {
                Some(oldest) => {
                    self.bytes -= oldest.len();
                    dropped += 1;
                }
                None => break,
            }
        }
        dropped
    }

    fn front(&self) -> Option<&[u8]> {
        self.batches.front().map(Vec::as_slice)
    }

    fn pop(&mut self) {
        if let Some(batch) = self.batches.pop_front() {
            self.bytes -= batch.len();
        }
    }

    fn len(&self) -> usize {
        self.batches.len()
    }
}

/// Exponential backoff with jitter; a delay the server named wins.
#[derive(Debug)]
pub(crate) struct Backoff {
    min: Duration,
    max: Duration,
    failures: u32,
    random: u64,
}

impl Backoff {
    pub(crate) fn new(min: Duration, max: Duration, seed: u64) -> Self {
        Self {
            min,
            max: max.max(min),
            failures: 0,
            random: seed | 1,
        }
    }

    pub(crate) fn reset(&mut self) {
        self.failures = 0;
    }

    /// The wait before the next attempt: `retry_after`, at least `min` and at
    /// most five minutes, else `min * 2^failures` capped at `max` and scaled into its upper half.
    pub(crate) fn next(&mut self, retry_after: Option<Duration>) -> Duration {
        let failures = self.failures;
        self.failures = failures.saturating_add(1);
        // Zero names no delay: obeying it would retry in a hot loop.
        if let Some(after) = retry_after.filter(|after| !after.is_zero()) {
            return after.min(MAX_RETRY_AFTER).max(self.min);
        }
        let ceiling = self
            .min
            .checked_mul(1u32.checked_shl(failures).unwrap_or(u32::MAX))
            .unwrap_or(self.max)
            .min(self.max);
        // xorshift64: spreading retries needs variety, not unpredictability.
        self.random ^= self.random << 13;
        self.random ^= self.random >> 7;
        self.random ^= self.random << 17;
        let fraction = 0.5 + (self.random % 1024) as f64 / 2048.0;
        ceiling.mul_f64(fraction)
    }
}

pub(crate) struct Uploader {
    pub(crate) windows: Receiver<Window>,
    pub(crate) sink: Box<dyn Sink>,
    pub(crate) counters: Arc<Counters>,
    pub(crate) request_timeout: Duration,
    pub(crate) flush_timeout: Duration,
    pub(crate) backoff: Backoff,
    /// Says on stderr, once, when the first profile is taken.
    pub(crate) announce_first_delivery: bool,
}

impl Uploader {
    pub(crate) fn run(mut self) {
        let mut symbolizer = Symbolizer::default();
        let mut queue = RetryQueue::default();
        let mut next_attempt = Instant::now();
        let executable = std::env::current_exe()
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_default();

        loop {
            let received = if queue.len() == 0 {
                self.windows
                    .recv()
                    .map_err(|_| RecvTimeoutError::Disconnected)
            } else {
                self.windows
                    .recv_timeout(next_attempt.saturating_duration_since(Instant::now()))
            };
            match received {
                Ok(window) => match encode(&window, &mut symbolizer, &executable) {
                    Some(batch) => bump(&self.counters.batches_dropped, queue.push(batch)),
                    None => bump(&self.counters.batches_dropped, 1),
                },
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
            if Instant::now() >= next_attempt
                && let Some(wait) = self.pump(&mut queue, None)
            {
                next_attempt = later(wait);
            }
        }

        // The probe is stopping: one attempt per batch, oldest first, within
        // the flush budget. Whatever is left is dropped and counted.
        let deadline = later(self.flush_timeout);
        let _: Option<Duration> = self.pump(&mut queue, Some(deadline));
        bump(&self.counters.batches_dropped, queue.len() as u64);
    }

    /// Offers queued batches to the sink, oldest first, until the queue is
    /// empty, the sink asks to retry (returns the wait) or `deadline` passes.
    fn pump(&mut self, queue: &mut RetryQueue, deadline: Option<Instant>) -> Option<Duration> {
        while let Some(batch) = queue.front() {
            let timeout = match deadline {
                Some(deadline) => {
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        return None;
                    }
                    left.min(self.request_timeout)
                }
                None => self.request_timeout,
            };
            match self.sink.deliver(batch, timeout) {
                Delivery::Accepted => {
                    bump(&self.counters.uploads_ok, 1);
                    if self.announce_first_delivery {
                        static LOGGED_FIRST: std::sync::atomic::AtomicBool =
                            std::sync::atomic::AtomicBool::new(false);
                        let stats = self.counters.snapshot();
                        crate::stats::log_once(
                            &LOGGED_FIRST,
                            format_args!(
                                "first profile delivered ({} samples so far, {} dropped)",
                                stats.samples_taken, stats.samples_dropped
                            ),
                        );
                    }
                    self.backoff.reset();
                    queue.pop();
                }
                Delivery::Rejected => {
                    bump(&self.counters.uploads_failed, 1);
                    bump(&self.counters.batches_dropped, 1);
                    queue.pop();
                }
                Delivery::Retry { after } => {
                    bump(&self.counters.uploads_failed, 1);
                    return Some(self.backoff.next(after));
                }
            }
        }
        None
    }
}

/// Window to gzip-compressed pprof; `None` when it would exceed the size the
/// server accepts or compression fails.
fn encode(window: &Window, symbolizer: &mut Symbolizer, executable: &str) -> Option<Vec<u8>> {
    let images = stackmap::images_with_build_ids();
    let profile = pprof::build(
        window,
        |address| symbolizer.resolve(address),
        &images,
        executable,
    );
    symbolizer.release_debug_info();
    let raw = profile.encode();
    if raw.len() > MAX_PROFILE_BYTES {
        return None;
    }
    let mut gzip = GzEncoder::new(
        Vec::with_capacity(raw.len() / 4 + 64),
        Compression::default(),
    );
    gzip.write_all(&raw).ok()?;
    let mut body = gzip.finish().ok()?;
    // The queue limits `len`; spare capacity would be held uncounted.
    body.shrink_to_fit();
    Some(body)
}

/// `now + wait`, or a day from now when that does not fit an `Instant`.
fn later(wait: Duration) -> Instant {
    let now = Instant::now();
    now.checked_add(wait)
        .or_else(|| now.checked_add(Duration::from_secs(86_400)))
        .unwrap_or(now)
}

pub(crate) fn seed() -> u64 {
    let nanos = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |since| since.subsec_nanos());
    u64::from(nanos) ^ (u64::from(std::process::id()) << 32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queue_drops_oldest_first_and_stays_bounded() {
        let mut queue = RetryQueue::default();
        for i in 0..MAX_QUEUED_BATCHES {
            assert_eq!(queue.push(vec![i as u8; 10]), 0);
        }
        assert_eq!(queue.push(vec![99; 10]), 1);
        assert_eq!(queue.len(), MAX_QUEUED_BATCHES);
        assert_eq!(queue.front().unwrap()[0], 1);

        assert_eq!(queue.push(vec![7; MAX_QUEUED_BYTES + 1]), 1);
        assert_eq!(queue.len(), MAX_QUEUED_BATCHES);

        assert_eq!(
            queue.push(vec![8; MAX_QUEUED_BYTES]),
            MAX_QUEUED_BATCHES as u64
        );
        assert_eq!(queue.len(), 1);
        assert_eq!(queue.bytes, MAX_QUEUED_BYTES);
        queue.pop();
        assert_eq!((queue.len(), queue.bytes), (0, 0));
    }

    #[test]
    fn backoff_doubles_within_bounds_and_obeys_retry_after() {
        let min = Duration::from_secs(1);
        let max = Duration::from_secs(60);
        let mut backoff = Backoff::new(min, max, 42);
        for failures in 0..40u32 {
            let ceiling = min
                .saturating_mul(1u32.checked_shl(failures).unwrap_or(u32::MAX))
                .min(max);
            let wait = backoff.next(None);
            assert!(
                wait >= ceiling / 2 && wait <= ceiling,
                "{failures}: {wait:?}"
            );
        }
        assert_eq!(
            backoff.next(Some(Duration::from_secs(7))),
            Duration::from_secs(7)
        );
        assert_eq!(
            backoff.next(Some(Duration::from_secs(9999))),
            MAX_RETRY_AFTER
        );
        backoff.reset();
        assert!(backoff.next(None) <= min);
    }

    #[test]
    fn a_retry_after_of_zero_still_backs_off() {
        let min = Duration::from_secs(1);
        let mut backoff = Backoff::new(min, Duration::from_secs(60), 42);
        for failures in 0..6u32 {
            let wait = backoff.next(Some(Duration::ZERO));
            assert!(wait >= min * 2u32.pow(failures) / 2, "{failures}: {wait:?}");
        }
        assert_eq!(backoff.next(Some(Duration::from_millis(1))), min);
    }

    #[test]
    fn memory_sink_keeps_the_newest() {
        let mut sink = MemorySink::new();
        let reader = sink.clone();
        for i in 0..=MemorySink::CAPACITY {
            assert_eq!(sink.deliver(&[i as u8], Duration::ZERO), Delivery::Accepted);
        }
        let stored = reader.take();
        assert_eq!(stored.len(), MemorySink::CAPACITY);
        assert_eq!(stored[0], [1]);
        assert!(reader.take().is_empty());
    }
}
