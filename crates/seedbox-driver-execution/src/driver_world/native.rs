//! The retained worker's closed native sum, not a backend registry.
#[cfg(test)]
mod tests;
use super::checkpoint::Opened;
use seedbox_engine_protocol::driver_world::Inventory;
use seedbox_machine::machine::{Machine, RunContext, SplitRun, StopReason, Timestamp};
use std::{
    io::{Read, Write},
    path::Path,
};

#[cfg(any(
    all(target_os = "linux", target_arch = "x86_64"),
    all(target_arch = "aarch64", any(target_os = "linux", target_os = "macos"))
))]
use seedbox_machine_pv::machine::pv;
use seedbox_machine_tcg::machine::tcg;

pub(super) enum Native {
    #[cfg(any(
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_arch = "aarch64", any(target_os = "linux", target_os = "macos"))
    ))]
    Pv {
        name: String,
        machine: Box<pv::PVMachine>,
    },
    Tcg {
        name: String,
        machine: Box<tcg::TcgMachine>,
    },
}
pub(super) enum Snapshot {
    #[cfg(any(
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_arch = "aarch64", any(target_os = "linux", target_os = "macos"))
    ))]
    Pv(Box<pv::Snapshot>),
    Tcg(Box<tcg::Snapshot>),
    /// Only an already-verified descriptor, never a decoded native RAM image.
    Retained(Opened),
}
#[cfg(any(
    all(target_os = "linux", target_arch = "x86_64"),
    all(target_arch = "aarch64", any(target_os = "linux", target_os = "macos"))
))]
impl Native {
    fn split_pv(&mut self) -> &mut pv::PVMachine {
        match self {
            Self::Pv { machine, .. } => machine,
            Self::Tcg { .. } => unreachable!("only PV exposes split runs"),
        }
    }
}
#[cfg(any(
    all(target_os = "linux", target_arch = "x86_64"),
    all(target_arch = "aarch64", any(target_os = "linux", target_os = "macos"))
))]
impl SplitRun<(), String> for Native {
    fn start(
        &mut self,
        context: &mut RunContext<'_, ()>,
        upto: Timestamp,
    ) -> Result<Option<StopReason>, String> {
        self.split_pv()
            .start(context, upto)
            .map_err(|e| e.to_string())
    }
    fn watch_reply(&mut self, ticket: u64) -> Option<std::os::fd::RawFd> {
        self.split_pv().watch_reply(ticket)
    }
    fn ready(&mut self) -> bool {
        self.split_pv().ready()
    }
    fn finish(&mut self, context: &mut RunContext<'_, ()>) -> Result<StopReason, String> {
        self.split_pv().finish(context).map_err(|e| e.to_string())
    }
}
impl Machine for Native {
    type Context = ();
    type Error = String;
    type Snapshot = Snapshot;
    fn run(
        &mut self,
        context: &mut RunContext<'_, ()>,
        upto: Timestamp,
    ) -> Result<StopReason, String> {
        match self {
            #[cfg(any(
                all(target_os = "linux", target_arch = "x86_64"),
                all(target_arch = "aarch64", any(target_os = "linux", target_os = "macos"))
            ))]
            Self::Pv { machine, .. } => machine.run(context, upto).map_err(|e| e.to_string()),
            Self::Tcg { machine, .. } => machine.run(context, upto).map_err(|e| e.to_string()),
        }
    }
    fn timed_inbox(&self) -> bool {
        match self {
            #[cfg(any(
                all(target_os = "linux", target_arch = "x86_64"),
                all(target_arch = "aarch64", any(target_os = "linux", target_os = "macos"))
            ))]
            Self::Pv { machine, .. } => machine.timed_inbox(),
            Self::Tcg { .. } => false,
        }
    }
    fn split_run(&mut self) -> Option<&mut dyn SplitRun<(), String>> {
        match self {
            #[cfg(any(
                all(target_os = "linux", target_arch = "x86_64"),
                all(target_arch = "aarch64", any(target_os = "linux", target_os = "macos"))
            ))]
            Self::Pv { .. } => Some(self),
            Self::Tcg { .. } => None,
        }
    }
    fn execution_evidence(
        &mut self,
    ) -> Result<Option<seedbox_machine::machine::ExecutionEvidence>, String> {
        match self {
            #[cfg(any(
                all(target_os = "linux", target_arch = "x86_64"),
                all(target_arch = "aarch64", any(target_os = "linux", target_os = "macos"))
            ))]
            Self::Pv { machine, .. } => machine
                .execution_evidence()
                .map_err(|error| error.to_string()),
            Self::Tcg { machine, .. } => machine
                .execution_evidence()
                .map_err(|error| error.to_string()),
        }
    }
    fn state_evidence(
        &mut self,
    ) -> Result<Option<seedbox_machine::machine::StateEvidence>, String> {
        match self {
            #[cfg(any(
                all(target_os = "linux", target_arch = "x86_64"),
                all(target_arch = "aarch64", any(target_os = "linux", target_os = "macos"))
            ))]
            Self::Pv { machine, .. } => machine.state_evidence().map_err(|error| error.to_string()),
            Self::Tcg { machine, .. } => {
                machine.state_evidence().map_err(|error| error.to_string())
            }
        }
    }
    fn take_fault_counts(
        &mut self,
        id: u64,
    ) -> Result<Option<seedbox_machine::pv::FaultCounts>, String> {
        match self {
            #[cfg(any(
                all(target_os = "linux", target_arch = "x86_64"),
                all(target_arch = "aarch64", any(target_os = "linux", target_os = "macos"))
            ))]
            Self::Pv { machine, .. } => machine
                .take_fault_counts(id)
                .map_err(|error| error.to_string()),
            Self::Tcg { machine, .. } => machine
                .take_fault_counts(id)
                .map_err(|error| error.to_string()),
        }
    }
    fn take_coverage(&mut self) -> Result<Option<seedbox_machine::machine::BlockCoverage>, String> {
        match self {
            #[cfg(any(
                all(target_os = "linux", target_arch = "x86_64"),
                all(target_arch = "aarch64", any(target_os = "linux", target_os = "macos"))
            ))]
            Self::Pv { machine, .. } => machine.take_coverage().map_err(|error| error.to_string()),
            Self::Tcg { machine, .. } => machine.take_coverage().map_err(|error| error.to_string()),
        }
    }
    fn disk_telemetry(
        &mut self,
    ) -> Result<Option<seedbox_machine::machine::DiskTelemetry>, String> {
        match self {
            #[cfg(any(
                all(target_os = "linux", target_arch = "x86_64"),
                all(target_arch = "aarch64", any(target_os = "linux", target_os = "macos"))
            ))]
            Self::Pv { machine, .. } => machine.disk_telemetry().map_err(|error| error.to_string()),
            Self::Tcg { machine, .. } => {
                machine.disk_telemetry().map_err(|error| error.to_string())
            }
        }
    }
    #[allow(clippy::type_complexity)]
    fn preview_crash_modes(
        &mut self,
        modes: &[seedbox_machine::pv::CrashDiskMode],
    ) -> Result<Option<Vec<(seedbox_machine::pv::CrashDiskMode, u64, String)>>, String> {
        match self {
            #[cfg(any(
                all(target_os = "linux", target_arch = "x86_64"),
                all(target_arch = "aarch64", any(target_os = "linux", target_os = "macos"))
            ))]
            Self::Pv { machine, .. } => machine
                .preview_crash_modes(modes)
                .map_err(|error| error.to_string()),
            Self::Tcg { machine, .. } => machine
                .preview_crash_modes(modes)
                .map_err(|error| error.to_string()),
        }
    }
    fn snapshot(&mut self) -> Result<Snapshot, String> {
        match self {
            #[cfg(any(
                all(target_os = "linux", target_arch = "x86_64"),
                all(target_arch = "aarch64", any(target_os = "linux", target_os = "macos"))
            ))]
            Self::Pv { machine, .. } => machine
                .snapshot()
                .map(|snapshot| Snapshot::Pv(Box::new(snapshot)))
                .map_err(|e| e.to_string()),
            Self::Tcg { machine, .. } => machine
                .snapshot()
                .map(|snapshot| Snapshot::Tcg(Box::new(snapshot)))
                .map_err(|e| e.to_string()),
        }
    }
}
impl Native {
    pub(super) fn name(&self) -> &str {
        match self {
            #[cfg(any(
                all(target_os = "linux", target_arch = "x86_64"),
                all(target_arch = "aarch64", any(target_os = "linux", target_os = "macos"))
            ))]
            Self::Pv { name, .. } => name,
            Self::Tcg { name, .. } => name,
        }
    }
    /// Have a PV machine's first worker load its boot images while nothing
    /// waits for it ([`pv::PVMachine::load_ahead`]); TCG machines start QEMU
    /// at their boot as before.
    pub(super) fn load_ahead(&mut self) {
        match self {
            #[cfg(any(
                all(target_os = "linux", target_arch = "x86_64"),
                all(target_arch = "aarch64", any(target_os = "linux", target_os = "macos"))
            ))]
            Self::Pv { machine, .. } => machine.load_ahead(),
            Self::Tcg { .. } => {}
        }
    }
    #[cfg(any(
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_arch = "aarch64", any(target_os = "linux", target_os = "macos"))
    ))]
    pub(super) fn retain_snapshots(&mut self, retention: pv::Retention) {
        if let Self::Pv { machine, .. } = self {
            machine.retain_snapshots(retention);
        }
    }
    #[cfg(any(
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_arch = "aarch64", any(target_os = "linux", target_os = "macos"))
    ))]
    pub(super) fn restored(&self) -> Option<pv::Restored> {
        match self {
            Self::Pv { machine, .. } => machine.restored(),
            Self::Tcg { .. } => None,
        }
    }
    /// Have an ARM64 PV machine record the application code it runs
    /// ([`super::branch::Session::record_coverage`]).
    pub(super) fn record_coverage(&mut self) -> Result<(), String> {
        match self {
            #[cfg(all(target_arch = "aarch64", any(target_os = "linux", target_os = "macos")))]
            Self::Pv { machine, .. } => machine.record_coverage(),
            _ => Err("only an ARM64 PV machine records coverage".into()),
        }
    }
    /// The descriptor-backed branch decodes exactly one body, restores the live
    /// target, then drops the decoded Snapshot before the next Driver callback.
    pub(super) fn restore(
        name: String,
        inventory: &Inventory,
        executable: &Path,
        snapshot: &Snapshot,
        limits: &seedbox_machine::snapshot::DecodeLimits,
        scratch_root: &Path,
    ) -> Result<Self, String> {
        super::policy::check_optional(inventory.backend_policy())?;
        let decoded;
        let snapshot = if let Snapshot::Retained(file) = snapshot {
            decoded = Snapshot::read_from(inventory, &mut file.reader(), limits)?;
            &decoded
        } else {
            snapshot
        };
        match snapshot {
            #[cfg(any(
                all(target_os = "linux", target_arch = "x86_64"),
                all(target_arch = "aarch64", any(target_os = "linux", target_os = "macos"))
            ))]
            Snapshot::Pv(snapshot) => {
                let Inventory::Pv { policy, .. } = inventory else {
                    return Err("PV native body differs from retained factory backend".into());
                };
                let policy = super::policy::check_optional(policy.as_ref())?;
                snapshot.validate_policy(&name, policy)?;
                super::policy::admit_restore(inventory)?;
                // Linux ARM64 KVM restore is not proven; HVF restore is
                // compiled for bd-877 and verified on hardware separately.
                #[cfg(any(
                    all(target_os = "linux", target_arch = "x86_64"),
                    all(target_os = "macos", target_arch = "aarch64")
                ))]
                {
                    pv::PVMachine::from_snapshot_in(executable, snapshot, scratch_root).map(
                        |machine| Self::Pv {
                            name,
                            machine: Box::new(machine),
                        },
                    )
                }
                #[cfg(not(any(
                    all(target_os = "linux", target_arch = "x86_64"),
                    all(target_os = "macos", target_arch = "aarch64")
                )))]
                {
                    Err(super::policy::PV_INCOMPLETE.into())
                }
            }
            Snapshot::Tcg(snapshot) => {
                let Inventory::Tcg { policy, .. } = inventory else {
                    return Err("TCG native body differs from retained factory backend".into());
                };
                let policy = super::policy::check_optional(policy.as_ref())?;
                snapshot
                    .validate_policy(&name, policy)
                    .map_err(|error| error.to_string())?;
                super::policy::admit(inventory)?;
                tcg::TcgMachine::from_snapshot_in(executable, snapshot, scratch_root)
                    .map(|machine| Self::Tcg {
                        name,
                        machine: Box::new(machine),
                    })
                    .map_err(|e| e.to_string())
            }
            Snapshot::Retained(_) => Err("nested retained native snapshot descriptor".into()),
        }
    }
}
impl Snapshot {
    /// Detach a PV retained snapshot to an immutable file beneath `dir` so
    /// parallel lanes can restore independent workers concurrently without
    /// contending on or stealing the source worker.
    pub(super) fn detach(&self, dir: &Path) -> Result<Self, String> {
        match self {
            #[cfg(any(
                all(target_os = "linux", target_arch = "x86_64"),
                all(target_arch = "aarch64", any(target_os = "linux", target_os = "macos"))
            ))]
            Self::Pv(snapshot) => snapshot.detach(dir).map(|s| Self::Pv(Box::new(s))),
            Self::Tcg(_) | Self::Retained(_) => {
                Err("only in-memory PV snapshots support detached cross-lane export".into())
            }
        }
    }
    pub(super) fn write_to(&self, writer: &mut impl Write) -> Result<(), String> {
        match self {
            #[cfg(any(
                all(target_os = "linux", target_arch = "x86_64"),
                all(target_arch = "aarch64", any(target_os = "linux", target_os = "macos"))
            ))]
            Self::Pv(snapshot) => snapshot.write_to(writer).map_err(|e| e.to_string()),
            Self::Tcg(snapshot) => snapshot.write_to(writer).map_err(|e| e.to_string()),
            Self::Retained(file) => std::io::copy(&mut file.reader(), writer)
                .map(|_| ())
                .map_err(|e| e.to_string()),
        }
    }
    fn read_from(
        inventory: &Inventory,
        reader: &mut impl Read,
        limits: &seedbox_machine::snapshot::DecodeLimits,
    ) -> Result<Self, String> {
        super::policy::check_optional(inventory.backend_policy())?;
        match inventory {
            Inventory::Pv { .. } => {
                #[cfg(any(
                    all(target_os = "linux", target_arch = "x86_64"),
                    all(target_arch = "aarch64", any(target_os = "linux", target_os = "macos"))
                ))]
                {
                    pv::Snapshot::read_from(reader, limits)
                        .map(|snapshot| Self::Pv(Box::new(snapshot)))
                        .map_err(|e| e.to_string())
                }
                #[cfg(not(any(
                    all(target_os = "linux", target_arch = "x86_64"),
                    all(target_arch = "aarch64", any(target_os = "linux", target_os = "macos"))
                )))]
                {
                    Err("PV snapshot restore is unavailable on this host".into())
                }
            }
            Inventory::Tcg { .. } => tcg::Snapshot::read_from(reader, limits)
                .map(|snapshot| Self::Tcg(Box::new(snapshot)))
                .map_err(|e| e.to_string()),
        }
    }
}

