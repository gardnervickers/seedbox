use super::*;

const BASE: u64 = 0x4000_0000;
const TEXT: u64 = 0xffff_8000_8000_0000;
const RAM: usize = 8 << 20;
/// A kernel loaded 64 KiB into RAM, as an Image header's text offset says.
const TEXT_OFFSET: u64 = 0x1_0000;
const BUILD_ID: [u8; 4] = [0xde, 0xad, 0xbe, 0xef];

fn system_map() -> String {
    [
        (0, "T", "_text"),
        (0x1_0000, "T", "_stext"),
        (0x8_0000, "D", "kimage_voffset"),
        (0x8_0008, "D", "memstart_addr"),
        (0x9_0000, "R", "linux_banner"),
        (0xa_0000, "R", "__start_notes"),
        (0xa_0018, "R", "__stop_notes"),
        (0xb_0000, "D", "init_uts_ns"),
        (0xc_0000, "B", "swapper_pg_dir"),
        (0x10_0000, "B", "_end"),
    ]
    .iter()
    .map(|(offset, kind, name)| format!("{:016x} {kind} {name}\n", TEXT + offset))
    .collect()
}

struct Fixture {
    kernel: Vec<u8>,
    ram: Vec<u8>,
    cpu: Cpu,
    config: String,
}

impl Fixture {
    /// A kernel past early boot: its variables say where it runs.
    fn booted() -> Self {
        let mut kernel = vec![0; 64];
        kernel[8..16].copy_from_slice(&TEXT_OFFSET.to_le_bytes());
        let mut fixture = Self {
            kernel,
            ram: vec![0; RAM],
            cpu: Cpu {
                pc: TEXT + 0x1234,
                // EL1h with interrupts masked.
                pstate: 0x3c5,
                sp_el0: 0xffff_0000_0123_4000,
                sp_el1: 0xffff_8000_8200_3f00,
                // T1SZ 16 (48-bit), TG1 4 KiB.
                tcr_el1: (16 << 16) | (2 << 30),
                ..Cpu::default()
            },
            config: "CONFIG_ARM64_VA_BITS=48\n".into(),
        };
        fixture.cpu.x[0] = 7;
        fixture.cpu.x[30] = TEXT + 0x2000;
        fixture.kernel_word(0x8_0000, TEXT - (BASE + TEXT_OFFSET));
        fixture.kernel_word(0x8_0008, BASE);
        fixture.kernel_bytes(
            0x9_0000,
            b"Linux version 6.12.112-test (seedbox@seedbox) #1\n\0",
        );
        let mut note = Vec::new();
        for field in [4u32, BUILD_ID.len() as u32, NT_GNU_BUILD_ID] {
            note.extend_from_slice(&field.to_le_bytes());
        }
        note.extend_from_slice(b"GNU\0");
        note.extend_from_slice(&BUILD_ID);
        note.resize(0x18, 0);
        fixture.kernel_bytes(0xa_0000, &note);
        fixture
    }
    fn kernel_bytes(&mut self, offset: usize, bytes: &[u8]) {
        let at = TEXT_OFFSET as usize + offset;
        self.ram[at..at + bytes.len()].copy_from_slice(bytes);
    }
    fn kernel_word(&mut self, offset: usize, value: u64) {
        self.kernel_bytes(offset, &value.to_le_bytes());
    }
    fn write(&self) -> Result<(CoreInfo, Vec<u8>), String> {
        let guest = Guest {
            kernel: &self.kernel,
            ram: vec![(BASE, &self.ram[..])],
            cpu: self.cpu.clone(),
        };
        let kernel = Kernel::new(&self.kernel, &system_map(), &self.config)?;
        let mut core = Vec::new();
        let info = write(&guest, &kernel, &mut core)?;
        Ok((info, core))
    }
}

struct Phdr {
    kind: u32,
    offset: u64,
    vaddr: u64,
    paddr: u64,
    size: u64,
}

fn u16_at(bytes: &[u8], at: usize) -> u16 {
    u16::from_le_bytes(bytes[at..at + 2].try_into().unwrap())
}
fn u32_at(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap())
}
fn u64_at(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap())
}

