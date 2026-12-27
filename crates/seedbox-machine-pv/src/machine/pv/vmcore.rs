//! ELF core files of stopped ARM64 PV guests, for kernel analyzers on the host.
//!
//! A core has the layout of a Linux kdump vmcore, so drgn, crash and gdb read
//! it with the guest kernel's vmlinux: one `PT_LOAD` per RAM segment at its
//! linear-map address, one more for the kernel image over the same bytes, an
//! `NT_PRSTATUS` note with the vCPU's registers and a `VMCOREINFO` note. The
//! guest kernel has no vmcoreinfo of its own (no crash support is built), so
//! the note is composed here from the System.map, the config and the stopped
//! state: the kernel's own variables give `kimage_voffset` and `PHYS_OFFSET`,
//! and TCR_EL1 the page size and the virtual address bits in use.
//!
//! Writing a core reads a snapshot only. A snapshot taken before the kernel
//! set up its mappings has nothing to describe, and is refused.
use super::Snapshot;
use sha2::Digest;
use std::io::Write;

const NT_PRSTATUS: u32 = 1;
const NT_GNU_BUILD_ID: u32 = 3;
const EM_AARCH64: u16 = 183;
const PRSTATUS_BYTES: usize = 392;
/// Where pr_pid and pr_reg are in the aarch64 `elf_prstatus`.
const PRSTATUS_PID: usize = 32;
const PRSTATUS_REGISTERS: usize = 112;
/// RAM starts at a 64 KiB file offset: page aligned for any granule.
const DATA_ALIGN: u64 = 1 << 16;

/// What a core needs to know about the guest kernel: its Image, symbols
/// from its System.map and its configured virtual address bits.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Kernel {
    /// SHA-256 of the Image: a snapshot of another kernel is refused.
    image: [u8; 32],
    /// CONFIG_ARM64_VA_BITS, which places the linear map. A 52-bit kernel
    /// running with 48 bits keeps it there by offsetting PHYS_OFFSET.
    va_bits: u32,
    text: u64,
    end: u64,
    stext: u64,
    swapper_pg_dir: u64,
    init_uts_ns: u64,
    linux_banner: u64,
    kimage_voffset: u64,
    memstart_addr: u64,
    notes: Option<(u64, u64)>,
}

impl Kernel {
    /// Describe a kernel by its Image, System.map (`address type name` per
    /// line) and .config.
    pub fn new(image: &[u8], system_map: &str, config: &str) -> Result<Self, String> {
        let va_bits = config
            .lines()
            .find_map(|line| line.strip_prefix("CONFIG_ARM64_VA_BITS="))
            .ok_or("kernel config lacks CONFIG_ARM64_VA_BITS")?
            .parse()
            .map_err(|e| format!("CONFIG_ARM64_VA_BITS: {e}"))?;
        let mut table = std::collections::HashMap::new();
        for line in system_map.lines() {
            let mut fields = line.split_whitespace();
            let (Some(address), Some(_), Some(name), None) =
                (fields.next(), fields.next(), fields.next(), fields.next())
            else {
                return Err(format!("System.map line {line:?}"));
            };
            let address = u64::from_str_radix(address, 16)
                .map_err(|e| format!("System.map address in {line:?}: {e}"))?;
            table.insert(name, address);
        }
        let symbol = |name: &str| {
            table
                .get(name)
                .copied()
                .ok_or_else(|| format!("System.map lacks {name}"))
        };
        let (text, end) = (symbol("_text")?, symbol("_end")?);
        if end <= text {
            return Err("System.map has _end before _text".into());
        }
        let notes = symbol("__start_notes")
            .ok()
            .zip(symbol("__stop_notes").ok());
        if let Some((start, stop)) = notes {
            if stop < start {
                return Err("System.map has __stop_notes before __start_notes".into());
            }
        }
        Ok(Self {
            image: sha2::Sha256::digest(image).into(),
            va_bits,
            text,
            end,
            stext: symbol("_stext")?,
            swapper_pg_dir: symbol("swapper_pg_dir")?,
            init_uts_ns: symbol("init_uts_ns")?,
            linux_banner: symbol("linux_banner")?,
            kimage_voffset: symbol("kimage_voffset")?,
            memstart_addr: symbol("memstart_addr")?,
            notes,
        })
    }
}

