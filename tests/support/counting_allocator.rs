//! Counts the bytes the running thread holds, so a test can say how much room a call took.
//! A test file that includes this module has this allocator for the whole test program.
#![allow(dead_code)]

use std::cell::Cell;

struct DeleteCounter;

thread_local! {
    static HELD: Cell<(isize, isize)> = const { Cell::new((0, 0)) };
}

thread_local! {
    static CALLS: Cell<u64> = const { Cell::new(0) };
}

/// How many times this thread asked for memory while `work` ran.
pub fn allocations_during(work: impl FnOnce()) -> u64 {
    let before = CALLS.with(|c| c.get());
    work();
    CALLS.with(|c| c.get()) - before
}

fn held(delta: isize) {
    let _ = HELD.try_with(|v| {
        let (now, peak) = v.get();
        v.set((now + delta, peak.max(now + delta)));
    });
}

/// Bytes held now by this thread.
pub fn bytes_now() -> isize {
    HELD.with(|v| v.get().0)
}

/// The most bytes this thread held above those it held when the call began, while `work` ran.
pub fn peak_above_start(work: impl FnOnce()) -> isize {
    let before = bytes_now();
    HELD.with(|v| v.set((before, before)));
    work();
    HELD.with(|v| v.get().1 - before)
}

#[global_allocator]
static ALLOCATOR: DeleteCounter = DeleteCounter;

// SAFETY: each allocation and layout is forwarded unchanged to the system allocator.
unsafe impl std::alloc::GlobalAlloc for DeleteCounter {
    unsafe fn alloc(&self, layout: std::alloc::Layout) -> *mut u8 {
        let p = unsafe { std::alloc::System.alloc(layout) };
        let _ = CALLS.try_with(|c| c.set(c.get() + 1));
        if !p.is_null() {
            held(layout.size() as isize);
        }
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, layout: std::alloc::Layout) {
        unsafe { std::alloc::System.dealloc(p, layout) };
        held(-(layout.size() as isize));
    }
    unsafe fn realloc(&self, p: *mut u8, layout: std::alloc::Layout, size: usize) -> *mut u8 {
        let p = unsafe { std::alloc::System.realloc(p, layout, size) };
        if !p.is_null() {
            held(size as isize - layout.size() as isize);
        }
        p
    }
}
