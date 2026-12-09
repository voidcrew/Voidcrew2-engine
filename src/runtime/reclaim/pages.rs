//! Exact marks prepared before the stop-the-world value scan. The mutable
//! store owns the cache and invalidates a page before a field can change.
//! Only packed value IDs cross a frozen-window boundary.
use super::{APPEARANCE, PIXLOC_TAG, Val};
use std::sync::Mutex;

pub(crate) const PAGE: usize = 256;

#[derive(Default)]
pub(crate) struct FieldPages(Vec<Mutex<FieldPage>>);

impl FieldPages {
    pub(crate) fn prepare(&mut self, pages: usize) {
        if pages > self.0.len() { self.0.resize_with(pages, Default::default); }
    }

    pub(crate) fn invalidate(&mut self, page: usize) {
        if let Some(entry) = self.0.get_mut(page) { entry.get_mut().unwrap().stamp = None; }
    }

    pub(crate) fn invalidate_all(&mut self) {
        for entry in &mut self.0 { entry.get_mut().unwrap().stamp = None; }
    }

    pub(crate) fn get(&self, page: usize) -> Option<&Mutex<FieldPage>> { self.0.get(page) }
}

#[derive(Default)]
pub(crate) struct FieldPage {
    // Number of static strings and the schema revision of this store's bindings.
    stamp: Option<(u32, u32)>,
    // Only names and values that can set a mark. Repeated values in a page
    // mark the same bit, including a field name also stored as ordinary text.
    held: Vec<(u8, u32)>,
    names: u64,
    fields: u64,
}

impl FieldPage {
    pub(super) fn prepare(&mut self, statics: u32, schema: u32,
        visit: impl FnOnce(&mut dyn FnMut(u32, Val))) {
        if self.stamp == Some((statics, schema)) { return; }
        self.held.clear();
        self.names = 0;
        self.fields = 0;
        visit(&mut |field, v| {
            self.fields += 1;
            if field >= statics {
                self.names += 1;
                self.held.push((0x06, field));
            }
            match v.tag {
                0x06 | 0x0d | 0x27 if v.data >= statics => self.held.push((0x06, v.data)),
                APPEARANCE | PIXLOC_TAG => self.held.push((v.tag, v.data)),
                _ => {}
            }
        });
        self.held.sort_unstable();
        self.held.dedup();
        self.stamp = Some((statics, schema));
    }

    pub(super) fn marked(&self, statics: u32, schema: u32) -> Option<(&[(u8, u32)], u64, u64)> {
        (self.stamp == Some((statics, schema))).then_some((&self.held, self.names, self.fields))
    }
}
