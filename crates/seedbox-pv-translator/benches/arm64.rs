//! Host-only compiler measurements. No executable mappings or guest inputs.
#![forbid(unsafe_code)]

use seedbox_pv_translator::{
    aarch64::decode,
    block::{translate, Block},
    policy::{branch, pack, recover, Build, CODE},
};
use std::{hint::black_box, mem::size_of_val, time::Instant};

const PC: u64 = 0x40_0000;
const CACHE: u64 = 0x1006_0020;
const RUNTIME: u64 = 0x1000_6000;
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

const OTHER: &[&str] = &["decode", "pack", "branch", "recover"];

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

fn policy_cases(selected: impl Fn(&str) -> bool) -> Result<(), String> {
    let mut b = Block::from_words(PC, LOOP).map_err(|e| format!("window failed with {e:?}"))?;
    b.generation = 1;
    b.fixed = 1;
    translate(&mut b, CACHE, RUNTIME).map_err(|e| format!("loop failed with {e:?}"))?;
    let input = Build::from(&b);
    let layout = pack(input, &b.steps).ok_or("invalid layout")?;
    let [site, _, kind] = b.links[1];
    let base = CACHE as u32 - CODE;
    branch(base, site, kind, base, layout).ok_or("unlinked loop")?;
    for &name in &OTHER[1..] {
        if !selected(name) {
            continue;
        }
        let times = match name {
            "pack" => measure(1, || {
                black_box(pack(black_box(input), black_box(&b.steps)));
            }),
            "branch" => measure(1, || {
                black_box(branch(
                    base,
                    black_box(site),
                    black_box(kind),
                    base,
                    black_box(layout),
                ));
            }),
            _ => {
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
        return Ok(());
    }
    for name in &names {
        if !OTHER.contains(&name.as_str()) && !CASES.iter().any(|(case, _)| case == name) {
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
    Ok(())
}
