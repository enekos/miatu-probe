//! Continuous CPU profiling for miatu.
//!
//! ```no_run
//! let _probe = miatu_probe::start(miatu_probe::Config::from_env())?;
//! // ... the application runs; dropping the guard stops sampling and flushes.
//! # Ok::<(), miatu_probe::Error>(())
//! ```
//!
//! The probe samples the process at `MIATU_PROFILE_HZ` (99) with
//! `setitimer(ITIMER_PROF)` and a `SIGPROF` handler, walks frame pointers in
//! the handler, and on its own threads turns the addresses into functions,
//! files and lines, encodes a gzip-compressed pprof profile every
//! `MIATU_PROFILE_PERIOD` (60 s) and posts it to `MIATU_URL`. Without
//! `MIATU_URL` and `MIATU_KEY`, or with `MIATU_PROBE=off`, [`start`] returns
//! an inert [`Probe`]; see [`Probe::disabled_reason`].
//!
//! # What the application must be built with
//!
//! - **Frame pointers**: `RUSTFLAGS="-C force-frame-pointers=yes"`, or in
//!   `.cargo/config.toml`:
//!
//!   ```toml
//!   [build]
//!   rustflags = ["-C", "force-frame-pointers=yes"]
//!   ```
//!
//!   Without them stacks are cut short or wrong (never unsafe: every frame
//!   record is checked against the thread's stack bounds before it is read).
//! - **Debug info** for names, files and line numbers: `debug = "limited"`
//!   (or more) in the release profile. `"line-tables-only"` works too, but
//!   functions then lose their module path (`burn_hot`, not
//!   `app::workload::burn_hot`). Symbols not
//!   stripped. Without them samples still carry function names where the
//!   symbol table has them.
//!
//! # Targets
//!
//! Linux and macOS on x86_64 and aarch64. Elsewhere the probe is inert, and
//! so it is for an x86_64 Linux binary translated by Rosetta on Apple silicon
//! (an `amd64` container on a Mac): timer signals crash that translator.
//!
//! # Signals
//!
//! The probe owns `SIGPROF` and the process profiling timer while it runs. It
//! does not start when another handler or an armed timer is already there.
//! When it stops it disarms the timer and leaves its handler installed, doing
//! nothing, for the rest of the process's life: a tick that is already on its
//! way must find a handler, and taking one away while ticks are in flight is
//! not safe on macOS. Slow system
//! calls that are not restartable can return `EINTR` more often, as under any
//! signal-based profiler.

mod buildid;
mod collector;
mod config;
mod http;
mod labels;
#[cfg(feature = "tracing")]
mod layer;
mod pprof;
mod ring;
#[cfg(all(
    any(target_os = "linux", target_os = "macos"),
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
mod sampler;
#[cfg(not(all(
    any(target_os = "linux", target_os = "macos"),
    any(target_arch = "x86_64", target_arch = "aarch64")
)))]
#[path = "sampler_stub.rs"]
mod sampler;
mod stackmap;
mod stats;
mod symbolize;
mod upload;

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::{Sender, channel, sync_channel};
use std::thread::JoinHandle;
use std::time::Duration;

pub use config::Config;
pub use labels::{OperationGuard, operation};
#[cfg(feature = "tracing")]
pub use layer::OperationLayer;
pub use sampler::Clock;
pub use stats::Stats;
pub use upload::{Delivery, MemorySink, Sink};

use collector::Collector;
use sampler::Sampler;
use stats::{Counters, log_once};
use upload::{Backoff, Uploader};

/// Windows waiting for the upload thread; a full queue drops the newest.
const WINDOW_QUEUE: usize = 4;

/// Why a [`Probe`] is not sampling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Disabled {
    /// `MIATU_PROBE=off` or [`Config::enabled`]`(false)`.
    Off,
    /// No `MIATU_URL`.
    MissingUrl,
    /// No `MIATU_KEY`.
    MissingKey,
    /// The URL is not `http://host…` or `https://host…`, or the service name is empty.
    InvalidUrl,
    /// An `https://` URL, but the crate was built without the `https` feature.
    HttpsUnsupported,
    /// A probe is already running in this process.
    AlreadyRunning,
    /// `SIGPROF` already has a handler (another profiler).
    SignalInUse,
    /// The process profiling timer is already armed (another profiler).
    TimerInUse,
    /// The process runs under Apple's Rosetta translation (an x86_64 image
    /// in a Linux VM on Apple silicon), where timer signals are not safe.
    Emulated,
    /// No sampler for this target, or the system refused the handler or timer.
    Unsupported,
    /// [`Clock::Wall`] was asked for on a system other than Linux.
    WallClockUnsupported,
}

