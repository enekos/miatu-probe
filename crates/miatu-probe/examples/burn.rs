//! A workload with a known CPU split for end-to-end runs: `burn_hot` takes
//! about 70% and `burn_cold` about 30%, on a couple of threads.
//!
//! ```sh
//! MIATU_URL=http://127.0.0.1:4600 MIATU_KEY=… MIATU_SERVICE=burn MIATU_PROFILE_PERIOD=5 \
//!   cargo run --release --example burn -- --seconds 20
//! ```
//!
//! Options: `--seconds N` (default 10) or `--rounds N` for a fixed amount of
//! work per thread, `--threads N` (default 2), `--memory` to profile into
//! memory instead of the network, `--labels a,b` to label worker `i` with
//! the operation `labels[i % n]`. The probe is configured from the
//! environment and flushed before exit.

#[path = "../tests/support/workload.rs"]
#[allow(dead_code, reason = "the example uses part of the shared workload")]
mod workload;

use std::process::ExitCode;
use std::time::{Duration, Instant};

use miatu_probe::{Config, MemorySink};

struct Options {
    seconds: u64,
    rounds: Option<u64>,
    threads: usize,
    memory: bool,
    labels: Vec<String>,
}

fn options() -> Result<Options, String> {
    let mut options = Options {
        seconds: 10,
        rounds: None,
        threads: 2,
        memory: false,
        labels: Vec::new(),
    };
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let mut number = |name: &str| {
            args.next()
                .and_then(|value| value.parse::<u64>().ok())
                .ok_or_else(|| format!("{name} needs a number"))
        };
        match arg.as_str() {
            "--seconds" => options.seconds = number("--seconds")?,
            "--rounds" => options.rounds = Some(number("--rounds")?),
            "--threads" => {
                options.threads =
                    usize::try_from(number("--threads")?).map_err(|e| e.to_string())?
            }
            "--memory" => options.memory = true,
            "--labels" => {
                let list = args.next().ok_or("--labels needs a list")?;
                options.labels = list.split(',').map(str::to_owned).collect();
            }
            other => return Err(format!("unknown option {other}")),
        }
    }
    Ok(options)
}

fn main() -> ExitCode {
    let options = match options() {
        Ok(options) => options,
        Err(message) => {
            eprintln!("burn: {message}");
            return ExitCode::FAILURE;
        }
    };

    let sink = MemorySink::new();
    let started = if options.memory {
        miatu_probe::start_with_sink(Config::from_env(), sink.clone())
    } else {
        miatu_probe::start(Config::from_env())
    };
    let probe = match started {
        Ok(probe) => probe,
        Err(error) => {
            eprintln!("burn: {error}");
            return ExitCode::FAILURE;
        }
    };
    match probe.disabled_reason() {
        Some(reason) => eprintln!("burn: probe inert ({reason})"),
        None => eprintln!("burn: probe running"),
    }

    let clock = Instant::now();
    let rounds = match options.rounds {
        Some(rounds) => workload::burn_rounds(options.threads, rounds),
        None => workload::burn_for_labelled(
            options.threads,
            Duration::from_secs(options.seconds),
            &options.labels,
        ),
    };
    let wall = clock.elapsed();

    let stats = probe.stop();
    let stored: usize = sink.take().iter().map(Vec::len).sum();
    println!(
        "burn: rounds={rounds} wall_ms={:.1} samples={} dropped={} uploads_ok={} uploads_failed={} batches_dropped={} memory_sink_bytes={stored}",
        wall.as_secs_f64() * 1000.0,
        stats.samples_taken,
        stats.samples_dropped,
        stats.uploads_ok,
        stats.uploads_failed,
        stats.batches_dropped,
    );
    ExitCode::SUCCESS
}
