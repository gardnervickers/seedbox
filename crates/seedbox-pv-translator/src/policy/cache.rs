// SPDX-License-Identifier: GPL-2.0
//! Translation cache shared by every thread of one `mm_struct`. A thread
//! mutates it only while stopped in the kernel, and no call that can sleep
//! runs between the first mutation and a consistent cache again, so a
//! sibling thread never observes a half-written publication.
//! The backing store can be Linux shmem pages or byte arrays in a host test.
use super::{
    arena::{Page, PAGE, SLOT},
    branch, pack, Block, Exit, Layout, Task, CODE, WORDS,
};

pub use crate::launch::INDEX;
// Keep chains short as the arena fills. The direct target array
// only stores fast entries and costs four times as much per site.
pub(crate) const BUCKETS: u32 = 65536;
pub(crate) const FAST_SLOTS: u32 = 65536;
pub(crate) const TARGETS: u32 = INDEX + 4 * BUCKETS;
pub const ARENA: u32 = TARGETS + 16 * FAST_SLOTS;
pub(crate) const CHAIN: usize = 12;
pub(crate) const NEXT: u32 = 16;
const HEADER: usize = CODE as usize;
const PENDING: usize = 256;
// Several branches can converge on the same unpublished target.
const CALLERS: usize = 4;
// Direct-mapped cache of fixed syscall return continuations.
const CONTINUATIONS: usize = 16;
const _: () = {
    assert!(BUCKETS.is_power_of_two() && FAST_SLOTS.is_power_of_two());
    assert!(TARGETS.is_multiple_of(4096) && TARGETS >> 12 < 4096);
};

/// A cache page has two numbers. The shmem file starts at the control
/// page, but the pin table starts at the first read-only index page.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Location {
    slot: u32,
    file_page: u32,
    pub(crate) within: u32,
}

const PAGE_BYTES: u32 = PAGE as u32;
const INDEX_PAGES: u32 = (ARENA - INDEX) / PAGE_BYTES;
const _: () = assert!(core::mem::size_of::<Location>() == 12);

impl Location {
    pub(super) fn new(off: u32, length: u32) -> Option<Self> {
        if !(INDEX..length).contains(&off) || !length.is_multiple_of(PAGE_BYTES) {
            return None;
        }
        Some(Self {
            slot: (off - INDEX) / PAGE_BYTES,
            file_page: off / PAGE_BYTES,
            within: off % PAGE_BYTES,
        })
    }

    pub fn offset(self) -> u32 {
        self.file_page * PAGE_BYTES + self.within
    }

    pub fn slot(self) -> usize {
        self.slot as usize
    }
}

/// Recovery and final return may only touch resident storage.
pub trait Pinned {
    fn length(&self) -> u32;
    fn pinned(&self, at: Location) -> Option<&Page>;
    fn clear_index(&mut self, count: u32);
}

/// Only release publishes a new chain head. All offsets and publication
/// spans are checked before handing a page to the storage provider.
pub trait Pages: Pinned {
    /// Pin the backing page, allocating it when it is still cold. This is
    /// the only storage call that can sleep, so it runs before any shared
    /// cache field has been mutated.
    fn pin(&mut self, at: Location) -> Option<&mut Page>;
    /// Already pinned storage. Never allocates, so it never sleeps and a
    /// sibling thread of the same address space cannot run during it.
    fn writable(&mut self, at: Location) -> Option<&mut Page>;
    fn sync(&mut self, at: Location, len: u32) -> Option<()>;
    fn release(&mut self, at: Location, value: u32) -> Option<()>;
}

/// Pin one checked offset before publication mutates the cache.
fn pin(pages: &mut impl Pages, off: u32) -> Option<()> {
    let at = Location::new(off, pages.length())?;
    pages.pin(at)?;
    Some(())
}

