//! Required causal handoff is one ordered drain.
use super::*;
use crate::driver::fixture::owned::*;

fn policy(driver: &mut Driver<Mock>) -> Vec<u8> {
    let mut bytes = Vec::new();
    driver
        .with_barrier(|barrier| {
            barrier.write_policy_evidence(&mut bytes).unwrap();
            Ok(())
        })
        .unwrap();
    bytes
}

#[test]
fn same_turn_admit_reject_and_continuation_share_one_drain() {
    let mut driver = build_network(
        vec![spec(0, true, vec![]), spec(1, true, vec![])],
        vec![],
        true,
        false,
    );
    driver
        .schedule(
            at(10),
            key("admit"),
            Action::Pause(Target::Machine(MachineId(1))),
        )
        .unwrap();
    driver
        .schedule(
            at(10),
            key("reject"),
            Action::Heal(HealTarget::Input(key("absent"))),
        )
        .unwrap();
    // Retain the required handoff until one drain.
    for _ in 0..1000 {
        if driver.now() >= at(40) {
            break;
        }
        driver.step(at(40)).unwrap();
    }
    assert_eq!(driver.now(), at(40));
    let batch = driver.drain_observations();
    let ordered: Vec<_> = batch
        .events
        .iter()
        .filter_map(|event| match &event.kind {
            EventKind::FaultAdmitted(record) => Some(("admitted", record.requested_at)),
            EventKind::InputRejected { .. } => Some(("rejected", event.at)),
            _ => None,
        })
        .collect();
    assert_eq!(ordered, [("admitted", at(10)), ("rejected", at(10))]);
    let checkpoint = driver.checkpoint().unwrap();
    let mut restored = restore(&checkpoint);
    advance(&mut driver, 80);
    advance(&mut restored, 80);
    assert_eq!(policy(&mut restored), policy(&mut driver));
    assert_eq!(states(&restored), states(&driver));
}

#[test]
fn a_frames_data_is_what_follows_its_own_headers() {
    let frame = |protocol: u8, fragment: u16, header: &[u8], data: &[u8]| {
        let mut frame = vec![0; 12];
        frame.extend([8, 0, 0x45, 0]);
        let total = 20 + header.len() + data.len();
        frame.extend((total as u16).to_be_bytes());
        frame.extend([0, 0]);
        frame.extend(fragment.to_be_bytes());
        frame.extend([64, protocol]);
        frame.extend([0; 10]);
        frame.extend(header);
        frame.extend(data);
        frame
    };
    // With twelve bytes of options.
    let mut tcp = [0; 32];
    tcp[12] = 8 << 4;
    let sent = frame(6, 0, &tcp, b"GET / HTTP/1.1");
    assert_eq!(transport_data(&sent), Some(&b"GET / HTTP/1.1"[..]));
    let mut padded = frame(6, 0, &tcp, b"");
    padded.extend([0; 6]);
    assert_eq!(transport_data(&padded), Some(&b""[..]));
    assert_eq!(
        transport_data(&frame(17, 0, &[0; 8], b"dns")),
        Some(&b"dns"[..])
    );
    // A later fragment has no header to skip, and a cut one no data to find.
    assert_eq!(transport_data(&frame(17, 9, &[0; 8], b"dns")), None);
    for length in 0..sent.len() {
        assert_eq!(transport_data(&sent[..length]), None);
    }

    let mut kept = FrameObservations::default();
    let long = frame(17, 0, &[0; 8], &[7; 900]);
    assert!(kept.head(&long).is_empty(), "nobody asked");
    kept.set_capacity(1);
    assert_eq!(kept.head(&long), [7; FRAME_HEAD]);
}
