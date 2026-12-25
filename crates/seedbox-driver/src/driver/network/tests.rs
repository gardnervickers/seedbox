use super::*;

fn mac(n: u8) -> MacAddress {
    MacAddress::new([2, 0, 0, 0, 0, n]).unwrap()
}
fn frame(to: [u8; 6], tag: u8) -> Vec<u8> {
    let mut bytes = to.to_vec();
    bytes.extend_from_slice(&[2, 0, 0, 0, 0, 0, 0x88, 0xb5, tag]);
    bytes
}
fn interface(n: u8) -> NetworkInterface {
    NetworkInterface::new(mac(n), std::net::Ipv4Addr::new(10, 0, 0, n), 16).unwrap()
}
fn network(config: NetworkConfig, attached: &[bool]) -> Network {
    let mut network = Network::new(config);
    for (index, &on) in attached.iter().enumerate() {
        network.admit(
            MachineId(index),
            &format!("m{index}"),
            index as u64 + 7,
            on.then(|| interface(index as u8 + 1)).as_ref(),
        );
    }
    network
}
fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

#[test]
fn configuration_bounds_match_legacy_link_policy() {
    use InvalidNetworkConfig::*;
    assert_eq!(NetworkConfig::new(ms(0), ms(0), 0), Err(ZeroLatency));
    assert_eq!(
        NetworkConfig::new(ms(1), ms(1), 0),
        Err(JitterNotBelowLatency)
    );
    let hour = Duration::from_secs(3600);
    assert!(NetworkConfig::new(hour, Duration::ZERO, 0).is_ok());
    assert_eq!(
        NetworkConfig::new(hour, Duration::from_nanos(1), 0),
        Err(DelayTooLong)
    );
    assert_eq!(
        NetworkConfig::new(Duration::MAX, Duration::ZERO, 0),
        Err(DelayTooLong)
    );
    assert_eq!(
        NetworkConfig::new(ms(1), ms(0), 1_000_001),
        Err(LossAboveCertain)
    );
    let config = NetworkConfig::new(ms(2), ms(1), 1_000_000).unwrap();
    assert_eq!(
        (config.latency(), config.jitter(), config.loss_ppm()),
        (ms(2), ms(1), 1_000_000)
    );
    assert_eq!(
        NetworkConfig::default(),
        NetworkConfig::new(ms(1), ms(0), 0).unwrap()
    );
}

#[test]
fn broadcast_unicast_and_unroutable_candidates_follow_legacy_rules() {
    let mut net = network(NetworkConfig::default(), &[true, false, true, true]);
    net.route(MachineId(0), 0, &frame([0xff; 6], 1)).unwrap();
    net.route(MachineId(0), 0, &frame(mac(4).octets(), 2))
        .unwrap();
    // Unattached owner, self, unknown and other group addresses reach nobody.
    for to in [
        mac(2).octets(),
        mac(1).octets(),
        [2, 9, 9, 9, 9, 9],
        [1, 0, 0x5e, 0, 0, 1],
    ] {
        net.route(MachineId(0), 0, &frame(to, 3)).unwrap();
    }
    let flights: Vec<_> = net
        .in_flight()
        .into_iter()
        .map(|(at, from, to, bytes)| (at, from, to, bytes[14]))
        .collect();
    // Same-arrival order: sender, sender sequence, receiver; strict pair FIFO.
    assert_eq!(
        flights,
        [
            (1_000_000, MachineId(0), MachineId(2), 1),
            (1_000_000, MachineId(0), MachineId(3), 1),
            (1_000_001, MachineId(0), MachineId(3), 2),
        ]
    );
}

#[test]
fn delivery_is_exact_and_due_frames_leave_in_key_order() {
    let mut net = network(NetworkConfig::default(), &[true, true, true]);
    net.route(MachineId(2), 5, &frame(mac(1).octets(), 1))
        .unwrap();
    net.route(MachineId(1), 5, &frame(mac(1).octets(), 2))
        .unwrap();
    assert_eq!(net.next_arrival(), Some(1_000_005));
    assert!(net.take_due(1_000_004).is_empty());
    let due = net.take_due(1_000_005);
    assert_eq!(
        due.iter().map(|d| (d.to, d.bytes[14])).collect::<Vec<_>>(),
        [(MachineId(0), 2), (MachineId(0), 1)]
    );
    assert!(net.is_idle());
}

