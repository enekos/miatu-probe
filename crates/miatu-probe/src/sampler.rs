//! The CPU sampler: `SIGPROF` handler, frame-pointer unwinder and the libc
//! calls around them. Apart from the read-only image walk in [`crate::buildid`],
//! this is the only module of the crate with `unsafe`.
//!
//! # What the handler may do
//!
//! It runs on whatever thread the kernel interrupts, at any instruction. It
//! therefore allocates nothing, takes no lock, performs no std I/O, and uses
//! no thread-local of its own; `errno` is saved and restored. Everything it
//! writes is a static atomic: counters here and sample slots in
//! [`crate::ring`]. It reads the thread's request label from the table in
//! [`crate::labels`], by `pthread_self()`, with atomic loads only.
//!
//! # Which memory the unwinder reads
//!
//! Only `[sp, top)` of the interrupted thread's stack, where `sp` is the
//! interrupted stack pointer and `top` comes from
//!
//! - macOS: `pthread_get_stackaddr_np(pthread_self())`, which for the calling
//!   thread reads two fields of its own pthread structure;
//! - Linux: the snapshot of `/proc/self/maps` in [`crate::stackmap`], looked up
//!   by `sp`. The snapshot can be stale, and the kernel merges a stack with
//!   adjacent anonymous memory whose protection changes later, so each page is
//!   also probed for readability, at the moment of the read, before its first
//!   word is loaded (see [`readable`]). If that probe does not behave on the
//!   running kernel, which is checked when the sampler starts, stacks are not
//!   walked at all.
//!
//! When `sp` lies in no known stack (alternate signal stack, a coroutine stack
//! on the heap, a thread newer than the snapshot) the sample is the program
//! counter alone.
//!
//! # Stop protocol
//!
//! The stopper stores `ENABLED = false` and then waits for
//! `IN_HANDLER == 0`; the handler increments `IN_HANDLER` and then loads
//! `ENABLED`. All four operations are `SeqCst` because this is a store/load
//! race in both directions: with a weaker ordering both sides could miss each
//! other. Once the stopper has seen zero, no handler will write a slot again.
//!
//! Stopping disarms the timer and leaves the handler installed for the rest of
//! the process's life; it does nothing while `ENABLED` is false, and a later
//! start reuses it. The disposition is never changed while ticks can be on
//! their way: on macOS the kernel can pick a pending `SIGPROF` for delivery,
//! lose a race with `sigaction(SIG_IGN)`, and hand the trampoline `SIG_IGN`
//! (the address 1) as the function to call, which kills the process.
#![allow(
    unsafe_code,
    reason = "signal handler, frame-pointer unwinder and libc calls live here and nowhere else"
)]

use std::ffi::{c_int, c_void};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use crate::Disabled;
use crate::ring::{self, MAX_DEPTH};

const WORD: usize = size_of::<usize>();
/// Return addresses below this are not code on any supported target.
const LOWEST_CODE_ADDRESS: usize = 4096;

static RUNNING: AtomicBool = AtomicBool::new(false);
static ENABLED: AtomicBool = AtomicBool::new(false);
static IN_HANDLER: AtomicUsize = AtomicUsize::new(0);

static TAKEN: AtomicU64 = AtomicU64::new(0);
static DROPPED: AtomicU64 = AtomicU64::new(0);
static PC_ONLY: AtomicU64 = AtomicU64::new(0);
static DEPTH_CAPPED: AtomicU64 = AtomicU64::new(0);
#[cfg(target_os = "linux")]
static PAGE_SIZE: AtomicUsize = AtomicUsize::new(4096);
/// Set when the readability probe passed its self-test (Linux); always set on macOS.
static CAN_UNWIND: AtomicBool = AtomicBool::new(false);
#[cfg(target_os = "linux")]
static STACK_MISS: AtomicBool = AtomicBool::new(false);

/// Handler-side counters since the sampler started.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Counts {
    pub(crate) taken: u64,
    pub(crate) dropped: u64,
    pub(crate) pc_only: u64,
    pub(crate) depth_capped: u64,
}

