//! Blackbox happens-before causal graph, fault-kind placement, and dead-window
//! / no-op fault pruning derived purely from observational `FrameFact` and
//! `Trace` records.
use crate::{faults::FaultKind, signals::InterestingEvent};
use seedbox_branch::Trace;
use seedbox_driver::driver::{
    FrameFact, FrameFate, MachineId, NetworkPairCountMap, WorldFootprint,
};
use seedbox_machine::machine::Timestamp;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

/// Maximum inter-send gap coalesced into a single directed burst (2 ms).
const BURST_GAP_NS: u64 = 2_000_000;
/// Maximum fanout spread across peers for quorum round detection (5 ms).
const FANOUT_WINDOW_NS: u64 = 5_000_000;
/// Minimum reply-window cap when pairing request and reply bursts (50 ms).
const MIN_RTT_CAP_NS: u64 = 50_000_000;
/// Microsecond margin for pre-send / post-delivery surgical cuts (50 us).
const CUT_EPSILON_NS: u64 = 50_000;

/// Coalesced burst of consecutive frames on one directed peer pair.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Burst {
    pub id: usize,
    pub from: MachineId,
    pub to: MachineId,
    pub first_sent: Timestamp,
    pub last_sent: Timestamp,
    pub first_due: Timestamp,
    pub last_due: Timestamp,
    pub frame_count: usize,
    pub total_bytes: usize,
    pub is_heartbeat: bool,
}

/// Paired request -> reply exchange between two machines.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Exchange {
    pub req: Burst,
    pub rep: Option<Burst>,
}

impl Exchange {
    pub fn observed_rtt_ns(&self) -> Option<u64> {
        let rep = self.rep.as_ref()?;
        Some(
            rep.last_due
                .as_nanos()
                .saturating_sub(self.req.first_sent.as_nanos()),
        )
    }
}

/// Quorum / broadcast fanout from one sender to `>= 2` peers within 5 ms.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fanout {
    pub sender: MachineId,
    /// `(peer, first_sent_ns)` sorted by `first_sent_ns`.
    pub legs: Vec<(MachineId, Timestamp)>,
}

/// Causal phase targeted by a fault anchor.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum CausalPhase {
    /// Cut right before request sends (`req.first_sent - 50us`).
    RequestCut,
    /// Cut reply after request arrived (`req.last_due + 50us`, CoFI/SAMC).
    ReplyCut,
    /// Strike receiver mid-handler (`req.first_due + alpha * handler_span`).
    MidHandler,
    /// Strike fanout sender between peer 1 and peer 2 sends (`(t1 + t2)/2`).
    MidFanout,
    /// Preempt a node receiving concurrent inbound bursts from `>= 2` peers.
    ConcurrentInbound,
    /// Anchor directly to a detected trace milestone.
    EventMilestone,
}

impl CausalPhase {
    /// Whether `kind` is causally meaningful at this phase (prevents wasting
    /// probes on mismatched pairs such as `ClockSkew` at a 2ms `ReplyCut`).
    pub fn matches_kind(self, kind: FaultKind) -> bool {
        match self {
            Self::RequestCut | Self::ReplyCut => matches!(
                kind,
                FaultKind::Partition
                    | FaultKind::QuorumSplit
                    | FaultKind::BridgePartition
                    | FaultKind::ClientMinority
                    | FaultKind::AsymPartition
                    | FaultKind::NetShape
                    | FaultKind::PeerDelay
                    | FaultKind::TcpReset
                    | FaultKind::DropConn
                    | FaultKind::Pause
                    | FaultKind::Stop
                    | FaultKind::FreezeProcess
                    | FaultKind::Throttle
            ),
            Self::MidHandler => matches!(
                kind,
                FaultKind::Crash
                    | FaultKind::CrashRecovery
                    | FaultKind::CrashPrefix
                    | FaultKind::CrashSuffix
                    | FaultKind::CrashDropWindow
                    | FaultKind::CrashTear4k
                    | FaultKind::Pause
                    | FaultKind::Stop
                    | FaultKind::FreezeProcess
                    | FaultKind::Throttle
                    | FaultKind::Preempt
                    | FaultKind::PctPreempt
                    | FaultKind::DiskLatency
                    | FaultKind::DiskEio
                    | FaultKind::DiskCorrupt
                    | FaultKind::DiskFlushEio
                    | FaultKind::Drift
                    | FaultKind::ClockSkew
            ),
            Self::MidFanout => matches!(
                kind,
                FaultKind::Crash
                    | FaultKind::CrashRecovery
                    | FaultKind::Pause
                    | FaultKind::Stop
                    | FaultKind::FreezeProcess
                    | FaultKind::Preempt
                    | FaultKind::PctPreempt
                    | FaultKind::Partition
                    | FaultKind::QuorumSplit
                    | FaultKind::BridgePartition
                    | FaultKind::ClientMinority
                    | FaultKind::AsymPartition
                    | FaultKind::NetShape
                    | FaultKind::PeerDelay
                    | FaultKind::TcpReset
                    | FaultKind::DropConn
            ),
            Self::ConcurrentInbound => matches!(
                kind,
                FaultKind::Preempt
                    | FaultKind::PctPreempt
                    | FaultKind::Pause
                    | FaultKind::Stop
                    | FaultKind::FreezeProcess
                    | FaultKind::Throttle
                    | FaultKind::Crash
                    | FaultKind::CrashRecovery
                    | FaultKind::PeerDelay
                    | FaultKind::NetShape
            ),
            Self::EventMilestone => true,
        }
    }
}

