use super::{Row, Transfer};
use crate::runtime::refcount::HostRoots;
use crate::runtime::{Frame, Val, Var, val_eq};

impl Transfer<'_, '_> {
    fn list(&self, values: Vec<Val>) -> Val {
        Val {
            tag: 0x28,
            data: self.caller.lists().create(values, false),
        }
    }

    // The common CopyOnTop operation has a fixed ignore_bottom=1 and copy_air=1.
    // Keep association values and the original game's shared baseturf interning.
    pub(super) fn copy_on_top(&mut self, row: &Row, depth: Val, flags: Val) -> Result<(), String> {
        let yes = Val::num(1.);
        let source = self.read(row.from, "baseturfs");
        let blacklist = self.controller_member(self.blacklist_slot, "blacklisted_automated_baseturfs");
        let interner = self
            .vm
            .proc_index
            .get("/proc/baseturfs_string_list")
            .copied();
        let lists = self.caller.lists();
        let count = if source.tag == 0x28 {
            lists.len(source.data)
        } else {
            0
        };
        let n = depth.as_f32();
        let Some(interner) = interner.filter(|_| {
            depth.tag == 0x2a
                && n >= 1.
                && n <= count as f32
                && n.fract() == 0.
                && !lists.is_alist(source.data)
                && blacklist.tag == 0x28
                && self.is_base(row.to, "CopyOnTop", "/turf/proc/CopyOnTop")
        }) else {
            self.call(row.to, "CopyOnTop", &[row.from, yes, depth, yes, flags])?;
            return Ok(());
        };
        #[cfg(feature = "vm-counters")]
        let _scope = crate::vm_counters::scopes::native("native CopyOnTop");
        let roots = HostRoots::enter(&self.vm.exec);
        let base = self.read(row.to, "baseturfs");
        let class = self.read(row.to, "type");
        let start = 2usize.max(1 + count - n as usize).min(count) - 1;
        let stack = if let Some(merged) = Self::disjoint_stack(self.caller, base, class, source, start) {
            let stack = self.list(merged);
            roots.add(stack);
            stack
        } else {
            let stack = self.list(Vec::new());
            roots.add(stack);
            self.vm.dm_add_inplace(self.caller, stack, base);
            self.vm.dm_add_inplace(self.caller, stack, class);
            let top = Val { tag: 0x28, data: lists.copy(source.data, Some(start..count)) };
            let excluded = self.vm.list_bitwise(self.caller, "&", stack, blacklist);
            self.vm.dm_sub_inplace(self.caller, top, excluded);
            self.vm.dm_add_inplace(self.caller, stack, top);
            stack
        };
        let turf = self.copy_turf(row, flags)?;
        let shared = self.invoke(
            interner,
            Val::null(),
            "baseturfs_string_list",
            &[stack, turf],
        )?;
        self.write(turf, "baseturfs", shared)
    }

    /// Only items already in the destination prefix can be subtracted from
    /// the copied hull stack. Disjoint positional path lists therefore need
    /// just the final DM list, independent of the live blacklist's contents.
    fn disjoint_stack(frame: &Frame, base: Val, class: Val, source: Val, start: usize) -> Option<Vec<Val>> {
        if crate::engine::probe::observing() || frame.world.region_profile.is_some() {
            return None;
        }
        let lists = frame.lists();
        let plain = |v: Val| v.tag == 0x28 && v != crate::runtime::WORLD_CONTENTS
            && lists.is_live(v.data) && !lists.is_alist(v.data) && !lists.has_associations(v.data)
            && frame.world.contents.borrow().area_of_view(v.data).is_none()
            && !frame.world.vars_proxies.borrow().contains_key(&v.data);
        if class.tag != 0x0a || !plain(source) { return None; }
        let mut prefix = if base.tag == 0x0a { vec![base] } else if plain(base) {
            lists.items(base.data)
        } else { return None; };
        prefix.push(class);
        lists.with_positions(source.data, |positions| {
            let top = positions.get(start..)?;
            if !prefix.iter().all(|v| v.tag == 0x0a)
                || !top.iter().all(|v| v.tag == 0x0a && !prefix.contains(v))
            { return None; }
            prefix.extend_from_slice(top);
            Some(prefix)
        })
    }