/// The armed timer and installed handler. Dropping it disarms both.
#[derive(Debug)]
pub(crate) struct Sampler {
    halted: bool,
    #[cfg(target_os = "linux")]
    wall: Option<wall::Timers>,
}

impl Sampler {
    /// Installs the handler and arms the timer at `hz`: `ITIMER_PROF` for
    /// [`Clock::Cpu`], one `CLOCK_MONOTONIC` timer per thread for
    /// [`Clock::Wall`] (Linux only; [`Sampler::refresh_threads`] keeps the set
    /// of threads current).
    ///
    /// Refuses when a sampler is already running in this process, when
    /// `SIGPROF` already has a handler, or when the profiling timer is armed.
    pub(crate) fn start(hz: u32, clock: Clock) -> Result<Self, Disabled> {
        if cfg!(not(target_os = "linux")) && clock == Clock::Wall {
            return Err(Disabled::WallClockUnsupported);
        }
        if RUNNING
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return Err(Disabled::AlreadyRunning);
        }
        let mut sampler = Self {
            halted: false,
            #[cfg(target_os = "linux")]
            wall: None,
        };
        match arm(hz, clock) {
            Ok(()) => {
                #[cfg(target_os = "linux")]
                if clock == Clock::Wall {
                    let mut timers = wall::Timers::new(hz);
                    timers.refresh();
                    sampler.wall = Some(timers);
                }
                Ok(sampler)
            }
            Err(reason) => {
                sampler.halted = true;
                Err(reason)
            }
        }
    }

    /// Wall-clock mode: arms a timer for every thread that started since the
    /// last call and deletes those of threads that ended. Other modes: nothing.
    pub(crate) fn refresh_threads(&mut self) {
        #[cfg(target_os = "linux")]
        if let Some(timers) = self.wall.as_mut()
            && !self.halted
        {
            timers.refresh();
        }
    }

    /// Threads with a wall-clock timer; 0 in CPU mode.
    pub(crate) fn timed_threads(&self) -> usize {
        #[cfg(target_os = "linux")]
        if let Some(timers) = self.wall.as_ref() {
            return timers.len();
        }
        0
    }

    /// Disarms the timer and waits until no handler is running. Idempotent.
    pub(crate) fn halt(&mut self) {
        if self.halted {
            return;
        }
        self.halted = true;
        #[cfg(target_os = "linux")]
        if let Some(mut timers) = self.wall.take() {
            timers.delete_all();
        }
        disarm_timer();
        // The handler stays installed (see "Stop protocol" in the module
        // documentation): a tick already on its way finds `ENABLED` false.
        quiesce();
    }

    /// Hands every finished sample to `visit` (frames leaf first, span id).
    /// Taking `&mut self` keeps the ring to its single consumer.
    pub(crate) fn drain(&mut self, scratch: &mut Vec<usize>, visit: impl FnMut(&[usize], u64)) {
        ring::drain(scratch, visit);
    }

    pub(crate) fn counts(&self) -> Counts {
        Counts {
            taken: TAKEN.load(Ordering::Relaxed),
            dropped: DROPPED.load(Ordering::Relaxed),
            pc_only: PC_ONLY.load(Ordering::Relaxed),
            depth_capped: DEPTH_CAPPED.load(Ordering::Relaxed),
        }
    }

    /// False when stacks cannot be walked safely on this system; samples are
    /// then the program counter alone.
    pub(crate) fn unwinds(&self) -> bool {
        CAN_UNWIND.load(Ordering::Relaxed)
    }

    /// True once after a sample found its stack pointer in no known stack.
    pub(crate) fn take_stack_miss(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            STACK_MISS.swap(false, Ordering::Relaxed)
        }
        #[cfg(not(target_os = "linux"))]
        {
            false
        }
    }
}

impl Drop for Sampler {
    fn drop(&mut self) {
        self.halt();
        RUNNING.store(false, Ordering::SeqCst);
    }
}

/// What the sampling timer counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Clock {
    /// Process CPU time (`ITIMER_PROF`): where the CPU goes. The default.
    Cpu,
    /// Wall time, per thread (Linux): where each thread spends its time,
    /// running or waiting. Profiles are of kind `wall`.
    Wall,
}

