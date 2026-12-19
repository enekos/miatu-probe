//! Overhead budget: the same fixed amount of work with the probe off and on,
//! alternating, and the median slowdown checked against a budget.
//!
//! ```sh
//! cargo run --release --example overhead -- [--pairs 7] [--rounds 400] [--budget 3.0] [--hz 99]
//! ```
//!
//! Each pair runs the workload once without a probe and once with one
//! sampling at `--hz` into memory, one-second windows so symbolisation and
//! encoding run during the work too. Exits 1 when the median slowdown is
//! above `--budget` percent.

#[path = "../tests/support/workload.rs"]
#[allow(dead_code, reason = "the example uses part of the shared workload")]
mod workload;

use std::process::ExitCode;
use std::time::{Duration, Instant};

use miatu_probe::{Config, MemorySink};

struct Options {
    pairs: usize,
    rounds: u64,
    budget: f64,
    hz: u32,
    threads: usize,
}

fn options() -> Result<Options, String> {
    let mut options = Options {
        pairs: 7,
        rounds: 400,
        budget: 3.0,
        hz: 99,
        threads: 2,
    };
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let value = args.next().ok_or_else(|| format!("{arg} needs a value"))?;
        let bad = |e: &dyn std::fmt::Display| format!("{arg}: {e}");
        match arg.as_str() {
            "--pairs" => options.pairs = value.parse().map_err(|e| bad(&e))?,
            "--rounds" => options.rounds = value.parse().map_err(|e| bad(&e))?,
            "--budget" => options.budget = value.parse().map_err(|e| bad(&e))?,
            "--hz" => options.hz = value.parse().map_err(|e| bad(&e))?,
            "--threads" => options.threads = value.parse().map_err(|e| bad(&e))?,
            other => return Err(format!("unknown option {other}")),
        }
    }
    Ok(options)
}

fn timed(options: &Options) -> Duration {
    let started = Instant::now();
    std::hint::black_box(workload::burn_rounds(options.threads, options.rounds));
    started.elapsed()
}

fn median(values: &mut [f64]) -> f64 {
    values.sort_by(f64::total_cmp);
    values[values.len() / 2]
}

fn main() -> ExitCode {
    let options = match options() {
        Ok(options) => options,
        Err(message) => {
            eprintln!("overhead: {message}");
            return ExitCode::FAILURE;
        }
    };
    // Warm caches and the frequency governor before measuring.
    let _ = timed(&options);

    let mut off = Vec::new();
    let mut on = Vec::new();
    let mut ratios = Vec::new();
    let mut samples = 0;
    for _ in 0..options.pairs {
        let base = timed(&options).as_secs_f64();
        let sink = MemorySink::new();
        let config = Config::new()
            .hz(options.hz)
            .period(Duration::from_secs(1))
            .quiet(true);
        let probe = match miatu_probe::start_with_sink(config, sink.clone()) {
            Ok(probe) => probe,
            Err(error) => {
                eprintln!("overhead: {error}");
                return ExitCode::FAILURE;
            }
        };
        if let Some(reason) = probe.disabled_reason() {
            println!("overhead: skipped, the probe cannot sample here ({reason})");
            return ExitCode::SUCCESS;
        }
        let probed = timed(&options).as_secs_f64();
        samples += probe.stop().samples_taken;
        drop(sink.take());
        off.push(base);
        on.push(probed);
        ratios.push(100.0 * (probed - base) / base);
    }
    let slowdown = median(&mut ratios);
    println!(
        "overhead: {} pairs, {} rounds on {} threads at {} Hz: off {:.3}s, on {:.3}s (medians), \
         slowdown {slowdown:.2}% (budget {:.1}%), {samples} samples",
        options.pairs,
        options.rounds,
        options.threads,
        options.hz,
        median(&mut off),
        median(&mut on),
        options.budget,
    );
    if slowdown > options.budget {
        eprintln!(
            "overhead: {slowdown:.2}% is over the {:.1}% budget",
            options.budget
        );
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
