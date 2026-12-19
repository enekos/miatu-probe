//! Request labels: which operation a thread is working on, readable from the
//! signal handler.
//!
//! The handler may not touch a `thread_local!` (its first access on a thread
//! can allocate: lazy TLS on macOS, `__tls_get_addr` in a `dlopen`ed library),
//! so each labelled thread owns one slot of a fixed table of atomics, keyed by
//! its `pthread_self()` value. The owning thread writes its slot's operation
//! id; the handler, running on that same thread, finds the slot by key in at
//! most [`PROBES`] atomic loads and reads the id. A thread frees its slot when
//! it ends. Only the owner writes or frees a slot, and the handler reads the
//! slot of the thread it interrupted, so a key match is always the owner's.
//!
//! Operation names are interned to small ids when a label is set, outside the
//! handler; the uploader turns ids back into names when it encodes a window.

use std::cell::Cell;
use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use crate::sampler;

const SLOTS: usize = 1024;
/// Slots tried from a key's home before giving up, on claim and lookup alike.
const PROBES: usize = 16;
/// Distinct operation names kept; later ones share [`OVERFLOW_NAME`].
const MAX_OPERATIONS: usize = 4096;
const MAX_NAME_CHARS: usize = 200;
pub(crate) const OVERFLOW_NAME: &str = "(other)";

static KEYS: [AtomicUsize; SLOTS] = [const { AtomicUsize::new(0) }; SLOTS];
static OPERATIONS: [AtomicU64; SLOTS] = [const { AtomicU64::new(0) }; SLOTS];
/// Threads that wanted a slot and found none free near their home.
static UNSLOTTED: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Default)]
struct Names {
    ids: HashMap<String, u64>,
    /// `names[id - 1]` is the name of `id`.
    names: Vec<String>,
}

static NAMES: Mutex<Option<Names>> = Mutex::new(None);

fn with_names<T>(f: impl FnOnce(&mut Names) -> T) -> T {
    let mut guard = NAMES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    f(guard.get_or_insert_with(Names::default))
}

/// The id of `name`, interned on first use. Never 0.
pub(crate) fn intern(name: &str) -> u64 {
    let name: String = name.chars().take(MAX_NAME_CHARS).collect();
    with_names(|table| {
        if let Some(id) = table.ids.get(&name) {
            return *id;
        }
        let name = if table.names.len() >= MAX_OPERATIONS {
            OVERFLOW_NAME.to_owned()
        } else {
            name
        };
        if let Some(id) = table.ids.get(&name) {
            return *id;
        }
        table.names.push(name.clone());
        let id = table.names.len() as u64;
        table.ids.insert(name, id);
        id
    })
}

/// The name of an id [`intern`] returned; `None` for 0 or an unknown id.
pub(crate) fn name(id: u64) -> Option<String> {
    let index = usize::try_from(id.checked_sub(1)?).ok()?;
    with_names(|table| table.names.get(index).cloned())
}

fn home(key: usize) -> usize {
    // Fibonacci hashing: pthread handles are aligned pointers on both targets.
    (key.wrapping_mul(0x9E37_79B9_7F4A_7C15_u64 as usize) >> 7) % SLOTS
}

/// The operation id the interrupted thread runs under, 0 when none.
/// Async-signal-safe: atomic loads only.
pub(crate) fn current_in_handler() -> u64 {
    let key = sampler::thread_key();
    if key == 0 {
        return 0;
    }
    let start = home(key);
    for step in 0..PROBES {
        let index = (start + step) % SLOTS;
        let (Some(slot_key), Some(operation)) = (KEYS.get(index), OPERATIONS.get(index)) else {
            return 0;
        };
        if slot_key.load(Ordering::Relaxed) == key {
            return operation.load(Ordering::Relaxed);
        }
    }
    0
}

/// This thread's slot, claimed on first use and freed when the thread ends.
struct Claim {
    index: Option<usize>,
}

