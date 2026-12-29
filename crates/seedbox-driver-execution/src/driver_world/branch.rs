//! Host-side branching session over prepared native Driver worlds.
//!
//! Connects prepared OCI/Driver worlds to in-memory branching and in-place PV
//! snapshot rewind without starting a server or re-preparing images.
use super::{
    build,
    native::{self, Factory, Native},
};
use crate::{Error, Result};
use seedbox_driver::driver::{
    Checkpoint, Driver, LinkPolicy, NetworkConfig, NetworkPolicy, NetworkSetup,
};
use seedbox_engine_protocol::driver_world as wire;
use seedbox_machine::machine::{
    ExecutionEvidence, Machine as MachineTrait, RunContext, SplitRun, StateEvidence, StopReason,
    Timestamp,
};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

#[cfg(any(
    all(target_os = "linux", target_arch = "x86_64"),
    all(target_arch = "aarch64", any(target_os = "linux", target_os = "macos"))
))]
pub use seedbox_machine_pv::machine::pv::{Restored, Retention};

#[cfg(not(any(
    all(target_os = "linux", target_arch = "x86_64"),
    all(target_arch = "aarch64", any(target_os = "linux", target_os = "macos"))
)))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Retention {
    pub limit_bytes: u64,
    pub verify: bool,
}

/// Native machine owned by a host branching [`Session`].
pub struct Machine(Native);

/// In-memory machine snapshot retaining its machine name for restore.
pub struct Snapshot {
    name: String,
    inner: native::Snapshot,
}

impl Snapshot {
    /// Export a retained PV snapshot once to an immutable file beneath `dir` so
    /// parallel lanes can restore independent workers concurrently.
    pub fn detach(&self, dir: &Path) -> std::result::Result<Self, String> {
        Ok(Self {
            name: self.name.clone(),
            inner: self.inner.detach(dir)?,
        })
    }
}

impl SplitRun<(), String> for Machine {
    fn start(
        &mut self,
        context: &mut RunContext<'_, ()>,
        upto: Timestamp,
    ) -> std::result::Result<Option<StopReason>, String> {
        self.0
            .split_run()
            .expect("split_run called only when supported")
            .start(context, upto)
    }

    fn ready(&mut self) -> bool {
        self.0
            .split_run()
            .expect("split_run called only when supported")
            .ready()
    }

    fn watch_reply(&mut self, ticket: u64) -> Option<std::os::fd::RawFd> {
        self.0.split_run()?.watch_reply(ticket)
    }

    fn finish(
        &mut self,
        context: &mut RunContext<'_, ()>,
    ) -> std::result::Result<StopReason, String> {
        self.0
            .split_run()
            .expect("split_run called only when supported")
            .finish(context)
    }
}

impl MachineTrait for Machine {
    type Context = ();
    type Error = String;
    type Snapshot = Snapshot;

    fn run(
        &mut self,
        context: &mut RunContext<'_, ()>,
        upto: Timestamp,
    ) -> std::result::Result<StopReason, String> {
        self.0.run(context, upto)
    }

    fn timed_inbox(&self) -> bool {
        self.0.timed_inbox()
    }

    fn split_run(&mut self) -> Option<&mut dyn SplitRun<(), String>> {
        if self.0.split_run().is_some() {
            Some(self)
        } else {
            None
        }
    }

    fn snapshot(&mut self) -> std::result::Result<Snapshot, String> {
        let name = self.0.name().to_owned();
        let inner = self.0.snapshot()?;
        Ok(Snapshot { name, inner })
    }

    fn state_evidence(&mut self) -> std::result::Result<Option<StateEvidence>, String> {
        self.0.state_evidence()
    }

    fn execution_evidence(&mut self) -> std::result::Result<Option<ExecutionEvidence>, String> {
        self.0.execution_evidence()
    }

    fn take_fault_counts(
        &mut self,
        id: u64,
    ) -> std::result::Result<Option<seedbox_machine::pv::FaultCounts>, String> {
        self.0.take_fault_counts(id)
    }

    fn take_coverage(
        &mut self,
    ) -> std::result::Result<Option<seedbox_machine::machine::BlockCoverage>, String> {
        self.0.take_coverage()
    }

    fn disk_telemetry(
        &mut self,
    ) -> std::result::Result<Option<seedbox_machine::machine::DiskTelemetry>, String> {
        self.0.disk_telemetry()
    }

    fn preview_crash_modes(
        &mut self,
        modes: &[seedbox_machine::pv::CrashDiskMode],
    ) -> std::result::Result<Option<Vec<(seedbox_machine::pv::CrashDiskMode, u64, String)>>, String>
    {
        self.0.preview_crash_modes(modes)
    }
}

