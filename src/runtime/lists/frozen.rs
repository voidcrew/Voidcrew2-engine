//! Physical list storage during a frozen window. Logical empty IDs already
//! have a shared empty row, so even sparse list tables need no preparation.
use super::*;
use crate::engine::phase::{FrozenCell, FrozenToken};

pub(crate) struct FrozenLists<'a> {
    token: &'a FrozenToken,
    items: FrozenCell<'a, ListRows<Positions>>,
    assoc: FrozenCell<'a, ListRows<Assoc>>,
    alists: &'a HashSet<u32>,
    dead: &'a IdBits,
}

impl WorldState {
    pub(crate) fn with_frozen_lists<R>(
        &self,
        token: &FrozenToken,
        f: impl FnOnce(FrozenLists<'_>) -> R,
    ) -> R {
        let items = self.dmlists.reserve(token);
        let assoc = self.assoc.reserve(token);
        let alists = self.alist_ids.reserve(token);
        let dead = self.dead_lists.reserve(token);
        f(FrozenLists {
            token,
            items: items.frozen(),
            assoc: assoc.frozen(),
            alists: alists.read(token),
            dead: dead.read(token),
        })
    }
}

impl FrozenLists<'_> {
    pub(crate) fn len(&self) -> usize {
        self.items.read(self.token).len()
    }

    pub(crate) fn is_alist(&self, id: u32) -> bool {
        self.token.check();
        self.alists.contains(&id)
    }

    pub(crate) fn positions(&self, id: u32) -> Option<&[Val]> {
        if self.dead.contains(id) {
            return None;
        }
        self.items
            .read(self.token)
            .get(id as usize)
            .map(Positions::as_slice)
    }

    /// Physical item and association row counts. A killed list's rows are
    /// taken, so physical rows hold only live lists' values.
    pub(crate) fn physical_rows(&self) -> (usize, usize) {
        (self.items.read(self.token).physical_len(), self.assoc.read(self.token).physical_len())
    }

    #[inline]
    pub(crate) fn physical_positions(&self, row: usize) -> &[Val] {
        self.items.read(self.token).physical(row).map_or(&[], Positions::as_slice)
    }

    #[inline]
    pub(crate) fn physical_associations(&self, row: usize) -> AssocIter<'_> {
        self.assoc.read(self.token).physical(row).map_or(AssocIter::Empty, Assoc::iter)
    }

    pub(crate) fn visit_unclassified(&self, assoc: bool, range: std::ops::Range<usize>,
        use_clean: bool, visit: impl FnMut(usize)) -> (u64, u64) {
        if assoc { self.assoc.read(self.token).visit_unclassified(range, use_clean, visit) }
        else { self.items.read(self.token).visit_unclassified(range, use_clean, visit) }
    }

    /// Value scan: physical item (`assoc` false) or association row known to
    /// hold no marked value since it was last written.
    #[inline]
    pub(crate) fn physical_plain(&self, assoc: bool, row: usize) -> bool {
        if assoc { self.assoc.read(self.token).physical_plain(row) } else { self.items.read(self.token).physical_plain(row) }
    }

    #[inline]
    pub(crate) fn set_physical_plain(&self, assoc: bool, row: usize) {
        if assoc { self.assoc.read(self.token).set_physical_plain(row) } else { self.items.read(self.token).set_physical_plain(row) }
    }

    #[inline]
    pub(crate) fn physical_clean(&self, assoc: bool, row: usize) -> bool {
        if assoc { self.assoc.read(self.token).physical_clean(row) } else { self.items.read(self.token).physical_clean(row) }
    }

    #[inline]
    pub(crate) fn set_physical_clean(&self, assoc: bool, row: usize, counts: &[std::sync::atomic::AtomicU32]) {
        if assoc { self.assoc.read(self.token).set_physical_clean(row, counts) } else { self.items.read(self.token).set_physical_clean(row, counts) }
    }

    pub(crate) fn associations(&self, id: u32) -> Option<AssocIter<'_>> {
        self.positions(id)?;
        Some(
            self.assoc
                .read(self.token)
                .get(id as usize)
                .map_or(AssocIter::Empty, Assoc::iter),
        )
    }
}
