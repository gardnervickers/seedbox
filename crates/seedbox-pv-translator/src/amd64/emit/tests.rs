use super::*;

const BASE: u64 = 0x7f00_0000_0000;
const PC: u64 = 0x40_0000;
const ADDRESS: u64 = BASE + 4096;

fn compile(input: &[u8], left: u8) -> Slot {
    let mut slot = Slot::EMPTY;
    slot.compile(PC, left, ADDRESS, BASE, input).unwrap();
    slot
}

#[test]
fn only_logical_entries_have_a_meter() {
    let first = compile(&[0x90, 0x90, 0x0f], 64);
    assert_eq!(first.source_len, 2);
    assert_eq!(first.destinations[0], PC + 2);
    assert!(first.body > 0);
    assert_eq!(first.row(first.body + 2).unwrap().left, 62);
    let suffix = compile(&[0x90, 0xc3], 62);
    assert_eq!(suffix.body, 0);
    assert_eq!(suffix.row(0).unwrap().left, 62);
    assert_eq!(suffix.row(suffix.length - 1).unwrap().how, INDIRECT);
    let boundary = compile(&[0x90, 0x90, 0x90], 2);
    assert_eq!(boundary.source_len, 2);
    assert_eq!(boundary.row(2).unwrap().left, 0);
}

#[test]
fn call_pushes_the_application_return_and_links_only_the_exit() {
    let mut s = compile(&[0xe8, 0xfb, 0xff, 0xff, 0xff], 64);
    assert_eq!(s.literal, PC + 5);
    assert_eq!(s.destinations[0], PC);
    assert_eq!(s.link(s.body, -1), None);
    let edge = s.body + 6;
    assert_eq!(s.row(edge).unwrap().how, FIRST);
    s.link(edge, -8).unwrap();
    assert_eq!(
        &s.code[edge as usize..s.length as usize],
        &[0xe9, 0xf8, 0xff, 0xff, 0xff]
    );
}

#[test]
fn rip_spill_excludes_both_operands_and_tracks_store_commit() {
    let mut s = compile(&[0x48, 0x89, 0x35, 1, 0, 0, 0], 7);
    assert_eq!(&s.code[7..9], &[0x48, 0xbf]);
    assert_eq!(&s.code[9..17], &(PC + 8).to_le_bytes());
    assert_eq!(&s.code[17..20], &[0x48, 0x89, 0x37]);
    assert_eq!(
        s.row(17).unwrap(),
        Row {
            at: 7,
            offset: 0,
            left: 7,
            how: 8
        }
    );
    assert_eq!(
        s.row(20).unwrap(),
        Row {
            at: 20,
            offset: 7,
            left: 6,
            how: 8
        }
    );
    s = compile(&[0xc4, 0xe2, 0xc3, 0xf6, 0x35, 0, 0, 0, 0], 8);
    assert_eq!(&s.code[7..9], &[0x48, 0xbb]);
    assert_eq!(&s.code[17..22], &[0xc4, 0xe2, 0xc3, 0xf6, 0x33]);
}

/// An absent feature's encoding becomes the faulting form at the original
/// instruction, and nothing after it is compiled: #UD always traps.
#[test]
fn absent_features_compile_to_the_faulting_form_and_end_the_slot() {
    for (bytes, consumed) in [
        (&[0x8f, 0xe9, 0x78, 0xc1, 0xc0][..], 2usize), // XOP VPHADDBW
        (&[0xc6, 0xf8, 0x11], 3),                      // XABORT
        (&[0xc7, 0xf8, 1, 2, 3, 4], 6),                // XBEGIN
        (&[0x0f, 0x0b], 2),                            // UD2 itself
    ] {
        let mut input = bytes.to_vec();
        input.extend_from_slice(&[0x90, 0xc3]); // never reached
        let s = compile(&input, 64);
        assert_eq!(usize::from(s.source_len), consumed, "{bytes:x?}");
        assert_eq!(&s.source[..consumed], &bytes[..consumed]);
        let at = s.length - 2;
        assert_eq!(&s.code[at as usize..s.length as usize], &[0x0f, 0x0b]);
        assert_eq!(s.row(at).unwrap().how, ORIGINAL);
        assert_eq!(s.row(at).unwrap().offset, 0);
    }
}

