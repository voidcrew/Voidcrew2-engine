//! Count successful Rust allocation calls, including worker threads. Forward each
//! request to the same allocator (including its specialized realloc/zero paths).
use mimalloc::MiMalloc;
use std::alloc::{GlobalAlloc, Layout};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

pub(crate) struct Allocator;
pub(super) static ENABLED: AtomicBool = AtomicBool::new(false);
pub(super) static ALLOCATIONS: AtomicU64 = AtomicU64::new(0);
pub(super) static REALLOCATIONS: AtomicU64 = AtomicU64::new(0);

fn record(ptr: *mut u8, counter: &AtomicU64) -> *mut u8 {
    if !ptr.is_null() && ENABLED.load(Relaxed) {
        counter.fetch_add(1, Relaxed);
    }
    ptr
}

// SAFETY: each method forwards the original pointer, size and alignment unchanged.
unsafe impl GlobalAlloc for Allocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        record(unsafe { MiMalloc.alloc(layout) }, &ALLOCATIONS)
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        record(unsafe { MiMalloc.alloc_zeroed(layout) }, &ALLOCATIONS)
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { MiMalloc.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        record(unsafe { MiMalloc.realloc(ptr, layout, size) }, &REALLOCATIONS)
    }
}
