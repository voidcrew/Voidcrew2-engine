//! Stage-one terrain generation in planet-local coordinates.

mod caves;
pub(crate) mod r#gen;
mod noise;
pub(crate) mod spec;

// WP-02 integration: replace this local declaration with `use super::jobs::GenCx;`.
pub(crate) trait GenCx: Sync {
    fn cancelled(&self) -> bool;
    fn set_progress(&self, percent: u8);
    fn seed(&self) -> u64;
    fn par_for(
        &self,
        len: usize,
        chunk: usize,
        body: &(dyn Fn(usize, std::ops::Range<usize>) + Sync),
    );
}

fn check_cancelled(cx: &dyn GenCx) -> Result<(), String> {
    if cx.cancelled() {
        Err("planet generation cancelled".into())
    } else {
        Ok(())
    }
}

fn filled<T: Clone>(len: usize, value: T) -> Result<Vec<T>, String> {
    let mut buffer = Vec::new();
    buffer
        .try_reserve_exact(len)
        .map_err(|e| format!("planet buffer allocation failed: {e}"))?;
    buffer.resize(len, value);
    Ok(buffer)
}
