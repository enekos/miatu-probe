//! Safety under churn: threads that start and exit while the sampler runs at
//! its highest rate, and the probe started and stopped over and over.
#![allow(
    unsafe_code,
    reason = "installs a foreign SIGPROF handler and queries the disposition"
)]

mod support;

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use miatu_probe::{Config, Disabled, MemorySink};
use support::{pprof, workload};

static ONE_PROBE: Mutex<()> = Mutex::new(());

fn config() -> Config {
    Config::new()
        .hz(999)
        .period(Duration::from_millis(250))
        .quiet(true)
}

/// Sets the flag when dropped, so that a failed assertion inside a thread
/// scope still ends the load threads instead of leaving the scope waiting.
struct StopOnDrop<'a>(&'a AtomicBool);

impl Drop for StopOnDrop<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

#[inline(never)]
fn recurse(depth: u32, state: u64) -> u64 {
    if depth == 0 {
        workload::round(state)
    } else {
        std::hint::black_box(recurse(depth - 1, state).wrapping_add(1))
    }
}

/// Spawns short-lived threads (some with deep stacks) from `spawners` threads
/// until `stop` is set; returns how many it ran.
fn churn_threads(spawners: usize, stop: &AtomicBool) -> u64 {
    let spawned = AtomicU64::new(0);
    std::thread::scope(|scope| {
        for spawner in 0..spawners {
            let spawned = &spawned;
            scope.spawn(move || {
                let mut n = 0u32;
                while !stop.load(Ordering::Relaxed) {
                    let depth = if n.is_multiple_of(16) { 700 } else { n % 40 };
                    let batch: Vec<_> = (0..4)
                        .map(|i| {
                            std::thread::Builder::new()
                                .stack_size(256 * 1024)
                                .spawn(move || recurse(depth, u64::from(n) + i + spawner as u64))
                                .expect("spawn")
                        })
                        .collect();
                    for thread in batch {
                        thread.join().expect("short-lived thread panicked");
                    }
                    spawned.fetch_add(4, Ordering::Relaxed);
                    n += 1;
                }
            });
        }
    });
    spawned.load(Ordering::Relaxed)
}

#[test]
fn short_lived_threads_at_999_hz() {
    let _guard = ONE_PROBE.lock().unwrap_or_else(|e| e.into_inner());
    let sink = MemorySink::new();
    let probe = miatu_probe::start_with_sink(config(), sink.clone()).unwrap();
    if support::skipped_under_emulation(&probe) {
        return;
    }
    assert_eq!(probe.disabled_reason(), None);

    let stop = AtomicBool::new(false);
    let spawned = std::thread::scope(|scope| {
        let churn = scope.spawn(|| churn_threads(4, &stop));
        let stopper = StopOnDrop(&stop);
        std::thread::sleep(Duration::from_secs(4));
        drop(stopper);
        churn.join().expect("churn panicked")
    });
    let stats = probe.stop();
    let profiles = sink.take();
    let decoded: Vec<_> = profiles.iter().map(|p| pprof::decode_gzipped(p)).collect();
    let samples: i64 = decoded
        .iter()
        .flat_map(|p| &p.samples)
        .map(|s| s.values[0])
        .sum();
    let deepest = decoded
        .iter()
        .flat_map(|p| &p.samples)
        .map(|s| s.location_ids.len())
        .max();
    println!(
        "threads={spawned} profiles={} samples={samples} deepest={deepest:?} stats={stats:?}",
        profiles.len()
    );

    assert!(spawned > 100, "{spawned} threads");
    assert!(stats.samples_taken > 500, "{stats:?}");
    assert!(samples as u64 <= stats.samples_taken);
    // A slow machine symbolises fewer windows than the collector cuts; the
    // rest are dropped and counted, never held.
    let windows = profiles.len() as u64 + stats.batches_dropped;
    assert!(
        windows >= 8,
        "{windows} windows in 4 s at 250 ms: {stats:?}"
    );
    assert!(!profiles.is_empty());
    assert!(deepest.unwrap_or(0) <= 512);
    assert!(
        stats.stacks_truncated > 0,
        "the 700-deep recursion should hit the 512-frame cap: {stats:?}"
    );
    assert_eq!(stats.uploads_ok, profiles.len() as u64);
}

