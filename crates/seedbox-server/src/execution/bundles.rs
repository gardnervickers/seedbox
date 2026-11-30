//! Portable checkpoint files. Neither direction holds a server-wide lock while
//! bytes cross the connection; no archive field is ever used to derive a host
//! path or launch work on import.
use super::*;
use seedbox_artifacts::archive::{self, Options};
use std::io::Read;

impl ExecutionService {
    /// Export an independent resumable checkpoint, including every binary input.
    /// `output` learns the file's exact length before any byte is written.
    /// The evidence lock covers only resolving and planning the file; its
    /// objects stay pinned while they stream, so a deletion meanwhile neither
    /// waits for the client nor shortens the file.
    pub fn export_checkpoint_bundle<W: Write>(
        &self,
        id: &SimulationId,
        checkpoint: &str,
        options: &Options,
        output: impl FnOnce(u64) -> Result<W, Error>,
    ) -> Result<(), Error> {
        let bundle = |e: seedbox_artifacts::Error| Error::Bundle(e.to_string());
        let (export, _pin) = {
            let _guard = self
                .evidence
                .lock()
                .map_err(|_| catalogue::Error::StorageFailed)?;
            let resource = self.checkpoint_definition_locked(id, checkpoint, &mut |_| {
                if options.cancellation.is_cancelled() {
                    Err(std::io::Error::other("checkpoint export cancelled"))
                } else {
                    Ok(())
                }
            })?;
            // The public spec serializer folds the authoritative input program
            // (including recorded external controls) into the resolved definition.
            // Reading spec.inputs directly would lose those timeline edits.
            let definition: seedbox_spec::definition::Definition = serde_json::from_value(
                serde_json::to_value(resource.spec).map_err(|e| Error::Bundle(e.to_string()))?,
            )
            .map_err(|e| Error::Bundle(e.to_string()))?;
            let export =
                archive::checkpoint_export(&definition, &self.store, options).map_err(bundle)?;
            let pin = self.pin_transfer(export.objects().cloned().collect())?;
            (export, pin)
        };
        export
            .write_to(&self.store, output(export.size())?, options)
            .map_err(bundle)
    }

    /// Restore complete binary inputs without registering or launching a simulation.
    /// The file is read into unnamed files in the store first; `references` is
    /// held only to name its objects and pin them, never while the transfer runs.
    pub fn import_checkpoint_bundle(
        &self,
        input: impl Read,
        options: &Options,
    ) -> Result<seedbox_spec::definition::Definition, Error> {
        let bundle = |e: seedbox_artifacts::Error| Error::Bundle(e.to_string());
        let staged = archive::read_checkpoint(input, &self.store, options).map_err(bundle)?;
        // Its owned binaries stay pinned until a submission names them.
        let _references = self
            .references
            .read()
            .map_err(|_| catalogue::Error::StorageFailed)?;
        let definition = staged.publish(options).map_err(bundle)?;
        seedbox_application::definition::prepared(&definition, &self.store).map_err(bundle)?;
        self.pin_upload(&definition)?;
        Ok(definition)
    }

    pub(super) fn portable_simulation(
        &self,
        id: &SimulationId,
    ) -> seedbox_application::Result<seedbox_api::Simulation> {
        let simulation = self
            .describe(id)
            .map_err(|e| seedbox_application::Error::Setup(e.to_string()))?;
        let mut simulation: seedbox_api::Simulation =
            serde_json::from_value(serde_json::to_value(simulation)?)?;
        let path = self.root.join("inputs").join(format!("{id}.json"));
        match fs::File::open(path) {
            Ok(file) => {
                let inputs: RetainedInputs = serde_json::from_reader(file)?;
                if let (Some(path), InputSource::Resolved { definition }) =
                    (&inputs.checkpoint, &mut simulation.spec.inputs)
                {
                    definition.start = seedbox_application::definition::capture_start(
                        path,
                        &self.root.join("runs"),
                        &self.store,
                    )?;
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        Ok(simulation)
    }
}

/// Ignore only provenance at its owning schema paths, and the quantum: it
/// sets where rounds may end and the step of paced playback, and where rounds
/// end changes no result. Actual architecture, backend, launch kind,
/// policies, binaries and checkpoint state remain comparable execution inputs.
pub(super) fn semantic_definition(
    mut definition: Box<seedbox_spec::definition::Definition>,
) -> seedbox_application::Result<Box<seedbox_spec::definition::Definition>> {
    definition.simulator.quantum_ns = std::num::NonZeroU64::MIN;
    for machine in definition
        .machines
        .values_mut()
        .chain(std::iter::once(&mut definition.oracle))
    {
        machine.image = None;
    }
    if let Some(value) = definition
        .runtime
        .execution
        .pointer_mut("/semantic_parameters/engine")
        .filter(|value| !value.is_null())
    {
        let mut descriptor: seedbox_artifacts::execution::EngineDescriptor =
            serde_json::from_value(value.clone())?;
        descriptor.simulator_version.clear();
        descriptor.host_os.clear();
        descriptor.host_arch.clear();
        descriptor.guest_arch.clear();
        descriptor.engine_timebase.clear();
        *value = serde_json::to_value(descriptor)?;
    }
    Ok(definition)
}

#[cfg(test)]
mod tests {
    use super::semantic_definition;
    use seedbox_spec::definition::Definition;

    fn definition(quantum_ns: u64, blocks: u64) -> Box<Definition> {
        let asset = format!("sha256:{}", "a".repeat(64));
        Box::new(
            serde_json::from_value(serde_json::json!({
                "architecture": "aarch64", "seed": 7, "clock": {"epochSeconds": 86400},
                "runtime": {"execution": {}},
                "machines": {},
                "oracle": {"bootArchive": asset, "memoryBytes": 1073741824_u64,
                    "process": {"argv": ["/test"], "environment": {}, "workingDirectory": "/", "user": "0"},
                    "volumes": {}},
                "network": {"name": "default", "latency_ns": 1000000, "jitter_ns": 0},
                "simulator": {"quantumNs": quantum_ns, "blocksPerProgressCall": blocks,
                    "schedule": {"timer_jitter_ns": 0, "stop_tolerance_ns": 0},
                    "disk": {"torn_writes": false}, "oracleControl": false},
                "start": {"kind": "fresh"}
            }))
            .unwrap(),
        )
    }

    #[test]
    fn comparison_ignores_the_quantum_but_not_other_simulator_settings() {
        let semantic =
            |quantum_ns, blocks| semantic_definition(definition(quantum_ns, blocks)).unwrap();
        assert_eq!(semantic(1_000_000, 17), semantic(250_000, 17));
        assert_ne!(semantic(1_000_000, 17), semantic(1_000_000, 18));
    }
}
