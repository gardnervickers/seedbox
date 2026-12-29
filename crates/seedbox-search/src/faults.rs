//! Fault span generation with unique keys and handles for branching search.
use crate::{add_duration, Rng};
use seedbox_branch::{Input, What};
use seedbox_driver::{
    driver::{
        Action, Connection, FaultHandle, HealTarget, InputKey, MachineId, MachineState,
        NetworkFaults, NetworkPolicy, Target, WorldView,
    },
    pv::{CrashDiskMode, DeviceFault},
};
use seedbox_engine_protocol::control::{DiskEffect, DiskOp, DiskScope, PROCESS_EFFECT_TIMEOUT_NS};
use seedbox_machine::{clock::ClockRate, execution::ExecutionConfig, machine::Timestamp};
use serde::{Deserialize, Serialize};
use std::num::NonZeroI64;
use std::time::Duration;

/// Fault families available to search probes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FaultKind {
    Crash,
    /// Double crash: crashes target, reboots it, then crashes again mid-boot/recovery.
    CrashRecovery,
    /// Crash keeping only an ascending prefix of unflushed sectors (ordered writeback cutoff).
    CrashPrefix,
    /// Crash keeping only the tail of unflushed sectors (reordered tail-before-head writeback).
    CrashSuffix,
    /// Crash dropping a middle contiguous window of unflushed sectors (out-of-order dropped write).
    CrashDropWindow,
    /// Crash tearing every dirty 4 KiB page at its 2 KiB midpoint.
    CrashTear4k,
    Pause,
    Partition,
    /// Split cluster into two halves (minority vs majority on >=3 nodes).
    QuorumSplit,
    /// Intransitive bridge partition: cuts A<->C while both still talk to bridge B.
    BridgePartition,
    /// Isolate oracle/client from majority peers so traffic hits only a partitioned minority.
    ClientMinority,
    AsymPartition,
    NetShape,
    /// Directed latency/jitter burst on a single peer pair (selective RPC delay).
    PeerDelay,
    TcpReset,
    /// Surgical drop of one observed live TCP incarnation.
    DropConn,
    Stop,
    Throttle,
    Drift,
    ClockSkew,
    FreezeProcess,
    DiskLatency,
    DiskEio,
    DiskCorrupt,
    DiskFlushEio,
    Preempt,
    /// Bounded d-point PCT preemption: d in {1,2,3} short high-rate yield spikes.
    PctPreempt,
}

impl FaultKind {
    /// Conservative default menu that works on every PV cluster (with or
    /// without disks) and requires no guest instrumentation.
    pub fn standard() -> Vec<Self> {
        vec![
            Self::Crash,
            Self::CrashRecovery,
            Self::CrashPrefix,
            Self::CrashSuffix,
            Self::CrashDropWindow,
            Self::CrashTear4k,
            Self::Pause,
            Self::Partition,
            Self::QuorumSplit,
            Self::BridgePartition,
            Self::ClientMinority,
            Self::AsymPartition,
            Self::NetShape,
            Self::PeerDelay,
            Self::TcpReset,
            Self::DropConn,
            Self::Stop,
            Self::Throttle,
            Self::Drift,
            Self::ClockSkew,
        ]
    }

    /// Full database fault menu including virtio-blk latency, data-scoped EIO,
    /// silent write corruption, flush EIO, network topologies, and preemption.
    pub fn with_disk() -> Vec<Self> {
        vec![
            Self::Crash,
            Self::CrashRecovery,
            Self::CrashPrefix,
            Self::CrashSuffix,
            Self::CrashDropWindow,
            Self::CrashTear4k,
            Self::Pause,
            Self::Partition,
            Self::QuorumSplit,
            Self::BridgePartition,
            Self::ClientMinority,
            Self::AsymPartition,
            Self::NetShape,
            Self::PeerDelay,
            Self::TcpReset,
            Self::DropConn,
            Self::Stop,
            Self::DiskLatency,
            Self::DiskEio,
            Self::DiskCorrupt,
            Self::DiskFlushEio,
            Self::Throttle,
            Self::ClockSkew,
            Self::Preempt,
            Self::PctPreempt,
        ]
    }

    /// The full menu plus the kinds it leaves out: every kind there is.
    pub fn all() -> Vec<Self> {
        let mut kinds = Self::with_disk();
        kinds.extend([Self::Drift, Self::FreezeProcess]);
        kinds
    }

    /// Zero-EIO database fault menu (no disk corruption or IOERR): curated to
    /// ~13 orthogonal fault families so bandit arms stay dense and high-signal.
    /// Structured crash-disk modes (`crash-prefix`, `crash-tear4k`, etc.) are
    /// swept exhaustively via `seedbox-search crash-sweep` or `--faults all`.
    pub fn clean_db() -> Vec<Self> {
        vec![
            Self::Crash,
            Self::CrashRecovery,
            Self::Pause,
            Self::Partition,
            Self::BridgePartition,
            Self::AsymPartition,
            Self::NetShape,
            Self::PeerDelay,
            Self::TcpReset,
            Self::DropConn,
            Self::DiskLatency,
            Self::ClockSkew,
            Self::PctPreempt,
        ]
    }

    /// Whether this fault acts solely on persistent virtio-blk storage (so it is
    /// a guaranteed no-op on machines that performed zero disk writes/flushes).
    pub const fn is_disk_only(self) -> bool {
        matches!(
            self,
            Self::DiskLatency
                | Self::DiskEio
                | Self::DiskCorrupt
                | Self::DiskFlushEio
                | Self::CrashPrefix
                | Self::CrashSuffix
                | Self::CrashDropWindow
                | Self::CrashTear4k
        )
    }

