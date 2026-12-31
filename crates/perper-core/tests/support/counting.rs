//! A global allocator that counts what one thread does to the heap.
//!
//! Every allocation, reallocation and release of the measuring thread counts
//! while a measured section runs. Used by the allocation tests and the benchmark.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

thread_local! {
    static TRACKING: Cell<bool> = const { Cell::new(false) };
    static ALLOCATIONS: Cell<u64> = const { Cell::new(0) };
    static DEALLOCATIONS: Cell<u64> = const { Cell::new(0) };
}

fn count(counter: &'static std::thread::LocalKey<Cell<u64>>) {
    let tracking = TRACKING.try_with(Cell::get).unwrap_or(false);
    if tracking {
        let _ = counter.try_with(|count| count.set(count.get() + 1));
    }
}

struct CountingAllocator;

// SAFETY: every request is forwarded unchanged to the system allocator; the
// counters live in const-initialized thread-locals that never allocate.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count(&ALLOCATIONS);
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        count(&ALLOCATIONS);
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        count(&ALLOCATIONS);
        count(&DEALLOCATIONS);
        unsafe { System.realloc(ptr, layout, new_size) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        count(&DEALLOCATIONS);
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

/// What the measuring thread did to the heap.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HeapUse {
    pub allocations: u64,
    pub deallocations: u64,
}

/// Counts the heap use of the current thread while it is in scope.
struct Tracked;

impl Tracked {
    fn start() -> Self {
        TRACKING.with(|tracking| tracking.set(true));
        Self
    }
}

impl Drop for Tracked {
    fn drop(&mut self) {
        TRACKING.with(|tracking| tracking.set(false));
    }
}

pub fn reset_heap_use() {
    ALLOCATIONS.with(|count| count.set(0));
    DEALLOCATIONS.with(|count| count.set(0));
}

pub fn heap_use() -> HeapUse {
    HeapUse {
        allocations: ALLOCATIONS.with(Cell::get),
        deallocations: DEALLOCATIONS.with(Cell::get),
    }
}

pub fn measure<R>(work: impl FnOnce() -> R) -> (R, HeapUse) {
    reset_heap_use();
    let tracked = Tracked::start();
    let result = work();
    drop(tracked);
    (result, heap_use())
}
