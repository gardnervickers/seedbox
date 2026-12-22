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
        (0x5400_002e, Jump, 0x1238), // B.AL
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
    assert!(!at(0x5400_002e).reads_nzcv);
    assert_eq!(at(0x35ff_fff2).reads, 1 << 18);
    assert_eq!(at(0x9400_0003).writes, 1 << 30);
    assert_eq!(at(0x58ff_ff67).memory, Memory::Load(8));
    assert_eq!(at(0x9800_0046).memory, Memory::Load(4));
    // A literal form has no base register: bits 9:5 carry its immediate, so
    // the rejected memory shape's base must not survive into the dependency.
    for (word, writes) in [
        (0x187f_ffffu32, 0), // LDR WZR, .-4; bits 9:5 are 31, not SP
        (0x1808_1041, 1 << 1),
        (0x1c08_1041, 0), // LDR S1, .+0x10208
        (0x9808_1041, 1 << 1),
        (0xd808_1041, 0), // literal PRFM
    ] {
        let i = at(word);
        assert_eq!((i.reads, i.writes), (0, writes), "{word:#x}");
    }
    assert_eq!(at(0xd61f_0000).op, Op::Indirect(Indirect::Jump, 0));
    let call = at(0xd63f_03c0); // BLR X30 reads the old link before overwriting it
    assert_eq!(call.op, Op::Indirect(Indirect::Call, 30));
    assert_eq!((call.reads, call.writes), (1 << 30, 1 << 30));
    assert_eq!(at(0xd65f_0140).op, Op::Indirect(Indirect::Return, 10));
    assert_eq!(at(0xd400_0541).op, Op::Svc(42));
    assert_eq!(at(0xd420_a200).op, Op::Brk(0x510));
}

#[test]
fn dcps_is_undefined_outside_debug_state_for_every_immediate() {
    for imm in 0..=u16::MAX {
        for el in 1..=3 {
            let word = 0xd4a0_0000 | (u32::from(imm) << 5) | el;
            let i = at(word);
            assert_eq!(i.op, Op::Undefined, "{word:#x}");
            assert_eq!((i.reads, i.writes, i.memory), (0, 0, Memory::None));
        }
    }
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
}

// An encoding the processor would execute, or whose behavior is
// IMPLEMENTATION DEFINED, must never be answered with a faked SIGILL.
#[test]
fn allocated_encodings_without_a_model_stay_fatal_and_name_their_family() {
    for (word, family) in [
        (0xc840_7c00u32, Family::Atomic), // LDXR with a status field
        (0xc800_0001, Family::Atomic),    // STXR with two data registers
        (0x0821_7c00, Family::Atomic),    // CASP with an odd pair
        (0xf820_d001, Family::Atomic),    // LS64 with an odd transfer base
        (0x3820_9000, Family::Atomic),    // atomic opcode above the modelled set
        (0xf840_8400, Family::Memory),    // LDR X0,[X0],#8 overwrites its base
        (0xf800_0c00, Family::Memory),    // STR writeback overlapping Rt
        (0xa8c1_0400, Family::Memory),    // LDP X0,X1,[X0],#16
        (0x0d41_8440, Family::Memory),    // FEAT_LRCPC3 LDAP1 reuses Rm here
        (0xed40_0000, Family::Memory),    // FEAT_LSUI puts LDTP at pair opc 11
        (0x7400_0000, Family::Unknown),   // FEAT_CMPBR holds this branch row
        (0xf400_0000, Family::Unknown),
        (0x9a02_2020, Family::Unknown), // FEAT_CPA ADDPT, in the carry row
        (0xda16_338d, Family::Unknown), // FEAT_CPA SUBPT
        (0x1901_0440, Family::Memory),  // CPYFP with no model for its prologue
        (0x1dc2_0420, Family::Memory),  // MTE SETGP (bit 26 set for SET)
        (0x19c2_c420, Family::Memory),  // unallocated MOPS SET op2[3:2] == 11
        (0xd518_0000, Family::System),  // MSR to a register Linux may emulate
        (0xd538_1000, Family::System),  // MRS outside the EL0 identification page
        (0xd50b_7020, Family::System),  // cache maintenance outside the EL0 set
        (0x9b40_0400, Family::Unpredictable), // SMULH with Ra not 31
        (0x9180_4010, Family::Unpredictable), // ADDG with a nonzero reserved field
        (0x11e0_0000, Family::Unpredictable), // minimum/maximum immediate opc
    ] {
        assert_eq!(
            decode(0, &word.to_le_bytes()),
            Err(Error::Unsupported(family)),
            "{word:#x}"
        );
    }
}