    /// Whether `dominant` masks or renders redundant `subordinate` when both
    /// are scheduled simultaneously on the **same** target machine.
    ///
    /// Used by compound (`k >= 2`) wave planning to steer dominated partners
    /// onto a distinct running peer or orthogonal fault family rather than
    /// wasting budget on masked same-node pairs (e.g. `Crash` + `DiskLatency`
    /// or `Partition` + `PeerDelay` on the same machine), while preserving
    /// synergistic same-node pairs such as `Partition` + `ClockSkew` or
    /// `DiskLatency` + `PctPreempt`.
    pub const fn dominates_on_same_target(dominant: Self, subordinate: Self) -> bool {
        match dominant {
            // Node-down / hard-stop faults silence every overlapping fault on
            // the same target while the node is dead/stopped.
            Self::Crash
            | Self::CrashRecovery
            | Self::CrashPrefix
            | Self::CrashSuffix
            | Self::CrashDropWindow
            | Self::CrashTear4k
            | Self::Stop => true,

            // Hard VM/process suspension silences overlapping CPU scheduling,
            // disk, clock, and fine network-shaping faults on the same target.
            Self::Pause | Self::FreezeProcess => matches!(
                subordinate,
                Self::Pause
                    | Self::FreezeProcess
                    | Self::Throttle
                    | Self::Preempt
                    | Self::PctPreempt
                    | Self::NetShape
                    | Self::PeerDelay
                    | Self::TcpReset
                    | Self::DropConn
                    | Self::DiskLatency
                    | Self::DiskEio
                    | Self::DiskCorrupt
                    | Self::DiskFlushEio
                    | Self::Drift
                    | Self::ClockSkew
            ),

            // Full peer isolation masks finer network-layer perturbations on
            // the same target while remaining compatible with clock/disk/CPU.
            Self::Partition | Self::QuorumSplit => matches!(
                subordinate,
                Self::Partition
                    | Self::QuorumSplit
                    | Self::BridgePartition
                    | Self::ClientMinority
                    | Self::AsymPartition
                    | Self::NetShape
                    | Self::PeerDelay
                    | Self::TcpReset
                    | Self::DropConn
            ),

            _ => false,
        }
    }

    /// Whether `a` and `b` can meaningfully co-occur on the **same** target
    /// machine within one overlapping compound step without one masking the
    /// other.
    pub const fn same_target_compatible(a: Self, b: Self) -> bool {
        !Self::dominates_on_same_target(a, b) && !Self::dominates_on_same_target(b, a)
    }

    /// Parse a comma-separated list of fault names for CLI configuration.
    pub fn parse_list(spec: &str) -> Result<Vec<Self>, String> {
        let trimmed = spec.trim();
        if trimmed.eq_ignore_ascii_case("none") {
            return Ok(Vec::new());
        }
        if trimmed.eq_ignore_ascii_case("standard") {
            return Ok(Self::standard());
        }
        if trimmed.eq_ignore_ascii_case("clean") || trimmed.eq_ignore_ascii_case("db") {
            return Ok(Self::clean_db());
        }
        if trimmed.eq_ignore_ascii_case("disk") {
            return Ok(Self::with_disk());
        }
        if trimmed.eq_ignore_ascii_case("all") {
            return Ok(Self::all());
        }
        let mut out = Vec::new();
        for item in trimmed.split(',') {
            let token = item.trim().to_ascii_lowercase();
            if token.is_empty() {
                continue;
            }
            let kind = match token.as_str() {
                "crash" => Self::Crash,
                "crash-recovery" | "crash_recovery" | "double-crash" => Self::CrashRecovery,
                "crash-prefix" | "crash_prefix" => Self::CrashPrefix,
                "crash-suffix" | "crash_suffix" => Self::CrashSuffix,
                "crash-drop-window" | "crash_drop_window" | "crash-reorder" => {
                    Self::CrashDropWindow
                }
                "crash-tear4k" | "crash_tear4k" | "tear4k" => Self::CrashTear4k,
                "pause" => Self::Pause,
                "partition" => Self::Partition,
                "quorum-split" | "quorum_split" | "split" => Self::QuorumSplit,
                "bridge" | "bridge-partition" | "bridge_partition" => Self::BridgePartition,
                "client-minority" | "client_minority" => Self::ClientMinority,
                "asym-partition" | "asym_partition" | "asym" => Self::AsymPartition,
                "net-shape" | "net_shape" | "shape" => Self::NetShape,
                "peer-delay" | "peer_delay" | "rpc-delay" => Self::PeerDelay,
                "tcp-reset" | "tcp_reset" | "rst" => Self::TcpReset,
                "drop-conn" | "drop_conn" | "drop-connection" => Self::DropConn,
                "stop" => Self::Stop,
                "throttle" => Self::Throttle,
                "drift" => Self::Drift,
                "skew" | "clock-skew" | "clock_skew" => Self::ClockSkew,
                "freeze" | "freeze-process" => Self::FreezeProcess,
                "disk-latency" | "disk_latency" => Self::DiskLatency,
                "disk-eio" | "disk_eio" | "eio" => Self::DiskEio,
                "disk-corrupt" | "disk_corrupt" | "corrupt" => Self::DiskCorrupt,
                "disk-flush-eio" | "flush-eio" => Self::DiskFlushEio,
                "preempt" => Self::Preempt,
                "pct-preempt" | "pct_preempt" | "pct" => Self::PctPreempt,
                other => return Err(format!("unknown fault kind `{other}`")),
            };
            out.push(kind);
        }
        if out.is_empty() {
            return Err("fault list cannot be empty".into());
        }
        Ok(out)
    }
}

/// One logical fault (start + optional intermediate steps + matching recovery
/// input) so the shrinker can drop or shorten faults cleanly without leaving
/// dangling partitions/crashes.
#[derive(Clone, Debug)]
pub struct FaultSpan {
    pub label: String,
    pub start: Input,
    pub middle: Vec<Input>,
    pub end: Option<Input>,
}

impl FaultSpan {
    fn pair(label: String, start: Input, end: Input) -> Self {
        Self {
            label,
            start,
            middle: Vec::new(),
            end: Some(end),
        }
    }

    /// When this fault actually finishes: the last input it schedules.
    ///
    /// Not the same as the nominal duration it was asked for. A PCT preemption
    /// span can be one 40ms burst inside a 500ms request, and a crash-recovery
    /// span's final reboot can land after its nominal end, so anything watching
    /// for the recovery has to ask the span rather than the request.
    pub fn ends_at(&self) -> Timestamp {
        let mut last = self.start.at;
        for input in &self.middle {
            last = last.max(input.at);
        }
        if let Some(end) = &self.end {
            last = last.max(end.at);
        }
        last
    }