/// The application stack is only read, and every boundary inside the
/// sequence recovers the original IRETQ and RSP.
#[test]
fn iretq_pops_into_the_control_page_and_traps_once() {
    let s = compile(&[0x90, 0x48, 0xcf, 0x90], 7);
    assert_eq!(s.source_len, 3);
    let code = &s.code[..s.length as usize];
    assert_eq!(code.len(), 1 + 7 + 5 * 6 + 1);
    assert_eq!(&code[1..4], &[0x48, 0x89, 0x25]); // mov [saved], rsp
    let control = |at: usize| {
        let field = code[at..at + 4].try_into().unwrap();
        let next = ADDRESS + (ENTRY + at + 4) as u64;
        next.wrapping_add_signed(i64::from(i32::from_le_bytes(field))) - BASE
    };
    assert_eq!(control(4), SAVE as u64);
    for word in 0..5 {
        let at = 8 + word * 6;
        assert_eq!(&code[at..at + 2], &[0x8f, 0x05]); // pop [popped + 8 * word]
        assert_eq!(control(at + 2), (POPPED + word * 8) as u64);
    }
    assert_eq!(code[38], 0xcc);
    for (at, how) in [(1, ORIGINAL), (8, 5), (37, 5), (38, INTERRUPT_RETURN)] {
        let row = s.row(at).unwrap();
        assert_eq!((row.how, row.offset, row.left), (how, 1, 6), "{at}");
    }
}

#[test]
fn short_branches_and_loops_keep_their_original_predicate() {
    for bytes in [&[0x74, 0xfe][..], &[0xe2, 0xfe], &[0x67, 0xe3, 0xfd]] {
        let s = compile(bytes, 1);
        let n = bytes.len();
        assert_eq!(&s.code[..n - 1], &bytes[..n - 1]);
        assert_eq!(s.code[n - 1], 5);
        assert_eq!(s.destinations, [PC + n as u64, PC]);
        for (offset, how) in [(n, FIRST), (n + 5, SECOND)] {
            assert_eq!(s.row(offset as u8).unwrap().how, how);
        }
    }
}

#[test]
fn mov_cr_dr_with_modrm_rm5_copies_without_rip_relocation() {
    for op in 0x20u8..=0x23 {
        let bytes = [0x0f, op, 0x05];
        let s = compile(&bytes, 1);
        assert_eq!(s.source_len, 3);
        assert_eq!(&s.code[..3], &bytes);
    }
}

#[test]
fn evex_map5_vcmpsh_rip_relocation_preserves_immediate() {
    // vcmpsh k0, xmm0, word ptr [rip + 0x04030201], 7
    let vcmpsh = [
        0x62, 0xf5, 0x7e, 0x08, 0xc2, 0x05, 0x01, 0x02, 0x03, 0x04, 0x07,
    ];

    // Out-of-range RIP-relative rewrite spills a scratch register and keeps imm8.
    let s = compile(&vcmpsh, 7);
    assert_eq!(s.source_len, 11);
    assert_eq!(&s.source[..11], &vcmpsh);
    assert_eq!(&s.code[7..9], &[0x48, 0xbe]);
    assert_eq!(&s.code[9..17], &(PC + 11 + 0x0403_0201).to_le_bytes());
    assert_eq!(&s.code[17..24], &[0x62, 0xf5, 0x7e, 0x08, 0xc2, 0x06, 0x07]);

    // In-range RIP-relative rewrite adjusts disp32 and keeps imm8.
    let near_pc = ADDRESS - 0x1000;
    let mut near = Slot::EMPTY;
    near.compile(near_pc, 7, ADDRESS, BASE, &vcmpsh).unwrap();
    assert_eq!(near.source_len, 11);
    assert_eq!(&near.code[..6], &vcmpsh[..6]);
    let disp = i32::from_le_bytes(near.code[6..10].try_into().unwrap());
    let actual_target = (ADDRESS + ENTRY as u64 + 11).wrapping_add_signed(i64::from(disp));
    assert_eq!(actual_target, near_pc + 11 + 0x0403_0201);
    assert_eq!(near.code[10], 0x07);
}