/// A causally anchored fault-injection site extracted from the HB graph.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CausalAnchor {
    pub phase: CausalPhase,
    pub target: MachineId,
    pub peer: Option<MachineId>,
    pub at: Timestamp,
    pub handler_span_ns: u64,
    pub observed_rtt_ns: u64,
    pub event_class: String,
    pub priority: u32,
}

/// Blackbox happens-before summary extracted from `FrameFact`s and `Trace`.
#[derive(Clone, Debug, Default)]
pub struct CausalGraph {
    pub bursts: Vec<Burst>,
    pub exchanges: Vec<Exchange>,
    pub fanouts: Vec<Fanout>,
    pub concurrent_windows: Vec<(MachineId, Timestamp, u64)>,
}

impl CausalGraph {
    /// Reconstruct bursts, request/reply exchanges, quorum fanouts, and
    /// concurrent inbound windows from routed `FrameFact`s.
    pub fn build(frames: &[FrameFact], min_latency_ns: u64) -> Self {
        let mut scheduled: Vec<&FrameFact> = frames
            .iter()
            .filter(|f| {
                f.fate == FrameFate::Scheduled
                    && f.due.is_some()
                    && (f.bytes > 66 || !f.head.is_empty())
            })
            .collect();
        scheduled.sort_by_key(|f| (f.sent.as_nanos(), f.from, f.to));

        // 1. Coalesce directed bursts.
        let mut by_pair: BTreeMap<(MachineId, MachineId), Vec<Burst>> = BTreeMap::new();
        let mut next_id = 0usize;
        for f in scheduled {
            let due = f.due.unwrap_or(f.sent);
            let list = by_pair.entry((f.from, f.to)).or_default();
            if let Some(last) = list.last_mut() {
                if f.sent.as_nanos().saturating_sub(last.last_sent.as_nanos()) <= BURST_GAP_NS {
                    last.last_sent = last.last_sent.max(f.sent);
                    last.first_due = last.first_due.min(due);
                    last.last_due = last.last_due.max(due);
                    last.frame_count += 1;
                    last.total_bytes = last.total_bytes.saturating_add(f.bytes);
                    continue;
                }
            }
            list.push(Burst {
                id: next_id,
                from: f.from,
                to: f.to,
                first_sent: f.sent,
                last_sent: f.sent,
                first_due: due,
                last_due: due,
                frame_count: 1,
                total_bytes: f.bytes,
                is_heartbeat: false,
            });
            next_id += 1;
        }

        // 2. Heartbeat CV filter: low inter-arrival CV and low byte-size CV.
        for list in by_pair.values_mut() {
            if list.len() >= 6 {
                let intervals: Vec<f64> = list
                    .windows(2)
                    .map(|w| {
                        w[1].first_sent
                            .as_nanos()
                            .saturating_sub(w[0].first_sent.as_nanos())
                            as f64
                    })
                    .collect();
                let sizes: Vec<f64> = list.iter().map(|b| b.total_bytes as f64).collect();
                if coeff_of_variation(&intervals) < 0.15 && coeff_of_variation(&sizes) < 0.15 {
                    for b in list.iter_mut() {
                        b.is_heartbeat = true;
                    }
                }
            }
        }

        let mut bursts: Vec<Burst> = by_pair.into_values().flatten().collect();
        bursts.sort_by_key(|b| (b.first_sent.as_nanos(), b.id));

        // Guard: if heartbeat filter suppressed > 85% of bursts, keep them.
        let non_hb = bursts.iter().filter(|b| !b.is_heartbeat).count();
        if !bursts.is_empty() && non_hb * 100 < bursts.len() * 15 {
            for b in &mut bursts {
                b.is_heartbeat = false;
            }
        }

        // 3. Pair request -> reply exchanges.
        let rtt_cap = MIN_RTT_CAP_NS.max(min_latency_ns.saturating_mul(8));
        let mut used_as_reply: BTreeSet<usize> = BTreeSet::new();
        let mut exchanges = Vec::new();
        for (i, req) in bursts.iter().enumerate() {
            if used_as_reply.contains(&req.id) {
                continue;
            }
            let min_rep = req.first_due.as_nanos();
            let max_rep = req.last_due.as_nanos().saturating_add(rtt_cap);
            let rep = bursts[i + 1..]
                .iter()
                .find(|cand| {
                    !used_as_reply.contains(&cand.id)
                        && cand.from == req.to
                        && cand.to == req.from
                        && cand.first_sent.as_nanos() >= min_rep
                        && cand.first_sent.as_nanos() <= max_rep
                })
                .cloned();
            if let Some(ref r) = rep {
                used_as_reply.insert(r.id);
            }
            exchanges.push(Exchange {
                req: req.clone(),
                rep,
            });
        }

        // 4. Detect quorum fanouts (sender -> >= 2 distinct non-oracle peers within 5 ms).
        let mut fanouts = Vec::new();
        let mut by_sender: BTreeMap<MachineId, Vec<&Burst>> = BTreeMap::new();
        for b in &bursts {
            if !b.is_heartbeat && b.from != MachineId::ORACLE && b.to != MachineId::ORACLE {
                by_sender.entry(b.from).or_default().push(b);
            }
        }
        for (sender, list) in by_sender {
            let mut idx = 0;
            while idx < list.len() {
                let start_ns = list[idx].first_sent.as_nanos();
                let mut legs: Vec<(MachineId, Timestamp)> =
                    vec![(list[idx].to, list[idx].first_sent)];
                let mut seen_peers: BTreeSet<MachineId> = BTreeSet::from([list[idx].to]);
                let mut j = idx + 1;
                while j < list.len()
                    && list[j].first_sent.as_nanos().saturating_sub(start_ns) <= FANOUT_WINDOW_NS
                {
                    if seen_peers.insert(list[j].to) {
                        legs.push((list[j].to, list[j].first_sent));
                    }
                    j += 1;
                }
                if legs.len() >= 2 {
                    fanouts.push(Fanout { sender, legs });
                    idx = j;
                } else {
                    idx += 1;
                }
            }
        }

        // 5. Detect concurrent inbound handler windows (for PCT preemption).
        let mut inbound_by_node: BTreeMap<MachineId, Vec<(MachineId, u64, u64)>> = BTreeMap::new();
        for ex in &exchanges {
            if ex.req.is_heartbeat || ex.req.to == MachineId::ORACLE {
                continue;
            }
            let start = ex.req.first_due.as_nanos();
            let end = ex
                .rep
                .as_ref()
                .map_or(start.saturating_add(5_000_000), |r| r.first_sent.as_nanos())
                .max(start.saturating_add(1));
            inbound_by_node
                .entry(ex.req.to)
                .or_default()
                .push((ex.req.from, start, end));
        }
        let mut concurrent_windows = Vec::new();
        for (node, mut wins) in inbound_by_node {
            wins.sort_by_key(|w| w.1);
            for i in 0..wins.len() {
                for j in (i + 1)..wins.len() {
                    if wins[j].1 > wins[i].2 {
                        break;
                    }
                    if wins[j].0 != wins[i].0 {
                        let start = wins[j].1;
                        let end = wins[i].2.min(wins[j].2);
                        concurrent_windows.push((
                            node,
                            Timestamp::from_nanos(start),
                            end.saturating_sub(start).max(1_000_000),
                        ));
                        break;
                    }
                }
            }
        }

        Self {
            bursts,
            exchanges,
            fanouts,
            concurrent_windows,
        }
    }

