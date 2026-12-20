//! Construct stopped native Drivers from explicit retained service inputs.
pub(super) mod conversion;
#[cfg(test)]
mod policy_tests;
use super::{
    checkpoint,
    native::{Factory, Native, Snapshot},
    worker::{Constructed, Worker},
};
use crate::{Error, Result};
use seedbox_driver::driver::{Driver, LinkPolicy, NetworkConfig, NetworkPolicy, NetworkSetup};
use seedbox_engine_protocol::driver_world::{self as wire, Artifact, Inventory, State};
use seedbox_machine::{
    definition::{self, FilesystemArchive, MachineDefinition},
    machine::Timestamp,
};
use std::{
    collections::{BTreeMap, VecDeque},
    fs,
    io::{BufWriter, Read, Write},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
fn bad(message: impl Into<String>) -> Error {
    Error::Integrity(message.into())
}

pub(super) fn open(request: &wire::Request) -> Result<Worker<Native>> {
    super::policy::check_optional(request.prepared.inventory.backend_policy()).map_err(bad)?;
    super::controller::resolve(
        &request.prepared.inventory,
        &request.prepared.oracle.name,
        request.prepared.network.latency_ns,
    )?;
    super::policy::admit(&request.prepared.inventory).map_err(bad)?;
    fs::create_dir_all(request.output.join(super::NATIVE_SCRATCH))?;
    if let Some(path) = &request.resume_checkpoint {
        restore(request, path)
    } else {
        fresh(request)
    }
}
/// Apply the request's stop policy, which only a test-support build has,
/// and say on stderr (the run's retained worker diagnostics) which seed it
/// draws from, so that the run's stops can be repeated.
fn stop_policy(driver: &mut Driver<Native>, request: &wire::Request) -> Result<()> {
    let Some(seed) = request.stop_policy else {
        return Ok(());
    };
    #[cfg(feature = "test-support")]
    {
        eprintln!("{}", super::executor::stop_seed_notice(seed));
        driver.set_stop_policy(Some(seedbox_driver::test_support::StopPolicy::seeded(seed)));
        Ok(())
    }
    #[cfg(not(feature = "test-support"))]
    {
        let _ = (driver, seed);
        Err(bad(
            "a Driver stop policy needs a worker built with test support",
        ))
    }
}
/// Turn timed inboxes off when the request asks, which only a test-support
/// build can.
fn timed_inbox(driver: &mut Driver<Native>, request: &wire::Request) -> Result<()> {
    if !request.no_timed_inbox {
        return Ok(());
    }
    #[cfg(feature = "test-support")]
    {
        // The whole-run oracle reads this to see that the switch took.
        eprintln!("seedbox: Driver timed inboxes off");
        driver.set_timed_inbox(false);
        Ok(())
    }
    #[cfg(not(feature = "test-support"))]
    {
        let _ = driver;
        Err(bad(
            "turning timed inboxes off needs a worker built with test support",
        ))
    }
}
fn fresh(request: &wire::Request) -> Result<Worker<Native>> {
    let program = program(request)?;
    let assets = materialize_factory(
        &request.prepared.inventory,
        pv_engine(&request.prepared.inventory),
        &request.output,
        request.runtime_binding.as_ref(),
    )?;
    let mut factory = Factory::load(
        &assets.inventory,
        &assets.executable,
        &assets.guest_assets,
        assets.inputs.clone(),
        &request.output.join(super::NATIVE_SCRATCH),
    )
    .map_err(bad)?;
    let environments = factory.environments();
    let (oracle, machines, spawned) = conversion::definitions(&request.prepared)?;
    let mut initial: Vec<_> = std::iter::once(oracle.name.clone())
        .chain(machines.iter().map(|machine| machine.name.clone()))
        .collect();
    initial.sort();
    // Initial machines load their first boot's images in parallel, each in
    // its own worker, while the Driver is built and earlier machines boot.
    // Spawned machines are created when they boot, so they load then.
    let mut ahead: std::collections::BTreeSet<String> = initial.iter().cloned().collect();
    let constructed: Constructed = Arc::new(Mutex::new(VecDeque::new()));
    let ledger = constructed.clone();
    let network = NetworkConfig::new(
        Duration::from_nanos(request.prepared.network.latency_ns),
        Duration::from_nanos(request.prepared.network.jitter_ns),
        request.prepared.network.loss_ppm,
    )
    .map_err(|e| bad(e.to_string()))?;
    let network = NetworkSetup::new(
        network,
        request.prepared.network.bandwidth_bps,
        request.prepared.network.queue_bound_ns,
        request
            .prepared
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
        &request.prepared.inventory,
        &request.prepared.oracle.name,
        request.prepared.network.latency_ns,
    )?
    .configure(network)?;
    let mut driver = Driver::new_seeded(
        Timestamp::from_nanos(0),
        Duration::from_nanos(request.prepared.quantum_ns),
        request.seed,
        || Ok(()),
        oracle,
        machines,
        spawned,
        network,
        move |definition| {
            let mut machine = factory.create(definition)?;
            if ahead.remove(&definition.name) {
                machine.load_ahead();
            }
            ledger
                .lock()
                .map_err(|_| "Driver construction ledger poisoned".to_owned())?
                .push_back(definition.name.clone());
            Ok(machine)
        },
    )
    .map_err(|e| bad(e.to_string()))?;
    driver
        .allow_crashes(allow_crashes(&request.prepared))
        .map_err(|e| bad(e.to_string()))?;
    // Initial machines boot in a seeded order across the first moments of the
    // run; a restored Driver keeps the boots its checkpoint captured.
    driver
        .stagger_boots(seedbox_driver::driver::BOOT_SPREAD)
        .map_err(|e| bad(e.to_string()))?;
    // The engine decides the oracle's device faults and breakpoints.
    driver.set_engine(super::actions::engine(&request.prepared.inventory));
    stop_policy(&mut driver, request)?;
    timed_inbox(&mut driver, request)?;
    if request.start_paused {
        driver
            .with_barrier(|barrier| barrier.set_rate(seedbox_driver::driver::PlaybackRate::Paused))
            .map_err(|e| bad(e.to_string()))?;
    }
    let state = State {
        world: wire::World {
            seed: request.seed,
            machine_names: vec![],
            input_program: wire::Program {
                inputs: program,
                ..Default::default()
            },
            intervention_next: 0,
            readiness: wire::Readiness {
                initial,
                seen: vec![],
                latched: false,
            },
            publication: Default::default(),
            position: Default::default(),
        },
    };
    let mut worker = Worker::new(
        driver,
        state,
        assets.inventory.clone(),
        request.output.clone(),
        BTreeMap::new(),
        constructed,
        request.observations.as_deref(),
        encode,
    )?
    .with_environments(environments);
    worker.flush()?;
    Ok(worker)
}
/// The initial machines with `allowCrashes`, by name. A spawned machine's
/// definition carries its own, and restored Drivers keep the set their
/// checkpoint captured.
pub(super) fn allow_crashes(prepared: &wire::Prepared) -> std::collections::BTreeSet<String> {
    std::iter::once(&prepared.oracle)
        .chain(&prepared.machines)
        .filter(|machine| machine.allow_crashes)
        .map(|machine| machine.name.clone())
        .collect()
}
pub(super) fn validate_policy_binding(expected: &Inventory, captured: &Inventory) -> Result<()> {
    super::policy::check_optional(expected.backend_policy()).map_err(bad)?;
    super::policy::check_optional(captured.backend_policy()).map_err(bad)?;
    if std::mem::discriminant(expected) != std::mem::discriminant(captured)
        || expected.backend_policy() != captured.backend_policy()
    {
        return Err(bad("Driver checkpoint backend policy differs from requested factory authority; None is not Some(default), and restore never reconfigures or reseeds a saved machine"));
    }
    Ok(())
}

fn validate_checkpoint_quantum<S>(
    checkpoint: &seedbox_driver::driver::Checkpoint<S>,
    quantum_ns: u64,
) -> Result<()> {
    if checkpoint.quantum() != Duration::from_nanos(quantum_ns) {
        return Err(bad(
            "Driver checkpoint quantum differs from the simulation definition; start fresh to change quantum",
        ));
    }
    Ok(())
}

/// A restored Driver keeps the allowed crashes it captured, so a definition
/// that edits an initial machine's `allowCrashes` cannot continue from it.
fn validate_checkpoint_allow_crashes<S>(
    checkpoint: &seedbox_driver::driver::Checkpoint<S>,
    prepared: &wire::Prepared,
) -> Result<()> {
    let requested = allow_crashes(prepared);
    let mut initial = std::iter::once(&prepared.oracle).chain(&prepared.machines);
    if let Some(machine) = initial.find(|machine| {
        checkpoint.allowed_crashes().contains(&machine.name) != requested.contains(&machine.name)
    }) {
        return Err(Error::Setup(format!(
            "allowCrashes for {} differs from the checkpoint; start fresh to change allowCrashes",
            machine.name
        )));
    }
    Ok(())
}

fn restore(request: &wire::Request, path: &Path) -> Result<Worker<Native>> {
    // Only the envelope here: `checkpoint::open` verifies every body, once,
    // before anything is decoded.
    let mut envelope = checkpoint::load(path)?;
    if envelope.state.world.seed != request.seed {
        return Err(bad(
            "Driver checkpoint seed differs; restoration never reseeds a branch",
        ));
    }
    validate_policy_binding(&request.prepared.inventory, &envelope.inventory)?;
    let mut initial: Vec<_> = std::iter::once(request.prepared.oracle.name.clone())
        .chain(
            request
                .prepared
                .machines
                .iter()
                .map(|machine| machine.name.clone()),
        )
        .collect();
    let ordered_initial = initial.clone();
    initial.sort();
    if envelope.state.world.readiness.initial != initial
        || !envelope
            .state
            .world
            .machine_names
            .starts_with(&ordered_initial)
    {
        return Err(bad(
            "Driver checkpoint readiness/name inventory differs from prepared initial machines",
        ));
    }
    envelope
        .state
        .world
        .input_program
        .replace_pending(program(request)?)
        .map_err(bad)?;
    envelope
        .state
        .world
        .input_program
        .validate_at(envelope.state.world.position.simulated_time_ns)
        .map_err(bad)?;
    // Bind the codec5 controller/latency before extracting a factory runtime
    // or restoring even the first native machine. Saved queues stay in Driver.
    let retained = checkpoint::open(&envelope, driver_limits(envelope.driver.length)?)?;
    validate_checkpoint_quantum(&retained, request.prepared.quantum_ns)?;
    validate_checkpoint_allow_crashes(&retained, &request.prepared)?;
    super::controller::resolve(
        &request.prepared.inventory,
        &request.prepared.oracle.name,
        request.prepared.network.latency_ns,
    )?
    .validate_saved(retained.controller_setup())?;
    let assets = materialize_factory(
        &envelope.inventory,
        pv_engine(&request.prepared.inventory),
        &request.output,
        request.runtime_binding.as_ref(),
    )?;
    let mut factory = Factory::load(
        &assets.inventory,
        &assets.executable,
        &assets.guest_assets,
        assets.inputs.clone(),
        &request.output.join(super::NATIVE_SCRATCH),
    )
    .map_err(bad)?;
    let environments = factory.environments();
    let constructed: Constructed = Arc::new(Mutex::new(VecDeque::new()));
    let ledger = constructed.clone();
    // Only verified open descriptors accumulate here, not decoded RAM images.
    let retained = retained.try_map_snapshots(|file| Ok::<_, Error>(Snapshot::Retained(file)))?;
    let mut names = envelope.state.world.machine_names.iter();
    let native_limits = native_limits(
        envelope
            .machines
            .iter()
            .map(|body| body.length)
            .max()
            .ok_or_else(|| bad("Driver checkpoint has no native bodies"))?,
    )?;
    let mut driver = Driver::<Native>::from_checkpoint(
        &retained,
        || Ok(()),
        |snapshot| {
            let name = names
                .next()
                .ok_or_else(|| "Driver checkpoint name inventory is short".to_owned())?
                .clone();
            Native::restore(
                name,
                &assets.inventory,
                &assets.executable,
                snapshot,
                &native_limits,
                &request.output.join(super::NATIVE_SCRATCH),
            )
        },
        move |definition| {
            let machine = factory.create(definition)?;
            ledger
                .lock()
                .map_err(|_| "Driver construction ledger poisoned".to_owned())?
                .push_back(definition.name.clone());
            Ok(machine)
        },
    )
    .map_err(|e| bad(e.to_string()))?;
    driver.set_engine(super::actions::engine(&request.prepared.inventory));
    stop_policy(&mut driver, request)?;
    timed_inbox(&mut driver, request)?;
    if names.next().is_some() {
        return Err(bad("Driver checkpoint name inventory has unused entries"));
    }
    // Native snapshots decoded inside each callback above have already dropped.
    drop(retained);
    let map = driver
        .with_barrier(|barrier| {
            Ok(barrier
                .machines()
                .map(|(id, machine)| (id, machine.name().to_owned()))
                .collect::<BTreeMap<_, _>>())
        })
        .map_err(|e| bad(e.to_string()))?;
    // Playback is a request-owned host setting. Capturing while paused must not
    // make a new run (or replay) inherit an indefinitely paused worker.
    driver
        .with_barrier(|barrier| {
            barrier.set_rate(if request.start_paused {
                seedbox_driver::driver::PlaybackRate::Paused
            } else {
                seedbox_driver::driver::PlaybackRate::Unlimited
            })
        })
        .map_err(|e| bad(e.to_string()))?;
    let state = envelope.state;
    Worker::new(
        driver,
        state,
        assets.inventory,
        request.output.clone(),
        map,
        constructed,
        request.observations.as_deref(),
        encode,
    )
    .map(|worker| worker.with_environments(environments))
}
fn program(
    request: &wire::Request,
) -> Result<Vec<seedbox_engine_protocol::input_program::TimedInput>> {
    seedbox_engine_protocol::input_program::validate_program(
        &request.program,
        request.simulated_time_ns,
    )
    .map_err(bad)?;
    // Refuse what this engine cannot carry out before any machine boots,
    // rather than failing when the input becomes due.
    check_program_engine(&request.program, &request.prepared.inventory)?;
    Ok(request.program.clone())
}
/// Refuse a program input `inventory`'s engine cannot carry out, naming the
/// input and what the engine lacks. The parent runs it before it launches a
/// worker, so the refusal is the run's error rather than a worker failure;
/// the worker runs it again on the request it is given.
pub(super) fn check_program_engine(
    program: &[seedbox_engine_protocol::input_program::TimedInput],
    inventory: &Inventory,
) -> Result<()> {
    let engine = super::actions::engine(inventory);
    for input in program {
        seedbox_driver::driver::faults::check_engine(&input.action, engine)
            .map_err(|error| Error::Setup(format!("input {}: {error}", input.key)))?;
    }
    Ok(())
}
fn encode(snapshot: Snapshot, writer: &mut BufWriter<fs::File>) -> Result<()> {
    snapshot.write_to(writer).map_err(bad)
}
/// The engine executable a PV inventory runs; TCG machines run QEMU instead.
pub(super) fn pv_engine(inventory: &Inventory) -> Option<&Artifact> {
    match inventory {
        Inventory::Pv { executable, .. } => Some(executable),
        Inventory::Tcg { .. } => None,
    }
}
pub(super) struct Assets {
    pub(super) executable: PathBuf,
    pub(super) inputs: Option<crate::runtime_assets::Inputs>,
    pub(super) guest_assets: PathBuf,
    pub(super) inventory: Inventory,
}
/// `materialized` is the engine executable the parent materialized for this
/// request, when its inventory runs one (PV).
pub(super) fn materialize_factory(
    inventory: &Inventory,
    materialized: Option<&Artifact>,
    output: &Path,
    binding: Option<&wire::RuntimeBinding>,
) -> Result<Assets> {
    super::policy::check_optional(inventory.backend_policy()).map_err(bad)?;
    use crate::runtime_assets::Runtime;
    let (Inventory::Pv {
        runtime: archive, ..
    }
    | Inventory::Tcg {
        runtime: archive, ..
    }) = inventory;
    let engine = super::actions::engine(inventory);
    let (backend, architecture) = (engine.backend, engine.architecture);
    let (guest_assets, qemu, inputs) = if let Some(binding) = binding {
        binding.validate_archive(archive).map_err(bad)?;
        (binding.guest_assets.clone(), binding.qemu.clone(), None)
    } else {
        // An explicitly unbound standalone worker owns its own extraction. The
        // service supplies a matching binding while holding Inputs in the parent.
        // This is the worker's only executable write (the QEMU launcher and its
        // closure). It must stay here, before `Factory::load` creates any machine,
        // because machine QEMU and PV-worker spawns are not exec-file scoped
        // (see seedbox_exec): no fork can then copy its fd.
        let runtime = Runtime::from_archive(Path::new(&archive.artifact), output)?;
        let inputs = runtime.select(backend, architecture)?;
        (
            inputs.guest_assets.clone(),
            inputs.qemu.clone(),
            Some(inputs),
        )
    };
    let mut inventory = inventory.clone();
    let executable = match &mut inventory {
        Inventory::Pv {
            executable,
            kernel,
            init,
            command_line,
            progress,
            formatter,
            ..
        } => {
            for (artifact, name) in [
                (kernel, "kernel"),
                (init, "init"),
                (command_line, "command-line"),
                (progress, "progress.tar"),
            ] {
                remap(artifact, &guest_assets.join(name))?;
            }
            if let Some(formatter) = formatter {
                remap(formatter, &guest_assets.join("mke2fs"))?;
            }
            // PV workers run the engine. The parent already materialized this
            // request's engine as a private executable, so workers execute
            // that file in place instead of a fresh copy of it per attempt.
            let path = match materialized {
                Some(engine)
                    if engine.sha256 == executable.sha256 && engine.length == executable.length =>
                {
                    PathBuf::from(&engine.artifact)
                }
                // A checkpoint saved by another engine retains its engine as
                // plain bytes. The worker writes an executable copy before
                // `Factory::load` spawns anything (see above), in the attempt's
                // native scratch, which the parent removes after the monitor
                // exits, so the engine never becomes part of the attempt's
                // retained output logs.
                _ => {
                    let scratch = output.join(super::NATIVE_SCRATCH);
                    fs::create_dir_all(&scratch)?;
                    let path = scratch.join("factory-worker");
                    copy(executable, &path)?;
                    fs::set_permissions(&path, fs::Permissions::from_mode(0o500))?;
                    path
                }
            };
            remap(executable, &path)?;
            path
        }
        Inventory::Tcg {
            executable,
            kernel,
            init,
            command_line,
            firmware,
            formatter,
            ..
        } => {
            for (artifact, name) in [
                (kernel, "kernel"),
                (init, "init"),
                (command_line, "command-line"),
                (firmware, "firmware"),
            ] {
                remap(artifact, &guest_assets.join(name))?;
            }
            if let Some(formatter) = formatter {
                remap(formatter, &guest_assets.join("mke2fs"))?;
            }
            // The launcher is used ONLY inside its adjacent retained closure.
            let path = qemu
                .as_ref()
                .ok_or_else(|| bad("TCG runtime has no owned QEMU closure"))?
                .clone();
            remap(executable, &path)?;
            path
        }
    };
    let environments = match &mut inventory {
        Inventory::Pv { environments, .. } | Inventory::Tcg { environments, .. } => environments,
    };
    let directory = output.join("factory-environments");
    fs::create_dir(&directory)?;
    let mut index = 0usize;
    for environment in environments.values_mut() {
        for artifact in environment.configs.values_mut() {
            let path = directory.join(index.to_string());
            index += 1;
            copy(artifact, &path)?;
            remap(artifact, &path)?;
        }
    }
    Ok(Assets {
        executable,
        inputs,
        guest_assets,
        inventory,
    })
}
fn remap(artifact: &mut Artifact, path: &Path) -> Result<()> {
    artifact.artifact = path
        .to_str()
        .ok_or_else(|| bad("Driver factory path is not UTF-8"))?
        .into();
    Ok(())
}
fn copy(artifact: &Artifact, path: &Path) -> Result<()> {
    let mut input = open_input(artifact)?;
    let mut file = fs::File::options()
        .write(true)
        .create_new(true)
        .open(path)?;
    let bytes = std::io::copy(
        &mut (&mut input).take(artifact.length.saturating_add(1)),
        &mut file,
    )?;
    if bytes != artifact.length {
        return Err(bad(
            "Driver factory artifact changed during materialization",
        ));
    }
    file.flush()?;
    Ok(())
}
/// Open one input of this run. Its digest was checked before this worker was
/// given it, so only its recorded length is checked here.
pub(super) fn open_input(artifact: &Artifact) -> Result<fs::File> {
    artifact.validate().map_err(bad)?;
    let file = fs::File::open(&artifact.artifact)?;
    if file.metadata()?.len() != artifact.length {
        return Err(bad("Driver artifact encoded length differs"));
    }
    Ok(file)
}
/// Read one input of this run whole, once.
pub(super) fn read_input(artifact: &Artifact) -> Result<Vec<u8>> {
    read(&mut open_input(artifact)?, artifact.length)
}
/// Convert one retained machine. A machine that boots a retained archive
/// (`retained_boot`) has its filesystem in that archive already, and the
/// factory uses the archive verbatim, so its filesystem is not read and its
/// definition carries an empty one.
pub(super) fn definition(input: &wire::Machine, retained_boot: bool) -> Result<MachineDefinition> {
    let bytes = if retained_boot {
        Vec::new()
    } else {
        read_input(&input.filesystem)?
    };
    let application = definition::PreparedApplication {
        filesystem: FilesystemArchive::new(bytes).map_err(|e| bad(e.to_string()))?,
        launch: definition::Launch {
            argv: input.process.argv.clone(),
            environment: input.process.environment.clone(),
            working_directory: input.process.working_directory.clone(),
            user: input.process.user.clone(),
        },
    };
    let disk = match &input.disk {
        None => None,
        Some(wire::Disk::Zero { bytes }) => {
            Some(definition::DiskImage::zeroed(*bytes).map_err(|e| bad(e.to_string()))?)
        }
        Some(wire::Disk::Image { contents }) => Some(
            definition::DiskImage::from_bytes(read_input(contents)?)
                .map_err(|e| bad(e.to_string()))?,
        ),
    };
    let network = input
        .interface
        .as_ref()
        .map(|interface| {
            definition::NetworkInterface::new(
                definition::MacAddress::new(interface.mac)?,
                interface.address,
                interface.prefix_len,
            )
        })
        .transpose()
        .map_err(|e| bad(e.to_string()))?;
    Ok(MachineDefinition {
        name: input.name.clone(),
        resources: definition::Resources {
            memory_bytes: input.memory_bytes,
        },
        application,
        disk,
        network,
    })
}
fn read(reader: &mut impl Read, length: u64) -> Result<Vec<u8>> {
    let length =
        usize::try_from(length).map_err(|_| bad("Driver artifact exceeds host address space"))?;
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(length)
        .map_err(|_| bad("Driver artifact allocation failed"))?;
    bytes.resize(length, 0);
    reader.read_exact(&mut bytes)?;
    let mut extra = [0];
    if reader.read(&mut extra)? != 0 {
        return Err(bad("Driver artifact exceeds retained length"));
    }
    Ok(bytes)
}
fn allocation(encoded: u64) -> Result<u64> {
    encoded
        .checked_mul(4)
        .and_then(|bytes| bytes.checked_add(64 << 20))
        .ok_or_else(|| bad("Driver decode allocation budget overflow"))
}
fn driver_limits(encoded: u64) -> Result<seedbox_driver::driver::DecodeLimits> {
    Ok(seedbox_driver::driver::DecodeLimits {
        encoded_bytes: encoded,
        allocation_bytes: allocation(encoded)?,
        // The writer has no separate string/name/collection semantic cap.
        // Bound decoded resources by retained encoded bytes, not new pins that
        // make a successfully captured long handle or large map unrestorable.
        collection_items: encoded,
        total_items: encoded.saturating_mul(4),
        string_bytes: encoded,
        blob_bytes: encoded,
        depth: 128,
        archive_entries: encoded,
        archive_path_bytes: encoded,
        archive_expanded_bytes: encoded,
    })
}
/// The most one native snapshot's bodies may decode to. Bodies are
/// compressed, so their encoded length bounds nothing. The codecs hold PV RAM,
/// PV kernel plus initrd, and the TCG initramfs to the machine's memory, and
/// overlays and base to its disk; the TCG kernel, firmware and migration image
/// have no tighter bound than this one, which refuses only absurd metadata
/// before anything that large is allocated. Bodies are digest-checked before
/// they are decoded.
const NATIVE_DECODED_BYTES: u64 = 1 << 40;
pub(super) fn native_limits(encoded: u64) -> Result<seedbox_machine::snapshot::DecodeLimits> {
    Ok(seedbox_machine::snapshot::DecodeLimits {
        encoded_bytes: encoded,
        allocation_bytes: allocation(encoded)?
            .checked_add(NATIVE_DECODED_BYTES)
            .ok_or_else(|| bad("Driver decode allocation budget overflow"))?,
        collection_items: encoded,
        total_items: encoded.saturating_mul(4),
        string_bytes: encoded,
        blob_bytes: NATIVE_DECODED_BYTES,
    })
}
