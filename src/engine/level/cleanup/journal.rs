//! Write barriers of the cleanup index: which registration tables changed.
use super::*;
use std::rc::Rc;

#[derive(Clone, Default)]
pub(crate) struct Journal {
    pub(super) by_owner: Option<Rc<RefCell<registrations::Changes>>>,
    pub(super) by_list: Option<Rc<RefCell<lists::Changes>>>,
    pub(super) tile_fields: Rc<BTreeSet<u32>>,
}

impl Journal {
    #[inline]
    pub(crate) fn list_write(&self, id: u32) {
        if let Some(changes) = &self.by_list {
            changes.borrow_mut().list_write(id);
        }
        if let Some(changes) = &self.by_owner {
            changes.borrow_mut().list_write(id);
        }
    }

    pub(crate) fn list_writes(&self, ids: &[u32]) {
        if let Some(changes) = &self.by_list {
            changes.borrow_mut().list_writes(ids);
        }
        if let Some(changes) = &self.by_owner {
            changes.borrow_mut().list_writes(ids);
        }
    }

    #[inline]
    pub(crate) fn object_write(&self, id: u32, field: Option<u32>) {
        let tile_field = field.is_none_or(|f| self.tile_fields.contains(&f));
        if let Some(changes) = &self.by_list {
            let mut changes = changes.borrow_mut();
            if tile_field || changes.is_special(id) {
                changes.owner(Some(id));
            }
        }
        if let Some(changes) = &self.by_owner {
            let mut changes = changes.borrow_mut();
            if tile_field || changes.is_special(id) {
                changes.owner(Some(id));
            }
        }
    }

    pub(crate) fn tile_field(&self, id: u32, field: u32) {
        if self.tile_fields.contains(&field) {
            if let Some(changes) = &self.by_list {
                changes.borrow_mut().owner(Some(id));
            }
            if let Some(changes) = &self.by_owner {
                changes.borrow_mut().owner(Some(id));
            }
        }
    }

    pub(crate) fn watches_field(&self, field: u32) -> bool {
        self.tile_fields.contains(&field)
    }
}
