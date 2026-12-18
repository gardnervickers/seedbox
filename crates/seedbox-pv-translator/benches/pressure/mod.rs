//! Exercise the real slow path on checked code. A new mapping generation
//! forces a source lookup on each pass, even for a resident block.
use super::{Memory, BASE, PC, RUNTIME, SAMPLES};
use seedbox_pv_translator::{
    block::{translate, Block},
    policy::{
        arena::PAGE,
        cache::{Cache, Fetch, Mapping, Stats},
        mapping::configure,
        Task, CODE, WORDS,
    },
};
use std::{hint::black_box, time::Instant};

// Every pass revisits the same sites, then scans a fresh range. Varying
// the first word at a site forces the JIT version search in the chain.
pub(super) struct Case {
    pub name: &'static str,
    repeated: usize,
    fresh: usize,
    passes: usize,
    versions: usize,
    lengths: &'static [usize],
}

const SHORT: &[usize] = &[4, 8, 12, 26];

pub(super) const CASES: &[Case] = &[
    Case {
        name: "cache-fit",
        repeated: 8192,
        fresh: 0,
        passes: 4,
        versions: 1,
        lengths: SHORT,
    },
    Case {
        name: "cache-cycle",
        repeated: 24576,
        fresh: 0,
        passes: 3,
        versions: 1,
        lengths: SHORT,
    },
    // Cross the byte limit with both inline and shared source checks.
    Case {
        name: "cache-mixed",
        repeated: 49152,
        fresh: 0,
        passes: 3,
        versions: 1,
        lengths: &[2, 6, 9, 16, 22, 29, 48, 64],
    },
    // More sites than the entry limit, even with space left in the arena.
    Case {
        name: "cache-overflow",
        repeated: 73728,
        fresh: 0,
        passes: 2,
        versions: 1,
        lengths: SHORT,
    },
    Case {
        name: "cache-phases",
        repeated: 15360,
        fresh: 5120,
        passes: 8,
        versions: 1,
        lengths: SHORT,
    },
    Case {
        name: "cache-stream",
        repeated: 0,
        fresh: 24576,
        passes: 2,
        versions: 1,
        lengths: SHORT,
    },
    Case {
        name: "cache-versions",
        repeated: 512,
        fresh: 0,
        passes: 26,
        versions: 13,
        lengths: SHORT,
    },
];

impl Case {
    fn run(&self, cache: &mut Cache, pages: &mut Memory) -> Result<(), String> {
        let mut task = Task::default();
        // A power-of-two stride keeps every function on one source page.
        let stride = self
            .lengths
            .iter()
            .max()
            .ok_or("missing block lengths")?
            .next_power_of_two();
        for pass in 0..self.passes {
            let mapping = Mapping {
                generation: pass as u64 + 1,
                present: 1,
                executable: 1,
                readable: 1,
                ..Mapping::default()
            };
            let start = self.repeated + pass * self.fresh;
            for site in (0..self.repeated).chain(start..start + self.fresh) {
                let pc = PC + (4 * stride * site) as u64;
                task.remaining = WORDS as u32;
                let mut b = Block::default();
                if cache.fetch(&mut task, &mut b, pc, mapping) != Fetch::Read {
                    return Err(format!("invalid fetch at {pc:#x}"));
                }
                // Each ends in a return, with no dependence on its neighbour.
                let count = self.lengths[site % self.lengths.len()];
                if !(2..=b.count as usize).contains(&count) {
                    return Err(format!("invalid block length at {pc:#x}"));
                }
                b.source[..count].fill(0x9100_0400); // add x0, x0, #1
                b.source[0] = 0x9100_0000 | (((pass % self.versions) as u32 + 1) << 10);
                b.source[count - 1] = 0xd65f_03c0;
                let copied = 4 * b.count as i32;
                match cache.fetched(pages, &mut task, &b, copied, mapping.generation, 0) {
                    Fetch::Hit => {}
                    Fetch::Compile => {
                        let addr = cache.base + u64::from(cache.destination() + CODE);
                        translate(&mut b, addr, RUNTIME)
                            .map_err(|e| format!("translation at {pc:#x} failed with {e:?}"))?;
                        if b.count as usize != count {
                            return Err(format!("unexpected block length at {pc:#x}"));
                        }
                        cache
                            .publish(pages, &mut task, pc, &b)
                            .ok_or("publication failed")?;
                    }
                    other => return Err(format!("lookup at {pc:#x} failed with {other:?}")),
                }
                black_box(task.ready);
                task.ready = 0;
                task.compile = 0;
            }
        }
        Ok(())
    }

    pub fn measure(&self) -> Result<(), String> {
        let config = configure(97, 4096, 0).ok_or("invalid cache")?;
        let mut pages = Memory(vec![[0; PAGE]; config.pages as usize]);
        let requests = ((self.repeated + self.fresh) * self.passes) as u64;
        let mut sample = || {
            let mut cache = Cache::default();
            cache.init(BASE, config.length, config.capacity);
            cache.reset(&mut pages);
            cache.stats = Stats::default();
            let start = Instant::now();
            self.run(&mut cache, &mut pages)?;
            let ns = start.elapsed().as_secs_f64() * 1e9 / requests as f64;
            Ok::<_, String>((ns, cache.stats))
        };
        let (_, expected) = sample()?;
        let distinct = self.repeated * self.versions.min(self.passes) + self.fresh * self.passes;
        if expected.misses != requests
            || expected.compilations + expected.refreshes != requests
            || expected.compilations < distinct as u64
        {
            return Err(format!("{} lost requests or distinct versions", self.name));
        }
        let mut times = [0.; SAMPLES];
        for time in &mut times {
            let (ns, stats) = sample()?;
            if stats != expected {
                return Err(format!(
                    "{} changed cache decisions between samples",
                    self.name
                ));
            }
            *time = ns;
        }
        times.sort_by(f64::total_cmp);
        println!("{} {:8.2} ns/request [{:.2}, {:.2}]  {distinct} distinct  {} compiled  {} reused  {} resets  {} collisions  {} peak bytes",
            self.name, times[SAMPLES / 2], times[0], times[SAMPLES - 1],
            expected.compilations, expected.refreshes, expected.resets,
            expected.collisions, expected.peak_bytes);
        Ok(())
    }
}