    pub fn into_inputs(self) -> Vec<Input> {
        let mut out = Vec::with_capacity(2 + self.middle.len());
        out.push(self.start);
        out.extend(self.middle);
        if let Some(end) = self.end {
            out.push(end);
        }
        out
    }
}

impl FaultKind {
    /// Whether the fault is made to the machine it was aimed at. The others
    /// pick what they cut themselves, from the whole world.
    pub fn hits_target(self) -> bool {
        !matches!(self, Self::DropConn | Self::QuorumSplit)
    }
}

/// Build a single targeted [`FaultSpan`] against `target` at `at` lasting
/// `duration`, given the live peers. `None` when they cannot make this fault:
/// a network fault needs another peer, [`FaultKind::BridgePartition`] two, and
/// [`FaultKind::DropConn`] a live [`Connection`], which only
/// [`build_fault_with_connections`] takes.
///
/// Uses a 2 ms network latency floor; pass the cluster's actual floor via
/// [`build_fault_with_connections`] when global network latency may exceed 2 ms.
pub fn build_fault(
    kind: FaultKind,
    target: MachineId,
    peers: &[MachineId],
    at: Timestamp,
    duration: Duration,
    id: &str,
    rng: &mut Rng,
) -> Option<FaultSpan> {
    build_fault_with_connections(kind, target, peers, &[], 2_000_000, at, duration, id, rng)
}

/// Deduplicate `peers` in first-seen order so partition/shape sides never
/// carry repeated targets or miscount distinct peers.
fn distinct_peers(peers: &[MachineId]) -> Vec<MachineId> {
    let mut unique = Vec::with_capacity(peers.len());
    for &peer in peers {
        if !unique.contains(&peer) {
            unique.push(peer);
        }
    }
    unique
}

/// Distinct peers excluding `target`, preserving first-seen order.
fn other_peers(peers: &[MachineId], target: MachineId) -> Vec<MachineId> {
    distinct_peers(peers)
        .into_iter()
        .filter(|&m| m != target)
        .collect()
}

