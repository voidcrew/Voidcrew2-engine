use super::noise::{coordinate, draw, stream};
use super::spec::CaParams;
use super::{GenCx, check_cancelled, filled};

pub(crate) struct CaveMask {
    pitch: usize,
    cells: Vec<u8>,
}

impl CaveMask {
    pub(crate) fn closed(&self, x: usize, y: usize) -> bool {
        self.cells[(y + 1) * self.pitch + x + 1] != 0
    }

    pub(crate) fn write_mask(
        &self,
        width: u16,
        height: u16,
        dst: &mut [u8],
        cx: &dyn GenCx,
    ) -> Result<(), String> {
        let w = usize::from(width);
        let h = usize::from(height);
        for y in 0..h {
            check_cancelled(cx)?;
            for x in 0..w {
                dst[y * w + x] = u8::from(self.closed(x, y));
            }
        }
        Ok(())
    }

    pub(crate) fn build(
        width: u16,
        height: u16,
        ca: &CaParams,
        seed: u64,
        cx: &dyn GenCx,
    ) -> Result<Self, String> {
        // rust-g simulates one extra high-x column and high-y row, with
        // permanently open guards on all four sides. Export only the footprint.
        let pitch = usize::from(width) + 3;
        let rows = usize::from(height) + 3;
        let len = rows
            .checked_mul(pitch)
            .ok_or("cave mask dimensions overflow")?;
        let mut cells = filled(len, 0)?;
        let seed = stream(seed, 4);
        for y in 1..rows - 1 {
            check_cancelled(cx)?;
            for x in 1..pitch - 1 {
                let cell = coordinate(x as i32 - 1, y as i32 - 1);
                cells[y * pitch + x] =
                    u8::from(draw(seed, cell, 100) < u64::from(ca.initial_closed_chance));
            }
        }
        if ca.iterations > 0 {
            let mut next = filled(len, 0)?;
            for _ in 0..ca.iterations {
                let mut changed = false;
                for y in 1..rows - 1 {
                    check_cancelled(cx)?;
                    let i = y * pitch;
                    let below = &cells[i - pitch..i];
                    let row = &cells[i..i + pitch];
                    let above = &cells[i + pitch..i + 2 * pitch];
                    for x in 1..pitch - 1 {
                        let neighbors = below[x - 1]
                            + below[x]
                            + below[x + 1]
                            + row[x - 1]
                            + row[x + 1]
                            + above[x - 1]
                            + above[x]
                            + above[x + 1];
                        let closed = if row[x] == 1 {
                            neighbors >= ca.death_limit
                        } else {
                            neighbors > ca.birth_limit
                        };
                        let value = u8::from(closed);
                        next[i + x] = value;
                        changed |= value != row[x];
                    }
                }
                if !changed {
                    break;
                }
                std::mem::swap(&mut cells, &mut next);
            }
        }
        Ok(Self { pitch, cells })
    }
}
