use super::*;

fn at(word: u32) -> Instruction {
    let decoded = decode(0x1234, &word.to_le_bytes()).unwrap();
    assert_eq!(decoded.word, word);
    decoded
}

// Standalone assembler words, independent of the translator's encoders.
#[test]
fn branches_addresses_and_traps_have_explicit_actions() {
    use Relative::*;
    for (w, kind, target) in [
        (0x17ff_fffe, Jump, 0x122c),
        (0x9400_0003, Call, 0x1240),
        (0x54ff_f800, Condition, 0x1134),
        (0x35ff_fff2, Compare, 0x1230),
        (0xb620_0144, TestBit, 0x125c),
        (0x371f_ff02, TestBit, 0x1214),
        (0x70ff_ffde, Adr, 0x122f),
        (0xf0ff_ffe6, Adrp, 0),
        (0x58ff_ff67, Literal, 0x1220),
        (0x9800_0046, Literal, 0x123c),
    ] {
        assert_eq!(at(w).op, Op::Relative(kind, target), "{w:#x}");
    }
    assert!(at(0x54ff_f800).reads_nzcv);
    assert_eq!(at(0x35ff_fff2).reads, 1 << 18);
    assert_eq!(at(0x9400_0003).writes, 1 << 30);
    assert_eq!(at(0x58ff_ff67).memory, Memory::Load(8));
    assert_eq!(at(0x9800_0046).memory, Memory::Load(4));
    assert_eq!(at(0xd61f_0000).op, Op::Indirect(Indirect::Jump, 0));
    let call = at(0xd63f_03c0); // BLR X30 reads the old link before overwriting it
    assert_eq!(call.op, Op::Indirect(Indirect::Call, 30));
    assert_eq!((call.reads, call.writes), (1 << 30, 1 << 30));
    assert_eq!(at(0xd65f_0140).op, Op::Indirect(Indirect::Return, 10));
    assert_eq!(at(0xd400_0541).op, Op::Svc(42));
    assert_eq!(at(0xd420_a200).op, Op::Brk(0x510));
}

#[test]
fn distinguish_stack_zero_flags_and_writeback() {
    use Memory::*;
    for (word, reads, writes, flags, access) in [
        (0x9100_27f2, 1 << 31, 1 << 18, false, None), // ADD X18, SP, #9
        (0x7100_209f, 1 << 4, 0, true, None),         // CMP W4, #8
        (0x9100_001f, 1, 1 << 31, false, None),       // MOV SP, X0
        (0x8b03_1022, 10, 4, false, None),            // ADD X2, X1, X3, LSL #4
        (0x72a1_eb27, 128, 128, false, None),         // MOVK W7
        (0xaa1e_03f3, 1 << 30, 1 << 19, false, None), // MOV X19, X30
        (0xf800_8543, 0x408, 0x400, false, Store(8)), // STR X3,[X10],#8
        (0x3940_17e9, 1 << 31, 512, false, Load(1)),  // LDRB W9,[SP,#5]
        (0xb89f_0cb3, 32, 32 | (1 << 19), false, Load(4)), // LDRSW X19,[X5,#-16]!
        (0xf81f_0011, 1 | (1 << 17), 0, false, Store(8)), // STUR X17,[X0,#-16]
        (0x7840_254c, 1024, 5120, false, Load(2)),    // LDRH W12,[X10],#2
        (0xd503_201f, 0, 0, false, None),             // NOP
    ] {
        let i = at(word);
        assert_eq!(i.op, Op::Copy);
        assert_eq!(
            (i.reads, i.writes, i.writes_nzcv, i.memory),
            (reads, writes, flags, access),
            "{word:#x}"
        );
    }
}

#[test]
fn reject_partial_unaligned_and_unknown_inputs() {
    let nop = 0xd503_201fu32.to_le_bytes();
    for n in 0..4 {
        assert_eq!(decode(4092, &nop[..n]), Err(Error::Truncated));
    }
    assert_eq!(decode(4092, &nop).unwrap().op, Op::Copy);
    assert_eq!(decode(4094, &nop), Err(Error::Unaligned));
    for word in [
        0u32,
        0xffff_ffff,
        0xd503_207f,
        0xd53b_e040, // UDF, WFI, counter
        0xc85f_7c00,
        0xc800_7c01,
        0xd503_3f5f, // LDXR, STXR, CLREX
        0x0bc0_0000,
        0x0a00_8000,
        0x52c0_0000,
        0x3280_0000, // invalid shifts/opc
        0x5400_0010,
        0xd61f_0001,
        0xd400_0002, // BC.cond, malformed BR, HVC
        0xf840_8400,
        0xf800_0c00, // load/store writeback overlapping Rt
        0xf880_0000,
        0xb9c0_0000,
        0xf980_0000,
        0x9c00_0000, // prefetch, reserved, SIMD
    ] {
        assert_eq!(
            decode(0, &word.to_le_bytes()),
            Err(Error::Unsupported(word)),
            "unexpectedly accepted {word:#x}"
        );
    }
}

#[test]
fn pc_relative_limits_sign_extend_before_scaling() {
    let pc = 1u64 << 32;
    for (w, expected) in [
        (0x1600_0000u32, pc - (1 << 27)),
        (0x15ff_ffff, pc + (1 << 27) - 4),
        (0x5480_0000, pc - (1 << 20)),
        (0x547f_ffe0, pc + (1 << 20) - 4),
        (0x3604_0000, pc - (1 << 15)),
        (0x3603_ffe0, pc + (1 << 15) - 4),
        (0x9080_0000, 0),
        (0xf07f_ffe0, pc + (1 << 32) - 4096),
    ] {
        let Op::Relative(_, address) = decode(pc, &w.to_le_bytes()).unwrap().op else {
            panic!("not a relative instruction");
        };
        assert_eq!(address, expected, "{w:#x}");
    }
    for (base, word) in [(0, 0x17ff_ffffu32), (u64::MAX - 3, 0x1400_0001)] {
        assert_eq!(
            decode(base, &word.to_le_bytes()),
            Err(Error::AddressOverflow)
        );
    }
}