/// Variant of [`build_fault`] that also accepts observed live TCP connections
/// from [`seedbox_driver::driver::Barrier::all_connections`] for [`FaultKind::DropConn`]
/// and the cluster's global network latency floor (`min_latency_ns`, from
/// [`seedbox_driver::driver::Barrier::network_latency_ns`]) so network-shaping
/// faults always satisfy the Driver's latency floor.
#[allow(clippy::too_many_arguments)]
pub fn build_fault_with_connections(
    kind: FaultKind,
    target: MachineId,
    peers: &[MachineId],
    connections: &[Connection],
    min_latency_ns: u64,
    at: Timestamp,
    duration: Duration,
    id: &str,
    rng: &mut Rng,
) -> Option<FaultSpan> {
    let end_at = add_duration(at, duration);
    let key_start = InputKey::new(format!("{id}-start")).ok()?;
    let key_end = InputKey::new(format!("{id}-end")).ok()?;
    let target_ref = Target::Machine(target);

    match kind {
        FaultKind::Crash => Some(FaultSpan::pair(
            format!("crash(m{})", target.index()),
            Input::action(at, key_start, Action::Crash(target_ref.clone())),
            Input::action(end_at, key_end, Action::Reboot(target_ref)),
        )),
        FaultKind::CrashRecovery => {
            // Crash -> quick reboot -> second crash mid-boot/WAL-replay -> final reboot.
            let total_ns = u64::try_from(duration.as_nanos()).unwrap_or(600_000_000);
            let first_down = Duration::from_nanos((total_ns / 4).clamp(20_000_000, 200_000_000));
            let boot_window_ms = [15u64, 35, 70, 120][rng.range_usize(4)];
            let boot_window = Duration::from_millis(boot_window_ms);
            let t_reboot1 = add_duration(at, first_down);
            let t_crash2 = add_duration(t_reboot1, boot_window);
            let t_reboot2 = add_duration(t_crash2, first_down).max(end_at);
            let k_r1 = InputKey::new(format!("{id}-m1")).ok()?;
            let k_c2 = InputKey::new(format!("{id}-m2")).ok()?;
            Some(FaultSpan {
                label: format!(
                    "crash-recovery(m{},boot={boot_window_ms}ms)",
                    target.index()
                ),
                start: Input::action(at, key_start, Action::Crash(target_ref.clone())),
                middle: vec![
                    Input::action(t_reboot1, k_r1, Action::Reboot(target_ref.clone())),
                    Input::action(t_crash2, k_c2, Action::Crash(target_ref.clone())),
                ],
                end: Some(Input::action(
                    t_reboot2,
                    key_end,
                    Action::Reboot(target_ref),
                )),
            })
        }
        FaultKind::CrashPrefix => {
            let permille = [250u16, 500, 750][rng.range_usize(3)];
            build_crash_disk_span(
                target,
                CrashDiskMode::PrefixPermille { permille },
                at,
                duration,
                id,
            )
        }
        FaultKind::CrashSuffix => {
            let permille = [250u16, 500, 750][rng.range_usize(3)];
            build_crash_disk_span(
                target,
                CrashDiskMode::SuffixPermille { permille },
                at,
                duration,
                id,
            )
        }
        FaultKind::CrashDropWindow => {
            let start_permille = [0u16, 250, 500][rng.range_usize(3)];
            let drop_permille = 250u16;
            build_crash_disk_span(
                target,
                CrashDiskMode::DropWindowPermille {
                    start_permille,
                    drop_permille,
                },
                at,
                duration,
                id,
            )
        }
        FaultKind::CrashTear4k => {
            let keep_upper = rng.range_usize(2) == 1;
            build_crash_disk_span(
                target,
                CrashDiskMode::Tear4k { keep_upper },
                at,
                duration,
                id,
            )
        }
        FaultKind::Pause => Some(FaultSpan::pair(
            format!("pause(m{})", target.index()),
            Input::action(at, key_start, Action::Pause(target_ref.clone())),
            Input::action(end_at, key_end, Action::Resume(target_ref)),
        )),
        FaultKind::Partition => {
            let right: Vec<Target> = other_peers(peers, target)
                .into_iter()
                .map(Target::Machine)
                .collect();
            if right.is_empty() {
                return None;
            }
            let handle = FaultHandle::named(format!("h-{id}")).ok()?;
            Some(FaultSpan::pair(
                format!("partition(m{})", target.index()),
                Input {
                    at,
                    key: key_start,
                    what: What::Action {
                        action: Action::Partition {
                            left: vec![target_ref],
                            right,
                        },
                        handle: Some(handle.clone()),
                    },
                },
                Input::action(end_at, key_end, Action::Heal(HealTarget::Handle(handle))),
            ))
        }
        FaultKind::QuorumSplit => {
            let mut ordered: Vec<MachineId> = distinct_peers(peers);
            if ordered.len() < 2 {
                return None;
            }
            if ordered.len() > 1 {
                for i in (1..ordered.len()).rev() {
                    let j = rng.range_usize(i + 1);
                    ordered.swap(i, j);
                }
            }
            let split_at = (ordered.len() / 2).max(1);
            let left: Vec<Target> = ordered[..split_at]
                .iter()
                .copied()
                .map(Target::Machine)
                .collect();
            let right: Vec<Target> = ordered[split_at..]
                .iter()
                .copied()
                .map(Target::Machine)
                .collect();
            let handle = FaultHandle::named(format!("h-{id}")).ok()?;
            Some(FaultSpan::pair(
                format!("quorum-split({}v{})", left.len(), right.len()),
                Input {
                    at,
                    key: key_start,
                    what: What::Action {
                        action: Action::Partition { left, right },
                        handle: Some(handle.clone()),
                    },
                },
                Input::action(end_at, key_end, Action::Heal(HealTarget::Handle(handle))),
            ))
        }
        FaultKind::BridgePartition => {
            // Intransitive partition: cut target <-> one peer, leaving all other
            // peers (bridge nodes) able to communicate with both sides!
            let others = other_peers(peers, target);
            if others.len() < 2 {
                return None;
            }
            let peer = others[rng.range_usize(others.len())];
            let handle = FaultHandle::named(format!("h-{id}")).ok()?;
            Some(FaultSpan::pair(
                format!("bridge(m{}!=m{})", target.index(), peer.index()),
                Input {
                    at,
                    key: key_start,
                    what: What::Action {
                        action: Action::Partition {
                            left: vec![target_ref],
                            right: vec![Target::Machine(peer)],
                        },
                        handle: Some(handle.clone()),
                    },
                },
                Input::action(end_at, key_end, Action::Heal(HealTarget::Handle(handle))),
            ))
        }
        FaultKind::ClientMinority => {
            // Partition target+oracle from the remaining majority peers so the
            // client continues talking to an isolated minority replica!
            if target == MachineId::ORACLE {
                return None;
            }
            let majority: Vec<Target> = other_peers(peers, target)
                .into_iter()
                .filter(|&m| m != MachineId::ORACLE)
                .map(Target::Machine)
                .collect();
            if majority.is_empty() {
                return None;
            }
            let handle = FaultHandle::named(format!("h-{id}")).ok()?;
            Some(FaultSpan::pair(
                format!("client-minority(m{})", target.index()),
                Input {
                    at,
                    key: key_start,
                    what: What::Action {
                        action: Action::Partition {
                            left: vec![Target::Machine(MachineId::ORACLE), target_ref],
                            right: majority,
                        },
                        handle: Some(handle.clone()),
                    },
                },
                Input::action(end_at, key_end, Action::Heal(HealTarget::Handle(handle))),
            ))
        }
        FaultKind::PeerDelay => {
            let others = other_peers(peers, target);
            if others.is_empty() {
                return None;
            }
            let peer = others[rng.range_usize(others.len())];
            let handle = FaultHandle::named(format!("h-{id}")).ok()?;
            let ms = [30u64, 75, 150, 250][rng.range_usize(4)];
            let latency_ns = (ms * 1_000_000).max(min_latency_ns);
            let jitter_ns = (latency_ns / 3).min(latency_ns.saturating_sub(1));
            Some(FaultSpan::pair(
                format!(
                    "peer-delay(m{}->m{},{}ms)",
                    target.index(),
                    peer.index(),
                    latency_ns / 1_000_000
                ),
                Input {
                    at,
                    key: key_start,
                    what: What::Action {
                        action: Action::Shape {
                            from: vec![target_ref],
                            to: vec![Target::Machine(peer)],
                            policy: NetworkPolicy {
                                latency_ns,
                                jitter_ns,
                                loss_ppm: 0,
                                bandwidth_bps: None,
                                queue_bound_ns: None,
                            },
                            network_faults: NetworkFaults {
                                reorder_ppm: 150_000,
                                reorder_delay_ns: 20_000_000,
                                ..NetworkFaults::default()
                            },
                        },
                        handle: Some(handle.clone()),
                    },
                },
                Input::action(end_at, key_end, Action::Heal(HealTarget::Handle(handle))),
            ))
        }
        FaultKind::DropConn => {
            if connections.is_empty() {
                return None;
            }
            let conn = connections[rng.range_usize(connections.len())].clone();
            let handle = FaultHandle::named(format!("h-{id}")).ok()?;
            Some(FaultSpan::pair(
                format!("drop-conn({}->{}#{})", conn.from, conn.to, conn.incarnation),
                Input {
                    at,
                    key: key_start,
                    what: What::Action {
                        action: Action::DropConnection { connection: conn },
                        handle: Some(handle.clone()),
                    },
                },
                Input::action(end_at, key_end, Action::Heal(HealTarget::Handle(handle))),
            ))
        }
        FaultKind::AsymPartition => {
            let right: Vec<Target> = other_peers(peers, target)
                .into_iter()
                .map(Target::Machine)
                .collect();
            if right.is_empty() {
                return None;
            }
            let handle = FaultHandle::named(format!("h-{id}")).ok()?;
            let outgoing = rng.chance(1, 2);
            let (from, to, dir) = if outgoing {
                (vec![target_ref], right, "out")
            } else {
                (right, vec![target_ref], "in")
            };
            Some(FaultSpan {
                label: format!("asym-partition(m{},{dir})", target.index()),
                start: Input {
                    at,
                    key: key_start,
                    what: What::Action {
                        action: Action::Shape {
                            from,
                            to,
                            policy: NetworkPolicy {
                                latency_ns: min_latency_ns.max(2_000_000),
                                jitter_ns: 0,
                                loss_ppm: 1_000_000,
                                bandwidth_bps: None,
                                queue_bound_ns: None,
                            },
                            network_faults: NetworkFaults::default(),
                        },
                        handle: Some(handle.clone()),
                    },
                },
                middle: Vec::new(),
                end: Some(Input::action(
                    end_at,
                    key_end,
                    Action::Heal(HealTarget::Handle(handle)),
                )),
            })
        }
        FaultKind::NetShape => {
            let right: Vec<Target> = other_peers(peers, target)
                .into_iter()
                .map(Target::Machine)
                .collect();
            if right.is_empty() {
                return None;
            }
            let handle = FaultHandle::named(format!("h-{id}")).ok()?;
            let latencies_ms = [20u64, 60, 150];
            let ms = latencies_ms[rng.range_usize(latencies_ms.len())];
            let latency_ns = (ms * 1_000_000).max(min_latency_ns);
            let jitter_ns = (latency_ns / 3).min(latency_ns.saturating_sub(1));
            let loss_ppm = [50_000u64, 150_000, 300_000][rng.range_usize(3)];
            let reorder_ppm = [0u64, 100_000, 250_000][rng.range_usize(3)];
            Some(FaultSpan {
                label: format!(
                    "net-shape(m{},{}ms,loss={loss_ppm})",
                    target.index(),
                    latency_ns / 1_000_000
                ),
                start: Input {
                    at,
                    key: key_start,
                    what: What::Action {
                        action: Action::Shape {
                            from: vec![target_ref],
                            to: right,
                            policy: NetworkPolicy {
                                latency_ns,
                                jitter_ns,
                                loss_ppm,
                                bandwidth_bps: None,
                                queue_bound_ns: None,
                            },
                            network_faults: NetworkFaults {
                                reorder_ppm,
                                reorder_delay_ns: if reorder_ppm > 0 { 25_000_000 } else { 0 },
                                duplicate_ppm: 25_000,
                                burst_loss_ppm: 0,
                                burst_length: 0,
                                latency_spike_ppm: 100_000,
                                latency_spike_ns: 100_000_000,
                                tcp_reset_ppm: 0,
                            },
                        },
                        handle: Some(handle.clone()),
                    },
                },
                middle: Vec::new(),
                end: Some(Input::action(
                    end_at,
                    key_end,
                    Action::Heal(HealTarget::Handle(handle)),
                )),
            })
        }
        FaultKind::TcpReset => {
            let right: Vec<Target> = other_peers(peers, target)
                .into_iter()
                .map(Target::Machine)
                .collect();
            if right.is_empty() {
                return None;
            }
            let handle = FaultHandle::named(format!("h-{id}")).ok()?;
            let rst_ppm = [250_000u64, 500_000, 1_000_000][rng.range_usize(3)];
            Some(FaultSpan {
                label: format!("tcp-reset(m{},ppm={rst_ppm})", target.index()),
                start: Input {
                    at,
                    key: key_start,
                    what: What::Action {
                        action: Action::Shape {
                            from: vec![target_ref],
                            to: right,
                            policy: NetworkPolicy {
                                latency_ns: min_latency_ns.max(2_000_000),
                                jitter_ns: 0,
                                loss_ppm: 0,
                                bandwidth_bps: None,
                                queue_bound_ns: None,
                            },
                            network_faults: NetworkFaults {
                                tcp_reset_ppm: rst_ppm,
                                ..NetworkFaults::default()
                            },
                        },
                        handle: Some(handle.clone()),
                    },
                },
                middle: Vec::new(),
                end: Some(Input::action(
                    end_at,
                    key_end,
                    Action::Heal(HealTarget::Handle(handle)),
                )),
            })
        }
        FaultKind::Throttle => {
            let handle = FaultHandle::named(format!("h-{id}")).ok()?;
            let factor = [2000u32, 4000, 8000][rng.range_usize(3)];
            let config =
                ExecutionConfig::new(factor).expect("every factor is within the Driver's bounds");
            Some(FaultSpan {
                label: format!("throttle(m{},{factor})", target.index()),
                start: Input {
                    at,
                    key: key_start,
                    what: What::Action {
                        action: Action::Throttle {
                            target: target_ref,
                            config,
                        },
                        handle: Some(handle.clone()),
                    },
                },
                middle: Vec::new(),
                end: Some(Input::action(
                    end_at,
                    key_end,
                    Action::Heal(HealTarget::Handle(handle)),
                )),
            })
        }
        FaultKind::Drift => {
            let handle = FaultHandle::named(format!("h-{id}")).ok()?;
            // The Driver accepts a rate error of at most 10%.
            let rates = [-100_000_000i64, -50_000_000, 50_000_000, 100_000_000];
            let rate = ClockRate::new(rates[rng.range_usize(rates.len())])
                .expect("every rate is within the Driver's bound");
            Some(FaultSpan {
                label: format!("drift(m{})", target.index()),
                start: Input {
                    at,
                    key: key_start,
                    what: What::Action {
                        action: Action::Drift {
                            target: target_ref,
                            rate,
                        },
                        handle: Some(handle.clone()),
                    },
                },
                middle: Vec::new(),
                end: Some(Input::action(
                    end_at,
                    key_end,
                    Action::Heal(HealTarget::Handle(handle)),
                )),
            })
        }
        FaultKind::ClockSkew => {
            let handle = FaultHandle::named(format!("h-{id}")).ok()?;
            let offsets_ms = [-5000i64, -1000, 1000, 5000, 15000];
            let nanos = offsets_ms[rng.range_usize(offsets_ms.len())] * 1_000_000;
            let shift = NonZeroI64::new(nanos)?;
            Some(FaultSpan {
                label: format!("skew(m{},{nanos}ns)", target.index()),
                start: Input {
                    at,
                    key: key_start,
                    what: What::Action {
                        action: Action::StepRealtime {
                            target: target_ref,
                            nanoseconds: shift,
                        },
                        handle: Some(handle.clone()),
                    },
                },
                middle: Vec::new(),
                end: Some(Input::action(
                    end_at,
                    key_end,
                    Action::Heal(HealTarget::Handle(handle)),
                )),
            })
        }
        FaultKind::Stop => {
            let deadline = Duration::from_nanos(PROCESS_EFFECT_TIMEOUT_NS);
            Some(FaultSpan {
                label: format!("stop(m{})", target.index()),
                start: Input::action(
                    at,
                    key_start,
                    Action::Stop {
                        target: target_ref.clone(),
                        deadline,
                    },
                ),
                middle: Vec::new(),
                end: Some(Input::action(
                    end_at,
                    key_end,
                    Action::Restart {
                        target: target_ref,
                        deadline,
                    },
                )),
            })
        }
        FaultKind::FreezeProcess => {
            let deadline = Duration::from_nanos(PROCESS_EFFECT_TIMEOUT_NS);
            Some(FaultSpan {
                label: format!("freeze(m{})", target.index()),
                start: Input::action(
                    at,
                    key_start,
                    Action::PauseProcess {
                        target: target_ref.clone(),
                        deadline,
                    },
                ),
                middle: Vec::new(),
                end: Some(Input::action(
                    end_at,
                    key_end,
                    Action::ResumeProcess {
                        target: target_ref,
                        deadline,
                    },
                )),
            })
        }
        FaultKind::DiskLatency => {
            let handle = FaultHandle::named(format!("h-{id}")).ok()?;
            let latencies_ms = [25u64, 75, 150, 300];
            let ms = latencies_ms[rng.range_usize(latencies_ms.len())];
            let latency_ns = ms * 1_000_000;
            let jitter_ns = latency_ns / 2;
            Some(FaultSpan {
                label: format!("disk-latency(m{},{ms}ms)", target.index()),
                start: Input {
                    at,
                    key: key_start,
                    what: What::Action {
                        action: Action::DeviceFault {
                            target: target_ref,
                            fault: DeviceFault::DiskLatency {
                                op: DiskOp::Any,
                                latency_ns,
                                jitter_ns,
                            },
                        },
                        handle: Some(handle.clone()),
                    },
                },
                middle: Vec::new(),
                end: Some(Input::action(
                    end_at,
                    key_end,
                    Action::Heal(HealTarget::Handle(handle)),
                )),
            })
        }
        FaultKind::DiskEio => {
            let handle = FaultHandle::named(format!("h-{id}")).ok()?;
            let ppms = [250_000u32, 500_000, 1_000_000];
            let ppm = ppms[rng.range_usize(ppms.len())];
            Some(FaultSpan {
                label: format!("disk-eio(m{},ppm={ppm})", target.index()),
                start: Input {
                    at,
                    key: key_start,
                    what: What::Action {
                        action: Action::DeviceFault {
                            target: target_ref,
                            fault: DeviceFault::DiskError {
                                op: DiskOp::Write,
                                ppm,
                                effect: DiskEffect::Eio,
                                scope: DiskScope::Data,
                            },
                        },
                        handle: Some(handle.clone()),
                    },
                },
                middle: Vec::new(),
                end: Some(Input::action(
                    end_at,
                    key_end,
                    Action::Heal(HealTarget::Handle(handle)),
                )),
            })
        }
        FaultKind::DiskCorrupt => {
            let handle = FaultHandle::named(format!("h-{id}")).ok()?;
            let ppms = [200_000u32, 500_000, 1_000_000];
            let ppm = ppms[rng.range_usize(ppms.len())];
            Some(FaultSpan {
                label: format!("disk-corrupt(m{},ppm={ppm})", target.index()),
                start: Input {
                    at,
                    key: key_start,
                    what: What::Action {
                        action: Action::DeviceFault {
                            target: target_ref,
                            fault: DeviceFault::DiskError {
                                op: DiskOp::Write,
                                ppm,
                                effect: DiskEffect::Corrupt,
                                scope: DiskScope::Data,
                            },
                        },
                        handle: Some(handle.clone()),
                    },
                },
                middle: Vec::new(),
                end: Some(Input::action(
                    end_at,
                    key_end,
                    Action::Heal(HealTarget::Handle(handle)),
                )),
            })
        }
        FaultKind::DiskFlushEio => {
            let handle = FaultHandle::named(format!("h-{id}")).ok()?;
            let ppms = [500_000u32, 1_000_000];
            let ppm = ppms[rng.range_usize(ppms.len())];
            Some(FaultSpan {
                label: format!("disk-flush-eio(m{},ppm={ppm})", target.index()),
                start: Input {
                    at,
                    key: key_start,
                    what: What::Action {
                        action: Action::DeviceFault {
                            target: target_ref,
                            fault: DeviceFault::DiskError {
                                op: DiskOp::Flush,
                                ppm,
                                effect: DiskEffect::Eio,
                                scope: DiskScope::All,
                            },
                        },
                        handle: Some(handle.clone()),
                    },
                },
                middle: Vec::new(),
                end: Some(Input::action(
                    end_at,
                    key_end,
                    Action::Heal(HealTarget::Handle(handle)),
                )),
            })
        }
        FaultKind::Preempt => {
            let handle = FaultHandle::named(format!("h-{id}")).ok()?;
            let ppms = [20_000u32, 50_000, 100_000];
            let ppm = ppms[rng.range_usize(ppms.len())];
            Some(FaultSpan {
                label: format!("preempt(m{},ppm={ppm})", target.index()),
                start: Input {
                    at,
                    key: key_start,
                    what: What::Action {
                        action: Action::DeviceFault {
                            target: target_ref,
                            fault: DeviceFault::Preempt { ppm },
                        },
                        handle: Some(handle.clone()),
                    },
                },
                middle: Vec::new(),
                end: Some(Input::action(
                    end_at,
                    key_end,
                    Action::Heal(HealTarget::Handle(handle)),
                )),
            })
        }
        FaultKind::PctPreempt => {
            // Bounded d-point PCT preemption: d in {1, 2, 3} short sharp yield bursts
            // (250k..500k ppm, 15..40ms each) separated by 30..100ms so thread schedules
            // flip cleanly without saturating the whole window with uniform noise. The
            // bursts set their own length, whatever `duration` asks for.
            let depth = [1usize, 2, 3][rng.range_usize(3)];
            let ppm = [250_000u32, 400_000, 500_000][rng.range_usize(3)];
            let burst_ms = [15u64, 25, 40][rng.range_usize(3)];
            let gap_ms = [30u64, 60, 100][rng.range_usize(3)];
            let mut inputs = Vec::with_capacity(depth * 2);
            let mut cur = at;
            for p in 0..depth {
                let h = FaultHandle::named(format!("h-{id}-p{p}")).ok()?;
                let ks = if p == 0 {
                    key_start.clone()
                } else {
                    InputKey::new(format!("{id}-m{}s", p)).ok()?
                };
                let ke = if p + 1 == depth {
                    key_end.clone()
                } else {
                    InputKey::new(format!("{id}-m{}e", p)).ok()?
                };
                let t_end = add_duration(cur, Duration::from_millis(burst_ms));
                inputs.push(Input {
                    at: cur,
                    key: ks,
                    what: What::Action {
                        action: Action::DeviceFault {
                            target: target_ref.clone(),
                            fault: DeviceFault::Preempt { ppm },
                        },
                        handle: Some(h.clone()),
                    },
                });
                inputs.push(Input::action(
                    t_end,
                    ke,
                    Action::Heal(HealTarget::Handle(h)),
                ));
                cur = add_duration(t_end, Duration::from_millis(gap_ms));
            }
            let start = inputs.remove(0);
            let end = inputs.pop();
            Some(FaultSpan {
                label: format!(
                    "pct-preempt(m{},d={depth},ppm={ppm},burst={burst_ms}ms)",
                    target.index()
                ),
                start,
                middle: inputs,
                end,
            })
        }
    }
}