// Everything else the sub-decoders reject is unallocated, UNDEFINED at EL0,
// or an extension this kernel does not offer, so the guest must reproduce
// the processor's own undefined-instruction exception.
#[test]
fn unallocated_encodings_become_the_undefined_word() {
    for word in [
        0x0020_0000u32, // reserved group outside UDF
        0x0200_0000,    // top-level op1 0001
        0x0600_0000,    // top-level op1 0011
        0xffff_ffff,
        0x3e00_0000, // FP/SIMD rows with S set
        0x8e00_0000, // vector rows with bit 31 set
        0x9f00_0000, // three-source floating point with M set
        0xcf00_0000, // crypto rows outside 0xce
        0x9e62_2000, // 0x9e FCMP with M set
        0x1240_0400, // logical W with N set
        0x9240_fc00, // all-ones logical immediate
        0x9300_0000, // SBFM with N clear
        0x52c0_0000, // MOVZ W with hw above 1
        0x3280_0000, // 32-bit logical immediate with N set
        0x1200_f800, // all-ones element in a 32-bit logical immediate
        0x0b20_1400, // add extended register with imm3 above 4
        0x0bc0_0000, // add/subtract shifted register with shift 11
        0x0a00_8000, // logical shifted register, 32-bit with shift 32
        0x5ac0_2400, // data processing (1 source) opcode above ABS
        0x1ac0_1800, // data processing (2 source) reserved opcode
        0x1a80_0800, // conditional select with op2 bit 1 set
        0x5500_0010, // conditional branch with o1 set
        0x5600_0000, // conditional branch with the high op1 bit set
        0xd400_0002, // HVC at EL0
        0xd400_0003, // SMC at EL0
        0xd460_0000, // TCANCEL without FEAT_TME
        0xd4a0_0000, // reserved neighbours of DCPS1..3
        0xd4a0_0004,
        0xd61f_0001, // BR with a nonzero op4
        0xd69f_03e0, // ERET at EL0
        0xd6bf_03e0, // DRPS at EL0
        0xd700_0000, // unallocated branch-register opc
        0x8c00_0000, // SIMD structures with bit 31 set
        0x0c00_0c00, // undefined ST4 .1D (Q=0, size=3)
        0x0c20_0000, // SIMD structures with bit 21 set
        0x0d40_9400, // undefined LD1 single 64-bit with S=1
        0xdc00_0000, // reserved SIMD literal
        0x6840_0000, // LDPSW has no non-temporal form
        0xb9c0_0000, // LDR unsigned offset with size 10 and opc 11
        0xf8c0_0000, // LDUR with size 11 and opc 11
        0x7cc0_0400, // vector LDR post-index with opc 11 and a nonzero size
        0xf8e0_0800, // register offset with option bit 1 clear
        0x99c0_0000, // LDAPUR with size 10 and opc 11
    ] {
        let i = decode(0, &word.to_le_bytes()).unwrap_or_else(|e| panic!("{word:#x}: {e:?}"));
        assert_eq!(i.op, Op::Undefined, "{word:#x}");
        assert_eq!((i.reads, i.writes, i.memory), (0, 0, Memory::None));
    }
}