fn arm(hz: u32, clock: Clock) -> Result<(), Disabled> {
    let Some(previous) = disposition() else {
        return Err(Disabled::Unsupported);
    };
    if !is_free(previous) {
        return Err(Disabled::SignalInUse);
    }
    if timer_is_armed() {
        return Err(Disabled::TimerInUse);
    }

    ring::reset();
    for counter in [&TAKEN, &DROPPED, &PC_ONLY, &DEPTH_CAPPED] {
        counter.store(0, Ordering::Relaxed);
    }
    #[cfg(target_os = "linux")]
    {
        let page_size = page_size();
        PAGE_SIZE.store(page_size, Ordering::Relaxed);
        STACK_MISS.store(false, Ordering::Relaxed);
        CAN_UNWIND.store(probe_self_test(page_size), Ordering::Relaxed);
    }
    #[cfg(target_os = "macos")]
    CAN_UNWIND.store(true, Ordering::Relaxed);
    ENABLED.store(true, Ordering::SeqCst);

    // SAFETY: an all-zero `sigaction` is a valid value of this plain C struct.
    let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
    action.sa_sigaction = on_sigprof as *const () as usize;
    action.sa_flags = libc::SA_SIGINFO | libc::SA_RESTART | libc::SA_ONSTACK;
    // SAFETY: `sa_mask` is a live, writable `sigset_t`.
    let _: c_int = unsafe { libc::sigemptyset(&raw mut action.sa_mask) };
    // SAFETY: as above.
    let mut replaced: libc::sigaction = unsafe { std::mem::zeroed() };
    // SAFETY: both pointers refer to live `sigaction` values, and the handler
    // installed is async-signal-safe (see the module documentation).
    let installed = unsafe { libc::sigaction(libc::SIGPROF, &raw const action, &raw mut replaced) };
    if installed != 0 {
        ENABLED.store(false, Ordering::SeqCst);
        return Err(Disabled::Unsupported);
    }
    if !is_free(replaced.sa_sigaction) {
        // Somebody installed a handler between the check and the install.
        ENABLED.store(false, Ordering::SeqCst);
        // SAFETY: `replaced` was filled in by the kernel a moment ago.
        let _: c_int =
            unsafe { libc::sigaction(libc::SIGPROF, &raw const replaced, std::ptr::null_mut()) };
        quiesce();
        return Err(Disabled::SignalInUse);
    }

    if clock == Clock::Wall {
        // The per-thread timers are created by the caller.
        return Ok(());
    }
    let micros = (1_000_000 / hz.max(1)).max(1);
    let tick = libc::timeval {
        tv_sec: 0,
        tv_usec: convert(micros, 10_000),
    };
    let timer = libc::itimerval {
        it_interval: tick,
        it_value: tick,
    };
    // SAFETY: `timer` is a live, initialised `itimerval`; the old value is not requested.
    let armed =
        unsafe { libc::setitimer(libc::ITIMER_PROF, &raw const timer, std::ptr::null_mut()) };
    if armed != 0 {
        quiesce();
        return Err(Disabled::Unsupported);
    }
    Ok(())
}

/// True when `SIGPROF` has no handler of somebody else's: the disposition is
/// default, ignore, or the handler a stopped sampler of ours left behind.
fn is_free(disposition: libc::sighandler_t) -> bool {
    disposition == libc::SIG_DFL
        || disposition == libc::SIG_IGN
        || disposition == on_sigprof as *const () as libc::sighandler_t
}

/// `tv_usec` is 32 bits wide on some targets and 64 on others.
fn convert<T: TryFrom<u32>>(value: u32, fallback: T) -> T {
    T::try_from(value).unwrap_or(fallback)
}

fn disposition() -> Option<libc::sighandler_t> {
    // SAFETY: an all-zero `sigaction` is a valid value of this plain C struct.
    let mut current: libc::sigaction = unsafe { std::mem::zeroed() };
    // SAFETY: a null new action only queries; `current` is live and writable.
    let status = unsafe { libc::sigaction(libc::SIGPROF, std::ptr::null(), &raw mut current) };
    (status == 0).then_some(current.sa_sigaction)
}