/// One stopped vCPU's registers.
#[derive(Clone, Debug, Default)]
pub(super) struct Cpu {
    pub x: [u64; 31],
    pub pc: u64,
    pub pstate: u64,
    pub sp_el0: u64,
    pub sp_el1: u64,
    pub tcr_el1: u64,
}

/// A live boot's state as a core needs it.
pub(super) struct Guest<'a> {
    /// The boot's kernel Image, whose header gives its load offset.
    pub kernel: &'a [u8],
    /// Guest physical RAM segments: base address and bytes.
    pub ram: Vec<(u64, &'a [u8])>,
    pub cpu: Cpu,
}

/// What a written core describes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CoreInfo {
    /// The kernel release, as the guest's `linux_banner` states it.
    pub release: String,
    /// The guest kernel's GNU build ID, in hexadecimal.
    pub build_id: Option<String>,
    pub phys_offset: u64,
    pub kimage_voffset: u64,
    /// The configured virtual address bits, and those TCR_EL1 enables.
    pub va_bits: u32,
    pub va_bits_actual: u32,
    pub page_size: u64,
    /// The mode the vCPU stopped in: `EL0t`, `EL1t` or `EL1h`.
    pub mode: &'static str,
    pub pc: u64,
    /// The core file's length.
    pub bytes: u64,
}

impl Snapshot {
    /// Write an ELF core of this snapshot's live boot to `out`, for the guest
    /// kernel that `kernel` describes. Reads the snapshot only; a retained
    /// snapshot is copied out of its worker first. Fails for a snapshot
    /// between boots or before the kernel set up its mappings.
    pub fn write_vmcore(&self, kernel: &Kernel, out: &mut impl Write) -> Result<CoreInfo, String> {
        self.with_guest(|guest| write(&guest, kernel, out))
    }
}

struct Layout {
    /// The kernel's `memstart_addr`, as it reports PHYS_OFFSET.
    phys_offset: u64,
    kimage_voffset: u64,
    kimage_pa: u64,
    /// The configured virtual address bits, which place the linear map.
    va_bits: u32,
    /// The virtual address bits TCR_EL1 enables.
    va_bits_actual: u32,
    page_size: u64,
}

impl Layout {
    /// The linear-map address of a physical address: arm64 `__phys_to_virt`.
    fn linear(&self, physical: u64) -> u64 {
        physical.wrapping_sub(self.phys_offset) | (u64::MAX << self.va_bits)
    }
}

fn physical<'a>(guest: &Guest<'a>, address: u64, length: usize) -> Option<&'a [u8]> {
    guest.ram.iter().find_map(|&(base, bytes)| {
        let start = usize::try_from(address.checked_sub(base)?).ok()?;
        bytes.get(start..start.checked_add(length)?)
    })
}

fn word(bytes: &[u8]) -> u64 {
    u64::from_le_bytes(bytes[..8].try_into().expect("eight bytes"))
}

