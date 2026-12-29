//! Shared network configuration and the Driver-owned router for frames in flight.
//!
//! The router sees only simulation time. It decides each candidate delivery at
//! routing time, in the Driver's output publication order, and owns in-flight
//! frames, per-pair FIFO clocks and seeded loss/jitter streams. It is never part
//! of a machine snapshot; whole-Driver checkpoints retain it.
use super::{observation::FrameObservations, MachineId};
#[cfg(test)]
use super::{Position, Timestamp};
mod parity;
#[cfg(test)]
mod test_observer;
use crate::{
    definition::{MacAddress, NetworkInterface},
    rng::{RngDomain, RngStreamExt, SeededRng},
};
pub use parity::*;
use parity::{Flight, Layer};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    time::Duration,
};

/// Largest combined latency and jitter: one hour.
const MAX_DELAY_NS: u64 = 3_600_000_000_000;
/// Parts per million in a certain loss.
const MAX_LOSS_PPM: u32 = 1_000_000;

// The shared network spans machines, so neither a machine
// definition nor a factory can express it; one validated constructor input keeps
// the minimum delay that bounds causal rounds fixed for the Driver's lifetime.
/// Delay and loss applied to every frame between attached machines.
///
/// Every frame is delayed by `latency` plus an additional seeded jitter in
/// `0..=jitter`, and lost at a seeded rate of about `loss_ppm` per million.
/// Both map one 64-bit draw (multiply-high and threshold comparison), so they
/// are not exactly uniform unless the span divides 2^64.
/// Latency is
/// strictly positive: it is the minimum delay that bounds how far machines may
/// execute before others can observe their frames.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NetworkConfig {
    latency_ns: u64,
    jitter_ns: u64,
    loss_ppm: u32,
}

impl NetworkConfig {
    /// Accept a positive latency, jitter below latency, latency plus jitter at
    /// most one hour, and loss of at most 1_000_000 parts per million.
    pub fn new(
        latency: Duration,
        jitter: Duration,
        loss_ppm: u32,
    ) -> Result<Self, InvalidNetworkConfig> {
        let nanos = |d: Duration| u64::try_from(d.as_nanos()).ok();
        let (Some(latency_ns), Some(jitter_ns)) = (nanos(latency), nanos(jitter)) else {
            return Err(InvalidNetworkConfig::DelayTooLong);
        };
        if latency_ns == 0 {
            return Err(InvalidNetworkConfig::ZeroLatency);
        }
        if jitter_ns >= latency_ns {
            return Err(InvalidNetworkConfig::JitterNotBelowLatency);
        }
        if latency_ns
            .checked_add(jitter_ns)
            .is_none_or(|delay| delay > MAX_DELAY_NS)
        {
            return Err(InvalidNetworkConfig::DelayTooLong);
        }
        if loss_ppm > MAX_LOSS_PPM {
            return Err(InvalidNetworkConfig::LossAboveCertain);
        }
        Ok(Self {
            latency_ns,
            jitter_ns,
            loss_ppm,
        })
    }

    /// The minimum delay of every frame.
    pub fn latency(self) -> Duration {
        Duration::from_nanos(self.latency_ns)
    }

    /// The largest additional seeded delay.
    pub fn jitter(self) -> Duration {
        Duration::from_nanos(self.jitter_ns)
    }

    /// The seeded loss probability in parts per million.
    pub fn loss_ppm(self) -> u32 {
        self.loss_ppm
    }

    pub(crate) fn latency_ns(self) -> u64 {
        self.latency_ns
    }
}

impl Default for NetworkConfig {
    /// One millisecond of latency, without jitter or loss.
    fn default() -> Self {
        Self {
            latency_ns: 1_000_000,
            jitter_ns: 0,
            loss_ppm: 0,
        }
    }
}

/// A rejected [`NetworkConfig`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum InvalidNetworkConfig {
    /// Latency must be positive.
    ZeroLatency,
    /// Jitter must be below latency.
    JitterNotBelowLatency,
    /// Latency plus jitter exceeds one hour.
    DelayTooLong,
    /// Loss exceeds 1_000_000 parts per million.
    LossAboveCertain,
}

