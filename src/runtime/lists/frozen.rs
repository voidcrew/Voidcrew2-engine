//! Physical list storage during a frozen window. Logical empty IDs already
//! have a shared empty row, so even sparse list tables need no preparation.
use super::*;
use crate::engine::phase::{FrozenCell, FrozenToken};

pub(crate) struct FrozenLists<'a> {
    token: &'a FrozenToken,
    items: FrozenCell<'a, ListRows<Positions>>,
    assoc: FrozenCell<'a, ListRows<Assoc>>,
    alists: &'a HashSet<u32>,
    dead: &'a [u64],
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
        if self
            .dead
            .get(id as usize / 64)
            .is_some_and(|w| w >> (id % 64) & 1 != 0)
        {
            return None;
        }
        self.items
            .read(self.token)
            .get(id as usize)
            .map(Positions::as_slice)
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