#[test]
fn disabled_policies_draw_nothing_and_enabled_streams_are_independent() {
    let mut quiet = network(NetworkConfig::default(), &[true, true]);
    quiet
        .route(MachineId(0), 0, &frame(mac(2).octets(), 0))
        .unwrap();
    let untouched = network(NetworkConfig::default(), &[true, true]);
    // The pair exists, but neither stream advanced from a fresh derivation.
    let fresh = {
        let mut probe = untouched.clone();
        probe.pairs.insert(
            (MachineId(0), MachineId(1)),
            Pair {
                loss: SeededRng::derived(pair_seed(7, "m1"), RngDomain::NetworkLoss),
                jitter: SeededRng::derived(pair_seed(7, "m1"), RngDomain::NetworkJitter),
                last: None,
                ..Pair::new(pair_seed(7, "m1"))
            },
        );
        probe.pair_cursor(MachineId(0), MachineId(1))
    };
    assert_eq!(quiet.pair_cursor(MachineId(0), MachineId(1)), fresh);

    let config = NetworkConfig::new(ms(1), Duration::from_nanos(999), 500_000).unwrap();
    let mut a = network(config, &[true, true, true]);
    let mut b = network(config, &[true, true, true]);
    // Traffic on another pair never shifts this pair's draws.
    for tag in 0..50 {
        b.route(MachineId(0), 0, &frame(mac(3).octets(), tag))
            .unwrap();
    }
    for tag in 0..50 {
        a.route(MachineId(0), u64::from(tag), &frame(mac(2).octets(), tag))
            .unwrap();
        b.route(MachineId(0), u64::from(tag), &frame(mac(2).octets(), tag))
            .unwrap();
    }
    let pair = |n: &Network| {
        n.in_flight()
            .into_iter()
            .filter(|f| f.2 == MachineId(1))
            .collect::<Vec<_>>()
    };
    assert_eq!(pair(&a), pair(&b));
    let delivered = pair(&a);
    // Seeded loss drops some but not all; jitter stays within 0..=999.
    assert!(!delivered.is_empty() && delivered.len() < 50);
    for (arrival, ..) in &delivered {
        assert!((1_000_000..=1_001_100).contains(arrival));
    }
    assert!(delivered.windows(2).all(|w| w[0].0 < w[1].0));
    // Loss and jitter streams of one pair never share bytes.
    let seed = pair_seed(7, "m1");
    let mut loss = SeededRng::derived(seed, RngDomain::NetworkLoss);
    let mut jitter = SeededRng::derived(seed, RngDomain::NetworkJitter);
    assert_ne!(loss.next_u64(), jitter.next_u64());
    assert_ne!(pair_seed(7, "m1"), pair_seed(7, "m2"));
    assert_ne!(pair_seed(7, "m1"), pair_seed(8, "m1"));
}

#[test]
fn certain_loss_drops_every_candidate() {
    let config = NetworkConfig::new(ms(1), ms(0), 1_000_000).unwrap();
    let mut net = network(config, &[true, true]);
    for tag in 0..20 {
        net.route(MachineId(0), 0, &frame([0xff; 6], tag)).unwrap();
    }
    assert!(net.is_idle());
}

#[test]
fn unrepresentable_arrivals_fail_without_scheduling() {
    let mut net = network(NetworkConfig::default(), &[true, true]);
    assert_eq!(
        net.route(MachineId(0), u64::MAX - 999_999, &frame(mac(2).octets(), 0)),
        Err(RouteError::ArrivalOverflow)
    );
    assert!(net.is_idle());
    // The pair FIFO successor of the last representable nanosecond overflows too.
    let mut net = network(NetworkConfig::default(), &[true, true]);
    net.route(
        MachineId(0),
        u64::MAX - 1_000_000,
        &frame(mac(2).octets(), 0),
    )
    .unwrap();
    assert_eq!(net.next_arrival(), Some(u64::MAX));
    assert_eq!(
        net.route(
            MachineId(0),
            u64::MAX - 1_000_000,
            &frame(mac(2).octets(), 1)
        ),
        Err(RouteError::ArrivalOverflow)
    );
}

