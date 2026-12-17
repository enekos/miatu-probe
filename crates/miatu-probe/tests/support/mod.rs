//! Shared by the integration tests: a pprof decoder and the 70/30 workload.
#![allow(dead_code, reason = "each test binary uses a different part")]
#![allow(clippy::unwrap_used, reason = "test helpers fail by panicking")]

pub mod pprof;
pub mod workload;

/// True (after saying so) when the probe refuses to sample because the test
/// binary runs under Rosetta translation; such a test has nothing to check.
pub fn skipped_under_emulation(probe: &miatu_probe::Probe) -> bool {
    let emulated = probe.disabled_reason() == Some(miatu_probe::Disabled::Emulated);
    if emulated {
        println!("skipped: the probe does not sample under Rosetta translation");
    }
    emulated
}
