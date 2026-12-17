use std::fmt;
use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// Counters of one probe, as of the call to [`crate::Probe::stats`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Stats {
    /// Samples the signal handler recorded.
    pub samples_taken: u64,
    /// Samples lost: sample buffer full, or the window held too many distinct stacks.
    pub samples_dropped: u64,
    /// Recorded samples that are the program counter alone because the
    /// interrupted stack pointer was in no known stack.
    pub samples_without_stack: u64,
    /// Recorded samples cut at 512 frames.
    pub stacks_truncated: u64,
    /// Profiles the sink accepted.
    pub uploads_ok: u64,
    /// Upload attempts the sink refused or that did not get through.
    pub uploads_failed: u64,
    /// Profiles given up on: refused, too large, queue full, or still queued at stop.
    pub batches_dropped: u64,
    /// Probe threads that ended in a panic (seen when the probe stops).
    pub thread_panics: u64,
    /// 1 when the sampler refused to start for this probe (another profiler
    /// owns `SIGPROF` or the timer, a probe is already running, emulation).
    pub starts_refused: u64,
}

#[derive(Debug, Default)]
pub(crate) struct Counters {
    pub(crate) taken: AtomicU64,
    pub(crate) buffer_full: AtomicU64,
    pub(crate) window_full: AtomicU64,
    pub(crate) pc_only: AtomicU64,
    pub(crate) depth_capped: AtomicU64,
    pub(crate) uploads_ok: AtomicU64,
    pub(crate) uploads_failed: AtomicU64,
    pub(crate) batches_dropped: AtomicU64,
    pub(crate) thread_panics: AtomicU64,
    pub(crate) starts_refused: AtomicU64,
}

impl Counters {
    pub(crate) fn snapshot(&self) -> Stats {
        let load = |counter: &AtomicU64| counter.load(Ordering::Relaxed);
        Stats {
            samples_taken: load(&self.taken),
            samples_dropped: load(&self.buffer_full) + load(&self.window_full),
            samples_without_stack: load(&self.pc_only),
            stacks_truncated: load(&self.depth_capped),
            uploads_ok: load(&self.uploads_ok),
            uploads_failed: load(&self.uploads_failed),
            batches_dropped: load(&self.batches_dropped),
            thread_panics: load(&self.thread_panics),
            starts_refused: load(&self.starts_refused),
        }
    }
}

pub(crate) fn bump(counter: &AtomicU64, by: u64) {
    counter.fetch_add(by, Ordering::Relaxed);
}

static QUIET: AtomicBool = AtomicBool::new(false);

pub(crate) fn set_quiet(quiet: bool) {
    QUIET.store(quiet, Ordering::Relaxed);
}

/// Prints `message` to stderr the first time `seen` is used, never again.
pub(crate) fn log_once(seen: &AtomicBool, message: fmt::Arguments<'_>) {
    if seen.swap(true, Ordering::Relaxed) || QUIET.load(Ordering::Relaxed) {
        return;
    }
    // A closed stderr must not take the application down (`eprintln!` would
    // panic), so a failed write is dropped on purpose.
    writeln!(std::io::stderr(), "miatu-probe: {message}").ok();
}