impl fmt::Display for Disabled {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Off => "switched off",
            Self::MissingUrl => "MIATU_URL is not set",
            Self::MissingKey => "MIATU_KEY is not set",
            Self::InvalidUrl => "MIATU_URL is not an http(s) origin or the service name is empty",
            Self::HttpsUnsupported => "https URL but built without the `https` feature",
            Self::AlreadyRunning => "a probe is already running in this process",
            Self::SignalInUse => "SIGPROF already has a handler",
            Self::TimerInUse => "the profiling timer is already armed",
            Self::Emulated => "running under Rosetta translation, where signal sampling is unsafe",
            Self::Unsupported => "CPU sampling is not available on this system",
            Self::WallClockUnsupported => "wall-clock sampling needs Linux",
        })
    }
}

/// The probe could not be brought up at all.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// A probe thread could not be spawned.
    Spawn(std::io::Error),
    /// [`profile_for`] could not sample.
    Unavailable(Disabled),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Spawn(error) => write!(f, "could not spawn a probe thread: {error}"),
            Self::Unavailable(reason) => write!(f, "profiling unavailable: {reason}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Spawn(error) => Some(error),
            Self::Unavailable(_) => None,
        }
    }
}

struct Running {
    stop: Sender<()>,
    collector: JoinHandle<()>,
    uploader: JoinHandle<()>,
}

/// A running (or inert) probe. Dropping it stops the sampler, uploads what is
/// left within [`Config::flush_timeout`], and joins the probe's threads.
#[must_use = "dropping the probe stops profiling"]
pub struct Probe {
    running: Option<Running>,
    disabled: Option<Disabled>,
    counters: Arc<Counters>,
}

impl fmt::Debug for Probe {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Probe")
            .field("active", &self.is_active())
            .field("disabled", &self.disabled)
            .field("stats", &self.stats())
            .finish()
    }
}

const _: fn() = || {
    fn assert_send<T: Send>() {}
    assert_send::<Probe>();
};

impl Probe {
    fn inert(reason: Disabled) -> Self {
        Self {
            running: None,
            disabled: Some(reason),
            counters: Arc::default(),
        }
    }

    /// True while the sampler is armed.
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.running.is_some()
    }

    /// Why this probe never started; `None` for one that did.
    #[must_use]
    pub fn disabled_reason(&self) -> Option<Disabled> {
        self.disabled
    }

    /// Samples taken and dropped, uploads done and failed. Sample counters
    /// trail the handler by one collector tick (at most 100 ms).
    #[must_use]
    pub fn stats(&self) -> Stats {
        self.counters.snapshot()
    }

    /// Stops like `drop`, and returns the final counters.
    pub fn stop(mut self) -> Stats {
        self.shutdown();
        self.stats()
    }

    fn shutdown(&mut self) {
        let Some(running) = self.running.take() else {
            return;
        };
        drop(running.stop);
        // A probe thread's panic must not travel into the application: it is
        // counted, not resumed.
        for thread in [running.collector, running.uploader] {
            if thread.join().is_err() {
                stats::bump(&self.counters.thread_panics, 1);
            }
        }
    }
}

