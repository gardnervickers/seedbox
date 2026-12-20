//! Committed Driver publications become service observations and result evidence.
//! Transport loss never changes service state. A restored branch starts a new
//! transport stream and publication cursor. Logs and events wait for a live
//! observer to drain its receive buffer; the worker publishes between rounds,
//! so waiting only delays the next round. Optional frame batches never wait.
use crate::{Error, Result};
use seedbox_driver::driver::{
    self as driver, Event, EventKind, FaultAction, FaultOrigin, FaultRecord, FaultTarget,
    MachineId, SettlementStatus, Transition,
};
use seedbox_engine_protocol::{
    application_log,
    driver_world::State,
    fault_status::FaultStatus,
    observation::{self, Kind, MachineTransition},
};
use seedbox_machine::pv::{ApplicationCommand, Response, Stream};
use std::{
    collections::BTreeMap,
    os::unix::net::UnixDatagram,
    path::Path,
    time::{Duration, Instant},
};

#[cfg(test)]
pub(super) mod evidence;
#[cfg(test)]
mod tests;

fn invalid(message: impl Into<String>) -> Error {
    Error::Integrity(message.into())
}

/// How long one mandatory observation waits for a live observer to drain
/// earlier datagrams before it is dropped as a source gap.
const STALL: Duration = Duration::from_secs(2);

/// Whether a nonblocking send failed only because the receiver has not yet
/// drained earlier datagrams: Linux reports a full peer queue as `EAGAIN`,
/// Darwin a full receive buffer as `ENOBUFS`.
fn receiver_full(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::WouldBlock || error.raw_os_error() == Some(libc::ENOBUFS)
}

struct Sender {
    socket: UnixDatagram,
    stall: Duration,
    /// The observer let a datagram time out. Later sends try once until one is
    /// accepted, so a stopped observer delays a worker at most once.
    stalled: bool,
    /// Waits that ran out, for tests.
    #[cfg(test)]
    expired: u32,
    /// Told when a send starts waiting for the observer, for tests.
    #[cfg(test)]
    waiting: Option<std::sync::mpsc::Sender<()>>,
}

