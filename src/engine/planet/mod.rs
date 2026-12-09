//! Planet generation in planet-local coordinates: the v2 front end, the terrain, ore, river,
//! population and ruin stages it shares with recipes, and the level commit.

pub(crate) mod bridge;
pub(crate) mod caves;
mod commit;
pub(crate) mod r#gen;
pub(crate) mod noise;
pub(crate) mod preview;
pub(crate) mod ruins;
pub(crate) mod spec;
pub(crate) mod table;

use super::jobs::GenCx;
pub(crate) use bridge::Registry;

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
