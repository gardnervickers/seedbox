//! Retain and materialize the explicit prepared Driver input closure. Host paths
//! are launch authority only; the exported definition keeps hashes, not paths.
use crate::{
    execution::{ExecutionRequest, PreparedInputs},
    store::{ContentDigest, ContentStore},
    Error, Result,
};
use seedbox_engine_protocol::driver_world::{self as wire, Artifact, Prepared};
use seedbox_spec::backend::CpuBackend;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Read,
    path::Path,
};
pub(super) const MANIFEST: &str = "driver-world/manifest";
pub fn validate_contract(profile: &crate::execution::ExecutionProfile) -> Result<CpuBackend> {
    if profile.semantic_parameters.launch() != Some(crate::engine::ExecutableKind::DriverWorld) {
        return Err(bad(
            "Driver execution requires its recorded driver-world-v1 contract",
        ));
    }
    profile
        .driver_backend()
        .map_err(bad)?
        .ok_or_else(|| bad("Driver execution requires a recorded CPU backend"))
}

/// The validated profile is the CPU authority, including generic launch paths
/// with no independently supplied executor. Check actual retained factory type
/// before retaining, materializing runtime bytes, or adapting a launch request.
fn validate_inventory(
    profile: &crate::execution::ExecutionProfile,
    inventory: &wire::Inventory,
) -> Result<()> {
    let backend = validate_contract(profile)?;
    let actual = match inventory {
        wire::Inventory::Pv { .. } => CpuBackend::Pv,
        wire::Inventory::Tcg { .. } => CpuBackend::Tcg,
    };
    if backend != actual {
        return Err(bad(
            "Driver retained factory inventory backend differs from validated execution profile",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod authority_tests;

const OBJECT: &str = "driver-world/object/";
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Closure {
    manifest: ContentDigest,
    executable: ContentDigest,
    objects: Vec<ContentDigest>,
}
fn bad(message: impl Into<String>) -> Error {
    Error::Integrity(message.into())
}

/// Retain every bootstrap, filesystem and initial-disk artifact named by a
/// prepared Driver world, then its typed manifest. No image engine, builder or
/// guest is invoked. The manifest replaces source host paths with logical
/// content references and joins PreparedInputs' ordinary materialization set.
// Preparation and execution are separate lifetimes; retaining only the current
// boot would lose the factory inputs later branches and spawns need.
pub fn retain_prepared(
    inputs: &mut PreparedInputs,
    prepared: &Prepared,
    store: &ContentStore,
) -> Result<()> {
    validate_inventory(&inputs.profile, &prepared.inventory)?;
    let mut prepared = prepared.clone();
    let mut objects = BTreeSet::new();
    visit(&mut prepared, |artifact| {
        objects.insert(retain_artifact(artifact, store)?);
        Ok(())
    })?;
    let manifest = store.put(&serde_json::to_vec(&prepared)?)?;
    put_closure(
        inputs,
        Closure {
            executable: inputs.executable()?.clone(),
            manifest,
            objects: objects.into_iter().collect(),
        },
    )
}
/// Store one host-path artifact and refer to it by content from now on. An
/// `asset:` reference names an object the store must already hold in full.
fn retain_artifact(artifact: &mut Artifact, store: &ContentStore) -> Result<ContentDigest> {
    artifact.validate().map_err(bad)?;
    if artifact.artifact == format!("asset:{}", artifact.sha256) {
        let digest = ContentDigest::try_from(artifact.sha256.clone())?;
        if store.size(&digest)? != artifact.length {
            return Err(bad("Driver artifact encoded length differs"));
        }
        store.verify(&digest)?;
        return Ok(digest);
    }
    // `put_file` hashes the source and only reads, never rewrites or syncs,
    // an object the store already holds; the result is the stored digest.
    let path = Path::new(&artifact.artifact);
    if fs::metadata(path)?.len() != artifact.length {
        return Err(bad("Driver artifact encoded length differs"));
    }
    let digest = store.put_file(path)?;
    if digest.hex() != artifact.sha256 {
        return Err(bad("Driver input changed while retaining its content"));
    }
    artifact.artifact = format!("asset:{}", artifact.sha256);
    Ok(digest)
}
/// Add the machines a run's spawns prepared, with their environments, to
/// the retained manifest, so a replay builds each one at its spawn. A machine
/// the manifest already holds stays as it is.
pub fn retain_spawned(
    inputs: &mut PreparedInputs,
    spawned: Vec<(wire::Spawned, wire::Environment)>,
    store: &ContentStore,
) -> Result<()> {
    let closure = Closure::from_inputs(inputs)?
        .ok_or_else(|| bad("spawned machines need a retained Driver manifest"))?;
    let mut prepared: Prepared = serde_json::from_slice(&store.read(&closure.manifest)?)?;
    let mut objects: BTreeSet<_> = closure.objects.into_iter().collect();
    for (mut machine, mut environment) in spawned {
        let name = machine.machine.name.clone();
        if prepared
            .spawned
            .iter()
            .any(|retained| retained.machine.name == name)
        {
            continue;
        }
        objects.insert(retain_artifact(&mut machine.machine.filesystem, store)?);
        if let Some(wire::Disk::Image { contents }) = &mut machine.machine.disk {
            objects.insert(retain_artifact(contents, store)?);
        }
        for artifact in environment.configs.values_mut() {
            objects.insert(retain_artifact(artifact, store)?);
        }
        match &mut prepared.inventory {
            wire::Inventory::Pv { environments, .. }
            | wire::Inventory::Tcg { environments, .. } => {
                environments.insert(name, environment);
            }
        }
        prepared.spawned.push(machine);
    }
    let manifest = store.put(&serde_json::to_vec(&prepared)?)?;
    put_closure(
        inputs,
        Closure {
            executable: closure.executable,
            manifest,
            objects: objects.into_iter().collect(),
        },
    )
}
fn put_closure(inputs: &mut PreparedInputs, closure: Closure) -> Result<()> {
    closure.validate()?;
    inputs
        .auxiliary
        .retain(|key, _| key != MANIFEST && !key.starts_with(OBJECT));
    inputs
        .auxiliary
        .insert("driver-world/executable".into(), closure.executable);
    inputs.auxiliary.insert(MANIFEST.into(), closure.manifest);
    for (index, digest) in closure.objects.into_iter().enumerate() {
        inputs
            .auxiliary
            .insert(format!("{OBJECT}{index:08}"), digest);
    }
    Ok(())
}
impl Closure {
    fn validate(&self) -> Result<()> {
        if self.objects.len() > 65_536 || self.objects.windows(2).any(|pair| pair[0] >= pair[1]) {
            return Err(bad(
                "Driver retained object list must be bounded, unique and ordered",
            ));
        }
        Ok(())
    }
    pub fn from_inputs(inputs: &PreparedInputs) -> Result<Option<Self>> {
        let Some(manifest) = inputs.auxiliary.get(MANIFEST) else {
            if inputs.profile.semantic_parameters.launch()
                == Some(crate::engine::ExecutableKind::DriverWorld)
            {
                return Err(bad("prepared Driver world manifest is missing"));
            }
            return Ok(None);
        };
        let mut objects: Vec<_> = inputs
            .auxiliary
            .iter()
            .filter(|(key, _)| key.starts_with(OBJECT))
            .map(|(_, digest)| digest.clone())
            .collect();
        objects.sort();
        let value = Self {
            executable: inputs.executable()?.clone(),
            manifest: manifest.clone(),
            objects,
        };
        value.validate()?;
        Ok(Some(value))
    }
    /// Check that this closure, retained after a run, only adds what the
    /// run's spawns prepared to the `submitted` closure the run started
    /// from: the same executable and every submitted object. Its manifest
    /// differs once it names the spawned machines.
    pub fn extends(&self, submitted: &Self) -> Result<()> {
        if self.executable != submitted.executable {
            return Err(bad(
                "a run's retained Driver closure must keep its submitted executable",
            ));
        }
        if let Some(missing) = submitted
            .objects
            .iter()
            .find(|object| self.objects.binary_search(object).is_err())
        {
            return Err(bad(format!(
                "a run's retained Driver closure must keep its submitted object sha256:{}",
                missing.hex()
            )));
        }
        Ok(())
    }
    pub fn into_auxiliary(self) -> Result<BTreeMap<String, ContentDigest>> {
        self.validate()?;
        let mut entries = BTreeMap::from([
            (MANIFEST.into(), self.manifest),
            ("driver-world/executable".into(), self.executable),
        ]);
        for (index, digest) in self.objects.into_iter().enumerate() {
            entries.insert(format!("{OBJECT}{index:08}"), digest);
        }
        Ok(entries)
    }
}

/// Return the archive content identity declared by this retained Driver world.
/// This reads only bounded retained metadata and verifies closure membership and
/// length. It never searches startup/default assets, builds inputs or executes
/// a worker. The caller materializes precisely this content in its owned session.
// The CLI acquires the runtime before launch through this, without duplicating
// private manifest parsing or inferring authority from provenance.
pub fn runtime_digest(inputs: &PreparedInputs, store: &ContentStore) -> Result<ContentDigest> {
    validate_contract(&inputs.profile)?;
    let closure = Closure::from_inputs(inputs)?
        .ok_or_else(|| bad("Driver preparation manifest is missing"))?;
    if store.size(&closure.manifest)? > wire::MAX_ENVELOPE_BYTES {
        return Err(bad(
            "Driver preparation manifest exceeds metadata envelope limit",
        ));
    }
    let bytes = store.read(&closure.manifest)?;
    super::checkpoint::validate_metadata(&bytes)?;
    let prepared: Prepared = serde_json::from_slice(&bytes)?;
    prepared.inventory.validate().map_err(bad)?;
    validate_inventory(&inputs.profile, &prepared.inventory)?;
    let runtime = match &prepared.inventory {
        wire::Inventory::Pv { runtime, .. } | wire::Inventory::Tcg { runtime, .. } => runtime,
    };
    let digest = ContentDigest::try_from(runtime.sha256.clone())?;
    if closure.objects.binary_search(&digest).is_err() || store.size(&digest)? != runtime.length {
        return Err(bad(
            "Driver runtime archive differs from its retained input closure",
        ));
    }
    Ok(digest)
}

/// Materialize a retained Driver preparation into `inputs_dir` (hard-linking
/// store objects where possible) and return a [`Prepared`] ready for
/// [`super::branch::Session::open`].
/// The resolved policy has no timer jitter and no stop tolerance, whatever
/// schedule a server run of the same profile used.
pub fn materialize_prepared(
    inputs: &PreparedInputs,
    store: &ContentStore,
    runtime: &crate::runtime_assets::Inputs,
    engine_executable: &Path,
    seed: u64,
    control: Option<&str>,
    inputs_dir: &Path,
) -> Result<Prepared> {
    validate_contract(&inputs.profile)?;
    let closure = Closure::from_inputs(inputs)?
        .ok_or_else(|| bad("Driver preparation manifest is missing"))?;
    let bytes = store.read(&closure.manifest)?;
    super::checkpoint::validate_metadata(&bytes)?;
    let mut prepared: Prepared = serde_json::from_slice(&bytes)?;
    validate_inventory(&inputs.profile, &prepared.inventory)?;
    let binding = super::binding::Binding::new(runtime.clone())?;
    // As `request` does for a server run: the bound runtime must be the
    // archive this preparation retained.
    let archive = match &prepared.inventory {
        wire::Inventory::Pv { runtime, .. } | wire::Inventory::Tcg { runtime, .. } => runtime,
    };
    binding.wire.validate_archive(archive).map_err(bad)?;
    let engine_digest = crate::settled::file_digest(engine_executable)?;
    {
        let policy = match &mut prepared.inventory {
            wire::Inventory::Pv { policy, .. } | wire::Inventory::Tcg { policy, .. } => policy,
        };
        let resolved = wire::BackendPolicy {
            seed,
            timer_jitter_ns: 0,
            stop_tolerance_ns: 0,
            torn_writes: inputs.profile.semantic_parameters.torn_writes,
            full_state: inputs.profile.witness_mode == crate::execution::WitnessMode::FullState,
            seeded_pv_speed: policy.as_ref().is_some_and(|p| p.seeded_pv_speed),
            boot_end_evidence: false,
            controller: control.map(str::to_owned),
        };
        resolved.validate().map_err(bad)?;
        *policy = Some(resolved);
    }
    let mut materialized: BTreeMap<ContentDigest, std::path::PathBuf> = BTreeMap::new();
    visit(&mut prepared, |artifact| {
        let digest = ContentDigest::try_from(artifact.sha256.clone())?;
        let path = if digest == engine_digest {
            engine_executable.to_path_buf()
        } else if let Some(path) = binding.files.get(&digest) {
            path.clone()
        } else if let Some(path) = materialized.get(&digest) {
            path.clone()
        } else {
            let path = store.materialize_input(&digest, inputs_dir)?;
            materialized.insert(digest, path.clone());
            path
        };
        artifact.artifact = path
            .to_str()
            .ok_or_else(|| bad("Driver input path is not UTF-8"))?
            .into();
        Ok(())
    })?;
    Ok(prepared)
}

pub(crate) fn request(
    request: &ExecutionRequest<'_>,
    host_control: &Path,
    runtime: Option<&super::binding::Binding>,
) -> Result<wire::Request> {
    validate_contract(&request.prepared.profile)?;
    let manifest = request
        .prepared
        .auxiliary
        .get(MANIFEST)
        .ok_or_else(|| bad("Driver preparation manifest is missing"))?;
    let path = request
        .artifacts
        .get(manifest)
        .ok_or_else(|| bad("Driver preparation manifest was not materialized"))?;
    let bytes = bounded(path)?;
    let mut prepared: Prepared = serde_json::from_slice(&bytes)?;
    validate_inventory(&request.prepared.profile, &prepared.inventory)?;
    let archive = match &prepared.inventory {
        wire::Inventory::Pv { runtime, .. } | wire::Inventory::Tcg { runtime, .. } => runtime,
    };
    if let Some(runtime) = runtime {
        runtime.wire.validate_archive(archive).map_err(bad)?;
    }
    refuse_changed_machines(request, &prepared)?;
    let controller = request.control.map(|control| {
        request
            .prepared
            .placement
            .get(&control.service)
            .cloned()
            .unwrap_or_else(|| control.service.clone())
    });
    if controller
        .as_ref()
        .is_some_and(|name| name != &prepared.oracle.name)
    {
        return Err(bad(
            "Driver controller must name the retained oracle, not another retained machine",
        ));
    }
    refuse_unprepared_edits(request, &prepared, controller.as_deref())?;
    let boots = match &mut prepared.inventory {
        wire::Inventory::Pv { boot_archives, .. } | wire::Inventory::Tcg { boot_archives, .. } => {
            boot_archives
        }
    };
    let mut imported = BTreeSet::new();
    // Resolved inline process/memory edits are authoritative, not the launch
    // fields in the original preparation manifest. Binary filesystem identity
    // likewise comes from the current resolved machine record.
    for machine in std::iter::once(&mut prepared.oracle).chain(&mut prepared.machines) {
        let image = request.prepared.images.get(&machine.name).ok_or_else(|| {
            bad(format!(
                "resolved Driver launch is missing for {}",
                machine.name
            ))
        })?;
        let process = wire::Process {
            argv: image.launch.argv.clone(),
            environment: image.launch.environment.clone(),
            working_directory: image.launch.working_dir.clone(),
            user: image.launch.user.clone(),
        };
        let process_changed = machine.process != process;
        machine.process = process;
        machine.memory_bytes = u64::from(request.prepared.memory_mb(&machine.name)?) * 1024 * 1024;
        // The Driver judges crashes from this, not from the boot archive.
        machine.allow_crashes = request.allow_crashes.contains(&machine.name);
        let digest = request
            .prepared
            .guests
            .get(&machine.name)
            .ok_or_else(|| bad("resolved Driver filesystem is missing"))?;
        let path = request
            .artifacts
            .get(digest)
            .ok_or_else(|| bad("resolved Driver filesystem was not materialized"))?;
        let current = Artifact {
            sha256: digest.hex().into(),
            length: fs::metadata(path)?.len(),
            artifact: format!("asset:{}", digest.hex()),
        };
        let mut signature = Vec::new();
        fs::File::open(path)?.take(8).read_to_end(&mut signature)?;
        let paired = boots.get(&machine.name).is_some_and(|retained| {
            retained.manifest.sha256 == current.sha256 && retained.manifest.length == current.length
        });
        // A segment manifest is what preparation names; a newc archive is a
        // complete boot supplied whole. Both boot the composed bytes.
        let boot = if super::boot::complete(&signature) {
            Some(wire::BootArchive::whole(current.clone()))
        } else if super::boot::segmented(&signature) {
            // Only this definition's own manifests have their segments in its
            // closure; another's would be neither materialized nor exported.
            if !paired {
                return Err(Error::Setup(format!(
                    "machine {}: bootArchive names a boot segment manifest that this \
                     definition did not prepare; replace it with a complete newc archive",
                    machine.name
                )));
            }
            Some(super::boot::archive(
                current.clone(),
                &super::boot::read_manifest(path)?,
            )?)
        } else {
            None
        };
        if let Some(boot) = boot {
            if paired && process_changed {
                // A matching retained boot proves the original application pair.
                // Rebuild only for an actual inline launch edit, never for an
                // independently replaced complete archive.
                boots.remove(&machine.name);
            } else {
                if !paired {
                    imported.insert(machine.name.clone());
                }
                boots.insert(machine.name.clone(), boot);
            }
        } else {
            // Older private Driver manifests used a tar filesystem as their
            // guest reference. Keep that contract rather than treating it as
            // Linux boot bytes or requiring a newly introduced paired field.
            boots.remove(&machine.name);
            machine.filesystem = current;
        }
    }
    prepared.quantum_ns = request.quantum_ns.get();
    prepared.network.latency_ns = request.network.latency_ns;
    prepared.network.jitter_ns = request.network.jitter_ns;
    prepared.network.bandwidth_bps = request.network.bandwidth_bps;
    prepared.network.queue_bound_ns = request.network.queue_bound_ns;
    prepared.network.links = request
        .network
        .links
        .iter()
        .map(|link| wire::Link {
            from: link.from.clone(),
            to: link.to.clone(),
            latency_ns: link.latency_ns,
            jitter_ns: link.jitter_ns,
            loss_ppm: link.loss_ppm,
            bandwidth_bps: link.bandwidth_bps,
            queue_bound_ns: link.queue_bound_ns,
        })
        .collect();
    {
        let policy = match &mut prepared.inventory {
            wire::Inventory::Pv { policy, .. } | wire::Inventory::Tcg { policy, .. } => policy,
        };
        let resolved = wire::BackendPolicy {
            seed: request.seed,
            timer_jitter_ns: request.schedule.timer_jitter_ns,
            stop_tolerance_ns: request.schedule.stop_tolerance_ns,
            torn_writes: request.prepared.profile.semantic_parameters.torn_writes,
            full_state: request.prepared.profile.witness_mode
                == crate::execution::WitnessMode::FullState,
            seeded_pv_speed: policy.as_ref().is_some_and(|policy| policy.seeded_pv_speed),
            boot_end_evidence: false,
            controller,
        };
        resolved.validate().map_err(bad)?;
        *policy = Some(resolved);
    }
    // Point each input at the bound runtime's file or this run's materialized
    // copy. Both were hashed before this request, so neither is hashed again.
    visit(&mut prepared, |artifact| {
        let digest = ContentDigest::try_from(artifact.sha256.clone())?;
        let path = runtime
            .and_then(|runtime| runtime.files.get(&digest))
            .or_else(|| request.artifacts.get(&digest))
            .ok_or_else(|| {
                bad(format!(
                    "Driver runtime input {} was not retained/materialized",
                    artifact.sha256
                ))
            })?;
        artifact.artifact = path
            .to_str()
            .ok_or_else(|| bad("Driver materialized path is not UTF-8"))?
            .into();
        Ok(())
    })?;
    // Imported views are attempt-owned files retained under the same output
    // lifetime as the request; guest paths are never extracted onto the host.
    let boots = match &prepared.inventory {
        wire::Inventory::Pv { boot_archives, .. } | wire::Inventory::Tcg { boot_archives, .. } => {
            boot_archives
        }
    };
    for machine in std::iter::once(&mut prepared.oracle).chain(&mut prepared.machines) {
        if imported.contains(&machine.name) {
            let boot = boots
                .get(&machine.name)
                .ok_or_else(|| bad("complete boot authority missing during import"))?;
            let mut bytes = Vec::new();
            for segment in &boot.segments {
                super::checkpoint::verified(segment)?.read_to_end(&mut bytes)?;
            }
            machine.filesystem = super::boot::retain_view(&bytes, request.output)?;
        }
    }
    super::build::check_program_engine(request.program, &prepared.inventory)?;
    Ok(wire::Request {
        prepared,
        runtime_binding: runtime.map(|runtime| runtime.wire.clone()),
        seed: request.seed,
        program: request.program.to_vec(),
        simulated_time_ns: request.limits.simulated_time_ns,
        output: request.output.join(crate::execution::MACHINE_OUTPUT_DIR),
        stop_policy: request.stop_policy,
        no_timed_inbox: request.no_timed_inbox,
        start_paused: request.start_paused,
        full_state: request.prepared.profile.witness_mode
            == crate::execution::WitnessMode::FullState,
        host_control: host_control.into(),
        observations: request.observations.map(Path::to_path_buf),
        resume_checkpoint: request.resume_checkpoint.map(Path::to_path_buf),
    })
}
/// A resolved definition replays the world it prepared. Its boot archives
/// embed the realtime epoch, PV progress budget, volumes and control socket,
/// and the factory builds later machines from the same inventory, so an edit
/// to any of them, or to the machine set, is refused here rather than recorded
/// and ignored. Process, memory and `allowCrashes` edits are applied instead.
/// Refuses a definition whose machines differ from the prepared world's, naming
/// a prepared machine the definition dropped (or the oracle it renamed) first.
fn refuse_changed_machines(request: &ExecutionRequest<'_>, prepared: &Prepared) -> Result<()> {
    let initial: BTreeSet<&str> = std::iter::once(&prepared.oracle)
        .chain(&prepared.machines)
        .map(|machine| machine.name.as_str())
        .collect();
    let declared: BTreeSet<&str> = request.prepared.images.keys().map(String::as_str).collect();
    let change = if let Some(name) = initial.difference(&declared).next() {
        if *name == prepared.oracle.name {
            format!("oracle.name {name} is in the prepared world but missing from the definition")
        } else {
            format!("machines.{name} is in the prepared world but missing from the definition")
        }
    } else if let Some(name) = declared.difference(&initial).next() {
        format!("machines.{name} is not in the prepared world")
    } else {
        return Ok(());
    };
    Err(Error::Setup(format!(
        "{change}; a resolved definition replays the machines it prepared, so machines cannot be added, removed or renamed"
    )))
}
fn refuse_unprepared_edits(
    request: &ExecutionRequest<'_>,
    prepared: &Prepared,
    controller: Option<&str>,
) -> Result<()> {
    fn refuse(field: &str, change: &str) -> Error {
        Error::Setup(format!(
            "{field} {change}; a resolved definition replays prepared boot archives that embed it, so it cannot be changed"
        ))
    }
    let (epoch, budget, environments) = match &prepared.inventory {
        wire::Inventory::Pv {
            epoch_seconds,
            progress_budget,
            environments,
            ..
        } => (*epoch_seconds, Some(*progress_budget), environments),
        wire::Inventory::Tcg {
            epoch_seconds,
            environments,
            ..
        } => (*epoch_seconds, None, environments),
    };
    let clock = request
        .prepared
        .wall_clock_epoch
        .ok_or_else(|| bad("Driver realtime epoch was not resolved"))?;
    if clock != epoch {
        return Err(refuse(
            "clock.epochSeconds",
            &format!("{clock} differs from the prepared {epoch}"),
        ));
    }
    // TCG counts QEMU instructions and has no translator budget to embed.
    if let Some(budget) = budget.filter(|budget| *budget != request.progress_budget) {
        return Err(refuse(
            "simulator.blocksPerProgressCall",
            &format!(
                "{} differs from the prepared {}",
                request.progress_budget.get(),
                budget.get()
            ),
        ));
    }
    for machine in std::iter::once(&prepared.oracle).chain(&prepared.machines) {
        let field = |name: &str| {
            if machine.name == prepared.oracle.name {
                format!("oracle.{name}")
            } else {
                format!("machines.{}.{name}", machine.name)
            }
        };
        let launch = &request.prepared.images[&machine.name].launch;
        // A machine without a retained environment was prepared with none.
        let environment = environments.get(&machine.name);
        let volumes = super::volume_setup(&launch.disk_volumes)
            .map_err(|error| Error::Setup(format!("{}: {error}", field("volumes"))))?;
        let named = |volumes: &[wire::NamedVolume]| -> BTreeSet<(String, String)> {
            volumes
                .iter()
                .map(|volume| (volume.name.clone(), volume.target.clone()))
                .collect()
        };
        if named(&volumes.named_volumes)
            != environment.map_or_else(BTreeSet::new, |e| named(&e.named_volumes))
            || machine.disk != volumes.disk_bytes.map(|bytes| wire::Disk::Zero { bytes })
        {
            return Err(refuse(
                &field("volumes"),
                "differs from the prepared machine",
            ));
        }
        if launch.volumes.as_slice() != environment.map_or(&[][..], |e| &e.anonymous_volumes) {
            return Err(refuse(
                &field("anonymousVolumes"),
                "differs from the prepared machine",
            ));
        }
        let control = controller == Some(machine.name.as_str());
        if control != environment.is_some_and(|e| e.control_socket) {
            return Err(refuse(
                "simulator.oracleControl",
                &format!("{control} differs from the prepared {}", !control),
            ));
        }
    }
    Ok(())
}
pub(super) fn bounded(path: &Path) -> Result<Vec<u8>> {
    let file = fs::File::open(path)?;
    if file.metadata()?.len() > wire::MAX_ENVELOPE_BYTES {
        return Err(bad("Driver request metadata exceeds limit"));
    }
    let mut bytes = Vec::new();
    file.take(wire::MAX_ENVELOPE_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > wire::MAX_ENVELOPE_BYTES {
        return Err(bad("Driver request metadata exceeds limit"));
    }
    super::checkpoint::validate_metadata(&bytes)?;
    Ok(bytes)
}
pub(super) fn visit_inventory(
    inventory: &mut wire::Inventory,
    apply: impl FnMut(&mut Artifact) -> Result<()>,
) -> Result<()> {
    super::inventory::visit(inventory, apply)
}
fn visit(
    prepared: &mut Prepared,
    mut apply: impl FnMut(&mut Artifact) -> Result<()>,
) -> Result<()> {
    visit_inventory(&mut prepared.inventory, &mut apply)?;
    for machine in std::iter::once(&mut prepared.oracle)
        .chain(&mut prepared.machines)
        .chain(
            prepared
                .spawned
                .iter_mut()
                .map(|spawned| &mut spawned.machine),
        )
    {
        apply(&mut machine.filesystem)?;
        if let Some(wire::Disk::Image { contents }) = &mut machine.disk {
            apply(contents)?;
        }
    }
    Ok(())
}

/// Adapt verified prepared inputs without selecting runtime paths or starting a worker.
pub fn adapt_request(request: &ExecutionRequest<'_>, host_control: &Path) -> Result<wire::Request> {
    self::request(request, host_control, None)
}