/// An arrival before the time its receiver has already reached is a
/// scheduler bug, never a fate: routing fails.
#[test]
fn an_arrival_before_its_receiver_reached_fails_routing() {
    let mut net = network(NetworkConfig::default(), &[true, true]);
    let reached = |to: MachineId| if to == MachineId(1) { 1_000_001 } else { 0 };
    assert_eq!(
        net.route_at(
            Position {
                at: Timestamp::from_nanos(0),
                boundary_index: 0,
                completed_quanta: 0,
            },
            MachineId(0),
            0,
            &frame(mac(2).octets(), 0),
            &reached,
            &mut FrameObservations::default(),
        ),
        Err(RouteError::BeforeReceiver {
            to: MachineId(1),
            at: 1_000_000
        })
    );
}

#[test]
fn an_exhausted_sender_sequence_fails_without_scheduling() {
    let mut net = network(NetworkConfig::default(), &[true, true, true]);
    net.set_sequence(MachineId(0), u64::MAX - 1);
    // The last representable sequence orders one more candidate.
    net.route(MachineId(0), 0, &frame(mac(2).octets(), 0))
        .unwrap();
    assert_eq!(
        net.route(MachineId(0), 0, &frame(mac(3).octets(), 1)),
        Err(RouteError::SequenceOverflow)
    );
    assert_eq!(net.in_flight().len(), 1);
    // Other senders keep their own sequences.
    net.route(MachineId(1), 0, &frame(mac(3).octets(), 2))
        .unwrap();
}

/// The next loss and jitter draws of a fresh pair stream after `draws` each.
fn fresh(from_seed: u64, to: &str, draws: [usize; 2]) -> [u64; 2] {
    let seed = pair_seed(from_seed, to);
    let mut loss = SeededRng::derived(seed, RngDomain::NetworkLoss);
    let mut jitter = SeededRng::derived(seed, RngDomain::NetworkJitter);
    for _ in 0..draws[0] {
        loss.next_u64();
    }
    for _ in 0..draws[1] {
        jitter.next_u64();
    }
    [loss.next_u64(), jitter.next_u64()]
}

#[test]
fn each_policy_draws_only_its_own_stream_and_lost_frames_still_draw_jitter() {
    let route = |config, frames| {
        let mut net = network(config, &[true, true]);
        for tag in 0..frames {
            net.route(MachineId(0), 0, &frame(mac(2).octets(), tag))
                .unwrap();
        }
        (
            net.pair_cursor(MachineId(0), MachineId(1)).unwrap(),
            net.in_flight().len(),
        )
    };
    let loss_only = NetworkConfig::new(ms(1), ms(0), 500_000).unwrap();
    assert_eq!(route(loss_only, 8).0, fresh(7, "m1", [8, 0]));
    let jitter_only = NetworkConfig::new(ms(1), Duration::from_nanos(10), 0).unwrap();
    assert_eq!(route(jitter_only, 8), (fresh(7, "m1", [0, 8]), 8));
    // Every candidate is lost, yet each consumes its jitter draw.
    let all_lost = NetworkConfig::new(ms(1), Duration::from_nanos(10), 1_000_000).unwrap();
    assert_eq!(route(all_lost, 8), (fresh(7, "m1", [8, 8]), 0));
}

/// An Ethernet, IPv4 and TCP header with the given ports and no payload.
fn tcp_frame(from_port: u16, to_port: u16, flags: u8) -> Vec<u8> {
    let mut bytes = vec![0; 54];
    bytes[12..14].copy_from_slice(&[0x08, 0x00]);
    bytes[14] = 0x45;
    bytes[23] = WireCoverage::TCP;
    bytes[34..36].copy_from_slice(&from_port.to_be_bytes());
    bytes[36..38].copy_from_slice(&to_port.to_be_bytes());
    bytes[46] = 0x50;
    bytes[47] = flags;
    bytes
}

const SYN: u8 = WireCoverage::SYN;
const ACK: u8 = WireCoverage::ACK;
const FIN: u8 = WireCoverage::FIN;
const RST: u8 = WireCoverage::RST;

/// A client's connection to a service: two machines and their ports.
#[derive(Clone, Copy)]
struct Connection {
    client: (usize, u16),
    server: (usize, u16),
}

