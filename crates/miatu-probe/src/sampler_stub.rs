//! Targets without a sampler: the probe stays inert.

use crate::Disabled;

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Counts {
    pub(crate) taken: u64,
    pub(crate) dropped: u64,
    pub(crate) pc_only: u64,
    pub(crate) depth_capped: u64,
}

#[derive(Debug)]
pub(crate) struct Sampler;

impl Sampler {
    pub(crate) fn start(_hz: u32, _clock: Clock) -> Result<Self, Disabled> {
        Err(Disabled::Unsupported)
    }

    pub(crate) fn refresh_threads(&mut self) {}

    pub(crate) fn timed_threads(&self) -> usize {
        0
    }

    pub(crate) fn halt(&mut self) {}

    pub(crate) fn drain(&mut self, _scratch: &mut Vec<usize>, _visit: impl FnMut(&[usize], u64)) {}

    pub(crate) fn counts(&self) -> Counts {
        Counts::default()
    }

    pub(crate) fn unwinds(&self) -> bool {
        false
    }

    pub(crate) fn take_stack_miss(&self) -> bool {
        false
    }
}

/// What the sampling timer counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Clock {
    /// Process CPU time.
    Cpu,
    /// Wall time, per thread (Linux).
    Wall,
}

pub(crate) fn exclude_own_thread() {}

pub(crate) fn forget_own_thread() {}

pub(crate) fn thread_key() -> usize {
    0
}

pub(crate) fn process_cpu_nanos() -> Option<u64> {
    None
}

pub(crate) fn loader_symbol(_address: usize) -> Option<String> {
    None
}
