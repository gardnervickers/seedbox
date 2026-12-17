use super::*;

const LAYOUT: Layout = Layout {
    source: 0xd00,
    done: 0x1f00,
    table: 0x608,
    syscall: 0x2008,
    bad_pc: 0x2014,
};

fn compile(words: &[u32]) -> Result<Output, &'static str> {
    let input: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    translate(LAYOUT, &input)
}

#[test]
fn every_emitted_word_has_one_recovery_rule_and_calls_preserve_the_old_link() {
    // The expected sizes and spill positions are independent of the row builder.
    let output = compile(&[
        0x9100_27f2, // ADD X18, SP, #9
        0x9400_0002, // BL +8
        0xd400_0001, // SVC
        0xd63f_03c0, // BLR X30
        0xd65f_03c0, // RET
        0xd503_201f, // NOP
    ])
    .unwrap();
    let mut offset = LAYOUT.source;
    for (i, (count, link)) in [
        (1, false),
        (3, true),
        (2, false),
        (13, true),
        (11, false),
        (1, false),
    ]
    .into_iter()
    .enumerate()
    {
        let pc = LAYOUT.source + 4 * i as u32;
        assert_eq!(output.targets[i], PAGE + offset);
        for word in 0..count {
            let rows: Vec<_> = output
                .rows
                .iter()
                .filter(|r| (u32::from(r.start)..u32::from(r.end)).contains(&offset))
                .collect();
            assert_eq!(rows.len(), 1);
            let r = rows[0];
            let logical = u32::from(r.pc)
                + if r.recovery == Linear {
                    offset - u32::from(r.start)
                } else {
                    0
                };
            assert_eq!(logical, pc);
            let spill = link && word == count - 1;
            assert_eq!(r.recovery == RestoreLink, spill);
            if spill {
                assert_eq!(&r.bytes()[6..], &[2, 30]);
            }
            offset += 4;
        }
    }
    assert_eq!(output.targets[6], LAYOUT.bad_pc);
    assert_eq!(output.rows.last().unwrap().end, PAGE as u16);
    for adjacent in output.rows.windows(2) {
        assert_eq!(adjacent[0].end, adjacent[1].start);
    }
}

#[test]
fn forward_and_backward_edges_cross_a_call_expansion() {
    // The source spans 12 bytes and the translation spans 20. A branch to
    // the end reaches the exit stub. No branch may point into original text.
    let output = compile(&[0x5400_0060, 0x9400_0001, 0x35ff_ffc1]).unwrap();
    assert_eq!(output.code[0], 0x5400_00a0); // B.EQ +20
    assert_eq!(output.code[1], 0xaa1e_03f0); // MOV X16, X30
    assert_eq!(output.code[2], 0x10ff_801e); // ADR X30, -4096
    assert_eq!(output.code[3], 0x1400_0001); // B +4
    assert_eq!(output.code[4], 0x35ff_ff81); // CBNZ W1, -16
    assert_eq!(&output.targets[..3], &[0x1d00, 0x1d04, 0x1d10]);
}

#[test]
fn relocated_data_and_syscall_keep_their_logical_addresses() {
    // Assembled independently at the source PC 0xd00 and cache PC 0x1d00.
    let output = compile(&[0x1000_0009, 0x9000_000a, 0x58ff_ffcb, 0xd400_0001]).unwrap();
    assert_eq!(
        &output.code[..5],
        &[
            0x10ff_8009, // ADR X9, 0xd00
            0xf0ff_ffea, // ADRP X10, 0
            0x58ff_7fcb, // LDR X11, 0xd00
            0x10ff_8031, // ADR X17, 0xd10 (SVC successor)
            0x1400_00be, // B 0x2008 (syscall gate)
        ]
    );
}

#[test]
fn no_partial_or_unsupported_fragment_is_published() {
    for raw in [&[][..], &[1, 2, 3], &[0; 260]] {
        assert!(translate(LAYOUT, raw).is_err());
    }
    for instruction in [
        0x9100_0030, // writes X16
        0xf81f_0011, // reads X17
        0xd61f_0200, // BR X16
        0xd420_a200, // BRK, even with a private immediate
        0xd400_0021, // nonzero SVC
        0x1400_0002, // edge beyond the continuation
        0x17ff_fffe, // edge before the fragment
        0x0000_0000, // UDF
    ] {
        assert!(
            compile(&[0xd503_201f, instruction]).is_err(),
            "{instruction:#x}"
        );
    }
    assert!(compile(&[0xd65f_03c0; 12]).is_err()); // expansion exceeds the output slot
    assert!(compile(&[0xd503_201f; 64]).is_ok());
    assert!(displacement(0, 1 << 15, 14, 2).is_err());
    assert!(displacement(0, 2, 26, 2).is_err());
    assert!(address(0, 0, 1 << 20, false).is_err());
}