fn timer_is_armed() -> bool {
    // SAFETY: an all-zero `itimerval` is a valid value of this plain C struct.
    let mut current: libc::itimerval = unsafe { std::mem::zeroed() };
    // SAFETY: `current` is live and writable.
    let status = unsafe { libc::getitimer(libc::ITIMER_PROF, &raw mut current) };
    status == 0 && (current.it_value.tv_sec != 0 || current.it_value.tv_usec != 0)
}

fn disarm_timer() {
    // SAFETY: an all-zero `itimerval` is valid and means "disarmed".
    let off: libc::itimerval = unsafe { std::mem::zeroed() };
    // SAFETY: `off` is a live `itimerval`; the old value is not requested.
    let _: c_int =
        unsafe { libc::setitimer(libc::ITIMER_PROF, &raw const off, std::ptr::null_mut()) };
}

/// Second half of the stop protocol. A handler preempted by the scheduler can
/// hold this up, so the wait is bounded; giving up is safe because every
/// handler write goes to static atomics.
fn quiesce() {
    ENABLED.store(false, Ordering::SeqCst);
    for _ in 0..4000 {
        if IN_HANDLER.load(Ordering::SeqCst) == 0 {
            return;
        }
        std::thread::sleep(Duration::from_micros(50));
    }
}

#[cfg(target_os = "linux")]
fn page_size() -> usize {
    // SAFETY: `sysconf` has no preconditions.
    let size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    usize::try_from(size)
        .ok()
        .filter(|size| size.is_power_of_two())
        .unwrap_or(4096)
}

/// The calling thread's `pthread_self()` as a number; never 0 for a live
/// thread. Async-signal-safe in practice on both targets: it reads the
/// thread-pointer register.
pub(crate) fn thread_key() -> usize {
    // SAFETY: `pthread_self` has no preconditions.
    let me = unsafe { libc::pthread_self() };
    me as usize
}

/// CPU time this process has used so far, all threads, in nanoseconds.
pub(crate) fn process_cpu_nanos() -> Option<u64> {
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `now` is a live, writable `timespec`.
    let status = unsafe { libc::clock_gettime(libc::CLOCK_PROCESS_CPUTIME_ID, &raw mut now) };
    if status != 0 {
        return None;
    }
    let seconds = u64::try_from(now.tv_sec).ok()?;
    let nanos = u64::try_from(now.tv_nsec).ok()?;
    seconds.checked_mul(1_000_000_000)?.checked_add(nanos)
}

/// Symbol name from the dynamic loader, for addresses the debug-info reader
/// cannot place (on macOS, everything in the shared cache of system libraries).
pub(crate) fn loader_symbol(address: usize) -> Option<String> {
    // SAFETY: an all-zero `Dl_info` (null pointers) is a valid value.
    let mut info: libc::Dl_info = unsafe { std::mem::zeroed() };
    // SAFETY: `dladdr` accepts any address and only writes `info`.
    let found = unsafe { libc::dladdr(address as *const c_void, &raw mut info) };
    if found == 0 || info.dli_sname.is_null() {
        return None;
    }
    // SAFETY: a non-null `dli_sname` points at a NUL-terminated name inside a
    // loaded image's symbol table; it is copied before anything can unload it.
    let name = unsafe { std::ffi::CStr::from_ptr(info.dli_sname) };
    let name = name.to_string_lossy();
    (!name.is_empty()).then(|| name.into_owned())
}

/// Wall-clock timers, one per thread of the process (Linux).
#[cfg(target_os = "linux")]
mod wall {
    use std::collections::HashMap;
    use std::ffi::c_int;
    use std::sync::atomic::{AtomicI32, Ordering};

    /// Threads timed at once; beyond this, new threads are not sampled.
    const MAX_THREADS: usize = 512;

    /// The probe's own threads, which are never sampled.
    static OWN: [AtomicI32; 4] = [const { AtomicI32::new(0) }; 4];

