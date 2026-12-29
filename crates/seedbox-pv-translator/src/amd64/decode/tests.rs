use super::*;

fn check(bytes: &[u8], effect: Op) {
    for i in 0..bytes.len() {
        assert_eq!(
            decode(&bytes[..i]),
            Err(Error::Truncated),
            "{bytes:x?} at {i}"
        );
    }
    let mut following = [0xcc; 16];
    following[..bytes.len()].copy_from_slice(bytes);
    let inst = decode(&following).unwrap();
    assert_eq!(inst.bytes, bytes);
    assert_eq!(inst.op, effect);
}

#[test]
fn only_request_the_page_containing_the_last_required_byte() {
    for bytes in [
        &[0x90][..],
        &[0xf3, 0x0f, 0x1e, 0xfa],
        &[0x66, 0x66, 0x2e, 0x0f, 0x1f, 0x84, 0x00, 0, 0, 0, 0],
        &[0x48, 0xb9, 1, 2, 3, 4, 5, 6, 7, 8],
        &[0x67, 0x48, 0xa1, 0, 0, 0, 0],
        &[0x66, 0xf7, 0x05, 1, 2, 3, 4, 5, 6],
        &[0xf0, 0x48, 0x0f, 0xb1, 0x0d, 0, 0, 0, 0],
        &[0x64, 0x48, 0x8b, 0x04, 0x25, 0x28, 0, 0, 0],
        &[0x48, 0xc7, 0x44, 0x24, 4, 1, 2, 3, 4],
        &[0xc5, 0xf8, 0x77],
        &[0xc4, 0xe2, 0x7d, 0x18, 0x05, 1, 2, 3, 4],
        &[0xc4, 0xe3, 0x79, 0x0f, 0x05, 1, 2, 3, 4, 0xff],
        &[0x62, 0xf1, 0xfd, 0x48, 0x6f, 0x44, 0x24, 1],
        &[0x0f, 0x3a, 0x0f, 0xe8, 3],
        &[0x66, 0x0f, 0x78, 0xc0, 1, 2],
    ] {
        check(bytes, Op::Copy);
    }
    let mut max = [0x66; 15];
    max[14] = 0x90;
    check(&max, Op::Copy);
    assert_eq!(decode(&[0x66; 15]), Err(Error::TooLong));
    max[14] = 0x0f;
    assert_eq!(decode(&max), Err(Error::TooLong));
}

#[test]
fn addressing_lengths_cover_every_modrm_and_sib() {
    for address in [0x67, 0x64] {
        for m in 0u8..=255 {
            for sib in 0u8..=255 {
                let mut bytes = [address, 0x4f, 0x8b, m, sib, 0, 0, 0, 0];
                let extra = m & 0xc7;
                let indexed = m >> 6 != 3 && m & 7 == 4;
                let disp = match m >> 6 {
                    0 if extra == 5 || indexed && sib & 7 == 5 => 4,
                    1 => 1,
                    2 => 4,
                    _ => 0,
                };
                let len = 4 + usize::from(indexed) + disp;
                bytes[len..].fill(0xcc);
                let inst = decode(&bytes).unwrap();
                assert_eq!(inst.bytes.len(), len);
                assert_eq!(inst.relative(), extra == 5);
                assert_eq!(inst.address32, address == 0x67);
            }
        }
    }
}