fn phdrs(core: &[u8]) -> Vec<Phdr> {
    assert_eq!(&core[..4], b"\x7fELF");
    assert_eq!(u16_at(core, 16), 4, "ET_CORE");
    assert_eq!(u16_at(core, 18), EM_AARCH64);
    let (offset, count) = (u64_at(core, 32) as usize, u16_at(core, 56) as usize);
    (0..count)
        .map(|index| {
            let at = offset + index * 56;
            Phdr {
                kind: u32_at(core, at),
                offset: u64_at(core, at + 8),
                vaddr: u64_at(core, at + 16),
                paddr: u64_at(core, at + 24),
                size: u64_at(core, at + 32),
            }
        })
        .collect()
}

fn notes(core: &[u8], note: &Phdr) -> Vec<(String, u32, Vec<u8>)> {
    let bytes = &core[note.offset as usize..(note.offset + note.size) as usize];
    let mut out = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        let (name, desc, kind) = (
            u32_at(bytes, at) as usize,
            u32_at(bytes, at + 4) as usize,
            u32_at(bytes, at + 8),
        );
        let name_at = at + 12;
        let desc_at = name_at + name.next_multiple_of(4);
        out.push((
            String::from_utf8(bytes[name_at..name_at + name - 1].to_vec()).unwrap(),
            kind,
            bytes[desc_at..desc_at + desc].to_vec(),
        ));
        at = desc_at + desc.next_multiple_of(4);
    }
    out
}

#[test]
fn core_maps_ram_at_its_linear_and_kernel_image_addresses() {
    let fixture = Fixture::booted();
    let (info, core) = fixture.write().unwrap();
    assert_eq!(info.bytes, core.len() as u64);
    assert_eq!(info.release, "6.12.112-test");
    assert_eq!(info.build_id.as_deref(), Some("deadbeef"));
    assert_eq!(
        (info.va_bits, info.va_bits_actual, info.page_size, info.mode),
        (48, 48, 4096, "EL1h")
    );
    assert_eq!(info.phys_offset, BASE);
    assert_eq!(info.kimage_voffset, TEXT - BASE - TEXT_OFFSET);

    let phdrs = phdrs(&core);
    assert_eq!(
        phdrs.iter().map(|p| p.kind).collect::<Vec<_>>(),
        [4, 1, 1],
        "note, RAM, kernel image"
    );
    let (ram, image) = (&phdrs[1], &phdrs[2]);
    // The linear map starts at PAGE_OFFSET for PHYS_OFFSET.
    assert_eq!((ram.vaddr, ram.paddr), (0xffff_0000_0000_0000, BASE));
    assert_eq!(ram.offset % DATA_ALIGN, 0);
    assert_eq!(&core[ram.offset as usize..][..RAM], &fixture.ram[..]);
    assert_eq!((image.vaddr, image.paddr), (TEXT, BASE + TEXT_OFFSET));
    assert_eq!(image.offset, ram.offset + TEXT_OFFSET);
    assert_eq!(image.size, 0x10_0000);
}

#[test]
fn a_52_bit_kernel_on_48_bits_keeps_its_linear_map() {
    // The kernel lowers memstart_addr by PAGE_OFFSET(48) - PAGE_OFFSET(52).
    let lowered = BASE.wrapping_sub((1 << 52) - (1 << 48));
    let mut fixture = Fixture::booted();
    fixture.config = "CONFIG_ARM64_VA_BITS=52\n".into();
    fixture.kernel_word(0x8_0008, lowered);
    let (info, core) = fixture.write().unwrap();
    assert_eq!((info.va_bits, info.va_bits_actual), (52, 48));
    assert_eq!(info.phys_offset, 0xfff1_0000_4000_0000);
    let phdrs = phdrs(&core);
    assert_eq!(phdrs[1].vaddr, 0xffff_0000_0000_0000);
    let info = String::from_utf8(notes(&core, &phdrs[0])[1].2.clone()).unwrap();
    assert!(info.contains("NUMBER(VA_BITS)=52\n"), "{info}");
    assert!(
        info.contains("NUMBER(PHYS_OFFSET)=0xfff1000040000000\n"),
        "{info}"
    );
    assert!(info.contains("NUMBER(TCR_EL1_T1SZ)=0x10\n"), "{info}");

    // Unlowered, the same memstart_addr is above RAM: not yet set up.
    fixture.kernel_word(0x8_0008, BASE + (1 << 30));
    assert!(fixture.write().unwrap_err().contains("linear map"));
}

