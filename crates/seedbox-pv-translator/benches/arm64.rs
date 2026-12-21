//! Host-only translator measurements. No executable mappings or guest inputs.
#![forbid(unsafe_code)]

mod pressure;

use seedbox_pv_translator::{
    aarch64::decode,
    block::{translate, Block},
    launch,
    policy::{
        arena::{Control, Page, PAGE},
        branch,
        cache::{Fetch, Location, Pages, Pinned, ARENA, INDEX},
        mapping::configure,
        pack, recover,
        runtime::{Frame, Return, Runtime},
        Build, CODE, ENTER, SYSCALL,
    },
};
use std::{hint::black_box, mem::size_of_val, time::Instant};

const PC: u64 = 0x40_0000;
const BASE: u64 = 0x1000_0000;
const CACHE: u64 = BASE + (ARENA + CODE) as u64;
const RUNTIME: u64 = BASE + launch::RUNTIME as u64;
const SAMPLES: usize = 9;
const WORDS_PER_SAMPLE: usize = 64 * 1024;
const LOOP: &[u32] = &[
    0xca08_3508, // eor x8,x8,x8,lsl #13
    0xca48_1d08, // eor x8,x8,x8,lsr #7
    0xca08_4508, // eor x8,x8,x8,lsl #17
    0x9b0a_2509, // madd x9,x8,x10,x9
    0xf100_0400, // subs x0,x0,#1
    0x54ff_ff61, // b.ne loop
];

const OTHER: &[&str] = &[
    "decode",
    "pack",
    "branch",
    "recover",
    "publish",
    "reuse",
    "restore",
    "syscall",
    "syscall-hit",
];

// Keep the same input for the checked and write-denied text paths.
const CASES: &[(&str, &[u32])] = &[
    ("loop", LOOP),
    ("checked", LOOP),
    ("call", &[0x9100_0400, 0x9400_0010]),
    ("indirect", &[0x3868_6aa8, 0xf868_7ac8, 0xd63f_0100]),
    ("return", &[0x8b15_0000, 0xca40_0c00, 0xd65f_03c0]),
    ("spill", &[0xf800_8612, 0x8b12_0210, 0xb500_0050]),
    (
        "relative",
        &[0xb000_0001, 0x5800_0082, 0x9c00_0083, 0x1400_0004],
    ),
    ("exclusive", &[0xc824_4410]),
    ("linear", &[0x9100_0400; 64]),
];

// The warm-up and the checked result are outside the measured loop.
fn measure(n: usize, mut work: impl FnMut()) -> [f64; 3] {
    let iterations = WORDS_PER_SAMPLE.div_ceil(n);
    let mut sample = || {
        let start = Instant::now();
        for _ in 0..iterations {
            work();
        }
        start.elapsed().as_secs_f64() * 1e9 / iterations as f64
    };
    sample();
    let mut times = [0.0; SAMPLES];
    times.fill_with(sample);
    times.sort_by(f64::total_cmp);
    [times[0], times[SAMPLES / 2], times[SAMPLES - 1]]
}

// All pages are resident. No Linux allocation, instruction-cache maintenance
// or syscall time is included in these measurements.
struct Memory(Vec<Page>);

impl Pinned for Memory {
    fn length(&self) -> u32 {
        INDEX + (self.0.len() * PAGE) as u32
    }
    fn pinned(&self, at: Location) -> Option<&Page> {
        self.0.get(at.slot())
    }
    fn clear_index(&mut self, count: u32) {
        self.0[..count as usize].fill([0; PAGE]);
    }
}

impl Pages for Memory {
    fn pin(&mut self, at: Location) -> Option<&mut Page> {
        self.0.get_mut(at.slot())
    }
    fn writable(&mut self, at: Location) -> Option<&mut Page> {
        self.0.get_mut(at.slot())
    }
    fn sync(&mut self, at: Location, len: u32) -> Option<()> {
        black_box((self.writable(at)?, len));
        Some(())
    }
    fn release(&mut self, at: Location, value: u32) -> Option<()> {
        let i = at.offset() as usize % PAGE;
        self.writable(at)?[i..i + 4].copy_from_slice(&value.to_le_bytes());
        Some(())
    }
}