#[test]
fn transfer_operand_sizes_are_independent_of_stack_and_address_sizes() {
    check(&[0x75, 0x80], Op::Condition(5, -128));
    check(&[0x0f, 0x8e, 0xfe, 0xff, 0xff, 0xff], Op::Condition(14, -2));
    check(&[0xe8, 0xfe, 0xff, 0xff, 0xff], Op::Call(-2));
    check(&[0x67, 0xe3, 0x80], Op::Loop(0xe3, -128));
    check(&[0xff, 0x54, 0x24, 0x08], Op::Indirect { call: true });
    check(&[0x41, 0xff, 0xe2], Op::Indirect { call: false });
    check(&[0xf3, 0xc3], Op::Return(0));
    check(&[0xc2, 0x34, 0x12], Op::Return(0x1234));
    check(&[0x0f, 5], Op::Syscall);
    check(&[0xcd, 3], Op::Breakpoint);
    check(&[0xf0, 0x0f, 5], Op::Invalid);
    // These fault on the processor and kernel the guest actually has, so
    // they are copied and the fault is reported at the original PC: vector
    // 0x80 has no gate, SYSENTER_CS is invalid, and SYSEXIT and SYSRET are
    // ring-0 instructions.
    for copied in [
        &[0xcd, 0x80][..],
        &[0x0f, 0x34],
        &[0x0f, 0x35],
        &[0x0f, 0x07],
    ] {
        check(copied, Op::Copy);
    }
    // REX.W wins over the operand-size prefix, but only next to the opcode.
    for whole in [&[0x48, 0xcf][..], &[0x66, 0x4f, 0xcf], &[0xf3, 0x48, 0xcf]] {
        check(whole, Op::InterruptReturn);
    }
    check(&[0xf0, 0x48, 0xcf], Op::Invalid);
    // A far transfer still has no model: its destination selector is
    // outside the translation model entirely. Nor has an IRET that
    // truncates RIP and RSP.
    for far in [
        &[0xff, 0x1c, 0x24][..],
        &[0xff, 0x2c, 0x24],
        &[0xca, 0x34, 0x12],
        &[0xcb],
        &[0x48, 0xcb],
        &[0xcf],
        &[0x66, 0xcf],
        &[0x48, 0x66, 0xcf],
        &[0x47, 0xcf],
    ] {
        assert_eq!(decode(far), Err(Error::Unsupported), "{far:x?}");
    }
}

/// An instruction belonging to a feature the guest is not offered must
/// raise #UD where it stands instead of ending the thread group.
#[test]
fn absent_feature_encodings_take_the_faulting_form() {
    // AMD XOP. Only the escape byte and its map selector are consumed: the
    // faulting form ends the slot, so the operands are never reached.
    for selector in [0x2d, 0x48, 0xc8, 0xe8, 0xe9, 0xea, 0xff] {
        check(&[0x8f, selector], Op::Invalid);
        assert!(!decode(&[0x8f, selector]).unwrap().relative());
    }
    // MOV to/from control and debug registers ignores ModRM.mod and never
    // carries a RIP-relative displacement, even when ModRM & 0xc7 == 5.
    for op in 0x20u8..=0x23 {
        for m in [0x05u8, 0x0d, 0x35, 0xc5] {
            let bytes = [0x0f, op, m];
            check(&bytes, Op::Copy);
            assert!(!decode(&bytes).unwrap().relative(), "{bytes:x?}");
        }
    }
    // POP with the same escape byte keeps its ModRM and displacement.
    check(&[0x8f, 0xc0], Op::Copy);
    check(&[0x8f, 0x45, 0x08], Op::Copy);
    check(&[0x8f, 0x04, 0x25, 1, 2, 3, 4], Op::Copy);
    // Transactional memory: all four forms, including the 16-bit fallback
    // displacement and the REX.W override of the operand-size prefix.
    check(&[0xc6, 0xf8, 0x11], Op::Invalid);
    check(&[0xc7, 0xf8, 1, 2, 3, 4], Op::Invalid);
    check(&[0x66, 0xc7, 0xf8, 1, 2], Op::Invalid);
    check(&[0x66, 0x48, 0xc7, 0xf8, 1, 2, 3, 4], Op::Invalid);
    check(&[0x48, 0xc7, 0xf8, 1, 2, 3, 4], Op::Invalid);
    check(&[0x0f, 0x01, 0xd5], Op::Invalid);
    check(&[0x0f, 0x01, 0xd6], Op::Invalid);
    // The same opcodes with any other ModRM are ordinary stores.
    check(&[0xc6, 0x00, 0x11], Op::Copy);
    check(&[0xc7, 0x00, 1, 2, 3, 4], Op::Copy);
    check(&[0x66, 0xc7, 0x00, 1, 2], Op::Copy);
}