    /// Marks the calling thread as the probe's own.
    pub(crate) fn exclude_current_thread() {
        let tid = current_tid();
        for slot in &OWN {
            if slot
                .compare_exchange(0, tid, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
            {
                return;
            }
        }
    }

    pub(crate) fn forget_current_thread() {
        let tid = current_tid();
        for slot in &OWN {
            slot.compare_exchange(tid, 0, Ordering::Relaxed, Ordering::Relaxed)
                .ok();
        }
    }

    fn current_tid() -> i32 {
        // SAFETY: `gettid` has no arguments and no preconditions.
        let tid = unsafe { libc::syscall(libc::SYS_gettid) };
        i32::try_from(tid).unwrap_or(0)
    }

    #[derive(Debug)]
    pub(crate) struct Timers {
        interval: libc::timespec,
        timers: HashMap<i32, libc::timer_t>,
    }

    // SAFETY: a `timer_t` is an opaque kernel timer id; nothing in it is tied
    // to the thread that created it.
    unsafe impl Send for Timers {}

    impl Timers {
        pub(crate) fn new(hz: u32) -> Self {
            // Supported Linux targets are 64-bit: `c_long` holds any `u32`.
            let nanos: libc::c_long = 1_000_000_000 / libc::c_long::from(hz.max(1));
            Self {
                interval: libc::timespec {
                    tv_sec: 0,
                    tv_nsec: nanos,
                },
                timers: HashMap::new(),
            }
        }

        pub(crate) fn refresh(&mut self) {
            let Ok(entries) = std::fs::read_dir("/proc/self/task") else {
                return;
            };
            let own: Vec<i32> = OWN.iter().map(|t| t.load(Ordering::Relaxed)).collect();
            let mut alive: Vec<i32> = entries
                .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok())
                .filter(|tid| !own.contains(tid))
                .collect();
            alive.sort_unstable();
            self.timers.retain(|tid, timer| {
                let keep = alive.binary_search(tid).is_ok();
                if !keep {
                    delete(*timer);
                }
                keep
            });
            for tid in alive {
                if self.timers.len() >= MAX_THREADS {
                    break;
                }
                if !self.timers.contains_key(&tid)
                    && let Some(timer) = self.create(tid)
                {
                    self.timers.insert(tid, timer);
                }
            }
        }

        fn create(&self, tid: i32) -> Option<libc::timer_t> {
            // SAFETY: an all-zero `sigevent` is a valid value of this plain C struct.
            let mut event: libc::sigevent = unsafe { std::mem::zeroed() };
            event.sigev_notify = libc::SIGEV_THREAD_ID;
            event.sigev_signo = libc::SIGPROF;
            event.sigev_notify_thread_id = tid;
            let mut timer: libc::timer_t = std::ptr::null_mut();
            // SAFETY: `event` and `timer` are live and writable; the kernel
            // checks that `tid` is a thread of this process.
            let created = unsafe {
                libc::timer_create(libc::CLOCK_MONOTONIC, &raw mut event, &raw mut timer)
            };
            if created != 0 {
                return None;
            }
            let spec = libc::itimerspec {
                it_interval: self.interval,
                it_value: self.interval,
            };
            // SAFETY: `timer` was just created; `spec` is a live `itimerspec`.
            let armed: c_int =
                unsafe { libc::timer_settime(timer, 0, &raw const spec, std::ptr::null_mut()) };
            if armed != 0 {
                delete(timer);
                return None;
            }
            Some(timer)
        }

        pub(crate) fn len(&self) -> usize {
            self.timers.len()
        }

        pub(crate) fn delete_all(&mut self) {
            for (_, timer) in self.timers.drain() {
                delete(timer);
            }
        }
    }

    impl Drop for Timers {
        fn drop(&mut self) {
            self.delete_all();
        }
    }

    fn delete(timer: libc::timer_t) {
        // SAFETY: `timer` came from `timer_create` and is deleted once.
        let _: c_int = unsafe { libc::timer_delete(timer) };
    }
}

/// Marks the calling thread as one of the probe's own, which wall-clock
/// sampling leaves out, until [`forget_own_thread`].
pub(crate) fn exclude_own_thread() {
    #[cfg(target_os = "linux")]
    wall::exclude_current_thread();
}

pub(crate) fn forget_own_thread() {
    #[cfg(target_os = "linux")]
    wall::forget_current_thread();
}