/// Summary of how the machines in the most recent [`Session::restore`] restored.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RestoreStats {
    pub rewound: usize,
    pub exported: usize,
    pub loaded: usize,
    pub deferred: usize,
    pub pages_rewritten: u64,
}

/// Reusable host branching session for one prepared Driver world and seed.
pub struct Session {
    prepared: wire::Prepared,
    assets: build::Assets,
    seed: u64,
    scratch: PathBuf,
    retention: Option<Retention>,
    /// Loaded once per session and shared across `boot()` and `restore()` so
    /// every restore does not re-read the kernel, init, translator and mke2fs
    /// assets from disk.
    factory: Arc<Mutex<Factory>>,
    coverage: bool,
    last_restore: RestoreStats,
}

fn bad(message: impl Into<String>) -> Error {
    Error::Integrity(message.into())
}

impl Session {
    /// Materialize the factory assets once and prepare a branching session.
    pub fn open(
        prepared: wire::Prepared,
        runtime: Option<crate::runtime_assets::Inputs>,
        seed: u64,
        output: &Path,
        retention: Option<Retention>,
    ) -> Result<Self> {
        super::policy::check_optional(prepared.inventory.backend_policy()).map_err(bad)?;
        super::controller::resolve(
            &prepared.inventory,
            &prepared.oracle.name,
            prepared.network.latency_ns,
        )?;
        super::policy::admit(&prepared.inventory).map_err(bad)?;
        let scratch = output.join(super::NATIVE_SCRATCH);
        fs::create_dir_all(&scratch)?;
        let binding = match runtime {
            Some(inputs) => Some(super::binding::Binding::new(inputs)?),
            None => None,
        };
        let wire_binding = binding.as_ref().map(|b| &b.wire);
        let mut assets = build::materialize_factory(
            &prepared.inventory,
            build::pv_engine(&prepared.inventory),
            output,
            wire_binding,
        )?;
        if let Some(binding) = binding {
            assets.inputs = Some(binding.retained_inputs());
        }
        let factory = load_factory(&assets, &scratch, retention).map_err(bad)?;
        Ok(Self {
            prepared,
            assets,
            seed,
            scratch,
            retention,
            factory: Arc::new(Mutex::new(factory)),
            coverage: false,
            last_restore: RestoreStats::default(),
        })
    }

    /// Have every machine this session boots or restores from now on record
    /// which application code it runs, for `take_coverage`. Costs host time in
    /// each block a guest compiles. It moves no guest and no witness, but the
    /// guest keeps a note of it in RAM, so a digest of all of RAM differs.
    ///
    /// Only the ARM64 PV translator reports coverage; any other machine is an
    /// error here, not a run that records none.
    pub fn record_coverage(&mut self) -> Result<()> {
        if !cfg!(target_arch = "aarch64")
            || !matches!(self.prepared.inventory, wire::Inventory::Pv { .. })
        {
            return Err(bad(
                "code coverage needs PV machines on an ARM64 host: nothing else reports it",
            ));
        }
        self.coverage = true;
        Ok(())
    }

    pub fn seed(&self) -> u64 {
        self.seed
    }

    pub fn oracle_name(&self) -> &str {
        &self.prepared.oracle.name
    }

    pub fn service_names(&self) -> Vec<String> {
        self.prepared
            .machines
            .iter()
            .map(|machine| machine.name.clone())
            .collect()
    }

    pub fn prepared(&self) -> &wire::Prepared {
        &self.prepared
    }

    pub fn last_restore(&self) -> RestoreStats {
        self.last_restore
    }