// Both sides of every mask the verdict table uses: the neighbouring
// encodings must keep translating or stay fatal.
#[test]
fn verdict_boundaries_leave_their_neighbours_alone() {
    for (word, op) in [
        (0x0430_5a10u32, Op::Undefined), // SVE, the group below op1 0011
        (0x1800_0000, Op::Relative(Relative::Literal, 0x1234)), // literal LDR W
        (0x9800_0000, Op::Relative(Relative::Literal, 0x1234)), // literal LDRSW
        (0xd800_0000, Op::Skip),         // literal PRFM, the integer half of opc 11
        (0xce00_0000, Op::Copy),         // crypto, the top byte below 0xcf
        (0x9e00_0000, Op::Copy),         // floating point to integer with M set
        (0x5e00_0000, Op::Copy),         // SIMD scalar, the row below 0x5f
        (0x1b00_0000, Op::Copy),         // MADD, in the three-source group kept fatal
        (0x9bc0_7c00, Op::Copy),         // UMULH with Ra 31
        (0xf940_0000, Op::Copy),         // LDR unsigned offset with size 11 and opc 01
        (0xf980_0000, Op::Copy),         // PRFM, the allocated size 11 opc 10
        (0xf880_0000, Op::Copy),         // PRFUM, its unscaled form
        (0xf860_6800, Op::Copy),         // register offset with option bit 1 set
        (0x9900_0000, Op::Copy),         // STLUR with size 10 and opc 00
        (0x2c40_0000, Op::Copy),         // vector LDNP with opc 00
        (0x6940_4000, Op::Copy),         // LDPSW with a signed offset
        (0x0c40_0000, Op::Copy),         // LD4 multiple structures
        (0xd503_201f, Op::Copy),         // HINT space, in the system row kept fatal
        (0xd65f_03c0, Op::Indirect(Indirect::Return, 30)),
    ] {
        assert_eq!(at(word).op, op, "{word:#x}");
    }
}

