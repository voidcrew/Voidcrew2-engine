//! Deterministic streams shared by planet generation and native job chunks.
// SplitMix64 finalizer. Each draw is addressed by its stream and coordinate so
// splitting work or skipping another tile's draw cannot change subsequent draws.
pub(crate) fn mix(mut x: u64) -> u64 {
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

pub(crate) fn stream(seed: u64, domain: u64) -> u64 {
    mix(seed.wrapping_add(domain.wrapping_mul(0x9e37_79b9_7f4a_7c15)))
}

/// Uniform integer in 0..bound. Reject the short interval in the 64-bit draw
/// space that cannot be evenly divided among outcomes.
pub(crate) fn draw(seed: u64, cell: u64, bound: u64) -> u64 {
    let mut counter = seed ^ cell;
    loop {
        let product = u128::from(mix(counter)) * u128::from(bound);
        let low = product as u64;
        if low >= bound || low >= bound.wrapping_neg() % bound {
            return (product >> 64) as u64;
        }
        counter = counter.wrapping_add(0x9e37_79b9_7f4a_7c15);
    }
}

pub(crate) struct Random {
    seed: u64,
    counter: u64,
}
impl Random {
    pub fn new(seed: u64, domain: u64) -> Self {
        Self {
            seed: stream(seed, domain),
            counter: 0,
        }
    }
    pub fn below(&mut self, bound: u64) -> u64 {
        let n = draw(self.seed, self.counter, bound);
        self.counter += 1;
        n
    }
}