/// Pin every page a publication writes. Allocation can sleep, so this runs
/// with no borrow of the shared cache held and before the switch re-check.
pub fn pin_pages(pages: &mut impl Pages, offsets: &[u32]) -> Option<()> {
    for &off in offsets {
        pin(pages, off)?;
    }
    Some(())
}

fn bytes(pages: &mut impl Pages, off: u32) -> Option<&mut [u8]> {
    let at = Location::new(off, pages.length())?;
    pages.writable(at)?.get_mut(at.within as usize..)
}

fn resident(pages: &impl Pinned, off: u32) -> Option<&[u8]> {
    let at = Location::new(off, pages.length())?;
    pages.pinned(at)?.get(at.within as usize..)
}

fn sync(pages: &mut impl Pages, off: u32, len: u32) -> Option<()> {
    let at = Location::new(off, pages.length())?;
    if off < ARENA || (off | len) & 3 != 0 || len == 0 || len > PAGE_BYTES - at.within {
        return None;
    }
    pages.sync(at, len)
}

fn resident32(pages: &impl Pinned, off: u32) -> Option<u32> {
    Some(u32::from_le_bytes(*resident(pages, off)?.first_chunk()?))
}

/// Read a chain head without pinning anything. Publication pins an index
/// page before it installs the first entry on it, so an unpinned bucket
/// page cannot hold a head and reads as empty.
fn head(pages: &impl Pinned, off: u32) -> u32 {
    resident32(pages, off).unwrap_or(0)
}

fn write32(pages: &mut impl Pages, off: u32, value: u32) -> Option<()> {
    *bytes(pages, off)?.first_chunk_mut()? = value.to_le_bytes();
    Some(())
}

fn write64(pages: &mut impl Pages, off: u32, value: u64) -> Option<()> {
    *bytes(pages, off)?.first_chunk_mut()? = value.to_le_bytes();
    Some(())
}

fn bucket(pc: u64) -> u32 {
    INDEX + (((pc ^ (pc >> 14)) as u32) & ((BUCKETS - 1) << 2))
}

fn fast_slot(pc: u64) -> u32 {
    TARGETS + 16 * ((pc as u32 >> 2) & (FAST_SLOTS - 1))
}

enum Lookup {
    Miss,
    Hit(u32, Layout),
}

#[derive(Clone, Copy)]
struct Header {
    pc: u64,
    next: u32,
    layout: Layout,
}

impl Header {
    fn read(pages: &impl Pinned, off: u32) -> Option<Self> {
        let b = resident(pages, off)?;
        Some(Self {
            pc: u64::from_le_bytes(*b.first_chunk()?),
            next: u32::from_le_bytes(*b.get(16..)?.first_chunk()?),
            layout: Layout::read(b.get(20..)?)?,
        })
    }
}

fn write_words(dst: &mut [u8], words: &[u32]) -> Option<()> {
    let (out, tail) = dst.as_chunks_mut::<4>();
    if !tail.is_empty() || out.len() != words.len() {
        return None;
    }
    for (d, &w) in out.iter_mut().zip(words) {
        *d = w.to_le_bytes();
    }
    Some(())
}