    /// Extract prioritized causal anchors across exchanges, fanouts, concurrent
    /// inbound windows, and backward cones of detected `InterestingEvent`s.
    pub fn extract_anchors(
        &self,
        events: &[InterestingEvent],
        ready_at: Timestamp,
        max_anchors: usize,
    ) -> Vec<CausalAnchor> {
        let mut anchors = Vec::new();
        let mut cone_bursts: BTreeSet<usize> = BTreeSet::new();

        // Backward causal cone C^-(m, t_ev) up to 4 hops & 500ms look-back.
        for ev in events {
            let Some(m) = ev.machine else { continue };
            let ev_ns = ev.at.as_nanos();
            let lo_ns = ev_ns.saturating_sub(500_000_000).max(ready_at.as_nanos());
            let mut queue: VecDeque<(MachineId, u64, usize)> = VecDeque::from([(m, ev_ns, 0)]);
            let mut visited: BTreeSet<(MachineId, usize)> = BTreeSet::new();
            while let Some((cur, cur_ns, hop)) = queue.pop_front() {
                if hop >= 4 {
                    continue;
                }
                for b in self.bursts.iter().rev() {
                    if b.to == cur
                        && b.last_due.as_nanos() <= cur_ns
                        && b.first_sent.as_nanos() >= lo_ns
                        && !b.is_heartbeat
                    {
                        cone_bursts.insert(b.id);
                        if visited.insert((b.from, b.id)) {
                            queue.push_back((b.from, b.first_sent.as_nanos(), hop + 1));
                        }
                        if visited.len() >= 16 {
                            break;
                        }
                    }
                }
            }
        }

        // Fanouts (highest priority for split-brain / partial replication).
        for fanout in &self.fanouts {
            if fanout.legs.len() < 2 {
                continue;
            }
            let t1 = fanout.legs[0].1.as_nanos();
            let t2 = fanout.legs[1].1.as_nanos();
            let mid = Timestamp::from_nanos(t1 + (t2.saturating_sub(t1)) / 2).max(ready_at);
            anchors.push(CausalAnchor {
                phase: CausalPhase::MidFanout,
                target: fanout.sender,
                peer: Some(fanout.legs[1].0),
                at: mid,
                handler_span_ns: t2.saturating_sub(t1).max(1_000_000),
                observed_rtt_ns: 10_000_000,
                event_class: "causal:fanout".into(),
                priority: 100,
            });
        }

        // Exchanges -> RequestCut, ReplyCut, and MidHandler anchors.
        for ex in &self.exchanges {
            if ex.req.is_heartbeat {
                continue;
            }
            let in_cone = cone_bursts.contains(&ex.req.id);
            let base_prio = if in_cone { 90 } else { 50 };
            let rtt = ex.observed_rtt_ns().unwrap_or(10_000_000);
            let req_at =
                Timestamp::from_nanos(ex.req.first_sent.as_nanos().saturating_sub(CUT_EPSILON_NS))
                    .max(ready_at);
            if ex.req.from != MachineId::ORACLE {
                anchors.push(CausalAnchor {
                    phase: CausalPhase::RequestCut,
                    target: ex.req.from,
                    peer: Some(ex.req.to),
                    at: req_at,
                    handler_span_ns: 0,
                    observed_rtt_ns: rtt,
                    event_class: "causal:request_cut".into(),
                    priority: base_prio,
                });
            }
            if ex.req.to != MachineId::ORACLE {
                let rep_at = Timestamp::from_nanos(
                    ex.req.last_due.as_nanos().saturating_add(CUT_EPSILON_NS),
                )
                .max(ready_at);
                anchors.push(CausalAnchor {
                    phase: CausalPhase::ReplyCut,
                    target: ex.req.to,
                    peer: Some(ex.req.from),
                    at: rep_at,
                    handler_span_ns: 0,
                    observed_rtt_ns: rtt,
                    event_class: "causal:reply_cut".into(),
                    priority: base_prio + 5,
                });
                let handler_span = ex
                    .rep
                    .as_ref()
                    .map_or(5_000_000, |r| {
                        r.first_sent
                            .as_nanos()
                            .saturating_sub(ex.req.first_due.as_nanos())
                    })
                    .max(500_000);
                anchors.push(CausalAnchor {
                    phase: CausalPhase::MidHandler,
                    target: ex.req.to,
                    peer: Some(ex.req.from),
                    at: ex.req.first_due.max(ready_at),
                    handler_span_ns: handler_span,
                    observed_rtt_ns: rtt,
                    event_class: "causal:mid_handler".into(),
                    priority: base_prio + 3,
                });
            }
        }

        // Concurrent inbound windows -> PCT preemption.
        for &(node, at, span) in &self.concurrent_windows {
            anchors.push(CausalAnchor {
                phase: CausalPhase::ConcurrentInbound,
                target: node,
                peer: None,
                at: at.max(ready_at),
                handler_span_ns: span,
                observed_rtt_ns: 10_000_000,
                event_class: "causal:concurrent_inbound".into(),
                priority: 85,
            });
        }

        // Also keep detected trace events as milestone anchors.
        for ev in events {
            let Some(m) = ev.machine else { continue };
            if m == MachineId::ORACLE {
                continue;
            }
            anchors.push(CausalAnchor {
                phase: CausalPhase::EventMilestone,
                target: m,
                peer: None,
                at: ev.at.max(ready_at),
                handler_span_ns: 50_000_000,
                observed_rtt_ns: 10_000_000,
                event_class: event_class_of(&ev.reason),
                priority: 70,
            });
        }

        // Deduplicate near-identical (phase, target, time_bucket_20ms) and sort by priority.
        anchors.sort_by(|a, b| {
            b.priority
                .cmp(&a.priority)
                .then_with(|| a.at.cmp(&b.at))
                .then_with(|| a.target.cmp(&b.target))
                .then_with(|| a.phase.cmp(&b.phase))
        });
        let mut deduped = Vec::new();
        let mut seen: BTreeSet<(CausalPhase, MachineId, u64)> = BTreeSet::new();
        for a in anchors {
            let bucket = a.at.as_nanos() / 20_000_000;
            if seen.insert((a.phase, a.target, bucket)) {
                deduped.push(a);
                if deduped.len() >= max_anchors {
                    break;
                }
            }
        }
        deduped
    }

