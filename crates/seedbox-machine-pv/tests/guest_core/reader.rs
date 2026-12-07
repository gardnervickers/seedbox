//! A minimal reader of a guest kernel core, independent of drgn: kernel
//! virtual addresses through the core's program headers, and task_struct
//! member offsets from the debug vmlinux's DWARF.
use gimli::{AttributeValue, EndianSlice, LittleEndian, UnitOffset};

type Slice<'a> = EndianSlice<'a, LittleEndian>;

fn u16_at(bytes: &[u8], at: usize) -> u16 {
    u16::from_le_bytes(bytes[at..at + 2].try_into().unwrap())
}
fn u32_at(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap())
}
fn u64_at(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap())
}

/// The loadable segments of an ELF core, by virtual address.
pub struct Core<'a> {
    bytes: &'a [u8],
    /// (virtual address, length, file offset)
    loads: Vec<(u64, u64, u64)>,
}

impl<'a> Core<'a> {
    pub fn new(bytes: &'a [u8]) -> Self {
        assert_eq!(&bytes[..4], b"\x7fELF");
        assert_eq!(u16_at(bytes, 16), 4, "ET_CORE");
        let (offset, count) = (u64_at(bytes, 32) as usize, u16_at(bytes, 56) as usize);
        let loads = (0..count)
            .map(|index| offset + index * 56)
            .filter(|&at| u32_at(bytes, at) == 1)
            .map(|at| {
                (
                    u64_at(bytes, at + 16),
                    u64_at(bytes, at + 32),
                    u64_at(bytes, at + 8),
                )
            })
            .collect();
        Self { bytes, loads }
    }
    pub fn read(&self, address: u64, length: usize) -> &'a [u8] {
        let &(base, _, offset) = self
            .loads
            .iter()
            .find(|&&(base, size, _)| address >= base && address + length as u64 <= base + size)
            .unwrap_or_else(|| panic!("{address:#x} is not in the core"));
        let at = (offset + address - base) as usize;
        &self.bytes[at..at + length]
    }
    pub fn word(&self, address: u64) -> u64 {
        u64_at(self.read(address, 8), 0)
    }
    pub fn comm(&self, address: u64) -> String {
        let bytes = self.read(address, 16);
        let end = bytes.iter().position(|&b| b == 0).unwrap_or(16);
        String::from_utf8_lossy(&bytes[..end]).into_owned()
    }
}

/// Byte offsets of the task_struct members the census needs.
#[derive(Debug, Default)]
pub struct TaskLayout {
    pub tasks: u64,
    pub pid: u64,
    pub comm: u64,
}

fn section<'a>(elf: &'a [u8], wanted: &str) -> &'a [u8] {
    let shoff = u64_at(elf, 40) as usize;
    let (size, count, names) = (
        u16_at(elf, 58) as usize,
        u16_at(elf, 60) as usize,
        u16_at(elf, 62) as usize,
    );
    let header = |index: usize| shoff + index * size;
    let strings = u64_at(elf, header(names) + 24) as usize;
    for index in 0..count {
        let at = header(index);
        let name = &elf[strings + u32_at(elf, at) as usize..];
        let name = &name[..name.iter().position(|&b| b == 0).unwrap()];
        if name == wanted.as_bytes() {
            let (offset, length) = (u64_at(elf, at + 24) as usize, u64_at(elf, at + 32) as usize);
            return &elf[offset..offset + length];
        }
    }
    &[]
}

impl TaskLayout {
    /// Find the first complete `struct task_struct` in a vmlinux's DWARF.
    pub fn from_vmlinux(elf: &[u8]) -> Self {
        let dwarf = gimli::Dwarf::load(|id| {
            Ok::<_, gimli::Error>(Slice::new(section(elf, id.name()), LittleEndian))
        })
        .unwrap();
        let mut units = dwarf.units();
        while let Some(header) = units.next().unwrap() {
            let unit = dwarf.unit(header).unwrap();
            let mut entries = unit.entries();
            while let Some((_, entry)) = entries.next_dfs().unwrap() {
                if entry.tag() != gimli::DW_TAG_structure_type
                    || entry.attr(gimli::DW_AT_declaration).unwrap().is_some()
                {
                    continue;
                }
                let Some(name) = entry.attr_value(gimli::DW_AT_name).unwrap() else {
                    continue;
                };
                if dwarf.attr_string(&unit, name).unwrap().slice() != b"task_struct" {
                    continue;
                }
                let mut layout = Self::default();
                let mut found = 0;
                members(&dwarf, &unit, entry.offset(), 0, &mut |name, offset| {
                    let slot = match name {
                        "tasks" => &mut layout.tasks,
                        "pid" => &mut layout.pid,
                        "comm" => &mut layout.comm,
                        _ => return,
                    };
                    *slot = offset;
                    found += 1;
                });
                assert_eq!(found, 3, "task_struct lacks tasks, pid or comm");
                return layout;
            }
        }
        panic!("vmlinux has no DWARF for struct task_struct");
    }
}

/// Visit the named members of a structure, descending into anonymous
/// structures and unions with their offsets added.
fn members(
    dwarf: &gimli::Dwarf<Slice<'_>>,
    unit: &gimli::Unit<Slice<'_>>,
    structure: UnitOffset,
    base: u64,
    visit: &mut dyn FnMut(&str, u64),
) {
    let mut tree = unit.entries_tree(Some(structure)).unwrap();
    let mut children = tree.root().unwrap().children();
    while let Some(child) = children.next().unwrap() {
        let entry = child.entry();
        if entry.tag() != gimli::DW_TAG_member {
            continue;
        }
        let offset = base
            + match entry.attr_value(gimli::DW_AT_data_member_location).unwrap() {
                Some(value) => value.udata_value().expect("constant member offset"),
                None => 0,
            };
        match entry.attr_value(gimli::DW_AT_name).unwrap() {
            Some(name) => {
                let name = dwarf.attr_string(unit, name).unwrap();
                visit(&name.to_string_lossy(), offset);
            }
            None => {
                if let Some(AttributeValue::UnitRef(inner)) =
                    entry.attr_value(gimli::DW_AT_type).unwrap()
                {
                    members(dwarf, unit, inner, offset, visit);
                }
            }
        }
    }
}

/// One process the kernel lists: a thread group leader.
pub fn processes(core: &Core<'_>, layout: &TaskLayout, init_task: u64) -> Vec<(i32, String)> {
    let head = init_task + layout.tasks;
    let mut out = Vec::new();
    let mut next = core.word(head);
    while next != head {
        let task = next - layout.tasks;
        let pid = u32_at(core.read(task + layout.pid, 4), 0) as i32;
        out.push((pid, core.comm(task + layout.comm)));
        assert!(
            out.len() < 1 << 16,
            "task list does not return to init_task"
        );
        next = core.word(next);
    }
    out
}