struct Registers {
    pc: usize,
    fp: usize,
    sp: usize,
}

struct Bounds {
    top: usize,
}

extern "C" fn on_sigprof(_signal: c_int, _info: *mut libc::siginfo_t, context: *mut c_void) {
    let saved = errno();
    IN_HANDLER.fetch_add(1, Ordering::SeqCst);
    if ENABLED.load(Ordering::SeqCst) {
        record(context);
    }
    IN_HANDLER.fetch_sub(1, Ordering::SeqCst);
    set_errno(saved);
}

fn record(context: *mut c_void) {
    // SAFETY: `context` is the third argument the kernel passed to an
    // `SA_SIGINFO` handler: null or a `ucontext_t` that lives until we return.
    let Some(registers) = (unsafe { registers(context) }) else {
        return;
    };
    let Some(slot) = ring::claim() else {
        DROPPED.fetch_add(1, Ordering::Relaxed);
        return;
    };
    let frames = slot.frames();
    if let Some(first) = frames.first() {
        first.store(registers.pc, Ordering::Relaxed);
    }
    let bounds = if CAN_UNWIND.load(Ordering::Relaxed) {
        stack_bounds(registers.sp)
    } else {
        None
    };
    let depth = match bounds {
        // SAFETY: `stack_bounds` returned the top of the stack this thread is
        // running on, and `registers.sp` is inside it, so `[sp, top)` is this
        // thread's live stack; on Linux `CAN_UNWIND` says the page probe works.
        Some(bounds) => unsafe { unwind(&registers, &bounds, frames) },
        None => {
            PC_ONLY.fetch_add(1, Ordering::Relaxed);
            1
        }
    };
    if depth >= MAX_DEPTH {
        DEPTH_CAPPED.fetch_add(1, Ordering::Relaxed);
    }
    slot.publish(depth, crate::labels::current_in_handler());
    TAKEN.fetch_add(1, Ordering::Relaxed);
}

/// Walks the frame-pointer chain and stores return addresses after the program
/// counter already in `frames[0]`. Returns the number of frames stored.
///
/// A frame record is two words at `fp`: the caller's `fp`, then the return
/// address (x86_64 and aarch64 alike). Each `fp` must be word-aligned, not
/// below the previous record, and end at or below `bounds.top`.
///
/// # Safety
///
/// `[registers.sp, bounds.top)` must be the calling thread's own live stack.
/// On Linux, where that range comes from a snapshot, the readability probe
/// must have passed its self-test: every page is probed before its first read.
unsafe fn unwind(
    registers: &Registers,
    bounds: &Bounds,
    frames: &[AtomicUsize; MAX_DEPTH],
) -> usize {
    let mut depth = 1;
    let mut fp = registers.fp;
    let mut floor = registers.sp;
    let mut pages = PageCheck::new();
    while depth < MAX_DEPTH {
        if !fp.is_multiple_of(WORD) || fp < floor {
            break;
        }
        let Some(end) = fp.checked_add(2 * WORD) else {
            break;
        };
        if end > bounds.top || !pages.readable(fp, end) {
            break;
        }
        // SAFETY: `fp` is word-aligned and `[fp, fp + 2 words)` lies inside
        // `[sp, top)` of this thread's stack (checked above, guaranteed live
        // by the caller), and on Linux its pages were just probed readable,
        // so this word can be read.
        let caller_fp = unsafe { (fp as *const usize).read() };
        // SAFETY: as above; this is the second word of the same range.
        let return_address = unsafe { ((fp + WORD) as *const usize).read() };
        if return_address < LOWEST_CODE_ADDRESS {
            break;
        }
        let Some(frame) = frames.get(depth) else {
            break;
        };
        frame.store(return_address, Ordering::Relaxed);
        depth += 1;
        if caller_fp <= fp {
            break;
        }
        floor = end;
        fp = caller_fp;
    }
    depth
}