impl Connection {
    /// Observe each `(from the client, flags)` frame in turn.
    fn send(self, coverage: &mut WireCoverage, frames: &[(bool, u8)]) {
        for &(from_client, flags) in frames {
            let (from, to) = if from_client {
                (self.client, self.server)
            } else {
                (self.server, self.client)
            };
            coverage.observe(
                MachineId(from.0),
                MachineId(to.0),
                &tcp_frame(from.1, to.1, flags),
            );
        }
    }
}

const HANDSHAKE: [(bool, u8); 3] = [(true, SYN), (false, SYN | ACK), (true, ACK)];
const CLOSE: [(bool, u8); 3] = [(true, FIN | ACK), (false, FIN | ACK), (true, ACK)];

/// The ports of a connection from machine 1 to machine 2.
fn connection(client_port: u16, service_port: u16) -> Connection {
    Connection {
        client: (1, client_port),
        server: (2, service_port),
    }
}

#[test]
fn a_connection_from_another_client_port_covers_no_new_wire_edge() {
    // Services listen below, among and above the client ports.
    for service in [9000, 45_000, 61_000] {
        let mut coverage = WireCoverage::default();
        connection(40_001, service).send(&mut coverage, &HANDSHAKE);
        let edges = coverage.edges.clone();
        for client in [40_002, 51_234] {
            connection(client, service).send(&mut coverage, &HANDSHAKE);
        }
        assert!(edges.keys().eq(coverage.edges.keys()), "service {service}");
    }
}

#[test]
fn interleaving_connections_covers_no_new_wire_edge() {
    let first = connection(40_001, 9000);
    // Between the same machines and service, and between two others.
    let other = Connection {
        client: (3, 40_001),
        server: (4, 9000),
    };
    for second in [connection(40_002, 9000), other] {
        let mut apart = WireCoverage::default();
        first.send(&mut apart, &HANDSHAKE);
        second.send(&mut apart, &HANDSHAKE);
        let mut mixed = WireCoverage::default();
        for frame in HANDSHAKE {
            first.send(&mut mixed, &[frame]);
            second.send(&mut mixed, &[frame]);
        }
        assert_eq!(apart.edges, mixed.edges);
    }
}

#[test]
fn an_unusual_reply_covers_a_new_wire_edge() {
    let mut coverage = WireCoverage::default();
    connection(40_001, 9000).send(&mut coverage, &HANDSHAKE);
    let edges = coverage.edges.len();
    connection(40_001, 9000).send(&mut coverage, &[(false, RST)]);
    assert_eq!(coverage.edges.len(), edges + 1);
}

#[test]
fn a_closed_connection_is_forgotten() {
    let mut coverage = WireCoverage::default();
    let (closed, reset) = (connection(40_001, 9000), connection(40_002, 9000));
    for connection in [closed, reset] {
        connection.send(&mut coverage, &HANDSHAKE);
    }
    assert_eq!(coverage.flows.len(), 2);
    closed.send(&mut coverage, &CLOSE);
    reset.send(&mut coverage, &[(false, RST)]);
    assert!(coverage.flows.is_empty());
    // A frame that arrives afterwards brings neither back.
    closed.send(&mut coverage, &[(false, ACK)]);
    assert!(coverage.flows.is_empty());
}

#[test]
fn reusing_the_ports_of_a_connection_whose_close_was_lost_covers_no_new_wire_edge() {
    let mut coverage = WireCoverage::default();
    connection(40_001, 9000).send(&mut coverage, &HANDSHAKE);
    let edges = coverage.edges.len();
    connection(40_001, 9000).send(&mut coverage, &HANDSHAKE);
    assert_eq!(coverage.edges.len(), edges);
    // A SYN sent twice is something else.
    connection(40_002, 9000).send(&mut coverage, &[(true, SYN), (true, SYN)]);
    assert_eq!(coverage.edges.len(), edges + 1);
}

#[test]
fn a_datagrams_later_fragments_are_not_read_for_ports() {
    // Their first bytes are the datagram's data, which can be anything.
    let fragment = |data: u16| {
        let mut frame = tcp_frame(data, data, 0);
        frame[20..22].copy_from_slice(&185u16.to_be_bytes());
        frame[23] = WireCoverage::UDP;
        frame
    };
    let mut coverage = WireCoverage::default();
    for data in [1, 2, 3] {
        coverage.observe(MachineId(1), MachineId(2), &fragment(data));
    }
    // The first, and one after another.
    assert_eq!((coverage.flows.len(), coverage.edges.len()), (1, 2));
}