#[test]
fn notes_carry_registers_and_vmcoreinfo() {
    let (_, core) = Fixture::booted().write().unwrap();
    let phdrs = phdrs(&core);
    let notes = notes(&core, &phdrs[0]);
    assert_eq!(notes.len(), 2);
    let (name, kind, prstatus) = &notes[0];
    assert_eq!(
        (name.as_str(), *kind, prstatus.len()),
        ("CORE", NT_PRSTATUS, PRSTATUS_BYTES)
    );
    assert_eq!(u32_at(prstatus, PRSTATUS_PID), 1, "CPU 0 plus one");
    let register = |index: usize| u64_at(prstatus, PRSTATUS_REGISTERS + index * 8);
    assert_eq!(register(0), 7);
    assert_eq!(register(30), TEXT + 0x2000);
    // EL1h: the stack pointer is SP_EL1.
    assert_eq!(
        (register(31), register(32), register(33)),
        (0xffff_8000_8200_3f00, TEXT + 0x1234, 0x3c5)
    );
    let (name, kind, info) = &notes[1];
    assert_eq!((name.as_str(), *kind), ("VMCOREINFO", 0));
    let info = String::from_utf8(info.clone()).unwrap();
    for line in [
        "OSRELEASE=6.12.112-test",
        "BUILD-ID=deadbeef",
        "PAGESIZE=4096",
        &format!("SYMBOL(swapper_pg_dir)={:x}", TEXT + 0xc_0000),
        &format!("SYMBOL(_stext)={:x}", TEXT + 0x1_0000),
        "NUMBER(VA_BITS)=48",
        &format!("NUMBER(kimage_voffset)={:#x}", TEXT - BASE - TEXT_OFFSET),
        "NUMBER(PHYS_OFFSET)=0x40000000",
        "KERNELOFFSET=0",
        "NUMBER(TCR_EL1_T1SZ)=0x10",
    ] {
        assert!(
            info.lines().any(|l| l == line),
            "{line} missing from {info}"
        );
    }
}

#[test]
fn user_mode_stops_record_the_user_stack() {
    let mut fixture = Fixture::booted();
    fixture.cpu.pstate = 0;
    let (info, core) = fixture.write().unwrap();
    assert_eq!(info.mode, "EL0t");
    let phdrs = phdrs(&core);
    let prstatus = &notes(&core, &phdrs[0])[0].2;
    assert_eq!(
        u64_at(prstatus, PRSTATUS_REGISTERS + 31 * 8),
        fixture.cpu.sp_el0
    );
}

#[test]
fn early_boot_and_foreign_kernels_are_refused() {
    let mut fixture = Fixture::booted();
    fixture.kernel_word(0x8_0000, 0);
    assert!(fixture
        .write()
        .unwrap_err()
        .contains("not set up its mappings"));

    let mut fixture = Fixture::booted();
    fixture.kernel_word(0x8_0008, u64::MAX);
    assert!(fixture.write().unwrap_err().contains("linear map"));

    let mut fixture = Fixture::booted();
    fixture.kernel_word(0x8_0000, TEXT - BASE);
    assert!(fixture
        .write()
        .unwrap_err()
        .contains("not this guest's kernel"));
}

#[test]
fn a_snapshot_of_another_kernel_is_refused() {
    let fixture = Fixture::booted();
    let kernel = Kernel::new(b"another Image", &system_map(), &fixture.config).unwrap();
    let guest = Guest {
        kernel: &fixture.kernel,
        ram: vec![(BASE, &fixture.ram[..])],
        cpu: fixture.cpu.clone(),
    };
    assert!(write(&guest, &kernel, &mut Vec::new())
        .unwrap_err()
        .contains("different kernel Image"));
}