fn environment(
    retained: &seedbox_engine_protocol::driver_world::Environment,
) -> Result<seedbox_machine::application::GuestEnvironment, String> {
    use seedbox_machine::application::{GuestEnvironment, GuestLimits, NamedVolume};
    let mut configs = std::collections::BTreeMap::new();
    for (target, artifact) in &retained.configs {
        let bytes = super::build::read_input(artifact).map_err(|error| error.to_string())?;
        configs.insert(target.clone(), bytes);
    }
    Ok(GuestEnvironment {
        hostname: retained.hostname.clone(),
        hosts: retained.hosts.clone(),
        anonymous_volumes: retained.anonymous_volumes.clone(),
        named_volumes: retained
            .named_volumes
            .iter()
            .map(|volume| NamedVolume {
                name: volume.name.clone(),
                target: volume.target.clone(),
            })
            .collect(),
        configs,
        limits: GuestLimits {
            max_map_count: retained.limits.max_map_count,
            nofile: retained.limits.nofile,
        },
        control_socket: retained.control_socket,
    })
}

pub(super) type Environments = std::sync::Arc<
    std::sync::Mutex<
        std::collections::BTreeMap<String, seedbox_engine_protocol::driver_world::Environment>,
    >,
>;
pub(super) struct Factory {
    inner: FactoryKind,
    // Selected paths include QEMU's adjacent loader/libraries. This ownership
    // must survive every machine and future factory call, not just loading.
    // None only for a launch-only binding whose parent retains Inputs through
    // worker/group shutdown. It is never authority recovered from a checkpoint.
    _runtime: Option<crate::runtime_assets::Inputs>,
    // Shared so a spawn's environment can join after the factory moves into
    // the Driver's construction callback.
    environments: Environments,
    boot_archives:
        std::collections::BTreeMap<String, seedbox_engine_protocol::driver_world::BootArchive>,
    /// QEMU takes one initramfs file, so TCG writes each machine's segmented
    /// boot archive, whole, into the run's scratch here. The machine segment
    /// is per machine, so no two machines share a file; each lasts as long
    /// as this factory.
    scratch: std::path::PathBuf,
    composed: Vec<tempfile::TempPath>,
}
fn check_boot_memory(
    definition: &seedbox_machine::definition::MachineDefinition,
    length: u64,
) -> Result<(), String> {
    let floor = super::boot::minimum_memory(length).map_err(|error| error.to_string())?;
    if definition.resources.memory_bytes < floor {
        return Err(format!("machine {}: {} bytes RAM is below {} bytes required by its actual {}-byte complete boot (archive * 3 + 128 MiB); increase machine memory", definition.name, definition.resources.memory_bytes, floor, length));
    }
    Ok(())
}