fn layout(guest: &Guest<'_>, kernel: &Kernel) -> Result<Layout, String> {
    if <[u8; 32]>::from(sha2::Sha256::digest(guest.kernel)) != kernel.image {
        return Err("the snapshot booted a different kernel Image than the one described".into());
    }
    let header = guest.kernel.get(..64).ok_or("kernel Image header")?;
    let base = guest.ram.first().ok_or("snapshot has no RAM")?.0;
    // The PV loader places the Image at RAM base plus its text offset.
    let kimage_pa = base
        .checked_add(word(&header[8..]))
        .ok_or("kernel Image text offset overflow")?;
    let kimage_voffset = kernel.text.wrapping_sub(kimage_pa);
    let kernel_word = |symbol: u64| {
        physical(guest, symbol.wrapping_sub(kimage_voffset), 8)
            .map(word)
            .ok_or_else(|| format!("kernel variable at {symbol:#x} is outside RAM"))
    };
    match kernel_word(kernel.kimage_voffset)? {
        0 => return Err("the guest kernel has not set up its mappings yet".into()),
        value if value != kimage_voffset => {
            return Err(format!(
                "the guest kernel runs at kimage_voffset {value:#x}, not {kimage_voffset:#x}: \
                 System.map is not this guest's kernel, or it moved itself"
            ))
        }
        _ => {}
    }
    let tcr = guest.cpu.tcr_el1;
    let va_bits_actual = 64 - ((tcr >> 16) & 0x3f) as u32;
    let page_size = match (tcr >> 30) & 3 {
        1 => 16 << 10,
        2 => 4 << 10,
        3 => 64 << 10,
        _ => {
            return Err(format!(
                "TCR_EL1 {tcr:#x} has no kernel translation granule"
            ))
        }
    };
    if !(36..=kernel.va_bits).contains(&va_bits_actual) || kernel.va_bits > 52 {
        return Err(format!(
            "TCR_EL1 {tcr:#x} gives {va_bits_actual} virtual address bits to a kernel built for {}",
            kernel.va_bits
        ));
    }
    // A kernel built for more address bits than it runs with lowers
    // memstart_addr by the difference of the two PAGE_OFFSETs.
    let phys_offset = kernel_word(kernel.memstart_addr)?;
    let lowered = (1u64 << kernel.va_bits) - (1u64 << va_bits_actual);
    if phys_offset == u64::MAX || phys_offset.wrapping_add(lowered) > base {
        return Err(format!(
            "the guest kernel has not set up its linear map yet (memstart_addr {phys_offset:#x})"
        ));
    }
    Ok(Layout {
        phys_offset,
        kimage_voffset,
        kimage_pa,
        va_bits: kernel.va_bits,
        va_bits_actual,
        page_size,
    })
}

fn kernel_bytes<'a>(
    guest: &Guest<'a>,
    layout: &Layout,
    address: u64,
    length: usize,
) -> Option<&'a [u8]> {
    physical(guest, address.wrapping_sub(layout.kimage_voffset), length)
}

fn release(guest: &Guest<'_>, layout: &Layout, kernel: &Kernel) -> Result<String, String> {
    let banner = kernel_bytes(guest, layout, kernel.linux_banner, 256)
        .ok_or("linux_banner is outside RAM")?;
    let banner = &banner[..banner.iter().position(|&b| b == 0).unwrap_or(banner.len())];
    let banner = std::str::from_utf8(banner).map_err(|_| "linux_banner is not UTF-8")?;
    banner
        .strip_prefix("Linux version ")
        .and_then(|rest| rest.split_whitespace().next())
        .map(str::to_owned)
        .ok_or_else(|| format!("linux_banner {banner:?}"))
}

fn build_id(guest: &Guest<'_>, layout: &Layout, kernel: &Kernel) -> Option<String> {
    let (start, stop) = kernel.notes?;
    let length = usize::try_from(stop.checked_sub(start)?).ok()?;
    let notes = kernel_bytes(guest, layout, start, length)?;
    let mut at: usize = 0;
    while let Some(header) = notes.get(at..).and_then(|rest| rest.get(..12)) {
        let field =
            |offset: usize| u32::from_le_bytes(header[offset..offset + 4].try_into().unwrap());
        let (name, desc, kind) = (field(0) as usize, field(4) as usize, field(8));
        let name_at = at.checked_add(12)?;
        let name_end = name_at.checked_add(name)?;
        let name_padded = name.checked_next_multiple_of(4)?;
        let desc_at = name_at.checked_add(name_padded)?;
        let owner = notes.get(name_at..name_end)?;
        if kind == NT_GNU_BUILD_ID && owner == b"GNU\0" {
            let desc_end = desc_at.checked_add(desc)?;
            let id = notes.get(desc_at..desc_end)?;
            return Some(id.iter().map(|b| format!("{b:02x}")).collect());
        }
        let desc_padded = desc.checked_next_multiple_of(4)?;
        at = desc_at.checked_add(desc_padded)?;
    }
    None
}