#[test]
fn kernel_needs_every_symbol_and_its_address_bits() {
    let map = system_map();
    let config = "CONFIG_ARM64_VA_BITS=48\n";
    assert!(Kernel::new(&[], &map, config).is_ok());
    assert_eq!(
        Kernel::new(&[], &map, "CONFIG_ARM64_VA_BITS_48=y\n").unwrap_err(),
        "kernel config lacks CONFIG_ARM64_VA_BITS"
    );
    let without: String = map
        .lines()
        .filter(|line| !line.ends_with(" swapper_pg_dir"))
        .map(|line| format!("{line}\n"))
        .collect();
    assert_eq!(
        Kernel::new(&[], &without, config).unwrap_err(),
        "System.map lacks swapper_pg_dir"
    );
    assert!(Kernel::new(&[], "ffff800080000000 T\n", config).is_err());
}

#[test]
fn inverted_notes_and_overflowing_note_headers_do_not_panic() {
    let config = "CONFIG_ARM64_VA_BITS=48\n";
    let inverted = system_map()
        .replace("__start_notes", "__TEMP_NOTES")
        .replace("__stop_notes", "__start_notes")
        .replace("__TEMP_NOTES", "__stop_notes");
    assert_eq!(
        Kernel::new(&[], &inverted, config).unwrap_err(),
        "System.map has __stop_notes before __start_notes"
    );

    let mut fixture = Fixture::booted();
    let mut kernel = Kernel::new(&fixture.kernel, &system_map(), &fixture.config).unwrap();
    let guest = Guest {
        kernel: &fixture.kernel,
        ram: vec![(BASE, &fixture.ram[..])],
        cpu: fixture.cpu.clone(),
    };
    let layout = layout(&guest, &kernel).unwrap();

    // Direct build_id check with an inverted notes range returns None cleanly.
    kernel.notes = Some((TEXT + 0xa_0018, TEXT + 0xa_0000));
    assert_eq!(build_id(&guest, &layout, &kernel), None);

    // Corrupted ELF note headers with u32::MAX lengths return None cleanly.
    let kernel = Kernel::new(&fixture.kernel, &system_map(), &fixture.config).unwrap();
    for (name_len, desc_len, kind) in [
        (u32::MAX, 0u32, 0u32),
        (4u32, u32::MAX, NT_GNU_BUILD_ID),
        (4u32, u32::MAX, 0u32),
    ] {
        let mut note = Vec::new();
        for field in [name_len, desc_len, kind] {
            note.extend_from_slice(&field.to_le_bytes());
        }
        note.extend_from_slice(b"GNU\0");
        note.resize(0x18, 0);
        fixture.kernel_bytes(0xa_0000, &note);
        let guest = Guest {
            kernel: &fixture.kernel,
            ram: vec![(BASE, &fixture.ram[..])],
            cpu: fixture.cpu.clone(),
        };
        assert_eq!(build_id(&guest, &layout, &kernel), None);
    }
}

#[test]
fn overflowing_kernel_image_length_is_refused_without_panicking() {
    let mut fixture = Fixture::booted();
    // Place _text at 0 and _end at u64::MAX so kimage_pa + image_length overflows u64
    // (which would panic in debug builds or wrap into the RAM segment in release builds).
    let map: String = [
        (0u64, "T", "_text"),
        (0x1_0000, "T", "_stext"),
        (0x8_0000, "D", "kimage_voffset"),
        (0x8_0008, "D", "memstart_addr"),
        (0x9_0000, "R", "linux_banner"),
        (0xb_0000, "D", "init_uts_ns"),
        (0xc_0000, "B", "swapper_pg_dir"),
        (u64::MAX, "B", "_end"),
    ]
    .iter()
    .map(|(addr, kind, name)| format!("{addr:016x} {kind} {name}\n"))
    .collect();
    fixture.kernel_word(0x8_0000, 0u64.wrapping_sub(BASE + TEXT_OFFSET));
    let kernel = Kernel::new(&fixture.kernel, &map, &fixture.config).unwrap();
    let guest = Guest {
        kernel: &fixture.kernel,
        ram: vec![(BASE, &fixture.ram[..])],
        cpu: fixture.cpu.clone(),
    };
    assert!(write(&guest, &kernel, &mut Vec::new())
        .unwrap_err()
        .contains("not inside one RAM segment"));
}

#[test]
fn overflowing_text_offset_is_refused_without_panicking() {
    let mut fixture = Fixture::booted();
    fixture.kernel[8..16].copy_from_slice(&u64::MAX.to_le_bytes());
    assert!(fixture
        .write()
        .unwrap_err()
        .contains("text offset overflow"));
}