/// Build a structured crash-disk [`FaultSpan`]: installs `DeviceFault::CrashDisk { mode }`
/// at `at`, crashes `target` 1 ns later, reboots at `at + duration`, and heals the mode.
pub fn build_crash_disk_span(
    target: MachineId,
    mode: CrashDiskMode,
    at: Timestamp,
    duration: Duration,
    id: &str,
) -> Option<FaultSpan> {
    let target_ref = Target::Machine(target);
    let handle = FaultHandle::named(format!("h-{id}")).ok()?;
    let k_mode = InputKey::new(format!("{id}-start")).ok()?;
    let k_crash = InputKey::new(format!("{id}-m1")).ok()?;
    let k_reboot = InputKey::new(format!("{id}-m2")).ok()?;
    let k_heal = InputKey::new(format!("{id}-end")).ok()?;
    let t_crash = add_duration(at, Duration::from_nanos(1));
    let t_reboot = add_duration(at, duration).max(add_duration(t_crash, Duration::from_millis(1)));
    let t_heal = add_duration(t_reboot, Duration::from_nanos(1));
    Some(FaultSpan {
        label: format!("crash-disk(m{},{mode:?})", target.index()),
        start: Input {
            at,
            key: k_mode,
            what: What::Action {
                action: Action::DeviceFault {
                    target: target_ref.clone(),
                    fault: DeviceFault::CrashDisk { mode },
                },
                handle: Some(handle.clone()),
            },
        },
        middle: vec![
            Input::action(t_crash, k_crash, Action::Crash(target_ref.clone())),
            Input::action(t_reboot, k_reboot, Action::Reboot(target_ref)),
        ],
        end: Some(Input::action(
            t_heal,
            k_heal,
            Action::Heal(HealTarget::Handle(handle)),
        )),
    })
}