/// The vmcoreinfo the kernel's own crash support would write, as far as it
/// needs no type information.
fn vmcoreinfo(
    kernel: &Kernel,
    layout: &Layout,
    release: &str,
    build_id: Option<&str>,
    tcr: u64,
) -> String {
    let mut text = format!("OSRELEASE={release}\n");
    if let Some(id) = build_id {
        text += &format!("BUILD-ID={id}\n");
    }
    text += &format!("PAGESIZE={}\n", layout.page_size);
    for (name, address) in [
        ("init_uts_ns", kernel.init_uts_ns),
        ("swapper_pg_dir", kernel.swapper_pg_dir),
        ("_stext", kernel.stext),
    ] {
        text += &format!("SYMBOL({name})={address:x}\n");
    }
    text += &format!("NUMBER(VA_BITS)={}\n", layout.va_bits);
    text += &format!("NUMBER(kimage_voffset)={:#x}\n", layout.kimage_voffset);
    text += &format!("NUMBER(PHYS_OFFSET)={:#x}\n", layout.phys_offset);
    // The guest's own kimage_voffset matched System.map's: no KASLR offset.
    text += "KERNELOFFSET=0\n";
    text += "NUMBER(KERNELPACMASK)=0x0\n";
    text += &format!("NUMBER(TCR_EL1_T1SZ)={:#x}\n", (tcr >> 16) & 0x3f);
    text
}

fn mode(pstate: u64) -> Result<&'static str, String> {
    match pstate & 0xf {
        0b0000 => Ok("EL0t"),
        0b0100 => Ok("EL1t"),
        0b0101 => Ok("EL1h"),
        other => Err(format!("vCPU stopped in unexpected mode {other:#06b}")),
    }
}

fn prstatus(cpu: &Cpu) -> Result<Vec<u8>, String> {
    let mut desc = vec![0; PRSTATUS_BYTES];
    let sp = match mode(cpu.pstate)? {
        "EL1h" => cpu.sp_el1,
        _ => cpu.sp_el0,
    };
    // As QEMU's dump-guest-memory does, a hypervisor's core numbers each
    // vCPU's note by its CPU plus one: the PV guest has CPU 0 only.
    desc[PRSTATUS_PID..PRSTATUS_PID + 4].copy_from_slice(&1u32.to_le_bytes());
    let registers = cpu.x.iter().chain([&sp, &cpu.pc, &cpu.pstate]);
    for (index, value) in registers.enumerate() {
        let at = PRSTATUS_REGISTERS + index * 8;
        desc[at..at + 8].copy_from_slice(&value.to_le_bytes());
    }
    Ok(desc)
}

fn note(out: &mut Vec<u8>, name: &str, kind: u32, desc: &[u8]) {
    let name = [name.as_bytes(), &[0]].concat();
    for field in [name.len() as u32, desc.len() as u32, kind] {
        out.extend_from_slice(&field.to_le_bytes());
    }
    for part in [&name[..], desc] {
        out.extend_from_slice(part);
        out.resize(out.len().next_multiple_of(4), 0);
    }
}

struct Load {
    offset: u64,
    virtual_address: u64,
    physical_address: u64,
    length: u64,
}