#[cfg(target_os = "macos")]
fn stack_bounds(sp: usize) -> Option<Bounds> {
    // SAFETY: `pthread_self` has no preconditions and is async-signal-safe.
    let me = unsafe { libc::pthread_self() };
    // SAFETY: for the calling thread this reads a field of its own pthread
    // structure, which lives as long as the thread: no lock, no allocation.
    let top = unsafe { libc::pthread_get_stackaddr_np(me) } as usize;
    // SAFETY: as above.
    let size = unsafe { libc::pthread_get_stacksize_np(me) };
    let bottom = top.checked_sub(size)?;
    (bottom <= sp && sp < top).then_some(Bounds { top })
}

#[cfg(target_os = "linux")]
fn stack_bounds(sp: usize) -> Option<Bounds> {
    match crate::stackmap::lookup(sp) {
        Some((_, top)) => Some(Bounds { top }),
        None => {
            STACK_MISS.store(true, Ordering::Relaxed);
            None
        }
    }
}

#[cfg(target_os = "macos")]
struct PageCheck;

#[cfg(target_os = "macos")]
impl PageCheck {
    fn new() -> Self {
        Self
    }

    /// The pthread bounds are exact for a live thread; nothing to confirm.
    fn readable(&mut self, _start: usize, _end: usize) -> bool {
        true
    }
}

#[cfg(target_os = "linux")]
struct PageCheck {
    page_size: usize,
    confirmed: usize,
}

#[cfg(target_os = "linux")]
impl PageCheck {
    fn new() -> Self {
        Self {
            page_size: PAGE_SIZE.load(Ordering::Relaxed),
            confirmed: usize::MAX,
        }
    }

    /// True when every page of `[start, end)` can be read right now. `end` is
    /// at most two words past `start`, so at most two pages are involved.
    fn readable(&mut self, start: usize, end: usize) -> bool {
        let mask = !(self.page_size - 1);
        let first = start & mask;
        let last = (end - 1) & mask;
        self.page_readable(first) && (last == first || self.page_readable(last))
    }

    fn page_readable(&mut self, page: usize) -> bool {
        if page == self.confirmed {
            return true;
        }
        let readable = readable(page);
        if readable {
            self.confirmed = page;
        }
        readable
    }
}

/// True when the eight bytes at `address` can be read at this moment, found
/// out without touching them.
///
/// `rt_sigprocmask` copies its eight-byte `set` argument in from user memory
/// before it looks at `how`. With an invalid `how` it therefore fails with
/// `EFAULT` when the bytes are unreadable (unmapped or `PROT_NONE`) and with
/// `EINVAL` when they are readable, and changes nothing either way. It needs
/// no file descriptor and is a plain system call, so it is async-signal-safe
/// (Abseil's `AddressIsReadable` relies on the same behaviour). Any other
/// outcome counts as unreadable.
///
/// Emulators that implement the call in user space break this: Rosetta reads
/// the set itself and dies on an unreadable address, which is why the crate
/// never starts the sampler under it, and one that validates `how` first
/// reports everything readable, which [`probe_self_test`] catches.
#[cfg(target_os = "linux")]
fn readable(address: usize) -> bool {
    const INVALID_HOW: c_int = -1;
    const KERNEL_SIGSET_BYTES: usize = 8;
    if address < LOWEST_CODE_ADDRESS || !address.is_multiple_of(WORD) {
        return false;
    }
    // SAFETY: the kernel reads `KERNEL_SIGSET_BYTES` at `address` with
    // `copy_from_user`, which reports a bad address instead of faulting; the
    // old-set pointer is null and `how` is invalid, so no state changes.
    let status = unsafe {
        libc::syscall(
            libc::SYS_rt_sigprocmask,
            INVALID_HOW,
            address,
            0usize,
            KERNEL_SIGSET_BYTES,
        )
    };
    status == -1 && errno() == libc::EINVAL
}

/// Checks that [`readable`] tells a readable page from a `PROT_NONE` one on
/// the running kernel (or emulator, or sandbox).
#[cfg(target_os = "linux")]
fn probe_self_test(page_size: usize) -> bool {
    let local = 0usize;
    if !readable(&raw const local as usize) {
        return false;
    }
    // SAFETY: a fresh anonymous private mapping at an address the kernel
    // picks; nothing else refers to it.
    let page = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            page_size,
            libc::PROT_NONE,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
            -1,
            0,
        )
    };
    if page == libc::MAP_FAILED {
        return false;
    }
    let refuses_protected = !readable(page as usize);
    // SAFETY: `page` is the mapping created above, of `page_size` bytes, and
    // no pointer into it exists.
    let _: c_int = unsafe { libc::munmap(page, page_size) };
    refuses_protected
}

