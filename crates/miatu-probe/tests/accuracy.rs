//! The probe on a workload with a known 70/30 split, through the in-memory sink.

#![allow(clippy::unwrap_used, reason = "test helpers fail by panicking")]

mod support;

use std::sync::Mutex;
use std::time::Duration;

use miatu_probe::{Config, MemorySink};
use support::pprof::{self, Profile};
use support::workload;

/// The sampler is process-wide: one test at a time.
static ONE_PROBE: Mutex<()> = Mutex::new(());

const HZ: u32 = 199;
const THREADS: usize = 2;
const SECONDS: u64 = 4;

fn share(profile: &Profile, suffix: &str) -> f64 {
    let both =
        profile.total_through("workload::burn_hot") + profile.total_through("workload::burn_cold");
    100.0 * profile.total_through(suffix) as f64 / both as f64
}

#[test]
fn seventy_thirty_split_is_reported_within_five_points() {
    let _guard = ONE_PROBE.lock().unwrap_or_else(|e| e.into_inner());
    let sink = MemorySink::new();
    let config = Config::new()
        .hz(HZ)
        .period(Duration::from_secs(3600))
        .quiet(true);
    let probe = miatu_probe::start_with_sink(config, sink.clone()).unwrap();
    if support::skipped_under_emulation(&probe) {
        return;
    }
    assert_eq!(probe.disabled_reason(), None);
    assert!(probe.is_active());

    workload::burn_for(THREADS, Duration::from_secs(SECONDS));
    let stats = probe.stop();

    let mut profiles = sink.take();
    assert_eq!(profiles.len(), 1, "one window: the final flush");
    let profile = pprof::decode_gzipped(&profiles.pop().unwrap());

    assert_eq!(
        profile.sample_types,
        [
            ("samples".to_owned(), "count".to_owned()),
            ("cpu".to_owned(), "nanoseconds".to_owned())
        ]
    );
    assert_eq!(
        profile.period_type,
        ("cpu".to_owned(), "nanoseconds".to_owned())
    );
    let nominal = 1_000_000_000 / i64::from(HZ);
    assert!(
        (nominal..=nominal * 64).contains(&profile.period),
        "period {}",
        profile.period
    );
    assert!(profile.time_nanos > 1_700_000_000_000_000_000);
    let seconds = profile.duration_nanos as f64 / 1e9;
    assert!(
        (SECONDS as f64..SECONDS as f64 + 2.0).contains(&seconds),
        "{seconds}"
    );
    assert_eq!(profile.strings[0], "");
    for sample in &profile.samples {
        assert_eq!(sample.values.len(), 2);
        assert_eq!(sample.values[1], sample.values[0] * profile.period);
        assert!(!sample.location_ids.is_empty() && sample.location_ids.len() <= 512);
    }

    let samples: i64 = profile.samples.iter().map(|s| s.values[0]).sum();
    assert_eq!(
        samples as u64, stats.samples_taken,
        "every recorded sample is in the profile"
    );
    let expected = (THREADS as u64 * SECONDS * u64::from(HZ)) as f64;
    // The stored value is CPU time: two threads burned for SECONDS each.
    let cpu_seconds = profile.total() as f64 / 1e9;
    let burned = (THREADS as u64 * SECONDS) as f64;
    let hot = share(&profile, "workload::burn_hot");
    let cold = share(&profile, "workload::burn_cold");
    let in_workload = 100.0
        * (profile.total_through("workload::burn_hot")
            + profile.total_through("workload::burn_cold")) as f64
        / profile.total() as f64;
    let through_round =
        100.0 * profile.total_through("workload::round") as f64 / profile.total() as f64;
    println!(
        "cpu={cpu_seconds:.2}s of {burned:.0}s burned, period={}ns (nominal {nominal}ns) \
         samples={samples} (nominal rate would give {expected:.0}, {:.0}%) hot={hot:.1}% cold={cold:.1}% \
         in_workload={in_workload:.1}% through_round={through_round:.1}% stats={stats:?}",
        profile.period,
        100.0 * samples as f64 / expected
    );
    println!("outside the workload: {:?}", outside_workload(&profile));
    assert!(
        (cpu_seconds - burned).abs() <= burned * 0.15,
        "{cpu_seconds:.2}s of CPU reported, {burned}s burned"
    );

    assert!((hot - 70.0).abs() <= 5.0, "hot share {hot:.1}%");
    assert!((cold - 30.0).abs() <= 5.0, "cold share {cold:.1}%");
    // Two known losses, both larger in an unoptimised build: a sample taken in
    // the first instructions of a small function called from a burn function
    // has not pushed its frame yet, so its caller is missing; and a new
    // thread's samples carry no stack until the stack table is next read.
    assert!(
        in_workload >= 85.0,
        "only {in_workload:.1}% of samples are in the workload; the rest: {:#?}",
        outside_workload(&profile)
    );
    // Unwinding works: the callers of the burn functions are on the stacks.
    assert!(
        through_round >= 90.0,
        "only {through_round:.1}% of stacks reach `round`"
    );
    assert!(
        samples as f64 >= expected * 0.25,
        "{samples} samples, the nominal rate would give {expected}"
    );
    assert_eq!(stats.samples_dropped, 0);
    assert_eq!(stats.uploads_ok, 1);

    for name in ["workload::burn_hot", "workload::burn_cold"] {
        let frames = profile.frames_named(name);
        assert!(!frames.is_empty());
        for frame in frames {
            assert!(frame.filename.ends_with("workload.rs"), "{frame:?}");
            assert!(frame.line > 0, "{frame:?}");
        }
    }

    // Inlined frames are resolved innermost first: `churn` sits inside a burn function.
    let inlined = profile.samples.iter().any(|sample| {
        let first = sample.location_ids[0];
        let lines = &profile.locations[&first].lines;
        lines.len() >= 2
            && profile.functions[&lines[0].0]
                .name
                .ends_with("workload::churn")
            && profile.functions[&lines[1].0]
                .name
                .contains("workload::burn_")
    });
    assert!(
        inlined,
        "no leaf location with `churn` inlined into a burn function"
    );
}