fn header(phdrs: &[(u32, Load)], align: u64) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(b"\x7fELF\x02\x01\x01");
    out.resize(16, 0);
    out.extend_from_slice(&4u16.to_le_bytes()); // ET_CORE
    out.extend_from_slice(&EM_AARCH64.to_le_bytes());
    out.extend_from_slice(&1u32.to_le_bytes());
    out.extend_from_slice(&0u64.to_le_bytes()); // entry
    out.extend_from_slice(&64u64.to_le_bytes()); // program headers
    out.extend_from_slice(&0u64.to_le_bytes()); // no sections
    out.extend_from_slice(&0u32.to_le_bytes());
    for half in [64u16, 56, phdrs.len() as u16, 0, 0, 0] {
        out.extend_from_slice(&half.to_le_bytes());
    }
    for (kind, load) in phdrs {
        let (flags, align) = if *kind == 1 { (7u32, align) } else { (0, 0) };
        out.extend_from_slice(&kind.to_le_bytes());
        out.extend_from_slice(&flags.to_le_bytes());
        for field in [
            load.offset,
            load.virtual_address,
            load.physical_address,
            load.length,
            load.length,
            align,
        ] {
            out.extend_from_slice(&field.to_le_bytes());
        }
    }
    out
}

fn write(guest: &Guest<'_>, kernel: &Kernel, out: &mut impl Write) -> Result<CoreInfo, String> {
    let layout = layout(guest, kernel)?;
    let release = release(guest, &layout, kernel)?;
    let build_id = build_id(guest, &layout, kernel);
    let info = vmcoreinfo(
        kernel,
        &layout,
        &release,
        build_id.as_deref(),
        guest.cpu.tcr_el1,
    );
    let mut notes = Vec::new();
    note(&mut notes, "CORE", NT_PRSTATUS, &prstatus(&guest.cpu)?);
    note(&mut notes, "VMCOREINFO", 0, info.as_bytes());

    let count = guest.ram.len() + 2;
    let notes_at = 64 + 56 * count as u64;
    let mut at = (notes_at + notes.len() as u64).next_multiple_of(DATA_ALIGN);
    let mut phdrs = vec![(
        4,
        Load {
            offset: notes_at,
            virtual_address: 0,
            physical_address: 0,
            length: notes.len() as u64,
        },
    )];
    let mut kimage = None;
    let image_length = kernel.end - kernel.text;
    let kimage_end = layout.kimage_pa.checked_add(image_length);
    for &(base, bytes) in &guest.ram {
        let length = bytes.len() as u64;
        let seg_end = base.checked_add(length);
        if layout.kimage_pa >= base && kimage_end.zip(seg_end).is_some_and(|(ke, se)| ke <= se) {
            let offset = at
                .checked_add(layout.kimage_pa - base)
                .ok_or("core file offset overflow")?;
            kimage = Some(Load {
                offset,
                virtual_address: kernel.text,
                physical_address: layout.kimage_pa,
                length: image_length,
            });
        }
        phdrs.push((
            1,
            Load {
                offset: at,
                virtual_address: layout.linear(base),
                physical_address: base,
                length,
            },
        ));
        at += length.next_multiple_of(DATA_ALIGN);
    }
    phdrs.push((
        1,
        kimage.ok_or("the kernel image is not inside one RAM segment")?,
    ));

    let io = |e: std::io::Error| format!("core write: {e}");
    let mut head = header(&phdrs, layout.page_size);
    head.extend_from_slice(&notes);
    let mut written = head.len() as u64;
    out.write_all(&head).map_err(io)?;
    for (index, &(_, bytes)) in guest.ram.iter().enumerate() {
        let start = phdrs[index + 1].1.offset;
        out.write_all(&vec![0; (start - written) as usize])
            .map_err(io)?;
        out.write_all(bytes).map_err(io)?;
        written = start + bytes.len() as u64;
    }
    out.flush().map_err(io)?;
    Ok(CoreInfo {
        release,
        build_id,
        phys_offset: layout.phys_offset,
        kimage_voffset: layout.kimage_voffset,
        va_bits: layout.va_bits,
        va_bits_actual: layout.va_bits_actual,
        page_size: layout.page_size,
        mode: mode(guest.cpu.pstate)?,
        pc: guest.cpu.pc,
        bytes: written,
    })
}

#[cfg(test)]
mod tests;