/// The file QEMU boots for a segmented archive: its segments written in
/// order into a new file in `scratch`, which `composed` keeps.
fn compose_file(
    composed: &mut Vec<tempfile::TempPath>,
    scratch: &Path,
    boot: &seedbox_engine_protocol::driver_world::BootArchive,
) -> crate::Result<std::path::PathBuf> {
    use std::io::Write;
    let mut file = tempfile::Builder::new()
        .prefix("boot-")
        .tempfile_in(scratch)?;
    let mut written = 0u64;
    for segment in &boot.segments {
        written += std::io::copy(&mut super::build::open_input(segment)?, file.as_file_mut())?;
    }
    file.as_file_mut().flush()?;
    if written != boot.composed.length {
        return Err(crate::Error::Integrity(
            "boot archive segments differ from their composed length".into(),
        ));
    }
    // QEMU opens it by name: keep the name, not the descriptor.
    let path = file.path().to_owned();
    composed.push(file.into_temp_path());
    Ok(path)
}

enum FactoryKind {
    #[cfg(any(
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_arch = "aarch64", any(target_os = "linux", target_os = "macos"))
    ))]
    Pv(pv::Factory),
    Tcg(tcg::Factory),
}
impl Factory {
    pub(super) fn load(
        inventory: &Inventory,
        executable: &Path,
        guest_assets: &Path,
        runtime: Option<crate::runtime_assets::Inputs>,
        scratch_root: &Path,
    ) -> Result<Self, String> {
        super::policy::admit(inventory)?;
        let inner = match inventory {
            Inventory::Pv {
                epoch_seconds,
                progress_budget,
                policy,
                ..
            } => {
                #[cfg(any(
                    all(target_os = "linux", target_arch = "x86_64"),
                    all(target_arch = "aarch64", any(target_os = "linux", target_os = "macos"))
                ))]
                {
                    let factory = pv::Factory::new(executable, guest_assets, *epoch_seconds)
                        .map_err(|error| error.to_string())?;
                    let factory = match policy {
                        Some(policy) => factory
                            .with_policy(super::policy::checked(policy)?)
                            .map_err(|error| error.to_string())?,
                        None => factory,
                    };
                    Ok::<FactoryKind, String>(FactoryKind::Pv(
                        factory
                            .with_scratch_root(scratch_root)
                            .with_progress_budget(*progress_budget),
                    ))
                }
                #[cfg(not(any(
                    all(target_os = "linux", target_arch = "x86_64"),
                    all(target_arch = "aarch64", any(target_os = "linux", target_os = "macos"))
                )))]
                {
                    Err("PV machine construction is unavailable on this host".into())
                }
            }
            Inventory::Tcg {
                epoch_seconds,
                policy,
                ..
            } => {
                let factory = tcg::Factory::new(executable, guest_assets, *epoch_seconds)
                    .map_err(|error| error.to_string())?;
                let factory = match policy {
                    Some(policy) => factory
                        .with_policy(super::policy::checked(policy)?)
                        .map_err(|error| error.to_string())?,
                    None => factory,
                };
                Ok(FactoryKind::Tcg(factory.with_scratch_root(scratch_root)))
            }
        }?;
        Ok(Self {
            inner,
            _runtime: runtime,
            scratch: scratch_root.to_owned(),
            composed: Default::default(),
            boot_archives: match inventory {
                Inventory::Pv { boot_archives, .. } | Inventory::Tcg { boot_archives, .. } => {
                    boot_archives.clone()
                }
            },
            environments: std::sync::Arc::new(std::sync::Mutex::new(match inventory {
                Inventory::Pv { environments, .. } | Inventory::Tcg { environments, .. } => {
                    environments.clone()
                }
            })),
        })
    }
    pub(super) fn environments(&self) -> Environments {
        self.environments.clone()
    }
    #[cfg(any(
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_arch = "aarch64", any(target_os = "linux", target_os = "macos"))
    ))]
    pub(super) fn with_retained_snapshots(mut self, retention: pv::Retention) -> Self {
        self.inner = match self.inner {
            FactoryKind::Pv(factory) => FactoryKind::Pv(factory.with_retained_snapshots(retention)),
            other => other,
        };
        self
    }
    pub(super) fn create(
        &mut self,
        definition: &seedbox_machine::definition::MachineDefinition,
    ) -> Result<Native, String> {
        let name = definition.name.clone();
        let environment = self
            .environments
            .lock()
            .map_err(|_| "factory environments poisoned".to_owned())?
            .get(&name)
            .map(environment)
            .transpose()?;
        let retained = self.boot_archives.get(&name).cloned();
        let missing = || format!("retained factory environment missing for {name}");
        match &mut self.inner {
            #[cfg(any(
                all(target_os = "linux", target_arch = "x86_64"),
                all(target_arch = "aarch64", any(target_os = "linux", target_os = "macos"))
            ))]
            // The PV worker maps a retained boot archive's segments into guest
            // RAM in place, so the engine never holds or rewrites their
            // hundreds of MB.
            FactoryKind::Pv(factory) => match &retained {
                Some(boot) => {
                    // Checked as every input read is, but only the worker reads them.
                    let mut files = Vec::with_capacity(boot.segments.len());
                    for segment in &boot.segments {
                        super::build::open_input(segment).map_err(|error| error.to_string())?;
                        files.push((Path::new(&segment.artifact).to_owned(), segment.length));
                    }
                    check_boot_memory(definition, boot.composed.length)?;
                    factory.create_boot_archive_files(definition, files)
                }
                None => {
                    let bytes = factory
                        .boot_archive_configured(
                            definition,
                            environment.as_ref().ok_or_else(missing)?,
                        )
                        .map_err(|error| error.to_string())?
                        .concat();
                    check_boot_memory(definition, bytes.len() as u64)?;
                    factory.create_boot_archive(definition, bytes)
                }
            }
            .map(|machine| Native::Pv {
                name,
                machine: Box::new(machine),
            })
            .map_err(|error| error.to_string()),
            // QEMU reads a whole retained boot archive in place. A segmented
            // one is written out once for this machine, since QEMU takes a
            // single initramfs file; the engine never holds it in memory.
            FactoryKind::Tcg(factory) => match &retained {
                Some(boot) => {
                    check_boot_memory(definition, boot.composed.length)?;
                    let path = match boot.segments.as_slice() {
                        // Checked as every input read is, but only QEMU reads it.
                        [whole] => {
                            super::build::open_input(whole).map_err(|error| error.to_string())?;
                            Path::new(&whole.artifact).to_owned()
                        }
                        _ => compose_file(&mut self.composed, &self.scratch, boot)
                            .map_err(|error| error.to_string())?,
                    };
                    factory.create_boot_archive_file(definition, &path, boot.composed.length)
                }
                None => {
                    let bytes = factory
                        .boot_archive_configured(
                            definition,
                            environment.as_ref().ok_or_else(missing)?,
                        )
                        .map_err(|error| error.to_string())?
                        .concat();
                    check_boot_memory(definition, bytes.len() as u64)?;
                    factory.create_boot_archive(definition, bytes)
                }
            }
            .map(|machine| Native::Tcg {
                name,
                machine: Box::new(machine),
            })
            .map_err(|error| error.to_string()),
        }
    }
}