    /// Extract rarity-weighted HTTP/1 and service-log link anchors from
    /// `(trace, frames)` strictly at or after `earliest`. Rare message
    /// templates (e.g. `POST /epoch/prepare`, `GET /sync_header`, `POST /vote`)
    /// receive higher priority than repetitive heartbeats.
    pub fn extract_link_anchors(
        trace: &Trace,
        trace_from: usize,
        frames: &[FrameFact],
        earliest: Timestamp,
        max_anchors: usize,
    ) -> Vec<CausalAnchor> {
        if frames.is_empty() || max_anchors == 0 {
            return Vec::new();
        }
        let links = crate::links::extract_links(trace, trace_from, frames);
        if links.is_empty() {
            return Vec::new();
        }
        let mut freq: BTreeMap<(String, String), usize> = BTreeMap::new();
        for l in &links {
            let then_key = l
                .then
                .as_ref()
                .map(|(w, _)| w.as_ref().to_owned())
                .unwrap_or_else(|| "lost".to_owned());
            *freq
                .entry((l.said.as_ref().to_owned(), then_key))
                .or_default() += 1;
        }
        let mut anchors = Vec::new();
        for l in &links {
            let then_key = l
                .then
                .as_ref()
                .map(|(w, _)| w.as_ref().to_owned())
                .unwrap_or_else(|| "lost".to_owned());
            let count = freq
                .get(&(l.said.as_ref().to_owned(), then_key.clone()))
                .copied()
                .unwrap_or(1);
            // Rare exchanges (1..3 occurrences) outrank repetitive heartbeats.
            let rarity_bonus = match count {
                1 => 35u32,
                2..=3 => 25,
                4..=8 => 12,
                _ => 0,
            };
            if l.sent >= earliest && l.from != MachineId::ORACLE {
                anchors.push(CausalAnchor {
                    phase: CausalPhase::EventMilestone,
                    target: l.from,
                    peer: (l.to != MachineId::ORACLE).then_some(l.to),
                    at: l.sent,
                    handler_span_ns: 40_000_000,
                    observed_rtt_ns: 10_000_000,
                    event_class: "link:sent".into(),
                    priority: 85 + rarity_bonus,
                });
            }
            if let Some((_, at)) = l.then {
                if at >= earliest && l.to != MachineId::ORACLE {
                    anchors.push(CausalAnchor {
                        phase: CausalPhase::EventMilestone,
                        target: l.to,
                        peer: (l.from != MachineId::ORACLE).then_some(l.from),
                        at,
                        handler_span_ns: 40_000_000,
                        observed_rtt_ns: 10_000_000,
                        event_class: "link:acted".into(),
                        priority: 88 + rarity_bonus,
                    });
                }
            }
        }
        anchors.sort_by(|a, b| {
            b.priority
                .cmp(&a.priority)
                .then_with(|| a.at.cmp(&b.at))
                .then_with(|| a.target.cmp(&b.target))
                .then_with(|| a.event_class.cmp(&b.event_class))
        });
        let mut out = Vec::new();
        let mut seen: BTreeSet<(MachineId, u64, String)> = BTreeSet::new();
        for a in anchors {
            let bucket = a.at.as_nanos() / 30_000_000;
            if seen.insert((a.target, bucket, a.event_class.clone())) {
                out.push(a);
                if out.len() >= max_anchors {
                    break;
                }
            }
        }
        out
    }