impl fmt::Display for InvalidNetworkConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::ZeroLatency => "network latency must be positive",
            Self::JitterNotBelowLatency => "network jitter must be below latency",
            Self::DelayTooLong => "network latency plus jitter exceeds one hour",
            Self::LossAboveCertain => "network loss exceeds 1000000 ppm",
        })
    }
}
impl std::error::Error for InvalidNetworkConfig {}

/// A machine's network identity: its seed and name derive its pair streams.
#[derive(Clone)]
struct Member {
    name: String,
    seed: u64,
    mac: Option<MacAddress>,
    /// The interface's IPv4 address, which the simulated nameserver answers.
    address: Option<[u8; 4]>,
    /// Frames this machine has routed, ordering same-arrival deliveries.
    /// Nameserver replies to this machine consume the same sequence.
    sent: u64,
}

/// Seeded per-pair streams. Each is derived from the sender's machine seed and
/// the receiver's name in its own domain, so neither shares bytes with the
/// machine, clock-fault or other pair streams, nor shifts with admission order.
#[derive(Clone)]
struct Pair {
    loss: SeededRng,
    jitter: SeededRng,
    /// The latest arrival scheduled on this pair; arrivals strictly follow it.
    last: Option<u64>,
    last_depart: Option<u64>,
    faults: [SeededRng; 5],
}

/// Why a frame could not be routed. The Driver fails without retrying.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum RouteError {
    /// The arrival time is not representable in u64 nanoseconds.
    ArrivalOverflow,
    /// The sender's frame sequence cannot order another candidate.
    SequenceOverflow,
    /// The frame would arrive at `at`, before the time its receiver has
    /// already reached: a scheduler bug, never a fate of the frame.
    BeforeReceiver { to: MachineId, at: u64 },
}

/// One frame in flight, keyed by (arrival, sender, sender sequence, receiver).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Delivery {
    pub(crate) from: MachineId,
    pub(crate) sent: u64,
    pub(crate) to: MachineId,
    pub(crate) bytes: Vec<u8>,
}

#[derive(Clone)]
pub(crate) struct Network {
    config: NetworkConfig,
    members: Vec<Member>,
    pairs: BTreeMap<(MachineId, MachineId), Pair>,
    in_flight: BTreeMap<(u64, MachineId, u64, MachineId), Flight>,
    global: NetworkPolicy,
    baselines: BTreeMap<(String, String), NetworkPolicy>,
    layers: BTreeMap<u32, Layer>,
    connections: seedbox_engine_core::connections::Connections,
    queue_counts: BTreeMap<(MachineId, MachineId), QueueCounts>,
    counts: BTreeMap<(MachineId, MachineId), NetworkPairCounts>,
    /// Active partitions per directed pair; overlapping partitions stack.
    cuts: BTreeMap<(MachineId, MachineId), u32>,
    /// The directed pairs each active partition handle cut.
    partitions: BTreeMap<String, Vec<(MachineId, MachineId)>>,
    /// Strictly observational AFL-style wire-protocol edge coverage.
    /// Never serialized into checkpoints or evidence; zero effect on execution.
    wire_coverage: WireCoverage,
}

/// Strictly observational wire-protocol edge-coverage tracker.
#[derive(Clone, Default)]
struct WireCoverage {
    edges: BTreeMap<u16, u8>,
    /// The open TCP connections and the UDP flows. Unrelated ones interleave
    /// differently in every run, so a frame follows only the one before it in
    /// its own.
    flows: BTreeMap<FlowKey, Flow>,
}

/// The protocol, then each end's machine and port, the lower end first.
type FlowKey = (u8, (MachineId, u16), (MachineId, u16));

#[derive(Clone, Copy, Default)]
struct Flow {
    /// The port of the end that did not open the flow, which every connection
    /// to the service shares; the other is new for each. Neither is
    /// recognisable by its number.
    service_port: u16,
    last_token: u16,
    last_flags: u8,
    /// Which ends sent a FIN: the lower one is bit 0, the higher bit 1.
    finished: u8,
}

