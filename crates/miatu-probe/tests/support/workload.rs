//! A CPU workload with a known split: per round, `burn_hot` does seven units
//! of the same arithmetic that `burn_cold` does three of. Each unit is the
//! always-inlined `churn`, so the leaf location of a sample is an inlined
//! chain (`churn` inside `burn_hot` or `burn_cold`).
//!
//! Rounds vary in length (one to eight times the base) so that the workload
//! has no fixed period a sampling timer could lock onto.

use std::hint::black_box;
use std::time::{Duration, Instant};

/// Iterations of one unit; about a tenth of a millisecond.
pub const UNIT: u64 = 40_000;
pub const HOT_UNITS: u64 = 7;
pub const COLD_UNITS: u64 = 3;

#[inline(always)]
fn churn(mut state: u64, iterations: u64) -> u64 {
    for i in 0..iterations {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(i | 1);
        state ^= state >> 29;
    }
    state
}

#[inline(never)]
pub fn burn_hot(state: u64, scale: u64) -> u64 {
    black_box(churn(black_box(state), black_box(scale * HOT_UNITS * UNIT)))
}

#[inline(never)]
pub fn burn_cold(state: u64, scale: u64) -> u64 {
    black_box(churn(
        black_box(state),
        black_box(scale * COLD_UNITS * UNIT),
    ))
}

/// One round: seven parts hot and three parts cold, `scale` times over.
#[inline(never)]
pub fn round(state: u64) -> u64 {
    let scale = 1 + (state >> 40) % 8;
    let hot = burn_hot(state, scale);
    // Not a tail call: `round` must stay on the stack while `burn_cold` runs.
    black_box(burn_cold(hot, scale))
}

/// Runs rounds on `threads` threads until `duration` has passed; returns the
/// rounds done.
pub fn burn_for(threads: usize, duration: Duration) -> u64 {
    let deadline = Instant::now() + duration;
    run(threads, move |_| Instant::now() >= deadline)
}

/// Runs rounds on the calling thread for `duration` under the operation `label`.
pub fn burn_rounds_labelled(duration: Duration, label: &str) -> u64 {
    let _op = miatu_probe::operation(label);
    let deadline = Instant::now() + duration;
    let mut state = 1;
    let mut rounds = 0;
    while Instant::now() < deadline {
        state = round(state);
        rounds += 1;
    }
    black_box(state);
    rounds
}

/// Runs exactly `rounds` rounds on each of `threads` threads.
pub fn burn_rounds(threads: usize, rounds: u64) -> u64 {
    run(threads, move |done| done >= rounds)
}

/// Like [`burn_for`], with worker `i` labelled `labels[i % labels.len()]`.
pub fn burn_for_labelled(threads: usize, duration: Duration, labels: &[String]) -> u64 {
    let deadline = Instant::now() + duration;
    run_labelled(threads, labels, move |_| Instant::now() >= deadline)
}

fn run(threads: usize, finished: impl Fn(u64) -> bool + Send + Sync) -> u64 {
    run_labelled(threads, &[], finished)
}

fn run_labelled(
    threads: usize,
    labels: &[String],
    finished: impl Fn(u64) -> bool + Send + Sync,
) -> u64 {
    let finished = &finished;
    std::thread::scope(|scope| {
        let workers: Vec<_> = (0..threads)
            .map(|seed| {
                let label = (!labels.is_empty()).then(|| labels[seed % labels.len()].clone());
                scope.spawn(move || {
                    let _op = label.as_deref().map(miatu_probe::operation);
                    let mut state = seed as u64 + 1;
                    let mut rounds = 0;
                    while !finished(rounds) {
                        state = round(state);
                        rounds += 1;
                    }
                    black_box(state);
                    rounds
                })
            })
            .collect();
        workers
            .into_iter()
            .map(|worker| worker.join().expect("burn worker panicked"))
            .sum()
    })
}