impl Drop for Probe {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Starts profiling and uploading as `config` says.
///
/// Returns an inert probe, not an error, when the probe is switched off, has
/// no URL or key, or cannot sample here; [`Probe::disabled_reason`] tells
/// which, and stderr gets one line unless [`Config::quiet`] is set.
///
/// # Errors
///
/// [`Error::Spawn`] when the operating system refuses a thread.
pub fn start(config: Config) -> Result<Probe, Error> {
    static LOGGED: AtomicBool = AtomicBool::new(false);
    stats::set_quiet(config.quiet);
    if !config.enabled {
        return Ok(Probe::inert(Disabled::Off));
    }
    let sink = config.endpoint().and_then(|endpoint| {
        let key = config.key.as_ref().ok_or(Disabled::MissingKey)?;
        Ok(http::HttpSink::new(endpoint, key))
    });
    match sink {
        Ok(sink) => {
            let probe = launch(&config, Box::new(sink), true)?;
            if probe.is_active() {
                let origin = config.url.as_ref().map(ToString::to_string);
                log_once(
                    &LOGGED,
                    format_args!(
                        "{}",
                        config::describe(&config, origin.as_deref().unwrap_or_default())
                    ),
                );
            }
            Ok(probe)
        }
        Err(reason) => {
            // A probe nobody configured stays quiet; half a configuration is a mistake.
            let unconfigured = config.url.is_none() && config.key.is_none();
            if !unconfigured {
                log_once(&LOGGED, format_args!("not started: {reason}"));
            }
            Ok(Probe::inert(reason))
        }
    }
}

/// Starts profiling and hands every finished profile to `sink` instead of the
/// network. URL and key are not needed; `MIATU_PROBE=off` still applies.
///
/// # Errors
///
/// [`Error::Spawn`] when the operating system refuses a thread.
pub fn start_with_sink(config: Config, sink: impl Sink) -> Result<Probe, Error> {
    stats::set_quiet(config.quiet);
    if !config.enabled {
        return Ok(Probe::inert(Disabled::Off));
    }
    launch(&config, Box::new(sink), false)
}

/// Samples this process at `hz` for `duration`, blocking the calling thread,
/// and returns one gzip-compressed pprof `Profile`.
///
/// # Errors
///
/// [`Error::Unavailable`] when the sampler cannot run (see [`Disabled`]) and
/// [`Error::Spawn`] when the operating system refuses a thread.
pub fn profile_for(duration: Duration, hz: u32) -> Result<Vec<u8>, Error> {
    let sink = MemorySink::new();
    let config = Config::new()
        .hz(hz)
        .period(Duration::MAX)
        .quiet(true)
        .keep_empty_windows();
    let probe = start_with_sink(config, sink.clone())?;
    if let Some(reason) = probe.disabled_reason() {
        return Err(Error::Unavailable(reason));
    }
    std::thread::sleep(duration);
    drop(probe);
    sink.take()
        .pop()
        .ok_or(Error::Unavailable(Disabled::Unsupported))
}

fn launch(config: &Config, sink: Box<dyn Sink>, announce: bool) -> Result<Probe, Error> {
    static LOGGED: AtomicBool = AtomicBool::new(false);
    // Checked before anything else touches signals: under Rosetta even the
    // sampler's start-up self-test is fatal.
    let started = if stackmap::has_rosetta(&stackmap::images()) {
        Err(Disabled::Emulated)
    } else {
        // Linux: the handler needs the stack ranges before the first tick.
        let _: Option<usize> = stackmap::refresh();
        Sampler::start(config.hz, config.clock)
    };
    let sampler = match started {
        Ok(sampler) => sampler,
        Err(reason) => {
            log_once(&LOGGED, format_args!("not started: {reason}"));
            let probe = Probe::inert(reason);
            stats::bump(&probe.counters.starts_refused, 1);
            return Ok(probe);
        }
    };

    if !sampler.unwinds() {
        static LOGGED_NO_STACKS: AtomicBool = AtomicBool::new(false);
        log_once(
            &LOGGED_NO_STACKS,
            format_args!("cannot check stack memory on this system; samples carry no call stacks"),
        );
    }

    let counters = Arc::new(Counters::default());
    let (stop, stop_requested) = channel();
    let (windows, queued_windows) = sync_channel(WINDOW_QUEUE);

    let uploader = Uploader {
        windows: queued_windows,
        sink,
        counters: Arc::clone(&counters),
        request_timeout: config.request_timeout,
        flush_timeout: config.flush_timeout,
        backoff: Backoff::new(config.retry_min, config.retry_max, upload::seed()),
        announce_first_delivery: announce,
    };
    let uploader = std::thread::Builder::new()
        .name("miatu-probe-up".to_owned())
        .spawn(move || {
            sampler::exclude_own_thread();
            uploader.run();
            sampler::forget_own_thread();
        })
        .map_err(Error::Spawn)?;

    let collector = Collector {
        sampler,
        stop: stop_requested,
        windows,
        counters: Arc::clone(&counters),
        period: config.period,
        period_nanos: config.period_nanos(),
        clock: config.clock,
        // Fast enough that the 512-slot buffer does not fill between drains.
        tick: Duration::from_millis(if config.hz > 200 { 20 } else { 100 }),
        keep_empty_windows: config.keep_empty_windows,
    };
    // If this spawn fails the closure is dropped with the collector inside:
    // the sampler disarms and the window sender closes, which ends the
    // uploader thread; it is detached at that point and exits on its own.
    let collector = std::thread::Builder::new()
        .name("miatu-probe".to_owned())
        .spawn(move || {
            sampler::exclude_own_thread();
            collector.run();
            sampler::forget_own_thread();
        })
        .map_err(Error::Spawn)?;

    Ok(Probe {
        running: Some(Running {
            stop,
            collector,
            uploader,
        }),
        disabled: None,
        counters,
    })
}