// The three classes partition the whole encoding space, every one of them
// is reachable, and the top-level rules agree with an independent reading
// of the group selector in bits 28:25.
#[test]
fn every_word_has_exactly_one_verdict() {
    // Mid-range, so no logical branch target can leave the address space.
    const PC: u64 = 1 << 40;
    let (mut copied, mut undefined, mut fatal) = (0u32, 0u32, 0u32);
    let mut state = 0x243f_6a88_85a3_08d3u64;
    for _ in 0..(1 << 18) {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let w = (state >> 32) as u32;
        // Read the group selector as a top byte rather than a mask: the four
        // groups below data-processing hold no allocated A64 encoding at all.
        let group = ((w >> 24) as u8 >> 1) & 15;
        let reserved = group < 4;
        match decode(PC, &w.to_le_bytes()) {
            Ok(i) if i.op == Op::Undefined => undefined += 1,
            Ok(_) => {
                copied += 1;
                assert!(!reserved, "{w:#x} translated in op1 {group}");
            }
            Err(Error::Unsupported(_)) => {
                fatal += 1;
                // Only the groups holding allocated encodings without a model.
                assert!(
                    matches!(group, 4 | 5 | 6 | 8 | 9 | 10 | 11 | 12 | 13 | 14),
                    "{w:#x} refused in op1 {group}"
                );
            }
            Err(e) => panic!("{w:#x}: {e:?}"),
        }
        if reserved {
            assert_eq!(
                decode(PC, &w.to_le_bytes()).unwrap().op,
                Op::Undefined,
                "{w:#x}"
            );
        }
    }
    assert!(copied > 0 && undefined > 0 && fatal > 0);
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

#[test]
fn scalar_vector_and_memory_register_banks() {
    use Memory::*;
    let anchor = 1 << 16;
    let sp = 1 << 31;
    for (w, reads, writes, memory) in [
        (0x927c_ec1f, 1, sp, None),              // and sp,x0,#-16
        (0x331e_0830, anchor | 2, anchor, None), // bfi w16,w1,#2,#3
        (0x1e27_0210, anchor, 0, None),          // fmov s16,w16
        (0x9e66_0030, 0, anchor, None),          // fmov x16,d1
        (0x9e78_0210, 0, anchor, None),          // fcvtzs x16,d16
        (0x9eae_0010, 0, anchor, None),          // fmov x16,v0.d[1]
        (0x9eaf_0200, anchor, 0, None),          // fmov v0.d[1],x16
        (0x1e7e_0010, 0, anchor, None),          // fjcvtzs w16,d0
        (0x1e42_8200, anchor, 0, None),          // scvtf d0,w16,#32
        // FEAT_FPRCVT filled the rounding-mode rows the conversions to and
        // from a general register left free. Both operands are SIMD&FP
        // registers, so no register field names one the translator can borrow.
        (0x1e72_0000, 0, 0, None),      // fcvtps s0,d0
        (0x1e72_0210, 0, 0, None),      // fcvtps s16,d16
        (0x1e7d_0000, 0, 0, None),      // ucvtf d0,s0
        (0x9e34_0215, 0, 0, None),      // fcvtms d21,s16
        (0x4e18_1e10, anchor, 0, None), // ins v16.d[1],x16
        (0x4e18_3e10, 0, anchor, None), // umov x16,v16.d[1]
        (0x4e04_0e0b, anchor, 0, None), // dup v11.4s,w16
        (0xf940_9200, anchor, 1, Load(8)),
        (0xa914_0a01, anchor | 6, 0, Store(8)),
        (0xa954_1203, anchor, 24, Load(8)),
        (0x9900_53f0, sp | anchor, 0, Store(4)),
        (0x9940_0210, anchor, anchor, Load(4)),
        (0x38bf_c210, anchor, anchor, Load(1)),
        (0x489f_7e10, anchor, 0, Store(2)),
        (0x4830_7fe0, sp | 3 | (3 << 16), 3 << 16, Atomic(16)),
        (0xc87f_8801, 1, 6, Load(16)),
        (0xc826_8801, 7, 64, Store(16)),
        (0x885f_fc01, 1, 2, Load(4)),
        (0x8806_fc01, 3, 64, Store(4)),
    ] {
        let i = at(w);
        assert_eq!(
            (i.reads, i.writes, i.memory),
            (reads, writes, memory),
            "{w:#x}"
        );
    }
    let q = at(0x9c00_0010);
    assert_eq!((q.memory, q.writes), (Load(16), 0));
    assert!(at(0x1e7e_0010).writes_nzcv); // FJCVTZS reports an inexact result
    assert!(at(0x1e62_cc20).reads_nzcv);
    assert!(at(0x1e63_2210).writes_nzcv);
    assert!(at(0x7a51_8200).reads_nzcv);
    assert!(at(0x7a51_8200).writes_nzcv);
}

#[test]
fn traps_publication_and_virtual_registers() {
    for (word, op) in [
        (0, Op::Undefined),
        (0xd53b_2400, Op::Undefined),
        (0xd503_205f, Op::Skip),
        (0xd503_207f, Op::Skip),
        (0xd503_1020, Op::Skip),
        (0xd503_1000, Op::Skip),
        (0xd53b_0030, Op::CacheType),
        (0xd53b_d070, Op::ThreadReadOnly),
        (0xd53b_d041, Op::Copy),
        (0xd53b_e040, Op::Copy),
        (0xd503_3f5f, Op::ClearExclusive),
        (0xd503_3f9f, Op::Publish),
        (0xd503_3fdf, Op::Publish),
        (0xd503_30df, Op::Publish),
        (0xd50b_7530, Op::Publish),
        (0xc85f_7c00, Op::LoadExclusive),
        (0xc800_7c01, Op::StoreExclusive),
    ] {
        assert_eq!(at(word).op, op, "{word:#x}");
    }
    assert_eq!(at(0xd50b_7530).reads, 1 << 16);
    assert_eq!(at(0xd503_215f).reads, 3 << 16);
    // CHKFEAT names no operand: X16 carries the query and the answer, and it
    // is the one hint-space encoding depending on the application's X16.
    let chkfeat = at(0xd503_251f);
    assert_eq!(
        (chkfeat.op, chkfeat.reads, chkfeat.writes),
        (Op::Copy, 1 << 16, 1 << 16)
    );
    for word in [0xd503_241f, 0xd503_24ff, 0xd503_253f] {
        let i = at(word); // BTI, PACM and the hint above CHKFEAT
        assert_eq!((i.op, i.reads | i.writes), (Op::Copy, 0), "{word:#x}");
    }
}

#[test]
fn architectural_extensions_keep_their_register_banks_and_targets() {
    let bc = at(0x5400_0211); // BC.NE .+64
    assert_eq!(bc.op, Op::Relative(Relative::Condition, 0x1274));
    assert!(bc.reads_nzcv);
    for word in [
        0xdac0_1a03,
        0xdac0_1c10,
        0xdac0_2203, // CTZ, CNT, ABS
        0x11c3_e7f0,
        0x91c4_be03,
        0x91c8_0a03,
        0x91cc_34d0, // CSSC immediate
        0x9ac9_6203,
        0x1ac3_6450,
        0x1ac2_6a03,
        0x9ad0_6c00, // CSSC register
        0xd53b_42d0,
        0xd51b_42d0,
        0xd53b_a290,
        0xd51b_a290, // SSBS, POR
        0xd50b_7390,
        0xd50b_73b0,
        0xd50b_73f0, // CFP, DVP, CPP
    ] {
        let i = at(word);
        assert_eq!(i.op, Op::Copy);
        assert_ne!((i.reads | i.writes) & (1 << 16), 0, "{word:#x}");
    }
    assert_eq!(at(0x11c3_e7f0).reads, 0); // WZR
    for (word, reads, writes) in [
        (0xf83f_d208, 1 << 16, 0xff00),      // LD64B
        (0xf83f_9208, 0x1_ff00, 0),          // ST64B
        (0xf830_b3e8, 0x8000_ff00, 1 << 16), // ST64BV
        (0xf830_a3e8, 0x8000_ff00, 1 << 16), // ST64BV0
        (0xf83f_d010, 1, 0xff_0000),         // X16 implicit in a transfer group
    ] {
        let i = at(word);
        assert_eq!(
            (i.reads, i.writes, i.memory),
            (reads, writes, Memory::Atomic(64))
        );
    }
}

#[test]
fn unavailable_extensions_fault_at_the_logical_instruction() {
    for word in [
        0xdac1_43f0,
        0xdac1_47f0,
        0xdac1_0202,
        0xdac1_0602,
        0xdac1_1a02,
        0xdac1_1e02,
        0xdac1_33e3,
        0x9ad0_3041,
        0xf820_2601,
        0xf8ff_ee02, // PAC, AUT and loads
        0xd73f_0a04,
        0xd63f_0e1f,
        0xd65f_0bff, // BLRAA, BLRABZ, RETAA
        0x9180_0010,
        0xd180_07f0,
        0x9ac0_1030,
        0x9ad0_1422,
        0xbac1_0202,
        0x6900_2207,
        0xd91f_0e0a,
        0xd91f_1c50,
        0xd503_419f, // MSR TCO, #1
        0xd50b_7700, // GCSPUSHM X0
        0xd53b_2530, // guarded stacks
        0xd53b_d0b0,
        0xd51b_d0b0,
        0xe120_6200,
        0x0430_5a10,
        0xd503_477f, // SME, SVE
    ] {
        assert_eq!(at(word).op, Op::Undefined, "{word:#x}");
    }
}
