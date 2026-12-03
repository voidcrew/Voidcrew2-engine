//! Mimalloc collection must run on the thread which owns the pages.
unsafe extern "C" {
    fn mi_collect(force: bool);
}

pub(crate) fn collect_thread() {
    // This process uses mimalloc for its Rust global allocator. Its public
    // API flushes cross-thread frees and retires empty pages in this thread's
    // heap, then purges arena slices already released by other threads.
    unsafe { mi_collect(true) }
}
