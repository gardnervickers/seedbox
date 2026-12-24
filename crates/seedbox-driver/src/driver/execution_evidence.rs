//! Specific guarded native witness read, not arbitrary mutable inspection.
use super::{Barrier, Error, Machine, MachineId};
use seedbox_machine::machine::{BlockCoverage, ExecutionEvidence};
/// Strictly observational basic-block PC coverage drained from one machine.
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

    /// Drain strictly observational guest basic-block PC coverage from every
    /// stopped machine in insertion order. Runs no machine, advances no time,
    /// draws no RNG, and does not perturb evidence or witnesses.
    pub fn take_coverage(&mut self) -> Result<Vec<MachineCoverage>, Error<M::Error>> {
        self.driver.check_valid()?;
        let names: Vec<Option<String>> = self
            .driver
            .execution
            .control
            .world_view(&self.driver.execution.machines)
            .map_err(Error::Control)?
            .machines
            .into_iter()
            .map(|m| m.name)
            .collect();
        let mut out = Vec::with_capacity(self.driver.execution.machines.len());
        for (index, entry) in self.driver.execution.machines.iter_mut().enumerate() {
            let id = MachineId(index);
            let name = names.get(index).cloned().flatten();
            let cov = match entry.machine.as_mut() {
                Some(machine) => machine
                    .take_coverage()
                    .map_err(|source| Error::Machine { id, source })?
                    .unwrap_or_default(),
                None => BlockCoverage::default(),
            };
            out.push((id, name, cov));
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests;