fn cache_case(name: &str, b: &Block) -> Result<[f64; 3], String> {
    let config = configure(97, 4096, 2048).ok_or("invalid cache")?;
    let mut pages = Memory(vec![[0; PAGE]; config.pages as usize]);
    let mut rt = Runtime::default();
    let mut initial = Control::default();
    rt.init(BASE, config, 0, &mut initial);
    let info = Return {
        generation: b.generation,
        ..Return::default()
    };
    let linked = name == "syscall-hit";
    if linked {
        // Reach the first lookup via a completed SVC so publication
        // installs the same continuation as in the guest.
        let mut frame = Frame {
            pc: PC,
            ..Frame::default()
        };
        rt.thread.task.restart = PC - 4;
        rt.resume(&mut pages, &mut frame, &mut initial, info);
        if frame.pc != RUNTIME + ENTER || rt.recover(&pages, &mut frame, &initial).pc != PC {
            return Err("bad syscall miss".into());
        }
    }
    rt.thread.task.remaining = b.allowance;
    rt.thread.task.available = b.count as u8;
    rt.thread.task.readable = 1;
    rt.thread.task.fixed = b.fixed;
    rt.thread.task.fetched_generation = b.generation;
    // Populate a page so recovery must walk past other packed slots.
    for _ in 0..12 {
        rt.shared
            .cache
            .publish(&mut pages, &mut rt.thread.task, PC, b)
            .ok_or("publication failed")?;
    }
    Ok(match name {
        "publish" => measure(1, || {
            black_box(
                rt.shared
                    .cache
                    .publish(&mut pages, &mut rt.thread.task, PC, black_box(b)),
            );
        }),
        "reuse" => {
            let mut lookup = || {
                rt.shared.cache.fetched(
                    &mut pages,
                    &mut rt.thread.task,
                    black_box(b),
                    4 * b.count as i32,
                    b.generation,
                    0,
                )
            };
            if lookup() != Fetch::Hit {
                return Err("missing published block".into());
            }
            measure(1, || {
                black_box(lookup());
            })
        }
        "restore" => {
            let pc = BASE + u64::from(rt.thread.task.ready + CODE + 6 * 4);
            let mut frame = Frame::default();
            let control = Control::default();
            let mut restore = || {
                frame.pc = black_box(pc);
                frame.regs[18] = 97;
                rt.recover(black_box(&pages), &mut frame, black_box(&control))
            };
            if restore().pc != PC {
                return Err("bad logical PC".into());
            }
            measure(1, || {
                black_box(restore());
            })
        }
        "syscall" | "syscall-hit" => {
            // Only the Rust register and credit transitions at an ordinary
            // SVC. Linux handles a logical frame between the two calls.
            let mut frame = Frame {
                pc: PC,
                ..Frame::default()
            };
            let next = if linked { PC } else { PC + 4 };
            let debit = BASE + u64::from(rt.thread.task.ready + CODE + 16);
            frame.regs[16..19].copy_from_slice(&[16, 17, 18]);
            let control = &mut initial;
            rt.resume(&mut pages, &mut frame, control, info);
            let mut round_trip = || {
                frame.pc = RUNTIME + SYSCALL + 4;
                frame.regs[17] = next;
                rt.syscall(black_box(&mut frame), black_box(control))
                    .then_some(())?;
                rt.resume(
                    &mut pages,
                    black_box(&mut frame),
                    black_box(control),
                    black_box(info),
                );
                Some((frame.pc, frame.regs[17], frame.regs[18], control.remaining))
            };
            let valid = match round_trip() {
                Some((pc, 17, 97, _)) if linked => pc == debit,
                Some((pc, target, 97, 0)) => !linked && pc == RUNTIME + ENTER && target == next,
                _ => false,
            };
            if !valid {
                return Err("bad syscall return".into());
            }
            measure(1, || {
                black_box(round_trip());
            })
        }
        _ => return Err(format!("unknown cache case {name}")),
    })
}