impl Sender {
    fn connect(path: &Path, stall: Duration) -> std::io::Result<Self> {
        let socket = UnixDatagram::unbound()?;
        observation::configure_socket(&socket)?;
        socket.connect(path)?;
        socket.set_nonblocking(true)?;
        Ok(Self {
            socket,
            stall,
            stalled: false,
            #[cfg(test)]
            expired: 0,
            #[cfg(test)]
            waiting: None,
        })
    }
    /// Send one datagram, waiting for a full receiver only when asked and not
    /// already stalled. False means the datagram was lost.
    fn send(&mut self, bytes: &[u8], wait: bool) -> bool {
        let mut deadline = None;
        let mut pause = Duration::from_micros(20);
        loop {
            match self.socket.send(bytes) {
                Ok(_) => {
                    self.stalled = false;
                    return true;
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(error) if wait && !self.stalled && receiver_full(&error) => {
                    let now = Instant::now();
                    #[cfg(test)]
                    if deadline.is_none() {
                        if let Some(waiting) = &self.waiting {
                            let _ = waiting.send(());
                        }
                    }
                    let deadline = *deadline.get_or_insert(now + self.stall);
                    if now >= deadline {
                        self.stalled = true;
                        #[cfg(test)]
                        {
                            self.expired += 1;
                        }
                        return false;
                    }
                    // A datagram socket has no writability wait that covers a
                    // full peer queue on both platforms; back off briefly.
                    std::thread::sleep(pause.min(deadline - now));
                    pause = (pause * 2).min(Duration::from_millis(1));
                }
                Err(_) => return false,
            }
        }
    }
}

pub(super) struct Publisher {
    socket: Option<Sender>,
    sequence: u64,
    /// Every committed Driver event, structurally encoded, for unit tests.
    #[cfg(test)]
    pub(super) published: Vec<serde_json::Value>,
}
impl Publisher {
    pub(super) fn connect(path: Option<&Path>) -> Result<Self> {
        let socket = path.map(|path| Sender::connect(path, STALL)).transpose()?;
        Ok(Self {
            socket,
            sequence: 0,
            #[cfg(test)]
            published: Vec::new(),
        })
    }
    /// Fan out one handoff after the worker applied its required bookkeeping.
    pub(super) fn batch(
        &mut self,
        state: &mut State,
        names: &BTreeMap<MachineId, String>,
        batch: driver::FlushResults,
    ) -> Result<()> {
        for event in batch.events {
            self.publish(state, names, event)?;
        }
        state.world.position = super::worker::position(batch.position);
        self.frames(state, names, batch.frames)
    }
    fn emit(
        &mut self,
        state: &mut State,
        machine: &str,
        boot: u64,
        at: u64,
        kind: Kind,
    ) -> Result<()> {
        let incarnation = u32::try_from(boot)
            .map_err(|_| invalid("Driver boot exceeds observation incarnation field"))?;
        self.sequence = self
            .sequence
            .checked_add(1)
            .ok_or_else(|| invalid("Driver observation sequence exhausted"))?;
        state.world.publication.session.observation_records = state
            .world
            .publication
            .session
            .observation_records
            .checked_add(1)
            .ok_or_else(|| invalid("Driver logical observation count exhausted"))?;
        if let Some(socket) = &mut self.socket {
            // Mandatory observations wait for a live observer; optional frame
            // batches never delay a round.
            let wait = !matches!(kind, Kind::Frames { .. });
            let record = observation::Observation {
                sequence: self.sequence,
                machine: machine.into(),
                incarnation,
                simulated_time_ns: at,
                kind,
            };
            let bytes = serde_json::to_vec(&record)?;
            if bytes.len() <= observation::MAX_DATAGRAM_BYTES {
                socket.send(&bytes, wait);
            }
            // Oversize, unavailable or stalled transport consumes its sequence.
            // The receiver reports gaps; no evidence mutation depends on it.
        }
        Ok(())
    }
    /// Publish the separate bounded routing-fact stream, never as Driver
    /// events. Lost facts reserve sequence slots so the existing
    /// receiver reports SourceGap, including when the next record is Closed.
    pub(super) fn frames(
        &mut self,
        state: &mut State,
        names: &BTreeMap<MachineId, String>,
        facts: driver::FrameFacts,
    ) -> Result<()> {
        if self.socket.is_none() {
            return Ok(());
        }
        let mut batch = Vec::new();
        let mut at = state.world.position.simulated_time_ns;
        for fact in facts.facts {
            at = fact.position.at.as_nanos();
            batch.push(observation::Frame {
                from: name(names, fact.from)?.into(),
                to: name(names, fact.to)?.into(),
                sent_ns: fact.sent.as_nanos(),
                due_ns: fact.due.map(|due| due.as_nanos()),
                bytes: u32::try_from(fact.bytes).unwrap_or(u32::MAX),
                fate: match fact.fate {
                    driver::FrameFate::Scheduled => observation::FrameFate::Scheduled,
                    driver::FrameFate::PartitionDropped => observation::FrameFate::PartitionDropped,
                    driver::FrameFate::LossDropped => observation::FrameFate::LossDropped,
                    driver::FrameFate::QueueDropped => observation::FrameFate::QueueDropped,
                    driver::FrameFate::ReceiverDropped => observation::FrameFate::ReceiverDropped,
                },
            });
            // Small bounded datagrams; oversized names or a full socket still
            // consume a sequence in emit(), never block or silently retry.
            if batch.len() == 16 {
                self.emit(
                    state,
                    "",
                    0,
                    at,
                    Kind::Frames {
                        frames: std::mem::take(&mut batch),
                    },
                )?;
            }
        }
        if !batch.is_empty() {
            self.emit(state, "", 0, at, Kind::Frames { frames: batch })?;
        }
        if facts.omitted != 0 {
            self.sequence = self
                .sequence
                .checked_add(facts.omitted)
                .ok_or_else(|| invalid("Driver frame observation sequence exhausted"))?;
            state.world.publication.session.observation_records = state
                .world
                .publication
                .session
                .observation_records
                .checked_add(facts.omitted)
                .ok_or_else(|| invalid("Driver logical frame observation count exhausted"))?;
            // Publish a watermark immediately, even if no later machine output
            // follows. The receiver reports the missing observation range.
            self.emit(state, "", 0, at, Kind::Frames { frames: vec![] })?;
        }
        Ok(())
    }
    /// Tell a new observer that a restored world's application is already
    /// ready, at the position it continues from.
    pub(super) fn restored_ready(&mut self, state: &mut State) -> Result<()> {
        if !state.world.readiness.latched {
            return Ok(());
        }
        let at = state.world.position.simulated_time_ns;
        self.emit(state, "", 0, at, Kind::ApplicationReady)
    }
    pub(super) fn close(&mut self, state: &mut State) -> Result<()> {
        self.emit(
            state,
            "",
            0,
            state.world.position.simulated_time_ns,
            Kind::Closed,
        )
    }
    pub(super) fn publish(
        &mut self,
        state: &mut State,
        names: &BTreeMap<MachineId, String>,
        event: Event,
    ) -> Result<()> {
        if event.sequence != state.world.publication.session.next_driver_sequence {
            return Err(invalid(
                "Driver publication cursor differs from service continuation",
            ));
        }
        #[cfg(test)]
        self.published.push(evidence::encode(names, &event)?);
        let publication = &mut state.world.publication;
        publication.session.next_driver_sequence = publication
            .session
            .next_driver_sequence
            .checked_add(1)
            .ok_or_else(|| invalid("Driver publication sequence exhausted"))?;
        let at = event.at.as_nanos();
        match &event.kind {
            EventKind::Output(output) => {
                let machine = name(names, output.machine)?;
                match &output.payload {
                    Response::Ready => {
                        let was_ready = state.world.readiness.latched;
                        state.world.readiness.observe(machine);
                        self.emit(state, machine, output.boot, at, Kind::MachineReady)?;
                        if !was_ready && state.world.readiness.latched {
                            self.emit(state, "", 0, at, Kind::ApplicationReady)?;
                        }
                    }
                    Response::ApplicationOutput { stream, bytes } => {
                        let stream = match stream {
                            Stream::Stdout => application_log::Stream::Stdout,
                            Stream::Stderr => application_log::Stream::Stderr,
                        };
                        for chunk in bytes.chunks(application_log::MAX_BYTES) {
                            self.emit(
                                state,
                                machine,
                                output.boot,
                                at,
                                Kind::Log(application_log::Chunk {
                                    stream,
                                    bytes: chunk.to_vec(),
                                }),
                            )?;
                        }
                    }
                    Response::OutOfMemoryKill { kill } => self.emit(
                        state,
                        machine,
                        output.boot,
                        at,
                        Kind::OutOfMemoryKill { kill: kill.clone() },
                    )?,
                    Response::ApplicationOutcome { code } => self.emit(
                        state,
                        machine,
                        output.boot,
                        at,
                        Kind::MachineExited { code: *code },
                    )?,
                    // The SDK owns at-most-once and ended-ordinal validation.
                    // Do not turn a carrier's prospective boot into another
                    // lifecycle transition or a fabricated application exit.
                    Response::BootEnded { .. } => {}
                    // Property evidence is reduced by the Driver and reported
                    // with the run's results, not as observation events.
                    Response::BootConsole { .. }
                    | Response::CommandAcknowledged { .. }
                    | Response::SimulationControl { .. }
                    | Response::Property { .. }
                    | Response::Crash { .. }
                    | Response::TransmitFrame { .. }
                    | Response::Break { .. }
                    | Response::BlockRequestHeld { .. } => {}
                    _ => return Err(invalid("unknown Driver output publication")),
                }
            }
            EventKind::Transition {
                machine,
                boot,
                change,
                ..
            } => {
                let transition = match change {
                    Transition::Paused => Some(MachineTransition::Paused),
                    Transition::Resumed => Some(MachineTransition::Resumed),
                    Transition::Crashed => Some(MachineTransition::Crashed),
                    Transition::Rebooted { .. } => Some(MachineTransition::Rebooted),
                    Transition::ExecutionSet(config) => Some(MachineTransition::Throttled {
                        factor_permille: config.factor_permille().into(),
                    }),
                    Transition::ShutdownRequested | Transition::ClockRate(_) => None,
                    _ => return Err(invalid("unknown Driver transition publication")),
                };
                if let Some(transition) = transition {
                    let boot = if let Transition::Rebooted { new_boot } = change {
                        *new_boot
                    } else {
                        *boot
                    };
                    self.emit(
                        state,
                        name(names, *machine)?,
                        boot,
                        at,
                        Kind::MachineLifecycle { transition },
                    )?;
                }
            }
            EventKind::FaultAdmitted(record) => self.fault(
                state,
                names,
                record,
                (FaultStatus::Requested, None, None),
                at,
            )?,
            EventKind::FaultSettled {
                record,
                status,
                outcome_at,
                counts,
                ..
            } => {
                let row = match status {
                    SettlementStatus::Applied => FaultStatus::Applied,
                    SettlementStatus::Unavailable => FaultStatus::Unavailable,
                    SettlementStatus::Rejected | SettlementStatus::Failed => FaultStatus::Failed,
                };
                self.fault(
                    state,
                    names,
                    record,
                    (row, outcome_at.map(|at| at.as_nanos()), *counts),
                    at,
                )?;
            }
            EventKind::InputRejected { key, rejection } => self.emit(
                state,
                "",
                0,
                at,
                Kind::OverrideRejected {
                    input_key: key.as_str().into(),
                    at_ns: at,
                    reason: rejection.detail.clone(),
                },
            )?,
            EventKind::MachineAdded { .. }
            | EventKind::ReplyAdmitted { .. }
            | EventKind::BreakHit { .. }
            | EventKind::BreakEnded { .. } => {}
            _ => return Err(invalid("unknown Driver event publication")),
        }
        Ok(())
    }
    fn fault(
        &mut self,
        state: &mut State,
        names: &BTreeMap<MachineId, String>,
        record: &FaultRecord,
        // Its status, applied time and, for a disk fault's heal, its counts.
        (status, applied_time_ns, counts): (
            FaultStatus,
            Option<u64>,
            Option<seedbox_engine_protocol::control::FaultCounts>,
        ),
        at: u64,
    ) -> Result<()> {
        let (machine, boot) = target_machine(names, &record.target)?;
        let input_key = if let FaultOrigin::Input { key } = &record.origin {
            Some(key.as_str().to_owned())
        } else {
            None
        };
        let plan = if let Some(key) = &input_key {
            Some(Box::new(
                state
                    .world
                    .input_program
                    .inputs
                    .iter()
                    .find(|input| input.key == *key)
                    .ok_or_else(|| invalid("Driver admitted input absent from service program"))?
                    .action
                    .clone(),
            ))
        } else {
            control_action(names, record)?.map(Box::new)
        };
        self.emit(
            state,
            machine.unwrap_or(""),
            boot,
            at,
            Kind::FaultChanged {
                input_key,
                id: record.fault.get(),
                action: action_name(record.action)?.into(),
                machine: machine.map(str::to_owned),
                status,
                applied_time_ns,
                plan,
                // A disk fault's heal settles with what the fault did.
                counts,
            },
        )
    }
}
fn name(names: &BTreeMap<MachineId, String>, machine: MachineId) -> Result<&str> {
    names
        .get(&machine)
        .map(String::as_str)
        .ok_or_else(|| invalid("Driver publication has no retained machine name"))
}
pub(super) fn target_machine<'a>(
    names: &'a BTreeMap<MachineId, String>,
    target: &FaultTarget,
) -> Result<(Option<&'a str>, u64)> {
    match target {
        FaultTarget::Machine { machine, boot } => Ok((Some(name(names, *machine)?), *boot)),
        FaultTarget::Links { .. }
        | FaultTarget::DirectedLinks { .. }
        | FaultTarget::Connection { .. } => Ok((None, 0)),
        _ => Err(invalid("unknown Driver fault target")),
    }
}
fn members(names: &BTreeMap<MachineId, String>, ids: &[MachineId]) -> Result<Vec<String>> {
    ids.iter()
        .map(|id| name(names, *id).map(str::to_owned))
        .collect()
}
pub(super) fn action_name(action: FaultAction) -> Result<&'static str> {
    Ok(match action {
        FaultAction::Spawn => crate::execution::SPAWN_ACTION,
        FaultAction::Pause => "pause",
        FaultAction::Resume => "resume",
        FaultAction::Crash => "crash",
        FaultAction::Reboot => "reboot",
        FaultAction::Shutdown => "shutdown",
        FaultAction::SetExecution(_) => "throttle",
        FaultAction::Drift(_) => "clock_drift",
        FaultAction::StepRealtime(_) => "clock_skew",
        FaultAction::Partition => "partition",
        FaultAction::Shape { .. } => "shape",
        FaultAction::DropConnection => "drop_connection",
        FaultAction::DeviceFault(fault) => match fault {
            seedbox_machine::pv::DeviceFault::DiskError { .. } => "disk_error",
            seedbox_machine::pv::DeviceFault::DiskLatency { .. } => "disk_latency",
            seedbox_machine::pv::DeviceFault::Preempt { .. } => "preempt",
            seedbox_machine::pv::DeviceFault::CrashDisk { .. } => "crash_disk",
        },
        FaultAction::Heal => "heal",
        FaultAction::Application(command) => match command {
            ApplicationCommand::Start => "restart",
            ApplicationCommand::Stop => "stop",
            ApplicationCommand::Pause => "pause_process",
            ApplicationCommand::Resume => "resume_process",
        },
        _ => return Err(invalid("unknown Driver fault action")),
    })
}
fn control_action(
    names: &BTreeMap<MachineId, String>,
    record: &FaultRecord,
) -> Result<Option<seedbox_engine_protocol::control::Action>> {
    use seedbox_engine_protocol::control::Action;
    let (target, _) = target_machine(names, &record.target)?;
    let machine = || {
        target
            .map(str::to_owned)
            .ok_or_else(|| invalid("Driver machine fault has no machine target"))
    };
    let handle = || {
        record
            .handle
            .as_ref()
            .map(|h| h.to_string())
            .ok_or_else(|| invalid("Driver healable fault has no handle"))
    };
    Ok(Some(match record.action {
        FaultAction::Pause => Action::Pause {
            machine: machine()?,
        },
        FaultAction::Resume => Action::Resume {
            machine: machine()?,
        },
        FaultAction::Crash => Action::Crash {
            machine: machine()?,
        },
        FaultAction::Reboot => Action::Reboot {
            machine: machine()?,
        },
        FaultAction::Application(command) => match command {
            ApplicationCommand::Start => Action::Restart {
                machine: machine()?,
            },
            ApplicationCommand::Stop => Action::Stop {
                machine: machine()?,
            },
            ApplicationCommand::Pause => Action::PauseProcess {
                machine: machine()?,
            },
            ApplicationCommand::Resume => Action::ResumeProcess {
                machine: machine()?,
            },
        },
        FaultAction::SetExecution(config) => Action::Throttle {
            machine: machine()?,
            handle: handle()?,
            factor_permille: config.factor_permille().into(),
        },
        FaultAction::Drift(rate) => Action::ClockDrift {
            machine: machine()?,
            handle: handle()?,
            rate_ppb: Some(rate.ppb().into()),
            max_rate_ppb: None,
        },
        FaultAction::StepRealtime(offset) => Action::ClockSkew {
            machine: machine()?,
            handle: handle()?,
            offset_ns: Some(offset),
            max_offset_ns: None,
        },
        FaultAction::Partition => {
            let FaultTarget::Links { left, right } = &record.target else {
                return Err(invalid("Driver partition has no link target"));
            };
            Action::Partition {
                handle: handle()?,
                left: members(names, left)?,
                right: members(names, right)?,
            }
        }
        FaultAction::Shape {
            policy,
            network_faults,
        } => {
            let FaultTarget::DirectedLinks { from, to } = &record.target else {
                return Err(invalid("Driver shape has no directed link target"));
            };
            Action::Shape {
                handle: handle()?,
                from: members(names, from)?,
                to: members(names, to)?,
                latency_ns: policy.latency_ns,
                jitter_ns: policy.jitter_ns,
                loss_ppm: policy.loss_ppm,
                bandwidth_bps: policy.bandwidth_bps,
                queue_bound_ns: policy.queue_bound_ns,
                network_faults,
            }
        }
        FaultAction::DropConnection => {
            let FaultTarget::Connection { connection } = &record.target else {
                return Err(invalid("Driver connection fault has no connection target"));
            };
            Action::DropConnection {
                handle: handle()?,
                connection: connection.clone(),
            }
        }
        FaultAction::DeviceFault(fault) => {
            use seedbox_machine::pv::DeviceFault;
            match fault {
                DeviceFault::DiskError {
                    op,
                    ppm,
                    effect,
                    scope,
                } => Action::DiskError {
                    handle: handle()?,
                    machine: machine()?,
                    request: op,
                    ppm: ppm.into(),
                    effect,
                    scope,
                },
                DeviceFault::DiskLatency {
                    op,
                    latency_ns,
                    jitter_ns,
                } => Action::DiskLatency {
                    handle: handle()?,
                    machine: machine()?,
                    request: op,
                    latency_ns,
                    jitter_ns,
                },
                DeviceFault::Preempt { ppm } => Action::Preempt {
                    handle: handle()?,
                    machine: machine()?,
                    ppm: ppm.into(),
                },
                DeviceFault::CrashDisk { .. } => return Ok(None),
            }
        }
        FaultAction::Heal => Action::Heal { handle: handle()? },
        FaultAction::Spawn | FaultAction::Shutdown => return Ok(None),
        _ => return Err(invalid("unknown Driver fault action projection")),
    }))
}
