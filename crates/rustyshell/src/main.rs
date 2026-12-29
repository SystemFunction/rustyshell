//! Entry point: command line, interpreter thread, Ctrl+C.

use libmimalloc_sys as mi;
use std::alloc::{GlobalAlloc, Layout};

mod cli;
mod interactive;
mod run;

/// Scripts create and drop small values all the time; the allocator of Windows
/// takes several times as long for each.
struct Alloc;

#[global_allocator]
static ALLOC: Alloc = Alloc;

// SAFETY: mimalloc aligns every block to at least eight bytes, larger
// alignments use its aligned functions. `mi_free` takes blocks of both kinds.
unsafe impl GlobalAlloc for Alloc {
    #[inline]
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        if l.align() <= 8 { mi::mi_malloc(l.size()).cast() } else { mi::mi_malloc_aligned(l.size(), l.align()).cast() }
    }
    #[inline]
    unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 {
        if l.align() <= 8 { mi::mi_zalloc(l.size()).cast() } else { mi::mi_zalloc_aligned(l.size(), l.align()).cast() }
    }
    #[inline]
    unsafe fn dealloc(&self, p: *mut u8, _: Layout) {
        mi::mi_free(p.cast())
    }
    #[inline]
    unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
        if l.align() <= 8 { mi::mi_realloc(p.cast(), n).cast() } else { mi::mi_realloc_aligned(p.cast(), n, l.align()).cast() }
    }
}

fn main() {
    // The interpreter recurses once per nested call, so it gets a large
    // stack. Only touched pages use memory.
    let t = std::thread::Builder::new().name("shell".into()).stack_size(256 << 20).spawn(run::main).expect("cannot start the interpreter thread");
    let code = t.join().unwrap_or(-1);
    rsh_core::host::flush();
    std::process::exit(code);
}