/// Build a crash-during-recovery structured crash-disk [`FaultSpan`]: crashes with `mode`,
/// reboots, then crashes a second time `boot_window` later (mid WAL/journal replay)
/// before rebooting cleanly and healing the mode handle.
pub fn build_crash_recovery_disk_span(
    target: MachineId,
    mode: CrashDiskMode,
    at: Timestamp,
    down_duration: Duration,
    boot_window: Duration,
    id: &str,
) -> Option<FaultSpan> {
    let target_ref = Target::Machine(target);
    let handle = FaultHandle::named(format!("h-{id}")).ok()?;
    let k_mode = InputKey::new(format!("{id}-start")).ok()?;
    let k_c1 = InputKey::new(format!("{id}-m1")).ok()?;
    let k_r1 = InputKey::new(format!("{id}-m2")).ok()?;
    let k_c2 = InputKey::new(format!("{id}-m3")).ok()?;
    let k_r2 = InputKey::new(format!("{id}-m4")).ok()?;
    let k_heal = InputKey::new(format!("{id}-end")).ok()?;
    let t_c1 = add_duration(at, Duration::from_nanos(1));
    let t_r1 = add_duration(t_c1, down_duration.max(Duration::from_millis(10)));
    let t_c2 = add_duration(t_r1, boot_window.max(Duration::from_millis(5)));
    let t_r2 = add_duration(t_c2, down_duration.max(Duration::from_millis(10)));
    let t_heal = add_duration(t_r2, Duration::from_nanos(1));
    Some(FaultSpan {
        label: format!("crash-disk-recovery(m{},{mode:?})", target.index()),
        start: Input {
            at,
            key: k_mode,
            what: What::Action {
                action: Action::DeviceFault {
                    target: target_ref.clone(),
                    fault: DeviceFault::CrashDisk { mode },
                },
                handle: Some(handle.clone()),
            },
        },
        middle: vec![
            Input::action(t_c1, k_c1, Action::Crash(target_ref.clone())),
            Input::action(t_r1, k_r1, Action::Reboot(target_ref.clone())),
            Input::action(t_c2, k_c2, Action::Crash(target_ref.clone())),
            Input::action(t_r2, k_r2, Action::Reboot(target_ref)),
        ],
        end: Some(Input::action(
            t_heal,
            k_heal,
            Action::Heal(HealTarget::Handle(handle)),
        )),
    })
}

