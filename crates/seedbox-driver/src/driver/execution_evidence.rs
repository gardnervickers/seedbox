//! Specific guarded native witness read, not arbitrary mutable inspection.
use super::{Barrier, Error, Machine, MachineId};
use seedbox_machine::machine::{BlockCoverage, ExecutionEvidence};
/// The application code one machine ran, with the machine's name if it has one.
pub type MachineCoverage = (MachineId, Option<String>, BlockCoverage);

impl<M> Barrier<'_, M>
where
    M: Machine,
{
    /// Observe native interaction evidence at a stopped barrier. Finished and
    /// permanently stopped drivers are allowed; poisoned/in-flight instances
    /// are rejected before any backend operation. This never grants run/RNG/
    /// clock access or forces full RAM collection. Required None is a caller
    /// diagnostic, not a successful normal native witness.
    pub fn execution_evidence(
        &mut self,
        id: MachineId,
    ) -> Result<Option<ExecutionEvidence>, Error<M::Error>> {
        self.driver.check_valid()?;
        self.driver
            .execution
            .machines
            .get_mut(id.0)
            .ok_or(Error::UnknownMachine(id))?
            .machine
            .as_mut()
            .ok_or(Error::Failed)?
            .execution_evidence()
            .map_err(|source| Error::Machine { id, source })
    }
}

/// One stopped native evidence read. Results retain machine identity even when
/// another machine fails, so consumers can validate them in insertion order.
#[derive(Debug)]
pub struct ExecutionEvidenceRead<E> {
    pub machine: MachineId,
    pub result: Result<Option<ExecutionEvidence>, Error<E>>,
}

impl<M> Barrier<'_, M>
where
    M: Machine,
{
    /// Read all stopped machines in insertion order, one after another.
    /// Reading evidence does not execute machines or change Driver policy.
    /// Per-machine failures remain in insertion order alongside successful reads.
    pub fn execution_evidence_all(
        &mut self,
    ) -> Result<Vec<ExecutionEvidenceRead<M::Error>>, Error<M::Error>> {
        self.driver.check_valid()?;
        Ok(self
            .driver
            .execution
            .machines
            .iter_mut()
            .enumerate()
            .map(|(index, entry)| {
                let id = MachineId(index);
                let machine = entry.machine.as_mut().expect("stopped machine");
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    machine.execution_evidence()
                }))
                .map_err(|_| Error::Panicked { id })
                .and_then(|read| read.map_err(|source| Error::Machine { id, source }));
                ExecutionEvidenceRead {
                    machine: id,
                    result,
                }
            })
            .collect())
    }

    /// The application code each machine that records it ran since this was last
    /// called ([`Machine::take_coverage`]), in insertion order. The blocks'
    /// times are simulation times here, not the machine's: a block from before
    /// the last change to the machine's clock rate has the time of that change.
    pub fn take_coverage(&mut self) -> Result<Vec<MachineCoverage>, Error<M::Error>> {
        self.driver.check_valid()?;
        let execution = &mut self.driver.execution;
        let view = execution
            .control
            .world_view(&execution.machines)
            .map_err(Error::Control)?;
        let mut out = Vec::new();
        for (index, (entry, view)) in execution.machines.iter_mut().zip(view.machines).enumerate() {
            let id = MachineId(index);
            let Some(machine) = entry.machine.as_mut() else {
                continue;
            };
            let Some(mut coverage) = machine
                .take_coverage()
                .map_err(|source| Error::Machine { id, source })?
            else {
                continue;
            };
            for block in &mut coverage.blocks {
                block.at_ns =
                    (entry.time.reached(block.at_ns)).map_err(|_| Error::ClockOverflow { id })?;
            }
            out.push((id, view.name, coverage));
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests;