    /// Merge two anchor lists, deduplicating by `(phase, target, 20ms bucket)`
    /// while preserving highest-priority anchors first.
    pub fn merge_anchors(
        primary: Vec<CausalAnchor>,
        secondary: Vec<CausalAnchor>,
        max_anchors: usize,
    ) -> Vec<CausalAnchor> {
        let mut all = primary;
        all.extend(secondary);
        all.sort_by(|a, b| {
            b.priority
                .cmp(&a.priority)
                .then_with(|| a.at.cmp(&b.at))
                .then_with(|| a.target.cmp(&b.target))
                .then_with(|| a.phase.cmp(&b.phase))
        });
        let mut out = Vec::new();
        let mut seen: BTreeSet<(CausalPhase, MachineId, u64)> = BTreeSet::new();
        for a in all {
            let bucket = a.at.as_nanos() / 20_000_000;
            if seen.insert((a.phase, a.target, bucket)) {
                out.push(a);
                if out.len() >= max_anchors {
                    break;
                }
            }
        }
        out
    }

    /// Pre-fork dead-window check: find whether any burst involving `target`
    /// (and optionally `peer`) occurred inside `[lo, hi]`, or return the
    /// nearest burst timestamp inside `[window_lo, window_hi]` to snap to.
    pub fn snap_to_active_window(
        &self,
        target: MachineId,
        peer: Option<MachineId>,
        lo: Timestamp,
        hi: Timestamp,
        window_lo: Timestamp,
        window_hi: Timestamp,
    ) -> Option<Timestamp> {
        let matches_target = |b: &Burst| match peer {
            Some(p) => (b.from == target && b.to == p) || (b.from == p && b.to == target),
            None => b.from == target || b.to == target,
        };
        let has_in_range = self.bursts.iter().any(|b| {
            matches_target(b)
                && b.last_due.as_nanos() >= lo.as_nanos()
                && b.first_sent.as_nanos() <= hi.as_nanos()
        });
        if has_in_range {
            return Some(lo);
        }
        // Snap to nearest active burst inside the parent window.
        let target_mid = lo.as_nanos();
        self.bursts
            .iter()
            .filter(|b| {
                !b.is_heartbeat
                    && matches_target(b)
                    && b.first_sent.as_nanos() >= window_lo.as_nanos()
                    && b.first_sent.as_nanos() <= window_hi.as_nanos()
            })
            .min_by_key(|b| b.first_sent.as_nanos().abs_diff(target_mid))
            .map(|b| {
                Timestamp::from_nanos(b.first_sent.as_nanos().saturating_sub(CUT_EPSILON_NS))
                    .max(window_lo)
            })
    }