#[test]
fn start_and_stop_repeatedly_under_load() {
    const CYCLES: u32 = 25;
    let _guard = ONE_PROBE.lock().unwrap_or_else(|e| e.into_inner());
    if support::skipped_under_emulation(
        &miatu_probe::start_with_sink(config(), MemorySink::new()).unwrap(),
    ) {
        return;
    }
    let stop = AtomicBool::new(false);
    std::thread::scope(|scope| {
        scope.spawn(|| churn_threads(2, &stop));
        scope.spawn(|| {
            while !stop.load(Ordering::Relaxed) {
                workload::burn_rounds(2, 20);
            }
        });

        let stopper = StopOnDrop(&stop);
        let started = Instant::now();
        let mut samples = 0;
        for cycle in 0..CYCLES {
            let sink = MemorySink::new();
            let probe = miatu_probe::start_with_sink(config(), sink.clone()).unwrap();
            assert_eq!(probe.disabled_reason(), None, "cycle {cycle}");

            let second = miatu_probe::start_with_sink(config(), MemorySink::new()).unwrap();
            assert_eq!(second.disabled_reason(), Some(Disabled::AlreadyRunning));
            drop(second);

            std::thread::sleep(Duration::from_millis(u64::from(cycle % 7) * 5));
            let stats = probe.stop();
            samples += stats.samples_taken;
            let stored: i64 = sink
                .take()
                .iter()
                .map(|profile| pprof::decode_gzipped(profile))
                .flat_map(|profile| profile.samples)
                .map(|sample| sample.values[0])
                .sum();
            assert_eq!(
                stored as u64, stats.samples_taken,
                "cycle {cycle}: every sample reaches a profile"
            );
        }
        drop(stopper);
        println!(
            "cycles={CYCLES} samples={samples} in {:?}",
            started.elapsed()
        );
        assert!(samples > 0);
    });
}

/// Taking the handler away on stop let macOS deliver a late tick to
/// `SIG_IGN` as if it were a function, which killed the process.
#[test]
fn stop_leaves_its_handler_installed() {
    let _guard = ONE_PROBE.lock().unwrap_or_else(|e| e.into_inner());
    let probe = miatu_probe::start_with_sink(config(), MemorySink::new()).unwrap();
    if support::skipped_under_emulation(&probe) {
        return;
    }
    let _stats = probe.stop();

    // SAFETY: an all-zero `sigaction` is a valid value of this plain C struct.
    let mut current: libc::sigaction = unsafe { std::mem::zeroed() };
    // SAFETY: a null new action only queries; `current` is live and writable.
    let status = unsafe { libc::sigaction(libc::SIGPROF, std::ptr::null(), &raw mut current) };
    assert_eq!(status, 0);
    assert_ne!(current.sa_sigaction, libc::SIG_IGN);
    assert_ne!(current.sa_sigaction, libc::SIG_DFL);

    let again = miatu_probe::start_with_sink(config(), MemorySink::new()).unwrap();
    assert_eq!(
        again.disabled_reason(),
        None,
        "its own handler is not in the way"
    );
}

extern "C" fn foreign_handler(_signal: libc::c_int) {}

#[test]
fn does_not_start_over_a_foreign_sigprof_handler() {
    let _guard = ONE_PROBE.lock().unwrap_or_else(|e| e.into_inner());
    // SAFETY: installs a handler that does nothing; the previous disposition is put back below.
    let previous = unsafe {
        libc::signal(
            libc::SIGPROF,
            foreign_handler as *const () as libc::sighandler_t,
        )
    };
    assert_ne!(previous, libc::SIG_ERR);

    let probe = miatu_probe::start_with_sink(config(), MemorySink::new()).unwrap();
    let emulated = support::skipped_under_emulation(&probe);
    if !emulated {
        assert!(!probe.is_active());
        assert_eq!(probe.disabled_reason(), Some(Disabled::SignalInUse));
        assert_eq!(probe.stats().starts_refused, 1);
    }
    drop(probe);

    // SAFETY: only queries the current disposition, by re-installing the previous one.
    let still = unsafe { libc::signal(libc::SIGPROF, previous) };
    assert_eq!(
        still, foreign_handler as *const () as libc::sighandler_t,
        "the foreign handler was left in place"
    );
    if emulated {
        return;
    }

    let probe = miatu_probe::start_with_sink(config(), MemorySink::new()).unwrap();
    assert_eq!(
        probe.disabled_reason(),
        None,
        "starts again once the handler is gone"
    );
}
