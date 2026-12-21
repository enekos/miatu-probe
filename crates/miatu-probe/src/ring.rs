//! The sample buffer between the signal handler and the collector thread:
//! a fixed set of slots in static memory, many producers (handlers on any
//! thread), one consumer.
//!
//! Slot ownership: `EMPTY -> WRITING` (producer, CAS) `-> READY` (producer,
//! `Release`) `-> READING` (consumer, CAS `Acquire`) `-> EMPTY`. Whoever moved
//! a slot into `WRITING` or `READING` is the only party touching its payload
//! until it moves the slot on, and the `Release` store of `READY` publishes
//! the payload to the consumer's `Acquire`. The payload is made of atomics, so
//! this is safe code throughout: a mistake in the protocol could mix samples
//! up, never corrupt memory. A producer never waits: a full buffer drops the
//! sample.
#![cfg_attr(
    not(all(
        any(target_os = "linux", target_os = "macos"),
        any(target_arch = "x86_64", target_arch = "aarch64")
    )),
    allow(
        dead_code,
        reason = "targets without a sampler have no producer; the buffer still compiles for its tests"
    )
)]

use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};

/// Deepest stack recorded, in frames. The wire contract allows 512.
pub(crate) const MAX_DEPTH: usize = 512;
pub(crate) const SLOTS: usize = 512;
/// Slots a producer tries before it gives the sample up.
const CLAIM_ATTEMPTS: usize = 4;

const EMPTY: u32 = 0;
const WRITING: u32 = 1;
const READY: u32 = 2;
const READING: u32 = 3;

/// One sample: `depth` frames, leaf first, and the span id it ran under.
pub(crate) struct Slot {
    state: AtomicU32,
    depth: AtomicU32,
    span: AtomicU64,
    frames: [AtomicUsize; MAX_DEPTH],
}

static BUFFER: [Slot; SLOTS] = [const { Slot::new() }; SLOTS];
static HEAD: AtomicUsize = AtomicUsize::new(0);

impl Slot {
    const fn new() -> Self {
        Self {
            state: AtomicU32::new(EMPTY),
            depth: AtomicU32::new(0),
            span: AtomicU64::new(0),
            frames: [const { AtomicUsize::new(0) }; MAX_DEPTH],
        }
    }

    /// Where the claiming producer writes its frames.
    pub(crate) fn frames(&self) -> &[AtomicUsize; MAX_DEPTH] {
        &self.frames
    }

    /// Hands a claimed slot, with `depth` frames written, to the consumer.
    pub(crate) fn publish(&self, depth: usize, span: u64) {
        let depth = u32::try_from(depth.min(MAX_DEPTH)).unwrap_or(0);
        self.depth.store(depth, Ordering::Relaxed);
        self.span.store(span, Ordering::Relaxed);
        self.state.store(READY, Ordering::Release);
    }
}

/// An empty slot, now owned by the caller until it calls [`Slot::publish`].
/// Async-signal-safe: a few atomic operations, no waiting.
pub(crate) fn claim() -> Option<&'static Slot> {
    for _ in 0..CLAIM_ATTEMPTS {
        let index = HEAD.fetch_add(1, Ordering::Relaxed) % SLOTS;
        let slot = BUFFER.get(index)?;
        if slot
            .state
            .compare_exchange(EMPTY, WRITING, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
        {
            return Some(slot);
        }
    }
    None
}

/// Hands every published sample to `visit` (frames leaf first, span id) and
/// frees its slot. One consumer at a time.
pub(crate) fn drain(scratch: &mut Vec<usize>, mut visit: impl FnMut(&[usize], u64)) {
    for slot in &BUFFER {
        if slot
            .state
            .compare_exchange(READY, READING, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            continue;
        }
        let depth = usize::try_from(slot.depth.load(Ordering::Relaxed)).unwrap_or(MAX_DEPTH);
        scratch.clear();
        scratch.extend(
            slot.frames
                .iter()
                .take(depth)
                .map(|frame| frame.load(Ordering::Relaxed)),
        );
        visit(scratch, slot.span.load(Ordering::Relaxed));
        slot.state.store(EMPTY, Ordering::Release);
    }
}

/// Empties the buffer. Only while no producer and no consumer is active.
pub(crate) fn reset() {
    for slot in &BUFFER {
        slot.state.store(EMPTY, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The buffer is one static: this is the only test that touches it.
    #[test]
    fn producers_on_many_threads_one_consumer_nothing_lost_or_torn() {
        const PRODUCERS: usize = 4;
        const PER_PRODUCER: usize = 5_000;
        reset();

        let mut seen = vec![0u32; PRODUCERS * PER_PRODUCER];
        let mut scratch = Vec::new();
        let mut collect = |seen: &mut Vec<u32>| {
            drain(&mut scratch, |frames, span| {
                let id = frames[0];
                assert_eq!(frames.len(), 1 + id % 7, "depth belongs to the sample");
                assert!(
                    frames.iter().all(|frame| *frame == id),
                    "frames belong to one sample"
                );
                assert_eq!(span, id as u64 + 1);
                seen[id] += 1;
            });
        };

        std::thread::scope(|scope| {
            let producers: Vec<_> = (0..PRODUCERS)
                .map(|producer| {
                    scope.spawn(move || {
                        for n in 0..PER_PRODUCER {
                            let id = producer * PER_PRODUCER + n;
                            let slot = loop {
                                match claim() {
                                    Some(slot) => break slot,
                                    None => std::thread::yield_now(),
                                }
                            };
                            let depth = 1 + id % 7;
                            for frame in slot.frames().iter().take(depth) {
                                frame.store(id, Ordering::Relaxed);
                            }
                            slot.publish(depth, id as u64 + 1);
                        }
                    })
                })
                .collect();
            while !producers.iter().all(|producer| producer.is_finished()) {
                collect(&mut seen);
            }
        });
        collect(&mut seen);
        assert!(
            seen.iter().all(|count| *count == 1),
            "every sample arrives exactly once"
        );

        // Full: a producer is turned away instead of waiting.
        let held: Vec<_> = std::iter::from_fn(claim).take(SLOTS).collect();
        assert_eq!(held.len(), SLOTS);
        assert!(claim().is_none());
        reset();
        assert!(claim().is_some());
        reset();
    }
}