    /// Pick the best causal phase & injection timestamp for `kind` given an
    /// anchor and log-space offset parameter `z1 in [0, 1]`.
    pub fn place_fault(
        kind: FaultKind,
        anchor: &CausalAnchor,
        z1: f64,
        earliest: Timestamp,
        step_window_ns: u64,
    ) -> Timestamp {
        let alpha = z1.clamp(0.05, 0.95);
        let ns = match (kind, anchor.phase) {
            (
                FaultKind::Crash
                | FaultKind::CrashRecovery
                | FaultKind::Pause
                | FaultKind::Stop
                | FaultKind::FreezeProcess,
                CausalPhase::MidHandler,
            ) => anchor
                .at
                .as_nanos()
                .saturating_add((anchor.handler_span_ns as f64 * alpha) as u64),
            (
                FaultKind::Preempt | FaultKind::PctPreempt,
                CausalPhase::ConcurrentInbound | CausalPhase::MidHandler,
            ) => anchor
                .at
                .as_nanos()
                .saturating_add((anchor.handler_span_ns as f64 * alpha * 0.5) as u64),
            (_, CausalPhase::EventMilestone) => {
                // Scale milestone window to `step_window_ns` (capped at 50ms/15ms
                // on real workloads) so both pre- and post-milestone windows are
                // hit cleanly across nanosecond and second-scale clusters.
                if is_network_fault(kind) {
                    let max_lead = (step_window_ns / 2).clamp(1, 50_000_000);
                    let lead = (max_lead as f64 * alpha) as u64;
                    anchor.at.as_nanos().saturating_sub(lead)
                } else {
                    let half = (step_window_ns / 4).clamp(1, 15_000_000);
                    let centered = ((alpha - 0.5) * 2.0 * half as f64).round() as i64;
                    if centered >= 0 {
                        anchor.at.as_nanos().saturating_add(centered as u64)
                    } else {
                        anchor.at.as_nanos().saturating_sub(centered.unsigned_abs())
                    }
                }
            }
            _ => anchor.at.as_nanos(),
        };
        Timestamp::from_nanos(ns).max(earliest)
    }
}