// Materialize just the active prefix. Header offsets also form the ABI
// with dispatch.S. A block never straddles two pages.
pub(super) fn encode(data: &mut [u8], b: &Block, l: Layout, next: u32) -> Option<()> {
    let slot = data.get_mut(..usize::from(l.size))?;
    let (head, _) = slot.split_first_chunk_mut::<HEADER>()?;
    head[..8].copy_from_slice(&b.pc.to_le_bytes());
    head[8..16].copy_from_slice(&b.generation.to_le_bytes());
    head[16..20].copy_from_slice(&next.to_le_bytes());
    head[20..22].copy_from_slice(&l.size.to_le_bytes());
    head[22..24].copy_from_slice(&l.source.to_le_bytes());
    head[24..].copy_from_slice(&[
        l.count,
        l.allowance,
        l.emitted,
        l.results[0],
        l.results[1],
        l.flags,
        l.guard,
        l.entry,
    ]);

    let words = usize::from(l.emitted) + usize::from(l.guard);
    let pool = HEADER + 4 * words.next_multiple_of(2);
    let source = usize::from(l.source);
    let rows = source + 4 * usize::from(l.count);
    write_words(
        slot.get_mut(HEADER..HEADER + 4 * words)?,
        b.code.get(..words)?,
    )?;
    write_words(
        slot.get_mut(pool..source)?,
        b.code.get(128 - 2 * usize::from(b.literals)..)?,
    )?;
    write_words(
        slot.get_mut(source..rows)?,
        b.source.get(..usize::from(l.count))?,
    )?;
    let steps = slot.get_mut(rows..rows + 2 * usize::from(l.emitted))?;
    for (dst, step) in steps.as_chunks_mut::<2>().0.iter_mut().zip(&b.steps) {
        *dst = [step.word, step.restore];
    }
    Some(())
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct Stats {
    pub hits: u64,
    pub misses: u64,
    pub compilations: u64,
    pub resets: u64,
    pub charges: u64,
    pub words: u64,
    pub emitted: u64,
    pub refreshes: u64,
    pub pages: u64,
    pub row_bytes: u64,
    pub peak_bytes: u64,
    pub collisions: u64,
    pub execute_only: u64,
    pub abandoned: u64,
    pub debits: u64,
    /// Words compiled as the undefined encoding, counted at publication.
    /// A block can be published with one that never executes, so this bounds
    /// the undefined words a workload reached, and a workload whose text
    /// contains no trap word of its own must leave it at zero.
    pub undefined: u64,
}

const _: () = assert!(core::mem::size_of::<Stats>() == 128);

impl Exit {
    // Check even deferred patches before changing any published state.
    fn valid(self, block: &Block) -> bool {
        use super::Link;
        if self.site == 0 {
            return false;
        }
        if u32::from(self.site) >= block.emitted || !(1..=block.literals).contains(&self.literal) {
            return false;
        }
        match Link::decode(self.kind) {
            Some(Link::Saved) => true,
            Some(Link::Plain) => self.site >= 2,
            Some(Link::Call) => self.site >= 8,
            Some(Link::Cond19 | Link::Test14) => {
                self.condition != 0 && self.condition < self.site.saturating_sub(2)
            }
            None => false,
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Pending {
    pc: u64,
    // Zero means empty. A static link names a block, a return with no
    // static exit names its first guard instruction.
    source: u32,
    exit: Exit,
}

impl Pending {
    fn patch(
        self,
        pages: &mut impl Pages,
        target: Layout,
        dest: u32,
        published: bool,
    ) -> Option<()> {
        // A return probe has no static exit. Load the expected logical
        // PC from the destination header. A match branches straight to
        // its X17 restore. Keep the general lookup if either is too far.
        if self.exit.site == 0 {
            let probe = self.source;
            let load = (i64::from(dest) - i64::from(probe)) / 4;
            // The third guard word branches one word past the pair load.
            let jump = load + i64::from(target.entry) - 1;
            let near = -(1 << 18)..(1 << 18);
            if target.flags & super::FIXED != 0 && near.contains(&load) && near.contains(&jump) {
                let imm = |d: i64| (d as u32 & 0x7ffff) << 5;
                write32(pages, probe, 0x5800_0011 | imm(load))?;
                write32(pages, probe + 8, 0xb400_0011 | imm(jump))?;
                sync(pages, probe, 12)?;
            }
            return Some(());
        }
        let p = branch(self.source, self.exit, dest, target)?;
        let slot = bytes(pages, p.offset)?.first_chunk_mut::<4>()?;
        let word = u32::from_le_bytes(*slot);
        *slot = ((word & p.keep) | p.bits).to_le_bytes();
        if published {
            sync(pages, p.offset, 4)?;
        }
        Some(())
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Continuation {
    pc: u64,
    debit: u32,
    _pad: u32,
}

// The kernel allocates this zero-initialized opaque state. Only integers
// and arrays of integers live here. No kernel or user references persist.
#[repr(C)]
pub struct Cache {
    pub base: u64,
    pub length: u32,
    pub capacity: u32,
    used: u32,
    cursor: u32,
    row_bytes: u32,
    pub has_fixed: u8,
    pub stats: Stats,
    continuations: [Continuation; CONTINUATIONS],
    pending: [[Pending; CALLERS]; PENDING],
}

impl Default for Cache {
    fn default() -> Self {
        Self {
            base: 0,
            length: 0,
            capacity: 0,
            used: 0,
            cursor: 0,
            row_bytes: 0,
            has_fixed: 0,
            stats: Stats::default(),
            continuations: [Continuation::default(); CONTINUATIONS],
            pending: [[Pending::default(); CALLERS]; PENDING],
        }
    }
}

impl Cache {
    pub fn init(&mut self, base: u64, length: u32, capacity: u32) {
        self.base = base;
        self.length = length;
        self.capacity = capacity;
        self.cursor = ARENA;
    }

    pub fn destination(&self) -> u32 {
        if self.used == self.capacity || self.cursor == self.length {
            ARENA
        } else {
            self.cursor
        }
    }

    pub fn contains(&self, off: u64) -> bool {
        (u64::from(ARENA)..u64::from(self.cursor)).contains(&off)
    }

    pub(super) fn private_address(&self, address: u64) -> bool {
        address.wrapping_sub(self.base) < u64::from(self.length)
    }

    pub fn reset(&mut self, pages: &mut impl Pinned) {
        pages.clear_index(INDEX_PAGES);
        self.used = 0;
        self.cursor = ARENA;
        self.row_bytes = 0;
        self.has_fixed = 0;
        self.continuations.fill(Continuation::default());
        self.pending.as_flattened_mut().fill(Pending::default());
        self.stats.resets += 1;
    }

    /// The pages `publish` writes: the destination slot, the fast target and
    /// the bucket. The caller pins them before publication mutates anything,
    /// with no borrow of this cache held, because pinning can sleep. Nothing
    /// after that allocates, so a publication cannot be interrupted with the
    /// cache half written. Both index pages stay pinned for the life of the
    /// address space, so later lookups for the same PC find them resident.
    pub fn publication_pages(&self, pc: u64) -> [u32; 3] {
        [self.destination(), fast_slot(pc), bucket(pc)]
    }

    fn pending(&mut self, pc: u64) -> &mut [Pending; CALLERS] {
        &mut self.pending[(pc as usize >> 2) % PENDING]
    }

    // Remember fixed syscall return edges through Linux. They may only target
    // immutable text for a full allowance, and the destination still debits.
    pub(super) fn continuation(&mut self, pages: &impl Pinned, pc: u64) -> Option<u32> {
        let idx = (pc as usize >> 2) & (CONTINUATIONS - 1);
        let entry = self.continuations[idx];
        if entry.pc == pc && entry.debit != 0 {
            return Some(entry.debit);
        }
        if let Some(Lookup::Hit(off, layout)) = Self::find(pages, pc, head(pages, bucket(pc))) {
            if layout.entry != 0 && layout.flags & super::FIXED != 0 {
                let debit = off + 4 * (u32::from(layout.entry) + 2);
                self.continuations[idx] = Continuation { pc, debit, _pad: 0 };
                return Some(debit);
            }
        }
        self.continuations[idx] = Continuation {
            pc,
            debit: 0,
            _pad: 0,
        };
        None
    }

    fn write_target(
        &self,
        pages: &mut impl Pages,
        pc: u64,
        off: u32,
        layout: Layout,
    ) -> Option<()> {
        if layout.entry != 0 {
            let pair = bytes(pages, fast_slot(pc))?.first_chunk_mut::<16>()?;
            let entry = self.base + u64::from(off) + 4 * u64::from(layout.entry);
            pair[..8].copy_from_slice(&pc.to_le_bytes());
            pair[8..].copy_from_slice(&entry.to_le_bytes());
        }
        Some(())
    }

    // A progress stop samples an actual destination. Refresh its fast
    // slot even if cold code displaced it after the original publication.
    // Only existing entries qualify, so both pages are already pinned and
    // nothing here allocates.
    pub(super) fn refresh_target(&self, pages: &mut impl Pages, pc: u64) -> Option<()> {
        let tag = resident(pages, fast_slot(pc))?.first_chunk::<8>()?;
        if *tag == pc.to_le_bytes() {
            return Some(());
        }
        if let Lookup::Hit(off, layout) = Self::find(pages, pc, head(pages, bucket(pc)))? {
            self.write_target(pages, pc, off, layout)?;
        }
        Some(())
    }

    fn install(&mut self, pages: &mut impl Pages, pc: u64, off: u32, layout: Layout) -> Option<()> {
        self.write_target(pages, pc, off, layout)?;
        pages.release(Location::new(bucket(pc), pages.length())?, off)?;
        let idx = (pc as usize >> 2) & (CONTINUATIONS - 1);
        if self.continuations[idx].pc == pc && layout.entry != 0 && layout.flags & super::FIXED != 0
        {
            // Skip the two restores. Linux still has live X14, X15, X17.
            self.continuations[idx].debit = off + 4 * (u32::from(layout.entry) + 2);
        }
        Some(())
    }

    fn link(&mut self, pages: &mut impl Pages, b: &Block, source: u32, exit: Exit) -> Option<()> {
        let start = 128 - 2 * usize::from(exit.literal);
        let &[lo, hi] = b.code.get(start..)?.first_chunk()?;
        let pc = u64::from(lo) | (u64::from(hi) << 32);
        let dest = if pc == b.pc {
            source
        } else {
            head(pages, bucket(pc))
        };
        self.connect(pages, pc, source, exit, dest)
    }

    /// Validate a return trap site without touching the cache. The words
    /// below sit in the block that is executing, so they are resident, and
    /// classification must not mutate anything: the patch runs only after
    /// the thread has recovered out of dispatch mode.
    pub(super) fn probe_site(pages: &impl Pinned, off: u32, second: bool) -> Option<u32> {
        let (back, words) = if second {
            (16, &super::RETURN_PROBE[3..])
        } else {
            (28, &super::RETURN_PROBE[..])
        };
        if off as usize % PAGE < CODE as usize + back as usize {
            return None;
        }
        let probe = off - back;
        for (i, &word) in words.iter().enumerate() {
            if resident32(pages, probe + 4 * i as u32)? != word {
                return None;
            }
        }
        Some(probe)
    }

    // The first two distinct returns capture X30 in X17 and populate up to
    // two inline target probes. The second trap restores SAVE_PAIR permanently.
    pub(super) fn learn(
        &mut self,
        pages: &mut impl Pages,
        off: u32,
        pc: u64,
        second: bool,
    ) -> Option<()> {
        let probe = Self::probe_site(pages, off, second)?;
        let word = if second {
            super::SAVE_PAIR
        } else {
            0xd420_0000 | (super::RETURN_TRAP2 << 5)
        };
        write32(pages, off, word)?;
        sync(pages, off, 4)?;
        let dest = head(pages, bucket(pc));
        self.connect(pages, pc, probe, Exit::default(), dest)
    }

    // Distinguish a missing target from an unreadable published header.
    fn find(pages: &impl Pinned, pc: u64, mut dest: u32) -> Option<Lookup> {
        for _ in 0..CHAIN {
            if dest == 0 {
                break;
            }
            let target = Header::read(pages, dest)?;
            if target.pc == pc && target.layout.entry != 0 {
                return Some(Lookup::Hit(dest, target.layout));
            }
            dest = target.next;
        }
        Some(Lookup::Miss)
    }

    fn connect(
        &mut self,
        pages: &mut impl Pages,
        pc: u64,
        source: u32,
        exit: Exit,
        dest: u32,
    ) -> Option<()> {
        if let Lookup::Hit(off, layout) = Self::find(pages, pc, dest)? {
            return Pending { pc, source, exit }.patch(pages, layout, off, false);
        }
        // Blocks append in address order. Take an empty slot (source
        // zero) or replace the earliest caller, retaining its slow exit.
        let slot = self.pending(pc).iter_mut().min_by_key(|p| p.source)?;
        *slot = Pending { pc, source, exit };
        Some(())
    }

    pub fn publish(
        &mut self,
        pages: &mut impl Pages,
        task: &mut Task,
        pc: u64,
        b: &Block,
    ) -> Option<()> {
        let links = b.links.get(..usize::from(b.link_count))?;
        if b.pc != pc
            || b.allowance != task.remaining
            || b.fixed != task.fixed
            || b.count > u32::from(task.available)
            || b.generation
                != if task.readable != 0 {
                    task.fetched_generation
                } else {
                    0
                }
            || (task.readable == 0 && b.guard != 0)
            || !links.iter().all(|exit| exit.valid(b))
        {
            return None;
        }
        let l = pack(b.into(), &b.steps)?;
        let off = self.destination();
        if off == ARENA && self.used != 0 {
            self.reset(pages);
        }
        let next = head(pages, bucket(pc));
        encode(bytes(pages, off)?, b, l, next)?;
        if l.entry != 0 {
            for incoming in self.pending(pc) {
                if incoming.source != 0 && incoming.pc == pc {
                    incoming.patch(pages, l, off, true)?;
                    incoming.source = 0;
                }
            }
        }
        for &exit in links {
            self.link(pages, b, off, exit)?;
        }
        let words = b.emitted + u32::from(b.guard);
        sync(pages, off + CODE, words * 4)?;
        self.used += 1;
        self.cursor = off + u32::from(l.size);
        if self.cursor as usize % PAGE > PAGE - SLOT {
            self.cursor = self.cursor.next_multiple_of(PAGE as u32);
        }
        self.row_bytes += 2 * b.emitted;
        self.stats.row_bytes = self.stats.row_bytes.max(u64::from(self.row_bytes));
        self.stats.peak_bytes = self.stats.peak_bytes.max(u64::from(self.cursor - ARENA));
        self.stats.compilations += 1;
        self.stats.words += u64::from(b.count);
        self.stats.emitted += u64::from(words);
        self.install(pages, pc, off, l)?;
        self.has_fixed |= b.fixed;
        task.ready = off;
        Some(())
    }

    // Search at most the same number of links as the fault-free dispatcher.
    // A JIT can switch back to an older version. Relink that entry at the
    // head, leaving the rest of the chain reachable.
    fn reuse(&mut self, pages: &mut impl Pages, b: &Block) -> Option<u32> {
        let head = head(pages, bucket(b.pc));
        let mut prev = 0;
        let mut off = head;
        for _ in 0..CHAIN {
            if off == 0 {
                break;
            }
            let h = Header::read(pages, off)?;
            let l = h.layout;
            if h.pc == b.pc
                && u32::from(l.allowance) == b.allowance
                && u32::from(l.count) <= b.count
            {
                let src = usize::from(l.source);
                let len = usize::from(l.count) * 4;
                let saved = bytes(pages, off)?.get(src..src + len)?;
                if saved
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .zip(&b.source)
                    .all(|(&a, &w)| u32::from_le_bytes(a) == w)
                {
                    write64(pages, off + 8, b.generation)?;
                    if prev != 0 {
                        write32(pages, prev + NEXT, h.next)?;
                        write32(pages, off + NEXT, head)?;
                        self.install(pages, b.pc, off, l)?;
                    }
                    self.stats.refreshes += 1;
                    return Some(off);
                }
            }
            self.stats.collisions += 1;
            prev = off;
            off = h.next;
        }
        Some(0)
    }

    pub fn fetch(&mut self, task: &mut Task, b: &mut Block, pc: u64, m: Mapping) -> Fetch {
        self.stats.misses += 1;
        if pc & 3 != 0 {
            return Fetch::Unaligned;
        }
        if m.present == 0 {
            return Fetch::Unmapped;
        }
        if m.executable == 0 || m.special != 0 || self.private_address(pc) {
            return Fetch::Denied;
        }
        if !(1..=WORDS as u32).contains(&task.remaining) {
            return Fetch::Invalid;
        }
        let n = task
            .remaining
            .min((PAGE as u32 - pc as u32 % PAGE as u32) / 4);
        let readable = m.readable != 0;
        let stable = m.stable(pc, 4 * u64::from(n));
        if !readable {
            self.stats.execute_only += 1;
        }
        task.fetched_generation = m.generation;
        task.fixed = u8::from(stable && task.remaining == WORDS as u32);
        task.available = n as u8;
        task.readable = m.readable;
        b.pc = pc;
        b.allowance = task.remaining;
        b.count = n;
        b.generation = if readable { m.generation } else { 0 };
        b.fixed = task.fixed;
        b.emitted = 0;
        b.error = 0;
        Fetch::Read
    }

    pub fn fetched(
        &mut self,
        pages: &mut impl Pages,
        task: &mut Task,
        b: &Block,
        copied: i32,
        generation: u64,
        switches: u64,
    ) -> Fetch {
        if task.fetched_generation != generation || switches != task.switches {
            task.fixed = 0;
            return Fetch::Retry;
        }
        if copied != 4 * i32::from(task.available) {
            task.fixed = 0;
            return Fetch::Truncated;
        }
        match self.reuse(pages, b) {
            None => {
                task.fixed = 0;
                Fetch::Invalid
            }
            Some(0) => {
                task.compile = 1;
                Fetch::Compile
            }
            Some(off) => {
                task.fixed = 0;
                task.ready = off;
                Fetch::Hit
            }
        }
    }

    /// Copy the process-wide counters and derive the two totals that have
    /// no counter of their own. The caller owns the result: nothing here
    /// mutates state a sibling thread of the same address space shares, and
    /// the copy stays still while Linux copies it out to userspace.
    pub fn snapshot(&self, pages: u32, period: u32, credits: u32, resumes: u64) -> Stats {
        let mut s = self.stats;
        s.pages = u64::from(pages);
        // Whole periods are process-wide; the partial period belongs to the
        // calling thread. Include it so two paths can be compared even when
        // they start with different numbers of available credits.
        s.debits = s
            .charges
            .saturating_mul(u64::from(period))
            .saturating_add(u64::from(period.saturating_sub(credits)));
        // Each paid entry resumes a lookup. All other entries decrement
        // W18 directly, without writing a statistics counter on hot edges.
        // A sibling thread's misses can exceed this thread's entries, so
        // the difference saturates instead of wrapping.
        s.hits = resumes
            .saturating_add(s.debits)
            .saturating_sub(s.charges)
            .saturating_sub(s.misses);
        s
    }
}

pub use crate::text::{Invalidation, Mapping};

#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fetch {
    Read,
    Hit,
    Compile,
    Retry,
    Unaligned,
    Unmapped,
    Denied,
    Truncated,
    Invalid,
}

const _: () = {
    assert!(core::mem::size_of::<Invalidation>() == 3);
    assert!(core::mem::size_of::<Mapping>() == 40);
    assert!(core::mem::align_of::<Cache>() <= 8);
};

#[cfg(test)]
mod tests;
