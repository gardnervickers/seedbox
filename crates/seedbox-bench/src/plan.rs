//! The session schedule: B blocks of four launches, ABBA or BAAB at random,
//! with the bench order shuffled per block and A/A blocks interleaved at
//! random positions (DESIGN §6 rules 1, 2 and 6).
use serde::Serialize;

/// splitmix64: a small seeded generator, so a session's schedule is
/// reproducible from the seed printed in its report.
pub struct Rng(u64);
impl Rng {
    pub fn new(seed: u64) -> Self {
        Self(seed)
    }
    pub fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    pub fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
    pub fn shuffle<T>(&mut self, items: &mut [T]) {
        for i in (1..items.len()).rev() {
            items.swap(i, self.below(i + 1));
        }
    }
}

/// Which side a launch measures. In an A/A block both labels run variant A;
/// `Second` plays the part of B in the block datum.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum Role {
    First,
    Second,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Ab,
    Aa,
}

#[derive(Clone, Debug, Serialize)]
pub struct Block {
    pub index: usize,
    pub kind: Kind,
    pub pattern: [Role; 4],
    /// Indices into the session's bench list, in run order.
    pub benches: Vec<usize>,
}

pub fn schedule(benches: usize, ab: usize, aa: usize, rng: &mut Rng) -> Vec<Block> {
    let mut kinds: Vec<Kind> = std::iter::repeat_n(Kind::Ab, ab)
        .chain(std::iter::repeat_n(Kind::Aa, aa))
        .collect();
    rng.shuffle(&mut kinds);
    kinds
        .into_iter()
        .enumerate()
        .map(|(index, kind)| {
            use Role::*;
            let pattern = if rng.below(2) == 0 {
                [First, Second, Second, First]
            } else {
                [Second, First, First, Second]
            };
            let mut order: Vec<usize> = (0..benches).collect();
            rng.shuffle(&mut order);
            Block {
                index,
                kind,
                pattern,
                benches: order,
            }
        })
        .collect()
}

/// The block datum from four launch values in pattern order:
/// ½ (Σ ln Second − Σ ln First).
pub fn datum(pattern: &[Role; 4], values: &[f64; 4]) -> f64 {
    let mut first = vec![];
    let mut second = vec![];
    for (role, value) in pattern.iter().zip(values) {
        match role {
            Role::First => first.push(*value),
            Role::Second => second.push(*value),
        }
    }
    crate::stats::block_datum(first[0], second[0], first[1], second[1])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_block_is_balanced_and_runs_every_bench_once() {
        let mut rng = Rng::new(7);
        let blocks = schedule(3, 8, 4, &mut rng);
        assert_eq!(blocks.len(), 12);
        assert_eq!(blocks.iter().filter(|b| b.kind == Kind::Aa).count(), 4);
        for block in &blocks {
            let firsts = block.pattern.iter().filter(|r| **r == Role::First).count();
            assert_eq!(firsts, 2);
            assert_eq!(block.pattern[0], block.pattern[3]);
            let mut order = block.benches.clone();
            order.sort();
            assert_eq!(order, [0, 1, 2]);
        }
    }

    #[test]
    fn the_schedule_is_reproducible_from_its_seed() {
        let a = schedule(4, 8, 4, &mut Rng::new(42));
        let b = schedule(4, 8, 4, &mut Rng::new(42));
        let key = |s: &[Block]| {
            s.iter()
                .map(|b| (b.kind, b.pattern, b.benches.clone()))
                .collect::<Vec<_>>()
        };
        assert_eq!(key(&a), key(&b));
    }

    #[test]
    fn datum_does_not_depend_on_the_pattern_orientation() {
        use Role::*;
        let abba = datum(
            &[First, Second, Second, First],
            &[100.0, 110.0, 110.0, 100.0],
        );
        let baab = datum(
            &[Second, First, First, Second],
            &[110.0, 100.0, 100.0, 110.0],
        );
        assert!((abba - 1.1f64.ln()).abs() < 1e-12);
        assert!((abba - baab).abs() < 1e-12);
    }
}
