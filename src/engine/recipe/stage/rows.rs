use crate::engine::jobs::GenCx;
use std::sync::Mutex;

pub(super) fn check_cancelled(cx: &dyn GenCx) -> Result<(), String> {
    if cx.cancelled() {
        Err("recipe generation cancelled".into())
    } else {
        Ok(())
    }
}

/// Each callback owns a non-overlapping group of rows. The mutex lends its
/// slice through GenCx's shared closure; no two workers contend for a slice.
pub(super) fn cells<T: Default + Clone + Send>(
    w: u16,
    h: u16,
    lanes: usize,
    cx: &dyn GenCx,
    visit: impl Fn(i32, i32, &mut [T]) + Sync,
) -> Result<Vec<T>, String> {
    let row = usize::from(w).checked_mul(lanes).ok_or("row is too wide")?;
    let len = row.checked_mul(usize::from(h)).ok_or("grid is too large")?;
    let mut data = Vec::new();
    data.try_reserve_exact(len)
        .map_err(|e| format!("grid allocation: {e}"))?;
    data.resize(len, T::default());
    let chunk = 4;
    let chunks: Vec<_> = data.chunks_mut(row * chunk).map(Mutex::new).collect();
    cx.par_for(usize::from(h), chunk, &|id, rows| {
        let mut slice = chunks[id].lock().unwrap();
        for (y, values) in rows.zip(slice.chunks_exact_mut(row)) {
            if cx.cancelled() {
                return;
            }
            for (x, out) in values.chunks_exact_mut(lanes).enumerate() {
                visit(x as i32 + 1, y as i32 + 1, out);
            }
        }
    });
    check_cancelled(cx)?;
    Ok(data)
}