    /// Boot a fresh Driver world from the prepared inputs.
    pub fn boot(&self) -> Result<Driver<Machine>> {
        let factory = Arc::clone(&self.factory);
        let (oracle, machines, spawned) = build::conversion::definitions(&self.prepared)?;
        let mut ahead: std::collections::BTreeSet<String> = std::iter::once(oracle.name.clone())
            .chain(machines.iter().map(|machine| machine.name.clone()))
            .collect();
        let network = NetworkConfig::new(
            Duration::from_nanos(self.prepared.network.latency_ns),
            Duration::from_nanos(self.prepared.network.jitter_ns),
            self.prepared.network.loss_ppm,
        )
        .map_err(|e| bad(e.to_string()))?;
        let network = NetworkSetup::new(
            network,
            self.prepared.network.bandwidth_bps,
            self.prepared.network.queue_bound_ns,
            self.prepared
                .network
                .links
                .iter()
                .map(|link| LinkPolicy {
                    from: link.from.clone(),
                    to: link.to.clone(),
                    policy: NetworkPolicy {
                        latency_ns: link.latency_ns,
                        jitter_ns: link.jitter_ns,
                        loss_ppm: link.loss_ppm,
                        bandwidth_bps: link.bandwidth_bps,
                        queue_bound_ns: link.queue_bound_ns,
                    },
                })
                .collect(),
        )
        .map_err(bad)?;
        let network = super::controller::resolve(
            &self.prepared.inventory,
            &self.prepared.oracle.name,
            self.prepared.network.latency_ns,
        )?
        .configure(network)?;
        let coverage = self.coverage;
        let mut driver = Driver::new_seeded(
            Timestamp::from_nanos(0),
            Duration::from_nanos(self.prepared.quantum_ns),
            self.seed,
            || Ok(()),
            oracle,
            machines,
            spawned,
            network,
            move |definition| {
                let mut machine = factory
                    .lock()
                    .map_err(|_| "branch factory poisoned".to_owned())?
                    .create(definition)?;
                if coverage {
                    machine.record_coverage()?;
                }
                if ahead.remove(&definition.name) {
                    machine.load_ahead();
                }
                Ok(Machine(machine))
            },
        )
        .map_err(|e| bad(e.to_string()))?;
        driver
            .allow_crashes(build::allow_crashes(&self.prepared))
            .map_err(|e| bad(e.to_string()))?;
        driver
            .stagger_boots(seedbox_driver::driver::BOOT_SPREAD)
            .map_err(|e| bad(e.to_string()))?;
        driver.set_engine(super::actions::engine(&self.prepared.inventory));
        Ok(driver)
    }

    /// Restore a Driver world from an in-memory checkpoint, re-attaching
    /// snapshot retention so branches stay rewindable in place.
    pub fn restore(
        &mut self,
        checkpoint: &Checkpoint<Snapshot>,
    ) -> std::result::Result<Driver<Machine>, seedbox_driver::driver::Error<String>> {
        let factory = Arc::clone(&self.factory);
        let limits =
            build::native_limits(0).map_err(|error| seedbox_driver::driver::Error::Machine {
                id: seedbox_driver::driver::MachineId::ORACLE,
                source: error.to_string(),
            })?;
        let stats = std::sync::Mutex::new(RestoreStats::default());
        let inventory = &self.assets.inventory;
        let executable = &self.assets.executable;
        let scratch = &self.scratch;
        let retention = self.retention;
        let coverage = self.coverage;
        let mut driver = Driver::<Machine>::from_checkpoint_parallel(
            checkpoint,
            || Ok(()),
            |snapshot| {
                #[allow(unused_mut)]
                let mut native = Native::restore(
                    snapshot.name.clone(),
                    inventory,
                    executable,
                    &snapshot.inner,
                    &limits,
                    scratch,
                )?;
                #[cfg(any(
                    all(target_os = "linux", target_arch = "x86_64"),
                    all(target_arch = "aarch64", any(target_os = "linux", target_os = "macos"))
                ))]
                {
                    let mut stats = stats.lock().expect("restore stats lock");
                    match native.restored() {
                        Some(Restored::Rewound { pages }) => {
                            stats.rewound += 1;
                            stats.pages_rewritten += pages;
                        }
                        Some(Restored::Exported) => stats.exported += 1,
                        Some(Restored::Loaded) => stats.loaded += 1,
                        Some(Restored::Deferred) => stats.deferred += 1,
                        _ => {}
                    }
                    drop(stats);
                    if let Some(retention) = retention {
                        native.retain_snapshots(retention);
                    }
                }
                #[cfg(not(any(
                    all(target_os = "linux", target_arch = "x86_64"),
                    all(target_arch = "aarch64", any(target_os = "linux", target_os = "macos"))
                )))]
                let _ = retention;
                if coverage {
                    native.record_coverage()?;
                }
                Ok(Machine(native))
            },
            move |definition| {
                let mut machine = factory
                    .lock()
                    .map_err(|_| "branch factory poisoned".to_owned())?
                    .create(definition)?;
                if coverage {
                    machine.record_coverage()?;
                }
                Ok(Machine(machine))
            },
        )?;
        driver.set_engine(super::actions::engine(&self.prepared.inventory));
        self.last_restore = stats.into_inner().expect("restore stats lock");
        Ok(driver)
    }
}

fn load_factory(
    assets: &build::Assets,
    scratch: &Path,
    retention: Option<Retention>,
) -> std::result::Result<Factory, String> {
    let factory = Factory::load(
        &assets.inventory,
        &assets.executable,
        &assets.guest_assets,
        assets.inputs.clone(),
        scratch,
    )?;
    #[cfg(any(
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_arch = "aarch64", any(target_os = "linux", target_os = "macos"))
    ))]
    let factory = match retention {
        Some(retention) => factory.with_retained_snapshots(retention),
        None => factory,
    };
    #[cfg(not(any(
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_arch = "aarch64", any(target_os = "linux", target_os = "macos"))
    )))]
    let _ = retention;
    Ok(factory)
}
