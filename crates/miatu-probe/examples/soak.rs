//! Soak: the probe profiles a busy process for a long time while the server
//! is unreachable, and its memory must stay bounded.
//!
//! ```sh
//! cargo run --release --example soak -- [--seconds 60] [--growth-mib 24] [--mode refused|silent]
//! ```
//!
//! `refused` points the probe at a port nobody listens on; `silent` at a
//! server that accepts connections and never answers, so every upload waits
//! out its timeout. Windows are 0.5 s, so the retry queue fills within
//! seconds and stays full. RSS is read with `ps` every second; the check is
//! the growth from the end of the first tenth of the run (when the queue is
//! full and the symbol cache warm) to the peak after it. Exits 1 above
//! `--growth-mib`.

#[path = "../tests/support/workload.rs"]
#[allow(dead_code, reason = "the example uses part of the shared workload")]
mod workload;

use std::net::TcpListener;
use std::process::{Command, ExitCode};
use std::time::{Duration, Instant};

use miatu_probe::Config;

fn rss_kib() -> Option<u64> {
    let out = Command::new("ps")
        .args(["-o", "rss=", "-p", &std::process::id().to_string()])
        .output()
        .ok()?;
    String::from_utf8_lossy(&out.stdout).trim().parse().ok()
}

fn main() -> ExitCode {
    let mut seconds = 60u64;
    let mut growth_mib = 24u64;
    let mut silent = false;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let value = args.next().unwrap_or_default();
        match arg.as_str() {
            "--seconds" => seconds = value.parse().unwrap_or(seconds),
            "--growth-mib" => growth_mib = value.parse().unwrap_or(growth_mib),
            "--mode" => silent = value == "silent",
            other => {
                eprintln!("soak: unknown option {other}");
                return ExitCode::FAILURE;
            }
        }
    }

    // `silent`: a listener whose backlog takes connections nobody reads.
    let listener = TcpListener::bind("127.0.0.1:0").ok();
    let url = match (&listener, silent) {
        (Some(listener), true) => match listener.local_addr() {
            Ok(addr) => format!("http://{addr}"),
            Err(_) => return ExitCode::FAILURE,
        },
        _ => {
            // Bound then dropped: nothing listens there now.
            let port = TcpListener::bind("127.0.0.1:0")
                .and_then(|l| l.local_addr())
                .map(|a| a.port())
                .unwrap_or(9);
            format!("http://127.0.0.1:{port}")
        }
    };
    let config = Config::new()
        .url(url)
        .key("soak")
        .service("soak")
        .period(Duration::from_millis(500))
        .request_timeout(Duration::from_secs(2))
        .retry_backoff(Duration::from_millis(100), Duration::from_secs(1))
        .quiet(true);
    let probe = match miatu_probe::start(config) {
        Ok(probe) => probe,
        Err(error) => {
            eprintln!("soak: {error}");
            return ExitCode::FAILURE;
        }
    };
    if let Some(reason) = probe.disabled_reason() {
        println!("soak: skipped, the probe cannot sample here ({reason})");
        return ExitCode::SUCCESS;
    }

    let started = Instant::now();
    let deadline = Duration::from_secs(seconds);
    let warm = deadline / 10;
    let worker = std::thread::spawn(move || workload::burn_for(2, deadline));
    let (mut baseline, mut peak, mut first) = (None, 0u64, 0u64);
    while started.elapsed() < deadline {
        std::thread::sleep(Duration::from_secs(1));
        let Some(rss) = rss_kib() else { continue };
        if first == 0 {
            first = rss;
        }
        if started.elapsed() >= warm {
            baseline.get_or_insert(rss);
            peak = peak.max(rss);
        }
    }
    if worker.join().is_err() {
        return ExitCode::FAILURE;
    }
    let stats = probe.stop();
    let baseline = baseline.unwrap_or(first);
    let growth = peak.saturating_sub(baseline);
    println!(
        "soak: {seconds}s, server {}: rss first {:.1} MiB, after warm-up {:.1} MiB, peak {:.1} MiB, \
         growth {:.1} MiB (budget {growth_mib} MiB); samples={} uploads_failed={} batches_dropped={}",
        if silent { "silent" } else { "refusing" },
        first as f64 / 1024.0,
        baseline as f64 / 1024.0,
        peak as f64 / 1024.0,
        growth as f64 / 1024.0,
        stats.samples_taken,
        stats.uploads_failed,
        stats.batches_dropped,
    );
    drop(listener);
    if growth > growth_mib * 1024 {
        eprintln!("soak: memory grew {:.1} MiB", growth as f64 / 1024.0);
        return ExitCode::FAILURE;
    }
    if stats.uploads_failed == 0 {
        eprintln!("soak: no upload was attempted");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