#[test]
fn a_labelled_thread_is_reported_under_its_operation() {
    let _guard = ONE_PROBE.lock().unwrap_or_else(|e| e.into_inner());
    let sink = MemorySink::new();
    let config = Config::new()
        .hz(HZ)
        .period(Duration::from_secs(3600))
        .quiet(true);
    let probe = miatu_probe::start_with_sink(config, sink.clone()).unwrap();
    if support::skipped_under_emulation(&probe) {
        return;
    }
    let labelled = std::thread::spawn(|| {
        let _op = miatu_probe::operation("GET /hot");
        workload::burn_for(1, Duration::from_secs(2));
    });
    // `burn_for` runs its rounds on a thread of its own: label inside it.
    labelled.join().unwrap();
    std::thread::spawn(|| workload::burn_rounds_labelled(Duration::from_secs(2), "GET /labelled"))
        .join()
        .unwrap();
    workload::burn_for(1, Duration::from_secs(1));
    probe.stop();

    let profile = pprof::decode_gzipped(&sink.take().pop().unwrap());
    let labelled = profile.total_for_operation("GET /labelled") as f64;
    let plain = profile.total_for_operation("") as f64;
    let share = 100.0 * labelled / (labelled + plain);
    println!("labelled={labelled:.0} unlabelled={plain:.0} share={share:.1}%");
    // Two seconds labelled against three unlabelled (the guard on the
    // spawning thread does not reach `burn_for`'s own worker).
    assert!((share - 40.0).abs() <= 8.0, "labelled share {share:.1}%");
    assert_eq!(profile.total_for_operation("GET /hot"), 0);
}

#[cfg(target_os = "linux")]
#[inline(never)]
fn sleep_in_wall_test(duration: Duration) {
    std::thread::sleep(duration);
    std::hint::black_box(());
}

