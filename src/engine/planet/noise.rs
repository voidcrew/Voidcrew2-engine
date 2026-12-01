use super::{GenCx, check_cancelled};

pub(super) const DRIFT: i32 = 2;
const STRIDE: i32 = 4;

// Fixed domains keep the lattice, automaton, jitter and turf draws independent.
#[derive(Clone, Copy)]
pub(super) enum Field {
    Heat,
    Humidity,
    Height,
}

// SplitMix64 finalizer. Each draw is addressed by its stream and coordinate so
// splitting work or skipping another tile's draw cannot change the terrain.
fn mix(mut x: u64) -> u64 {
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

pub(super) fn stream(seed: u64, domain: u64) -> u64 {
    mix(seed.wrapping_add(domain.wrapping_mul(0x9e37_79b9_7f4a_7c15)))
}

pub(super) fn coordinate(x: i32, y: i32) -> u64 {
    (u64::from(y as u32) << 32) | u64::from(x as u32)
}

/// Uniform integer in 0..bound. Reject the short interval in the 64-bit draw
/// space that cannot be evenly divided among outcomes.
pub(super) fn draw(seed: u64, cell: u64, bound: u64) -> u64 {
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

fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

// Two-dimensional Perlin noise with diagonal unit-square gradients, quintic
// fade, and the gain/clamp used by rust-g's noise_get_at_coordinates.
fn perlin(seed: u64, x: f64, y: f64) -> f32 {
    let floor_x = x.floor();
    let floor_y = y.floor();
    let dx = (x - floor_x) as f32;
    let dy = (y - floor_y) as f32;
    let ix = floor_x.rem_euclid(256.0) as i32;
    let iy = floor_y.rem_euclid(256.0) as i32;
    let gradient = |i, j| {
        let bits = mix(seed ^ coordinate((ix + i) & 255, (iy + j) & 255));
        let gx = dx - i as f32;
        let gy = dy - j as f32;
        (if bits & 1 == 0 { gx } else { -gx }) + (if bits & 2 == 0 { gy } else { -gy })
    };
    let fade = |t: f32| t * t * t * (t * (t * 6.0 - 15.0) + 10.0);
    let tx = fade(dx);
    let low = lerp(gradient(0, 0), gradient(1, 0), tx);
    let high = lerp(gradient(0, 1), gradient(1, 1), tx);
    (0.5 + lerp(low, high, fade(dy))).clamp(0.0, 1.0)
}

pub(super) struct Lattice {
    width: usize,
    points: Vec<[f32; 3]>,
}

impl Lattice {
    pub(super) fn build(
        width: u16,
        height: u16,
        zoom: f32,
        seed: u64,
        cx: &dyn GenCx,
    ) -> Result<Self, String> {
        // The first point is at (-2,-2). Leave a usable right/top neighbour
        // even for the last tile with maximum positive jitter.
        let extent = |n| ((i32::from(n) - 1 + 2 * DRIFT) / STRIDE + 2) as usize;
        let width = extent(width);
        let height = extent(height);
        let scaled = |i| f64::from(i * STRIDE - DRIFT) / f64::from(zoom);
        let seeds = [stream(seed, 1), stream(seed, 2), stream(seed, 3)];
        let mut points = Vec::new();
        points
            .try_reserve_exact(width * height)
            .map_err(|e| format!("noise lattice allocation failed: {e}"))?;
        for y in 0..height {
            check_cancelled(cx)?;
            for x in 0..width {
                points.push(seeds.map(|s| perlin(s, scaled(x as i32), scaled(y as i32))));
            }
        }
        Ok(Self { width, points })
    }

    pub(super) fn sample(&self, field: Field, x: i32, y: i32) -> f32 {
        let x = x + DRIFT;
        let y = y + DRIFT;
        let start = (y / STRIDE) as usize * self.width + (x / STRIDE) as usize;
        let tx = (x % STRIDE) as f32 / STRIDE as f32;
        let ty = (y % STRIDE) as f32 / STRIDE as f32;
        let field = field as usize;
        let row = |i: usize| lerp(self.points[i][field], self.points[i + 1][field], tx);
        lerp(row(start), row(start + self.width), ty).clamp(0.0, 1.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lattice_interpolates_all_four_corners_at_stride_four() {
        let points = [0.0, 0.5, 1.0, 0.25].map(|a| [a, 1.0 - a, 0.25]);
        let lattice = Lattice {
            width: 2,
            points: points.to_vec(),
        };
        assert_eq!(lattice.sample(Field::Heat, -2, -2), 0.);
        assert_eq!(lattice.sample(Field::Humidity, -2, -2), 1.);
        // (-1,1) is one quarter across and three quarters up the cell.
        assert_eq!(lattice.sample(Field::Heat, -1, 1), 0.640625);
        assert_eq!(lattice.sample(Field::Humidity, -1, 1), 1.0 - 0.640625);
        assert_eq!(lattice.sample(Field::Height, 1, 1), 0.25);
    }
}