fn policy_cases(selected: impl Fn(&str) -> bool) -> Result<(), String> {
    let mut b = Block::from_words(PC, LOOP).map_err(|e| format!("window failed with {e:?}"))?;
    b.generation = 1;
    b.fixed = 1;
    translate(&mut b, CACHE, RUNTIME).map_err(|e| format!("loop failed with {e:?}"))?;
    let input = Build::from(&b);
    let layout = pack(input, &b.steps).ok_or("invalid layout")?;
    let exit = b.links[0];
    let base = CACHE as u32 - CODE;
    branch(base, exit, base, layout).ok_or("unlinked loop")?;
    for &name in &OTHER[1..] {
        if !selected(name) {
            continue;
        }
        let times = match name {
            "pack" => measure(1, || {
                black_box(pack(black_box(input), black_box(&b.steps)));
            }),
            "branch" => measure(1, || {
                black_box(branch(base, black_box(exit), base, black_box(layout)));
            }),
            "recover" => {
                let steps = &b.steps[..layout.emitted as usize];
                measure(steps.len(), || {
                    for (i, &step) in black_box(steps).iter().enumerate() {
                        black_box(recover(
                            black_box(layout),
                            i as u32,
                            step,
                            PC,
                            PC + 24,
                            1,
                            0,
                        ));
                    }
                })
                .map(|v| v / steps.len() as f64)
            }
            _ => cache_case(name, &b)?,
        };
        let [min, median, max] = times;
        println!("{name:12} {median:8.2} ns/op    [{min:.2}, {max:.2}]");
    }
    Ok(())
}

fn main() -> Result<(), String> {
    let names: Vec<_> = std::env::args()
        .skip(1)
        .filter(|s| s != "--bench")
        .collect();
    if names == ["--list"] {
        for name in OTHER {
            println!("{name}");
        }
        for (name, _) in CASES {
            println!("{name}");
        }
        for case in pressure::CASES {
            println!("{}", case.name);
        }
        return Ok(());
    }
    for name in &names {
        if !OTHER.contains(&name.as_str())
            && !CASES.iter().any(|(case, _)| case == name)
            && !pressure::CASES.iter().any(|case| case.name == name)
        {
            return Err(format!("unknown ARM64 microbenchmark {name}. Use --list"));
        }
    }
    let selected = |name: &str| names.is_empty() || names.iter().any(|s| s == name);
    if selected("decode") {
        let corpus: Vec<_> = CASES
            .iter()
            .flat_map(|(_, words)| words.iter().copied())
            .map(u32::to_le_bytes)
            .collect();
        for bytes in &corpus {
            decode(PC, bytes).map_err(|e| format!("decode {bytes:x?} failed with {e:?}"))?;
        }
        let times = measure(corpus.len(), || {
            for (i, word) in black_box(&corpus).iter().enumerate() {
                let _ = black_box(decode(PC + 4 * i as u64, word));
            }
        });
        let [min, median, max] = times.map(|v| v / corpus.len() as f64);
        println!("decode        {median:7.2} ns/word  [{min:.2}, {max:.2}]");
    }
    if OTHER[1..].iter().any(|name| selected(name)) {
        policy_cases(selected)?;
    }
    for &(name, input) in CASES {
        if !selected(name) {
            continue;
        }
        let mut b =
            Block::from_words(PC, input).map_err(|e| format!("{name} failed with {e:?}"))?;
        b.generation = 1;
        b.fixed = u8::from(name != "checked");
        translate(&mut b, CACHE, RUNTIME).map_err(|e| format!("{name} failed with {e:?}"))?;
        if b.count as usize != input.len() {
            return Err(format!("{name} stopped after {} words", b.count));
        }
        let [min, median, max] = measure(input.len(), || {
            b.count = input.len() as u32;
            let _ = black_box(translate(black_box(&mut b), CACHE, RUNTIME));
        });
        let words = b.emitted + u32::from(b.guard);
        let rows = size_of_val(&b.steps[..b.emitted as usize]);
        println!("{name:12} {median:8.2} ns/block [{min:.2}, {max:.2}]  {} source  {words} emitted  {rows} row bytes", b.count);
    }
    for case in pressure::CASES.iter().filter(|case| selected(case.name)) {
        case.measure()?;
    }
    Ok(())
}