#[cfg(target_os = "linux")]
#[test]
fn wall_clock_sees_a_sleeping_thread_as_much_as_a_busy_one() {
    let _guard = ONE_PROBE.lock().unwrap_or_else(|e| e.into_inner());
    let sink = MemorySink::new();
    let config = Config::new()
        .hz(HZ)
        .clock(miatu_probe::Clock::Wall)
        .period(Duration::from_secs(3600))
        .quiet(true);
    let probe = miatu_probe::start_with_sink(config, sink.clone()).unwrap();
    if support::skipped_under_emulation(&probe) {
        return;
    }
    assert_eq!(probe.disabled_reason(), None);
    // The collector arms a timer for a new thread within a tick (100 ms).
    let sleeper = std::thread::spawn(|| sleep_in_wall_test(Duration::from_secs(3)));
    let burner = std::thread::spawn(|| {
        std::thread::sleep(Duration::from_millis(1));
        workload::burn_for(1, Duration::from_secs(3))
    });
    sleeper.join().unwrap();
    burner.join().unwrap();
    probe.stop();

    let profile = pprof::decode_gzipped(&sink.take().pop().unwrap());
    assert_eq!(
        profile.sample_types[1],
        ("wall".to_owned(), "nanoseconds".to_owned())
    );
    let slept = profile.total_through("sleep_in_wall_test") as f64 / 1e9;
    let burned = profile.total_through("workload::round") as f64 / 1e9;
    println!("wall: slept={slept:.2}s burned={burned:.2}s");
    assert!((2.4..=3.3).contains(&slept), "sleeping thread: {slept:.2}s");
    assert!(
        (2.4..=3.3).contains(&burned),
        "burning thread: {burned:.2}s"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn wall_clock_with_many_threads_keeps_every_sample() {
    const SLEEPERS: usize = 120;
    let _guard = ONE_PROBE.lock().unwrap_or_else(|e| e.into_inner());
    let config = Config::new()
        .hz(99)
        .clock(miatu_probe::Clock::Wall)
        .period(Duration::from_secs(3600))
        .quiet(true);
    let probe = miatu_probe::start_with_sink(config, MemorySink::new()).unwrap();
    if support::skipped_under_emulation(&probe) {
        return;
    }
    assert_eq!(probe.disabled_reason(), None);
    let sleepers: Vec<_> = (0..SLEEPERS)
        .map(|_| std::thread::spawn(|| sleep_in_wall_test(Duration::from_secs(3))))
        .collect();
    for sleeper in sleepers {
        sleeper.join().unwrap();
    }
    let stats = probe.stop();
    println!(
        "wall, {SLEEPERS} threads: taken={} dropped={}",
        stats.samples_taken, stats.samples_dropped
    );
    assert!(stats.samples_taken > 0);
    assert!(
        stats.samples_dropped * 100 <= stats.samples_taken,
        "dropped {} of {} samples",
        stats.samples_dropped,
        stats.samples_taken + stats.samples_dropped
    );
}

#[cfg(not(target_os = "linux"))]
#[test]
fn wall_clock_is_refused_off_linux() {
    let _guard = ONE_PROBE.lock().unwrap_or_else(|e| e.into_inner());
    let config = Config::new().clock(miatu_probe::Clock::Wall).quiet(true);
    let probe = miatu_probe::start_with_sink(config, MemorySink::new()).unwrap();
    assert_eq!(
        probe.disabled_reason(),
        Some(miatu_probe::Disabled::WallClockUnsupported)
    );
}

#[test]
fn profile_for_returns_one_profile_without_a_network() {
    let _guard = ONE_PROBE.lock().unwrap_or_else(|e| e.into_inner());
    let worker = std::thread::spawn(|| workload::burn_for(1, Duration::from_millis(1500)));
    let profiled = miatu_probe::profile_for(Duration::from_secs(1), 99);
    worker.join().unwrap();
    if matches!(
        profiled,
        Err(miatu_probe::Error::Unavailable(
            miatu_probe::Disabled::Emulated
        ))
    ) {
        println!("skipped: the probe does not sample under Rosetta translation");
        return;
    }
    let gzipped = profiled.unwrap();
    let profile = pprof::decode_gzipped(&gzipped);
    assert!(profile.total_through("workload::burn_hot") > 0);
    // The executable's mapping carries its build id (GNU note or LC_UUID).
    let exe = std::env::current_exe().unwrap();
    let exe = exe.to_string_lossy();
    let own = profile.mappings.iter().find(|m| m.filename == exe);
    assert!(
        own.is_some_and(|m| m.build_id.len() >= 32),
        "{exe}: {:#?}",
        profile.mappings
    );
    for sample in &profile.samples {
        for id in &sample.location_ids {
            assert_ne!(
                profile.locations[id].mapping_id, 0,
                "a location without a mapping"
            );
        }
    }
    assert!(profile.period >= 1_000_000_000 / 99);

    // Nothing running: still one (empty) profile, and the sampler is free again.
    let idle =
        pprof::decode_gzipped(&miatu_probe::profile_for(Duration::from_millis(150), 99).unwrap());
    assert_eq!(idle.sample_types.len(), 2);
}

#[test]
fn inert_without_url_or_key_or_when_off() {
    use miatu_probe::Disabled;
    let cases = [
        (Config::new().quiet(true), Disabled::MissingUrl),
        (
            Config::new().quiet(true).url("http://127.0.0.1:9"),
            Disabled::MissingKey,
        ),
        (
            Config::new()
                .quiet(true)
                .url("http://127.0.0.1:9")
                .key("k")
                .enabled(false),
            Disabled::Off,
        ),
        (
            Config::new().quiet(true).url("gopher://x").key("k"),
            Disabled::InvalidUrl,
        ),
    ];
    for (config, reason) in cases {
        let probe = miatu_probe::start(config).unwrap();
        assert!(!probe.is_active());
        assert_eq!(probe.disabled_reason(), Some(reason));
        assert_eq!(probe.stats(), miatu_probe::Stats::default());
    }
}

/// The costliest stacks that pass through neither burn function, leaf first.
fn outside_workload(profile: &support::pprof::Profile) -> Vec<(i64, String)> {
    let mut stacks: std::collections::HashMap<String, i64> = std::collections::HashMap::new();
    for sample in &profile.samples {
        let frames = profile.frames(sample);
        if frames.iter().any(|f| {
            f.name.ends_with("workload::burn_hot") || f.name.ends_with("workload::burn_cold")
        }) {
            continue;
        }
        let stack: Vec<&str> = frames.iter().take(6).map(|f| f.name.as_str()).collect();
        let shown = if stack.is_empty() {
            "[no frame]".to_owned()
        } else {
            stack.join(" < ")
        };
        *stacks.entry(shown).or_default() += sample.values.first().copied().unwrap_or(0);
    }
    let mut ranked: Vec<(i64, String)> = stacks.into_iter().map(|(k, v)| (v, k)).collect();
    ranked.sort_unstable_by(|a, b| b.cmp(a));
    ranked.truncate(8);
    ranked
}
