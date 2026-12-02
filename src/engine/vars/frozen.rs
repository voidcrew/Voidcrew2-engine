//! Borrowed binding metadata and packed parameters for a frozen window.
use super::*;

#[derive(Clone, Copy)]
pub(crate) struct FrozenBindings<'a> {
    schema: &'a Schema,
    columns: &'a [Column],
}

impl Bindings {
    pub(crate) fn with_frozen<R>(
        &self,
        token: &FrozenToken,
        f: impl FnOnce(FrozenBindings<'_>) -> R,
    ) -> R {
        let schema = self.schema.reserve(token);
        let columns = self.data.reserve(token);
        f(FrozenBindings {
            schema: schema.read(token),
            columns: columns.read(token),
        })
    }
}

impl FrozenBindings<'_> {
    pub(crate) fn column(&self, name: &str) -> Option<ColumnId> {
        self.schema.names.get(name).copied()
    }

    pub(crate) fn member(&self, class: u32, field: u32) -> Option<Member> {
        let row = self.schema.classes.get(&class)?;
        Some(row.members[*row.aliases.get(&field)?])
    }

    pub(crate) fn by_column(&self, class: u32, id: ColumnId) -> Option<Member> {
        self.schema
            .classes
            .get(&class)?
            .members
            .iter()
            .find(|m| m.column == id)
            .copied()
    }

    pub(crate) fn own(&self, id: u32, m: Member) -> Option<Val> {
        self.columns
            .get(usize::from(m.column.0))?
            .get(id, m.default)
    }

    pub(crate) fn entries(&self, id: u32, class: u32, mut visit: impl FnMut(u32, Val)) {
        if let Some(row) = self.schema.classes.get(&class) {
            for &m in &row.members {
                if let Some(value) = self.own(id, m) {
                    visit(m.field, value);
                }
            }
        }
    }
}