/// Normalize an `InterestingEvent::reason` into a compact event class for
/// HierTS leaf keys (e.g., `"break:commit"`, `"log:leader"`, `"pc-burst"`).
pub fn event_class_of(reason: &str) -> String {
    if let Some((prefix, rest)) = reason.split_once(':') {
        let token = rest
            .split(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-')
            .next()
            .unwrap_or("other");
        format!("{prefix}:{}", token.to_ascii_lowercase())
    } else {
        reason
            .split_whitespace()
            .next()
            .unwrap_or("event")
            .to_ascii_lowercase()
    }
}

pub fn is_network_fault(kind: FaultKind) -> bool {
    matches!(
        kind,
        FaultKind::Partition
            | FaultKind::QuorumSplit
            | FaultKind::BridgePartition
            | FaultKind::ClientMinority
            | FaultKind::AsymPartition
            | FaultKind::NetShape
            | FaultKind::PeerDelay
            | FaultKind::TcpReset
            | FaultKind::DropConn
    )
}

/// Post-step verdict indicating whether an injected fault actually interacted
/// with guest execution, network traffic, or disk I/O.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FaultInteraction {
    pub interacted: bool,
    pub network_drops_delta: u64,
    pub layer_matches_delta: u64,
    pub trace_diverged: bool,
}

impl FaultInteraction {
    /// Compute deterministic post-step interaction from committed Driver state.
    #[allow(clippy::too_many_arguments)]
    pub fn evaluate(
        faults: &[FaultKind],
        before_pairs: &NetworkPairCountMap,
        after_pairs: &NetworkPairCountMap,
        before_layers: &BTreeMap<String, u64>,
        after_layers: &BTreeMap<String, u64>,
        before_fp: Option<&WorldFootprint>,
        after_fp: Option<&WorldFootprint>,
        trace_before_len: usize,
        trace_after: &Trace,
    ) -> Self {
        let drop_sum = |map: &NetworkPairCountMap| -> u64 {
            map.values().fold(0u64, |acc, c| {
                acc.saturating_add(
                    c.partition_dropped
                        .saturating_add(c.loss_dropped)
                        .saturating_add(c.queue_dropped)
                        .saturating_add(c.receiver_dropped),
                )
            })
        };
        let network_drops_delta = drop_sum(after_pairs).saturating_sub(drop_sum(before_pairs));
        let layer_matches_delta: u64 = after_layers.iter().fold(0u64, |acc, (h, &v)| {
            acc.saturating_add(v.saturating_sub(before_layers.get(h).copied().unwrap_or(0)))
        });
        let conn_dropped = match (before_fp, after_fp) {
            (Some(b), Some(a)) => a.open_connections != b.open_connections,
            _ => false,
        };
        let trace_diverged = trace_after.len() > trace_before_len;
        let only_network_cuts = !faults.is_empty()
            && faults.iter().all(|&k| {
                matches!(
                    k,
                    FaultKind::Partition
                        | FaultKind::QuorumSplit
                        | FaultKind::BridgePartition
                        | FaultKind::ClientMinority
                        | FaultKind::AsymPartition
                        | FaultKind::TcpReset
                        | FaultKind::DropConn
                )
            });
        let only_network_shaping = !faults.is_empty()
            && faults
                .iter()
                .all(|&k| matches!(k, FaultKind::PeerDelay | FaultKind::NetShape));

        let interacted = if faults.is_empty() {
            false
        } else if only_network_cuts {
            network_drops_delta > 0 || conn_dropped
        } else if only_network_shaping {
            layer_matches_delta > 0 || network_drops_delta > 0
        } else {
            // Crash / Pause / Disk / Clock / Preempt interact whenever they
            // delivered drops, shaped traffic, altered trace, or changed CPU.
            let cpu_changed = match (before_fp, after_fp) {
                (Some(b), Some(a)) => a.per_machine_active_cpu_ns != b.per_machine_active_cpu_ns,
                _ => false,
            };
            network_drops_delta > 0 || layer_matches_delta > 0 || trace_diverged || cpu_changed
        };
        Self {
            interacted,
            network_drops_delta,
            layer_matches_delta,
            trace_diverged,
        }
    }
}

fn coeff_of_variation(xs: &[f64]) -> f64 {
    if xs.len() < 2 {
        return 1.0;
    }
    let mean = xs.iter().sum::<f64>() / xs.len() as f64;
    if mean <= 1e-9 {
        return 1.0;
    }
    let var = xs.iter().map(|&x| (x - mean) * (x - mean)).sum::<f64>() / xs.len() as f64;
    var.sqrt() / mean
}

#[cfg(test)]
mod tests {
    use super::*;
    use seedbox_driver::driver::Position;

    fn frame(from: usize, to: usize, sent_ms: u64, due_ms: u64, bytes: usize) -> FrameFact {
        FrameFact {
            position: Position {
                boundary_index: 0,
                completed_quanta: 0,
                at: Timestamp::from_nanos(sent_ms * 1_000_000),
            },
            from: MachineId::at(from),
            to: MachineId::at(to),
            sent: Timestamp::from_nanos(sent_ms * 1_000_000),
            due: Some(Timestamp::from_nanos(due_ms * 1_000_000)),
            bytes,
            head: Vec::new(),
            reset: false,
            fate: FrameFate::Scheduled,
        }
    }

