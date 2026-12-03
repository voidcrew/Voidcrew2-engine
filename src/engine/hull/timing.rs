use std::cell::RefCell;
use std::collections::BTreeMap;
use std::time::Instant;

/// Inclusive timings for a single bridge invocation. Counters are independent
/// when a callback starts another transfer.
#[derive(Default)]
pub(super) struct Timings {
    rows: RefCell<BTreeMap<String, (u32, u64)>>,
}

impl Timings {
    pub(super) fn start<'a>(&'a self, name: &'a str) -> Span<'a> {
        Span { timings: self, name, start: Instant::now() }
    }

    pub(super) fn report(&self, tick: u64) {
        for (name, (calls, ns)) in self.rows.borrow().iter() {
            eprintln!("[hull-time] tick={tick} name={name:?} calls={calls} ns={ns}");
        }
    }
}

pub(super) struct Span<'a> {
    timings: &'a Timings,
    name: &'a str,
    start: Instant,
}

impl Drop for Span<'_> {
    fn drop(&mut self) {
        let ns = self.start.elapsed().as_nanos() as u64;
        let mut rows = self.timings.rows.borrow_mut();
        if let Some(row) = rows.get_mut(self.name) {
            row.0 += 1;
            row.1 += ns;
        } else {
            rows.insert(self.name.to_owned(), (1, ns));
        }
    }
}
