//! `RUSTYOND_INDEX_CHECK=<seconds>`: at most that often in game time, when the list
//! index is ready, read the whole world again the old way and compare the two.
//! The world stands still for the length of a full census. For tests and proof
//! runs only; prints one `INDEX-CHECK` line per comparison.
use super::*;

type Row = (u32, Option<u32>, u32, u32);

pub(crate) struct Check {
    every: Option<f64>,
    next: f64,
}
impl Default for Check {
    fn default() -> Self {
        let every = std::env::var("RUSTYOND_INDEX_CHECK").ok().and_then(|v| v.parse::<f64>().ok());
        Self { every: every.filter(|&s| s > 0.).map(|s| s * 10.), next: 0. }
    }
}

/// Every row of an index, in visiting order.
pub(super) fn rows(vm: &Vm, visit: impl Fn(Rect, &mut dyn FnMut(u32, Option<u32>, u32, u32))) -> Vec<Row> {
    let (w, h, depth) = vm.world.tiles.as_ref().unwrap().dims();
    let mut rows = Vec::new();
    for z in 1..=depth {
        visit(Rect { z, x: 1, y: 1, w, h }, &mut |tile, owner, field, reason| {
            rows.push((tile, owner, field, reason));
        });
    }
    rows
}

/// The rows a census of the world as it stands gives.
pub(super) fn census(vm: &Vm) -> Result<Vec<Row>, String> {
    let mut index = registrations::Index::unwatched(vm);
    while !index.sync(vm)? {}
    Ok(rows(vm, |rect, f| index.visit(vm, rect, f)))
}

impl Check {
    pub(super) fn run(&mut self, vm: &Vm, index: &lists::Index) {
        let Some(every) = self.every else { return };
        let now = vm.world.time.get();
        if now < self.next {
            return;
        }
        self.next = now + every;
        let start = Instant::now();
        let found = rows(vm, |rect, f| index.visit(vm, rect, f));
        let visit_ms = start.elapsed().as_millis() as u64;
        let expected = match census(vm) {
            Ok(rows) => rows,
            Err(error) => {
                eprintln!("INDEX-CHECK {}", serde_json::json!({"world_time": now, "error": error}));
                return;
            }
        };
        let describe = |rows: &[&Row]| -> Vec<serde_json::Value> {
            rows.iter()
                .take(8)
                .map(|&&(tile, owner, field, reason)| {
                    let (x, y, z) = tile_xyz(tile);
                    serde_json::json!({
                        "tile": [x, y, z], "owner": registrations::kind(vm, owner), "owner_id": owner,
                        "field": vm.string_of(field), "reason": reason,
                    })
                })
                .collect()
        };
        let (mut missing, mut extra) = (Vec::new(), Vec::new());
        if found != expected {
            let (a, b) = (found.iter().collect::<BTreeSet<_>>(), expected.iter().collect::<BTreeSet<_>>());
            missing = b.difference(&a).copied().collect();
            extra = a.difference(&b).copied().collect();
        }
        eprintln!(
            "INDEX-CHECK {}",
            serde_json::json!({
                "world_time": now, "same": found == expected, "rows": found.len(), "expected": expected.len(),
                "missing": missing.len(), "extra": extra.len(), "visit_ms": visit_ms,
                "ms": start.elapsed().as_millis() as u64,
                "missing_rows": describe(&missing), "extra_rows": describe(&extra),
            })
        );
    }
}