#[test]
fn distinguish_entropy_timestamp_and_string_forms() {
    for group in [0xf0, 0xf8] {
        for r in 0..16 {
            for (prefix, wide, width) in [(0x66, 0, 2), (0x2e, 0, 4), (0x66, 8, 8)] {
                check(
                    &[prefix, 0x40 | wide | (r >> 3), 0x0f, 0xc7, group | (r & 7)],
                    Op::Random { register: r, width },
                );
            }
        }
    }
    check(
        &[0x49, 0x66, 0x0f, 0xc7, 0xf0],
        Op::Random {
            register: 0,
            width: 2,
        },
    );
    check(&[0x0f, 0xc7, 0x30], Op::Copy);
    check(&[0xf3, 0x0f, 0xc7, 0xf8], Op::ProcessorId { register: 0 });
    check(
        &[0x66, 0xf3, 0x0f, 0xc7, 0xf8],
        Op::ProcessorId { register: 0 },
    );
    check(
        &[0xf3, 0x66, 0x0f, 0xc7, 0xf8],
        Op::ProcessorId { register: 0 },
    );
    check(
        &[0xf3, 0x49, 0x0f, 0xc7, 0xff],
        Op::ProcessorId { register: 15 },
    );
    for invalid in [
        &[0xf3, 0x0f, 0xc7, 0xf0][..],
        &[0xf2, 0x0f, 0xc7, 0xf0],
        &[0xf2, 0x0f, 0xc7, 0xf8],
    ] {
        check(invalid, Op::Invalid);
    }
    check(&[0x0f, 0x01, 0xfd], Op::Invalid);
    check(&[0x0f, 0x33], Op::Copy);
    for op in [0xc8, 0xc9] {
        check(&[0x0f, 0x01, op], Op::Copy);
    }
    for op in [0xfa, 0xfb] {
        check(&[0x0f, 0x01, op], Op::MonitorHint);
    }
    for prefix in [0xf2, 0xf3, 0x66] {
        check(&[prefix, 0x0f, 0xae, 0xf1], Op::Invalid);
    }
    check(&[0x0f, 0x01, 0xf9], Op::Timestamp { auxiliary: true });
    check(&[0x0f, 0x31], Op::Timestamp { auxiliary: false });
    check(
        &[0xf2, 0xae],
        Op::Repeat {
            compare: true,
            equal: false,
        },
    );
    check(
        &[0xf3, 0x48, 0xa5],
        Op::Repeat {
            compare: false,
            equal: true,
        },
    );
    check(&[0xf3, 0x90], Op::Copy);
}

#[test]
fn evex_map5_fp16_compare_takes_an_immediate() {
    // vcmpph k0, zmm0, zmm1, 0
    let vcmpph = [0x62, 0xf5, 0x7c, 0x48, 0xc2, 0xc1, 0x00];
    check(&vcmpph, Op::Copy);
    assert!(!decode(&vcmpph).unwrap().relative());

    // vcmpsh k0, xmm0, word ptr [rip + 0x04030201], 7
    let vcmpsh = [
        0x62, 0xf5, 0x7e, 0x08, 0xc2, 0x05, 0x01, 0x02, 0x03, 0x04, 0x07,
    ];
    check(&vcmpsh, Op::Copy);
    let inst = decode(&vcmpsh).unwrap();
    assert_eq!(inst.bytes.len(), 11);
    assert!(inst.relative());

    // Other EVEX map 5 opcodes (e.g. vaddph zmm0, zmm0, zmm1) have no immediate.
    let vaddph = [0x62, 0xf5, 0x7c, 0x48, 0x58, 0xc1];
    check(&vaddph, Op::Copy);
    assert!(!decode(&vaddph).unwrap().relative());
}