impl WireCoverage {
    const TCP: u8 = 6;
    const UDP: u8 = 17;
    const FIN: u8 = 0x01;
    const SYN: u8 = 0x02;
    const RST: u8 = 0x04;
    const ACK: u8 = 0x10;

    fn observe(&mut self, from: MachineId, to: MachineId, frame: &[u8]) {
        // Parse Ethernet + IPv4 + TCP/UDP header safely without allocation.
        let mut proto = 0u8;
        let (mut from_port, mut to_port) = (0u16, 0u16);
        let mut tcp_flags = 0u8;
        let mut payload_len = frame.len();
        if frame.len() >= 14 {
            let ethertype = u16::from_be_bytes([frame[12], frame[13]]);
            if ethertype == 0x0800 && frame.len() >= 34 {
                let ihl = ((frame[14] & 0x0f) as usize) * 4;
                proto = frame[23];
                let l4 = 14 + ihl;
                // Only a datagram's first fragment has its ports.
                let first = u16::from_be_bytes([frame[20], frame[21]]) & 0x1fff == 0;
                let ports = first && matches!(proto, Self::TCP | Self::UDP);
                if ports && ihl >= 20 && frame.len() >= l4 + 4 {
                    let port = |at: usize| u16::from_be_bytes([frame[at], frame[at + 1]]);
                    (from_port, to_port) = (port(l4), port(l4 + 2));
                    if proto == Self::TCP && frame.len() >= l4 + 14 {
                        // FIN/SYN/RST/PSH/ACK/URG
                        tcp_flags = frame[l4 + 13] & 0x3f;
                        let data_off = ((frame[l4 + 12] >> 4) as usize) * 4;
                        payload_len = frame.len().saturating_sub(l4 + data_off.max(20));
                    } else {
                        payload_len = frame.len().saturating_sub(l4 + 8);
                    }
                }
            }
        }
        let size_bucket = if payload_len == 0 {
            0u8
        } else {
            (usize::BITS - payload_len.leading_zeros()).min(15) as u8
        };
        let (source, target) = ((from, from_port), (to, to_port));
        let key = (proto, source.min(target), source.max(target));
        let mut flow = self.flows.get(&key).copied().unwrap_or_default();
        let opens = match proto {
            Self::TCP => tcp_flags & Self::SYN != 0,
            _ => !self.flows.contains_key(&key),
        };
        if opens {
            // Only the reply to an opening SYN also carries an ACK.
            let reply = proto == Self::TCP && tcp_flags & Self::ACK != 0;
            // A SYN after anything but another is a new connection on the ports
            // of one whose close was lost, not a retransmission.
            if flow.last_flags & Self::SYN == 0 {
                flow = Flow::default();
            }
            flow.service_port = if reply { from_port } else { to_port };
        }
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        let mix = |h: &mut u64, v: u64| {
            *h ^= v;
            *h = h.wrapping_mul(0x0000_0100_0000_01b3);
        };
        mix(&mut h, from.0 as u64);
        mix(&mut h, to.0 as u64);
        mix(&mut h, proto as u64);
        mix(&mut h, flow.service_port as u64);
        mix(&mut h, tcp_flags as u64);
        mix(&mut h, size_bucket as u64);
        let cur = ((h ^ (h >> 16) ^ (h >> 32)) & 0xffff) as u16;
        let edge = (flow.last_token >> 1) ^ cur;
        flow.last_token = cur;
        flow.last_flags = tcp_flags;
        if tcp_flags & Self::FIN != 0 {
            flow.finished |= if source < target { 1 } else { 2 };
        }
        // A closed connection is forgotten, or every one a run ever made would
        // be copied into each checkpoint. A frame after that, or of one whose
        // opening was never seen, stands alone with no service port.
        let closed = tcp_flags & Self::RST != 0 || flow.finished == 3 && tcp_flags & Self::FIN == 0;
        if closed {
            self.flows.remove(&key);
        } else if opens || self.flows.contains_key(&key) {
            self.flows.insert(key, flow);
        }
        let slot = self.edges.entry(edge).or_insert(0);
        *slot = slot.saturating_add(1);
    }

