//! Cumulative work on the VM thread. Subtract two bridge snapshots for a phase.
//! Build with `--features vm-counters` and set RUSTYOND_VM_COUNTERS=1 at launch.
//! The ordinary build expands every instrumentation site to an empty block.
macro_rules! vm_count {
    ($field:ident) => {{
        #[cfg(feature = "vm-counters")]
        crate::vm_counters::WORK.with(|work| {
            if work.enabled.get() {
                work.$field.set(work.$field.get() + 1);
            }
        });
    }};
}

#[cfg(feature = "vm-counters")]
pub(crate) mod allocator;

#[cfg(feature = "vm-counters")]
pub(crate) mod scopes;

#[cfg(feature = "vm-counters")]
pub(crate) use measured::*;

#[cfg(feature = "vm-counters")]
mod measured {
    use std::cell::Cell;
    use super::allocator;
    use std::sync::atomic::Ordering::Relaxed;

    macro_rules! counters {
        ($($field:ident),+ $(,)?) => {
            pub(crate) struct Work {
                pub(crate) enabled: Cell<bool>,
                by_opcode: [Cell<u64>; 0x200],
                $(pub(crate) $field: Cell<u64>,)+
            }

            thread_local! {
                pub(crate) static WORK: Work = const { Work {
                    enabled: Cell::new(false),
                    by_opcode: [const { Cell::new(0) }; 0x200],
                    $($field: Cell::new(0),)+
                }};
            }

            impl Work {
                fn counts(&self) -> serde_json::Value {
                    let mut counts = serde_json::Map::new();
                    $(counts.insert(stringify!($field).into(), self.$field.get().into());)+
                    serde_json::Value::Object(counts)
                }
            }
        };
    }

    counters!(
        opcodes, proc_calls, proc_frames, standalone_frames, parked_frames, spawned_frames,
        field_reads, list_index_get, list_index_set, list_assoc_get, list_assoc_set,
        list_membership, list_enumerate, list_length, list_append, list_copy, list_cut,
        list_find, list_insert, list_remove, list_swap, object_allocations, list_allocations,
        string_intern_misses, gc_tick_passes, gc_settle_queries,
    );

    #[inline]
    pub(crate) fn instruction(op: u32) {
        WORK.with(|work| {
            if work.enabled.get() {
                work.opcodes.set(work.opcodes.get() + 1);
                if let Some(bin) = work.by_opcode.get(op as usize) {
                    bin.set(bin.get() + 1);
                }
            }
        });
    }

    pub(crate) fn initialize() {
        let enabled = std::env::var("RUSTYOND_VM_COUNTERS").as_deref() == Ok("1");
        WORK.with(|work| work.enabled.set(enabled));
        allocator::ENABLED.store(enabled, Relaxed);
    }

    pub(crate) fn snapshot() -> Option<String> {
        WORK.with(|work| work.enabled.get().then(|| {
            // Read both allocator totals before building the JSON itself.
            let allocations = allocator::ALLOCATIONS.load(Relaxed);
            let reallocations = allocator::REALLOCATIONS.load(Relaxed);
            let mut data = serde_json::json!({ "counts": work.counts() });
            data["counts"]["rust_allocations"] = allocations.into();
            data["counts"]["rust_reallocations"] = reallocations.into();
            data["by_opcode"] = work.by_opcode.iter().map(Cell::get).collect::<Vec<_>>().into();
            if let Some(cpu) = process_cpu_100ns() {
                data["process_cpu_100ns"] = cpu.into();
            }
            data.to_string()
        }))
    }

    #[cfg(windows)]
    fn process_cpu_100ns() -> Option<u64> {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetCurrentProcess() -> isize;
            fn GetProcessTimes(process: isize, created: *mut u64, exited: *mut u64,
                kernel: *mut u64, user: *mut u64) -> i32;
        }
        let (mut created, mut exited, mut kernel, mut user) = (0, 0, 0, 0);
        // FILETIME is two 32-bit words, little-endian on supported Windows targets.
        let ok = unsafe { GetProcessTimes(GetCurrentProcess(), &mut created, &mut exited,
            &mut kernel, &mut user) };
        (ok != 0).then_some(kernel + user)
    }

    #[cfg(not(windows))]
    fn process_cpu_100ns() -> Option<u64> { None }

    #[cfg(test)]
    #[test]
    fn snapshot_preserves_exact_counts_across_nested_reads() {
        WORK.with(|work| {
            work.enabled.set(true);
            work.opcodes.set(16_777_216);
            vm_count!(opcodes);
            let data: serde_json::Value = serde_json::from_str(&snapshot().unwrap()).unwrap();
            assert_eq!(data["counts"]["opcodes"], 16_777_217);
            assert_eq!(work.opcodes.get(), 16_777_217);
            work.enabled.set(false);
            vm_count!(opcodes);
            assert_eq!(work.opcodes.get(), 16_777_217);
            assert!(snapshot().is_none());
            work.opcodes.set(0);
        });
    }
}
