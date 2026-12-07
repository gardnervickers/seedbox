//! What one launch reports, at every tier.
use crate::rusage::Counters;
use serde::Serialize;
use std::collections::BTreeMap;

#[derive(Clone, Debug, Default, Serialize)]
pub struct Measure {
    /// The primary value, in ns: the work window where the fixture marks
    /// one (C: the fixture's own clock; P: host time between the two
    /// breakpoint hits), else the whole launch (J: the CLI's wall time).
    pub value_ns: u64,
    /// Host wall time of the whole launch, start to exit.
    pub whole_ns: u64,
    /// P: host time from the first run to the start marker (boot and start-up).
    pub start_ns: Option<u64>,
    /// The fixture's own window (C: host clock; P: simulated clock).
    pub fixture_ns: Option<u64>,
    /// Simulated ns of the window (P) or of the run (J).
    pub sim_ns: Option<u64>,
    /// Simulated ns at the application's exit (P).
    pub sim_total_ns: Option<u64>,
    /// Verified work: the fixture's check, or the project's verdict.
    pub check: String,
    /// Worker counters over the window and over the whole launch (P, macOS).
    pub window_counters: Option<Counters>,
    pub whole_counters: Option<Counters>,
    /// J: stage walls, the run's resolved inputs (epoch, images) and its id.
    pub stages: BTreeMap<String, u64>,
    pub resolved: BTreeMap<String, String>,
}

impl Measure {
    /// The share of worker cycles on performance cores, where measured.
    pub fn p_share(&self) -> Option<f64> {
        self.window_counters
            .or(self.whole_counters)
            .and_then(|c| c.p_share())
    }
}

pub fn elapsed_ns(since: std::time::Instant) -> u64 {
    since.elapsed().as_nanos().try_into().unwrap_or(u64::MAX)
}