    fn bucketed_edges(&self) -> Vec<(u16, u8)> {
        self.edges
            .iter()
            .map(|(&edge, &hits)| {
                let bucket = match hits {
                    0 => 0,
                    1 => 1,
                    2 => 2,
                    3 => 3,
                    4..=7 => 4,
                    8..=15 => 5,
                    16..=31 => 6,
                    32..=127 => 7,
                    _ => 8,
                };
                (edge, bucket)
            })
            .collect()
    }
}

/// Strictly observational snapshot of network & wire-protocol state at a barrier.
/// Reads committed Driver state only; never affects execution, RNG, or evidence.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WorldFootprint {
    pub open_connections: usize,
    pub in_flight_frames: usize,
    pub total_delivered: u64,
    pub total_dropped: u64,
    pub per_machine_names: Vec<String>,
    pub per_machine_sent: Vec<u64>,
    pub per_machine_active_cpu_ns: Vec<u64>,
    pub per_machine_boundary_hits: Vec<u64>,
    pub per_machine_exited: Vec<bool>,
    /// AFL-style directed wire-protocol edge coverage: `(edge_id, hit_bucket)`.
    pub wire_edges: Vec<(u16, u8)>,
}

/// The receiver's name, length-prefixed, mixed with the sender's seed.
fn pair_seed(sender_seed: u64, receiver: &str) -> u64 {
    let mut hash = Sha256::new();
    hash.update(b"seedbox-machine network pair v1\0");
    hash.update(sender_seed.to_le_bytes());
    hash.update((receiver.len() as u64).to_le_bytes());
    hash.update(receiver.as_bytes());
    u64::from_le_bytes(hash.finalize()[..8].try_into().expect("eight bytes"))
}

impl Network {
    pub(super) fn checkpoint_size(&self, machines: usize) -> bool {
        self.members.len() == machines
    }

    pub(crate) fn new(config: NetworkConfig) -> Self {
        Self {
            config,
            global: NetworkSetup::from(config).global(),
            baselines: BTreeMap::new(),
            layers: BTreeMap::new(),
            connections: seedbox_engine_core::connections::Connections::default(),
            queue_counts: BTreeMap::new(),
            counts: BTreeMap::new(),
            members: Vec::new(),
            pairs: BTreeMap::new(),
            in_flight: BTreeMap::new(),
            cuts: BTreeMap::new(),
            partitions: BTreeMap::new(),
            wire_coverage: WireCoverage::default(),
        }
    }

    /// Observe committed network counts, open connection count, in-flight
    /// backlog, and wire-protocol edge coverage without modifying any state.
    pub(crate) fn footprint(&self, open_connections: usize) -> WorldFootprint {
        let mut total_delivered = 0u64;
        let mut total_dropped = 0u64;
        for c in self.counts.values() {
            total_delivered = total_delivered.saturating_add(c.delivered);
            total_dropped = total_dropped
                .saturating_add(c.loss_dropped)
                .saturating_add(c.partition_dropped)
                .saturating_add(c.queue_dropped)
                .saturating_add(c.receiver_dropped);
        }
        WorldFootprint {
            open_connections,
            in_flight_frames: self.in_flight.len(),
            total_delivered,
            total_dropped,
            per_machine_names: self.members.iter().map(|m| m.name.clone()).collect(),
            per_machine_sent: self.members.iter().map(|m| m.sent).collect(),
            per_machine_active_cpu_ns: Vec::new(),
            per_machine_boundary_hits: Vec::new(),
            per_machine_exited: Vec::new(),
            wire_edges: self.wire_coverage.bucketed_edges(),
        }
    }

    /// Committed per-pair network delivery and drop counters.
    pub(crate) fn pair_counts(&self) -> BTreeMap<(MachineId, MachineId), NetworkPairCounts> {
        self.counts.clone()
    }

