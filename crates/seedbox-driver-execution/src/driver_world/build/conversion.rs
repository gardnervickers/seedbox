//! Independent retained data conversion before any native machine is created.
use super::{wire, MachineDefinition, Result};
use seedbox_driver::driver::SpawnDefinition;

/// Convert every retained machine in order: the oracle, the initial machines,
/// then the spawnable ones. The first invalid input fails the conversion.
///
/// An initial machine with a retained boot archive goes only to the factory,
/// which boots that archive, so its filesystem is not read. A spawnable
/// machine's definition stays in the Driver's state and evidence until it is
/// spawned, so it is read whole.
pub(in crate::driver_world) fn definitions(
    prepared: &wire::Prepared,
) -> Result<(
    MachineDefinition,
    Vec<MachineDefinition>,
    Vec<SpawnDefinition>,
)> {
    let (wire::Inventory::Pv { boot_archives, .. } | wire::Inventory::Tcg { boot_archives, .. }) =
        &prepared.inventory;
    let initial = std::iter::once(&prepared.oracle)
        .chain(&prepared.machines)
        .map(|machine| (machine, boot_archives.contains_key(&machine.name)));
    let spawnable = prepared
        .spawned
        .iter()
        .map(|spawned| (&spawned.machine, false));
    let mut converted = initial
        .chain(spawnable)
        .map(|(machine, retained_boot)| super::definition(machine, retained_boot))
        .collect::<Result<Vec<_>>>()?
        .into_iter();
    let oracle = converted.next().expect("converted oracle");
    let machines = converted.by_ref().take(prepared.machines.len()).collect();
    let spawned = converted
        .zip(&prepared.spawned)
        .map(|(definition, spawned)| SpawnDefinition {
            spec: spawned.spec.clone(),
            definition,
            allow_crashes: spawned.machine.allow_crashes,
        })
        .collect();
    Ok((oracle, machines, spawned))
}

#[cfg(test)]
mod tests;