    // Match the complete applicable parent chain before replacing its known
    // field-copy bodies. A custom wall, floor or intervening override runs DM.
    fn standard_copy(&self, from: Val) -> Option<(bool, Option<(&'static str, Val)>)> {
        let mut proc = self.method(from, "copyTurf")?;
        let mut field = None;
        let mut open = false;
        loop {
            if self.vm.previous_proc[proc].is_some() {
                return None;
            }
            match self.vm.proc_paths[proc].as_str() {
                "/turf/proc/copyTurf" => return Some((open, field)),
                "/turf/open/copyTurf" => open = true,
                "/turf/open/floor/copyTurf" => field = Some(("floor_tile", self.floor)),
                "/turf/closed/wall/copyTurf" => field = Some(("sheet_type", self.wall)),
                _ => return None,
            }
            proc = self.vm.parent_proc(proc, "copyTurf")?;
        }
    }

    fn appearance_field(&self, obj: Val, field: &str) -> Result<Val, String> {
        self.frame.set_cache(obj);
        self.vm.read_var(
            &self.frame,
            &Var::Field(self.vm.alloc_string(field.to_owned())),
        )
    }

    fn copy_turf(&mut self, row: &Row, flags: Val) -> Result<Val, String> {
        let (from, to) = (row.from, row.to);
        let Some((open, extra)) = self.standard_copy(from) else {
            return self.call(from, "copyTurf", &[to, Val::num(1.), flags]);
        };
        #[cfg(feature = "vm-counters")]
        let _scope = crate::vm_counters::scopes::native("native copyTurf");
        let class = self.read(from, "type");
        if self.read(to, "type") != class {
            // On this game revision flags is passed in positional slot two.
            self.call(to, "ChangeTurf", &[class, flags])?;
        }
        for field in ["icon_state", "icon"] {
            let source = self.appearance_field(from, field)?;
            if !val_eq(&self.appearance_field(to, field)?, &source) {
                self.write(to, field, source)?;
            }
        }
        let colours = self.read(from, "atom_colours");
        if colours.tag == 0x28 && self.caller.lists().len(colours.data) != 0 {
            let copy = Val {
                tag: 0x28,
                data: self.caller.lists().copy(colours.data, None),
            };
            self.write(to, "atom_colours", copy)?;
            self.call(to, "update_atom_colour", &[])?;
        } else {
            let colour = self.appearance_field(from, "color")?;
            if self.vm.truthy(&colour) {
                self.write(to, "color", colour)?;
            }
        }
        let direction = self.appearance_field(from, "dir")?;
        if !val_eq(&self.appearance_field(to, "dir")?, &direction) {
            self.call(to, "setDir", &[direction])?;
        }
        if open {
            if !self.vm.istype_value(self.caller, to, self.open) {
                return Err("copyTurf destination did not become open".into());
            }
            let wet = self.call(from, "GetComponent", &[self.wet_floor])?;
            if self.vm.truthy(&wet) {
                let roots = HostRoots::enter(&self.vm.exec);
                roots.add(wet);
                let installed =
                    self.call(to, "_AddComponent", &[self.list(vec![self.wet_floor])])?;
                self.call(installed, "InheritComponent", &[wet])?;
            }
            let mix = self.call(to, "return_air", &[])?;
            self.call(mix, "copy_from", &[self.read(from, "air")])?;
        }
        if let Some((field, expected)) = extra
            && self.vm.istype_value(self.caller, to, expected)
        {
            self.write(to, field, self.read(from, field))?;
        }
        Ok(to)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn joins_disjoint_path_stacks_preserving_order_and_duplicate_layers() {
        crate::runtime::with_test_vm(|vm| {
            let f = vm.standalone_frame(Val::null(), 0);
            let path = |id| Val { tag: 0x0a, data: id };
            let list = |v| Val { tag: 0x28, data: f.lists().create(v, false) };
            let source = list(vec![path(1), path(2), path(2)]);
            let ground = list(vec![path(1), path(1)]);
            assert_eq!(Transfer::disjoint_stack(&f, ground, path(3), source, 1),
                Some(vec![path(1), path(1), path(3), path(2), path(2)]));
            assert!(Transfer::disjoint_stack(&f, ground, path(2), source, 1).is_none());
            f.lists().set(ground.data, path(1), Val::num(1.));
            assert!(Transfer::disjoint_stack(&f, ground, path(3), source, 1).is_none());
        });
    }
}