    /// Directed pairs currently cut by one or more active partitions.
    pub(crate) fn active_cuts(&self) -> BTreeSet<(MachineId, MachineId)> {
        self.cuts
            .iter()
            .filter_map(|(&pair, &count)| (count > 0).then_some(pair))
            .collect()
    }

    /// Raw per-edge wire-coverage hit counts (for computing per-step deltas).
    pub(crate) fn wire_edge_counts(&self) -> BTreeMap<u16, u8> {
        self.wire_coverage.edges.clone()
    }

    /// Per-handle frame match counts for active network shaping layers.
    pub(crate) fn layer_match_counts(&self) -> BTreeMap<String, u64> {
        self.layers
            .values()
            .map(|layer| (layer.handle.clone(), layer.queue.matched))
            .collect()
    }

    /// Record machine `id`, admitted in identity order. `None` is unattached.
    pub(crate) fn admit(
        &mut self,
        id: MachineId,
        name: &str,
        seed: u64,
        interface: Option<&NetworkInterface>,
    ) {
        let mac = interface.map(NetworkInterface::mac);
        debug_assert_eq!(id.0, self.members.len());
        debug_assert!(mac.is_none_or(|mac| self.members.iter().all(|m| m.mac != Some(mac))));
        self.members.push(Member {
            name: name.to_owned(),
            seed,
            mac,
            address: interface.map(|i| i.ipv4().octets()),
            sent: 0,
        });
    }

    pub(crate) fn has_mac(&self, mac: MacAddress) -> bool {
        self.members.iter().any(|m| m.mac == Some(mac))
    }

    pub(crate) fn has_address(&self, address: std::net::Ipv4Addr) -> bool {
        self.members
            .iter()
            .any(|m| m.address == Some(address.octets()))
    }

    pub(crate) fn attached(&self, id: MachineId) -> bool {
        self.members.get(id.0).is_some_and(|m| m.mac.is_some())
    }

    pub(crate) fn latency_ns(&self) -> u64 {
        self.config.latency_ns()
    }

    /// Earliest arrival still in flight.
    pub(crate) fn next_arrival(&self) -> Option<u64> {
        self.in_flight.keys().next().map(|&(at, ..)| at)
    }

    /// Earliest arrival still in flight for a receiver that `to` selects.
    pub(crate) fn next_arrival_to(&self, to: impl Fn(MachineId) -> bool) -> Option<u64> {
        self.in_flight
            .keys()
            .find(|&&(_, _, _, receiver)| to(receiver))
            .map(|&(at, ..)| at)
    }

    /// Remove every frame arriving before `end` for a receiver that `to`
    /// selects, in (arrival, sender, sequence, receiver) order, with its
    /// arrival.
    pub(crate) fn take_before(
        &mut self,
        end: u64,
        to: impl Fn(MachineId) -> bool,
    ) -> Vec<(u64, Delivery)> {
        let keys: Vec<_> = self
            .in_flight
            .range(..(end, MachineId(0), 0, MachineId(0)))
            .map(|(&key, _)| key)
            .filter(|&(_, _, _, receiver)| to(receiver))
            .collect();
        keys.into_iter()
            .map(|key @ (arrival, from, _, to)| {
                let frame = self.in_flight.remove(&key).expect("frame in flight");
                (
                    arrival,
                    Delivery {
                        from,
                        to,
                        sent: frame.sent,
                        bytes: frame.bytes,
                    },
                )
            })
            .collect()
    }

    pub(crate) fn is_idle(&self) -> bool {
        self.in_flight.is_empty()
    }

    /// Cut both directions of every `left` × `right` pair under `handle`.
    /// False, changing nothing, for an already active handle.
    pub(crate) fn partition(
        &mut self,
        handle: String,
        left: &[MachineId],
        right: &[MachineId],
    ) -> bool {
        if self.partitions.contains_key(&handle) {
            return false;
        }
        let pairs: Vec<_> = left
            .iter()
            .flat_map(|&a| right.iter().flat_map(move |&b| [(a, b), (b, a)]))
            .collect();
        if pairs
            .iter()
            .any(|pair| self.cuts.get(pair).is_some_and(|&n| n == u32::MAX))
        {
            return false;
        }
        for &pair in &pairs {
            *self.cuts.entry(pair).or_default() += 1;
        }
        self.partitions.insert(handle, pairs);
        true
    }