/// # Safety
///
/// `context` must be null or point at the `ucontext_t` the kernel handed to a
/// signal handler that has not returned yet.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
unsafe fn registers(context: *mut c_void) -> Option<Registers> {
    let context = context.cast::<libc::ucontext_t>();
    if context.is_null() {
        return None;
    }
    // SAFETY: non-null and valid per this function's contract.
    let machine = unsafe { (*context).uc_mcontext };
    if machine.is_null() {
        return None;
    }
    // SAFETY: the kernel filled `uc_mcontext` with a pointer to the saved
    // thread state, valid for as long as the context is.
    let state = unsafe { &(*machine).__ss };
    Some(Registers {
        pc: state.__pc as usize,
        fp: state.__fp as usize,
        sp: state.__sp as usize,
    })
}

/// # Safety
///
/// `context` must be null or point at the `ucontext_t` the kernel handed to a
/// signal handler that has not returned yet.
#[cfg(all(target_os = "macos", target_arch = "x86_64"))]
unsafe fn registers(context: *mut c_void) -> Option<Registers> {
    let context = context.cast::<libc::ucontext_t>();
    if context.is_null() {
        return None;
    }
    // SAFETY: non-null and valid per this function's contract.
    let machine = unsafe { (*context).uc_mcontext };
    if machine.is_null() {
        return None;
    }
    // SAFETY: the kernel filled `uc_mcontext` with a pointer to the saved
    // thread state, valid for as long as the context is.
    let state = unsafe { &(*machine).__ss };
    Some(Registers {
        pc: state.__rip as usize,
        fp: state.__rbp as usize,
        sp: state.__rsp as usize,
    })
}

/// # Safety
///
/// `context` must be null or point at the `ucontext_t` the kernel handed to a
/// signal handler that has not returned yet.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
unsafe fn registers(context: *mut c_void) -> Option<Registers> {
    let context = context.cast::<libc::ucontext_t>();
    if context.is_null() {
        return None;
    }
    // SAFETY: non-null and valid per this function's contract.
    let registers = unsafe { &(*context).uc_mcontext.gregs };
    let read = |index: c_int| {
        usize::try_from(index)
            .ok()
            .and_then(|index| registers.get(index))
            .map(|value| *value as usize)
    };
    Some(Registers {
        pc: read(libc::REG_RIP)?,
        fp: read(libc::REG_RBP)?,
        sp: read(libc::REG_RSP)?,
    })
}

/// # Safety
///
/// `context` must be null or point at the `ucontext_t` the kernel handed to a
/// signal handler that has not returned yet.
#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
unsafe fn registers(context: *mut c_void) -> Option<Registers> {
    let context = context.cast::<libc::ucontext_t>();
    if context.is_null() {
        return None;
    }
    // SAFETY: non-null and valid per this function's contract.
    let machine = unsafe { &(*context).uc_mcontext };
    Some(Registers {
        pc: machine.pc as usize,
        fp: *machine.regs.get(29)? as usize,
        sp: machine.sp as usize,
    })
}

#[cfg(target_os = "macos")]
fn errno_location() -> *mut c_int {
    // SAFETY: `__error` has no preconditions; it returns this thread's errno slot.
    unsafe { libc::__error() }
}

#[cfg(target_os = "linux")]
fn errno_location() -> *mut c_int {
    // SAFETY: `__errno_location` has no preconditions; it returns this thread's errno slot.
    unsafe { libc::__errno_location() }
}

fn errno() -> c_int {
    // SAFETY: the errno slot is valid for the life of the calling thread.
    unsafe { *errno_location() }
}

fn set_errno(value: c_int) {
    // SAFETY: the errno slot is valid for the life of the calling thread.
    unsafe { *errno_location() = value };
}