/// Return all non-oracle running machines in `view` eligible for fault injection.
pub fn running_targets(view: &WorldView) -> Vec<MachineId> {
    view.machines
        .iter()
        .filter(|m| m.id != MachineId::ORACLE && m.state == MachineState::Running)
        .map(|m| m.id)
        .collect()
}

pub fn all_service_targets(view: &WorldView) -> Vec<MachineId> {
    view.machines
        .iter()
        .filter(|m| m.id != MachineId::ORACLE)
        .map(|m| m.id)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    fn assert_disjoint_distinct(a: &[Target], b: &[Target], context: &str) {
        assert!(!a.is_empty(), "{context}: first side empty");
        assert!(!b.is_empty(), "{context}: second side empty");
        let a_set: BTreeSet<String> = a.iter().map(|t| format!("{t:?}")).collect();
        let b_set: BTreeSet<String> = b.iter().map(|t| format!("{t:?}")).collect();
        assert_eq!(
            a_set.len(),
            a.len(),
            "{context}: duplicates in first side: {a:?}"
        );
        assert_eq!(
            b_set.len(),
            b.len(),
            "{context}: duplicates in second side: {b:?}"
        );
        assert!(
            a_set.is_disjoint(&b_set),
            "{context}: overlapping sides: {a:?} vs {b:?}"
        );
    }

    fn sides_of(span: &FaultSpan) -> (&[Target], &[Target]) {
        match &span.start.what {
            What::Action {
                action: Action::Partition { left, right },
                ..
            } => (left, right),
            What::Action {
                action: Action::Shape { from, to, .. },
                ..
            } => (from, to),
            other => panic!("expected network action, got {other:?}"),
        }
    }

    #[test]
    fn duplicate_and_oracle_peers_never_produce_overlapping_or_duplicate_sides() {
        let m1 = MachineId::at(1);
        let m2 = MachineId::at(2);
        let m3 = MachineId::at(3);
        let at = Timestamp::from_nanos(1_000_000_000);
        let dur = Duration::from_millis(100);

        let net_kinds = [
            FaultKind::Partition,
            FaultKind::QuorumSplit,
            FaultKind::BridgePartition,
            FaultKind::ClientMinority,
            FaultKind::PeerDelay,
            FaultKind::AsymPartition,
            FaultKind::NetShape,
            FaultKind::TcpReset,
        ];

        // Duplicate-only peers must not fool QuorumSplit or BridgePartition.
        for seed in 0..8 {
            assert!(build_fault(
                FaultKind::QuorumSplit,
                m1,
                &[m1, m1],
                at,
                dur,
                "q",
                &mut Rng::new(seed)
            )
            .is_none());
            assert!(build_fault(
                FaultKind::BridgePartition,
                m1,
                &[m1, m2, m2],
                at,
                dur,
                "b",
                &mut Rng::new(seed)
            )
            .is_none());
            // ClientMinority cannot target ORACLE or partition against ORACLE only.
            assert!(build_fault(
                FaultKind::ClientMinority,
                MachineId::ORACLE,
                &[m1, m2],
                at,
                dur,
                "cm0",
                &mut Rng::new(seed)
            )
            .is_none());
            assert!(build_fault(
                FaultKind::ClientMinority,
                m1,
                &[MachineId::ORACLE, m1, MachineId::ORACLE],
                at,
                dur,
                "cm1",
                &mut Rng::new(seed)
            )
            .is_none());
        }

        // Duplicate entries and ORACLE in peers yield clean, disjoint, duplicate-free sides.
        let messy_peers = [MachineId::ORACLE, m1, m2, m2, m3, m1, MachineId::ORACLE];
        for kind in net_kinds {
            for seed in 0..16 {
                let span = build_fault(kind, m1, &messy_peers, at, dur, "f", &mut Rng::new(seed))
                    .unwrap_or_else(|| panic!("{kind:?} should build"));
                let (a, b) = sides_of(&span);
                assert_disjoint_distinct(a, b, &format!("{kind:?} seed={seed}"));
                if kind == FaultKind::ClientMinority {
                    assert_eq!(
                        a,
                        &[Target::Machine(MachineId::ORACLE), Target::Machine(m1)]
                    );
                    assert_eq!(b, &[Target::Machine(m2), Target::Machine(m3)]);
                }
            }
        }
    }

    #[test]
    fn same_target_dominance_blocks_masked_pairs_and_preserves_synergies() {
        // Lethal / hard-stop faults mask every subtle fault on the same node.
        for lethal in [
            FaultKind::Crash,
            FaultKind::CrashRecovery,
            FaultKind::CrashTear4k,
            FaultKind::Stop,
        ] {
            for subtle in [
                FaultKind::DiskLatency,
                FaultKind::PeerDelay,
                FaultKind::ClockSkew,
                FaultKind::Partition,
                FaultKind::PctPreempt,
                FaultKind::DropConn,
            ] {
                assert!(
                    !FaultKind::same_target_compatible(lethal, subtle),
                    "{lethal:?} + {subtle:?} should be incompatible on the same target"
                );
                assert!(
                    !FaultKind::same_target_compatible(subtle, lethal),
                    "same_target_compatible must be symmetric for {subtle:?} + {lethal:?}"
                );
            }
        }

        // Full isolation masks fine network faults on the same target,
        // but keeps clock/disk/CPU synergies (e.g. Partition + ClockSkew) allowed.
        for fine_net in [
            FaultKind::PeerDelay,
            FaultKind::NetShape,
            FaultKind::DropConn,
            FaultKind::TcpReset,
        ] {
            assert!(!FaultKind::same_target_compatible(
                FaultKind::Partition,
                fine_net
            ));
            assert!(!FaultKind::same_target_compatible(
                FaultKind::QuorumSplit,
                fine_net
            ));
        }
        assert!(FaultKind::same_target_compatible(
            FaultKind::Partition,
            FaultKind::ClockSkew
        ));
        assert!(FaultKind::same_target_compatible(
            FaultKind::Partition,
            FaultKind::DiskLatency
        ));
        assert!(FaultKind::same_target_compatible(
            FaultKind::DiskLatency,
            FaultKind::PctPreempt
        ));
        assert!(FaultKind::same_target_compatible(
            FaultKind::Pause,
            FaultKind::Partition
        ));
        assert!(!FaultKind::same_target_compatible(
            FaultKind::Pause,
            FaultKind::PctPreempt
        ));
    }
}