    /// Restore only the links `handle` cut. False for an inactive handle.
    pub(crate) fn heal(&mut self, handle: &str) -> bool {
        let Some(pairs) = self.partitions.remove(handle) else {
            return false;
        };
        for pair in pairs {
            let count = self.cuts.get_mut(&pair).expect("counted cut");
            *count -= 1;
            if *count == 0 {
                self.cuts.remove(&pair);
            }
        }
        true
    }

    /// Route one frame `from` sent at simulation time `sent`, against the cuts
    /// in force now: the caller routes in publication and FIFO-turn order, not
    /// by timestamp alone. ARP and DNS frames for the simulated nameserver are
    /// answered back to the sender one latency later instead of routed, outside
    /// cuts and link policy. Broadcast reaches
    /// every other attached machine in identity order; unicast reaches its
    /// address's owner; other group addresses and frames to the sender itself
    /// reach nobody. Each candidate draws its pair's enabled loss and jitter
    /// streams once, in that order, whether or not it is lost; a partitioned
    /// candidate draws nothing and reserves no FIFO slot. An arrival no
    /// u64 nanosecond can represent, or an exhausted sender sequence, fails
    /// rather than being lost or clamped.
    #[cfg(test)]
    pub(crate) fn route(
        &mut self,
        from: MachineId,
        sent: u64,
        bytes: &[u8],
    ) -> Result<(), RouteError> {
        self.route_at(
            Position {
                at: Timestamp::from_nanos(sent),
                boundary_index: 0,
                completed_quanta: 0,
            },
            from,
            sent,
            bytes,
            &|_| 0,
            &mut FrameObservations::default(),
        )
    }

    /// Remove every frame arriving at `now`, in (sender, sequence, receiver)
    /// order. No frame may remain due before `now`.
    /// The Driver's round boundary includes every arrival, so none is skipped.
    pub(crate) fn take_due(&mut self, now: u64) -> Vec<Delivery> {
        let mut due = Vec::new();
        while let Some(entry) = self.in_flight.first_entry() {
            let (arrival, from, _, to) = *entry.key();
            if arrival > now {
                break;
            }
            debug_assert_eq!(arrival, now, "network arrival passed without delivery");
            let frame = entry.remove();
            due.push(Delivery {
                from,
                to,
                sent: frame.sent,
                bytes: frame.bytes,
            });
        }
        due
    }

    /// Place a sender's frame sequence near exhaustion.
    #[cfg(test)]
    pub(crate) fn set_sequence(&mut self, from: MachineId, sent: u64) {
        self.members[from.0].sent = sent;
    }

    #[cfg(test)]
    pub(crate) fn in_flight(&self) -> Vec<(u64, MachineId, MachineId, Vec<u8>)> {
        self.in_flight
            .iter()
            .map(|(&(at, from, _, to), bytes)| (at, from, to, bytes.bytes.clone()))
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn pair_cursor(&self, from: MachineId, to: MachineId) -> Option<[u64; 2]> {
        let pair = self.pairs.get(&(from, to))?;
        let mut loss = pair.loss.clone();
        let mut jitter = pair.jitter.clone();
        Some([loss.next_u64(), jitter.next_u64()])
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod parity_tests;

mod evidence;
mod persist;

/// Whether an interface claims the simulated nameserver's MAC or address,
/// whose frames the network answers instead of routing.
pub(crate) fn reserved(mac: crate::definition::MacAddress, address: [u8; 4]) -> bool {
    mac.octets() == seedbox_engine_core::dns::MAC || address == seedbox_engine_core::dns::ADDRESS
}

#[cfg(test)]
mod network_parity_tests;