    #[test]
    fn causal_graph_extracts_exchanges_fanouts_and_reply_cut_anchors() {
        let frames = vec![
            // Quorum fanout from n1 -> n2 at 100ms, n1 -> n3 at 102ms
            frame(1, 2, 100, 104, 256),
            frame(1, 3, 102, 106, 256),
            // Replies at 110ms and 112ms
            frame(2, 1, 110, 114, 128),
            frame(3, 1, 112, 116, 128),
        ];
        let graph = CausalGraph::build(&frames, 1_000_000);
        assert_eq!(graph.fanouts.len(), 1);
        assert_eq!(graph.fanouts[0].sender, MachineId::at(1));
        assert_eq!(graph.exchanges.len(), 2);
        assert!(graph.exchanges[0].rep.is_some());

        let anchors = graph.extract_anchors(&[], Timestamp::from_nanos(0), 16);
        assert!(anchors.iter().any(|a| a.phase == CausalPhase::MidFanout));
        assert!(anchors.iter().any(|a| a.phase == CausalPhase::ReplyCut));
        assert!(anchors.iter().any(|a| a.phase == CausalPhase::MidHandler));

        // Mid-fanout crash sits between 100ms and 102ms (101ms).
        let mid = anchors
            .iter()
            .find(|a| a.phase == CausalPhase::MidFanout)
            .unwrap();
        assert_eq!(mid.at.as_nanos(), 101_000_000);
    }

    #[test]
    fn dead_window_snaps_to_nearest_active_burst() {
        let frames = vec![frame(1, 2, 500, 504, 200)];
        let graph = CausalGraph::build(&frames, 1_000_000);
        let snapped = graph
            .snap_to_active_window(
                MachineId::at(1),
                Some(MachineId::at(2)),
                Timestamp::from_nanos(100_000_000),
                Timestamp::from_nanos(200_000_000),
                Timestamp::from_nanos(0),
                Timestamp::from_nanos(1_000_000_000),
            )
            .expect("snaps to 500ms burst");
        assert!(snapped.as_nanos() >= 499_000_000 && snapped.as_nanos() <= 500_000_000);
    }

    #[test]
    fn causal_phase_filters_mismatched_fault_kinds() {
        assert!(CausalPhase::ReplyCut.matches_kind(FaultKind::Partition));
        assert!(CausalPhase::ReplyCut.matches_kind(FaultKind::DropConn));
        assert!(!CausalPhase::ReplyCut.matches_kind(FaultKind::ClockSkew));
        assert!(!CausalPhase::ReplyCut.matches_kind(FaultKind::Crash));

        assert!(CausalPhase::ConcurrentInbound.matches_kind(FaultKind::PctPreempt));
        assert!(!CausalPhase::ConcurrentInbound.matches_kind(FaultKind::DiskLatency));

        assert!(CausalPhase::MidHandler.matches_kind(FaultKind::Crash));
        assert!(CausalPhase::MidHandler.matches_kind(FaultKind::ClockSkew));
        assert!(CausalPhase::EventMilestone.matches_kind(FaultKind::ClockSkew));
    }

    #[test]
    fn causal_graph_handles_max_u64_timestamp_without_overflow() {
        let max_frame = FrameFact {
            position: Position {
                boundary_index: 0,
                completed_quanta: 0,
                at: Timestamp::from_nanos(u64::MAX),
            },
            from: MachineId::at(1),
            to: MachineId::at(2),
            sent: Timestamp::from_nanos(u64::MAX),
            due: Some(Timestamp::from_nanos(u64::MAX)),
            bytes: 128,
            head: Vec::new(),
            reset: false,
            fate: FrameFate::Scheduled,
        };
        let graph = CausalGraph::build(&[max_frame], 1_000_000);
        assert_eq!(graph.bursts.len(), 1);
    }

    #[test]
    fn fault_interaction_evaluate_saturates_large_counters_without_overflow() {
        let mut after_layers = BTreeMap::new();
        after_layers.insert("h0".into(), u64::MAX);
        after_layers.insert("h1".into(), u64::MAX / 2);
        let res = FaultInteraction::evaluate(
            &[FaultKind::NetShape],
            &NetworkPairCountMap::new(),
            &NetworkPairCountMap::new(),
            &BTreeMap::new(),
            &after_layers,
            None,
            None,
            0,
            &Trace::default(),
        );
        assert!(res.interacted);
        assert_eq!(res.layer_matches_delta, u64::MAX);
    }
}