impl Claim {
    fn new() -> Self {
        let key = sampler::thread_key();
        if key == 0 {
            return Self { index: None };
        }
        let start = home(key);
        for step in 0..PROBES {
            let index = (start + step) % SLOTS;
            let Some(slot_key) = KEYS.get(index) else {
                break;
            };
            if slot_key
                .compare_exchange(0, key, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
            {
                return Self { index: Some(index) };
            }
        }
        UNSLOTTED.fetch_add(1, Ordering::Relaxed);
        Self { index: None }
    }

    fn set(&self, operation: u64) {
        if let Some(slot) = self.index.and_then(|index| OPERATIONS.get(index)) {
            slot.store(operation, Ordering::Relaxed);
        }
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        if let Some(index) = self.index {
            if let Some(operation) = OPERATIONS.get(index) {
                operation.store(0, Ordering::Relaxed);
            }
            if let Some(key) = KEYS.get(index) {
                key.store(0, Ordering::Release);
            }
        }
    }
}

thread_local! {
    static CLAIM: Claim = Claim::new();
    /// Operations entered on this thread and not yet left, outermost first.
    static STACK: Cell<Vec<u64>> = const { Cell::new(Vec::new()) };
}

/// The outermost entered operation labels the thread's samples.
fn with_stack(change: impl FnOnce(&mut Vec<u64>)) {
    let current = STACK
        .try_with(|stack| {
            let mut ids = stack.take();
            change(&mut ids);
            let current = ids.first().copied().unwrap_or(0);
            stack.set(ids);
            current
        })
        .unwrap_or(0);
    // A thread being torn down has no slot to write any more.
    CLAIM.try_with(|claim| claim.set(current)).ok();
}

pub(crate) fn enter(id: u64) {
    with_stack(|ids| ids.push(id));
}

pub(crate) fn exit(id: u64) {
    with_stack(|ids| {
        if let Some(at) = ids.iter().rposition(|entered| *entered == id) {
            ids.remove(at);
        }
    });
}

/// Labels this thread's samples with `name` until the guard is dropped.
///
/// The outermost label wins: an operation entered inside another one does not
/// relabel its samples. Labels are per thread; with an async runtime, use the
/// `tracing` layer ([`crate::OperationLayer`]) so the label follows a task to
/// whichever thread polls it.
///
/// ```
/// let _op = miatu_probe::operation("GET /jobs");
/// // samples taken on this thread now carry `operation=GET /jobs`
/// ```
pub fn operation(name: &str) -> OperationGuard {
    let id = intern(name);
    enter(id);
    OperationGuard {
        id,
        _not_send: std::marker::PhantomData,
    }
}

/// Returned by [`operation`]; ends the label when dropped, on the same thread.
#[derive(Debug)]
#[must_use = "the label ends when the guard is dropped"]
pub struct OperationGuard {
    id: u64,
    _not_send: std::marker::PhantomData<*const ()>,
}

impl Drop for OperationGuard {
    fn drop(&mut self) {
        exit(self.id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_intern_to_stable_nonzero_ids() {
        let a = intern("labels-test-a");
        let b = intern("labels-test-b");
        assert_ne!(a, 0);
        assert_ne!(a, b);
        assert_eq!(intern("labels-test-a"), a);
        assert_eq!(name(a).as_deref(), Some("labels-test-a"));
        assert_eq!(name(0), None);
        assert_eq!(name(u64::MAX), None);
    }

    #[cfg(all(
        any(target_os = "linux", target_os = "macos"),
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    #[test]
    fn the_outermost_operation_is_what_the_handler_reads() {
        std::thread::spawn(|| {
            assert_eq!(current_in_handler(), 0);
            let outer = operation("labels-test-outer");
            let id = current_in_handler();
            assert_eq!(name(id).as_deref(), Some("labels-test-outer"));
            {
                let _inner = operation("labels-test-inner");
                assert_eq!(current_in_handler(), id, "outermost wins");
            }
            assert_eq!(current_in_handler(), id);
            drop(outer);
            assert_eq!(current_in_handler(), 0);
        })
        .join()
        .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
    }

    #[cfg(all(
        any(target_os = "linux", target_os = "macos"),
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    #[test]
    fn a_thread_frees_its_slot_when_it_ends() {
        let used = || {
            KEYS.iter()
                .filter(|key| key.load(Ordering::Relaxed) != 0)
                .count()
        };
        for _ in 0..(SLOTS * 2) {
            std::thread::spawn(|| {
                let _op = operation("labels-test-churn");
            })
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
        }
        assert!(used() < SLOTS / 2, "slots leak: {}", used());
    }
}
