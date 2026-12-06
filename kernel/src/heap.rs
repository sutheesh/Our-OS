//! Kernel heap.
//!
//! Uses `linked_list_allocator` to manage a fixed-size region of memory, which
//! makes `Box`, `Vec`, `String` and the rest of the `alloc` crate work inside
//! the kernel. The region is a page-aligned static array (lives in `.bss`,
//! already mapped by Limine as part of the kernel image).

use core::alloc::Layout;

use linked_list_allocator::LockedHeap;

/// Heap size: 16 MiB.
///
/// The Phase 8 GUI back buffer alone is `width * height * 4` bytes (4 MiB at
/// 1280x800), so a 1 MiB heap was no longer enough; 16 MiB leaves headroom for
/// window buffers and future display-server shared buffers.
const HEAP_SIZE: usize = 16 * 1024 * 1024;

/// The global allocator used by `alloc` types like `Box` and `Vec`.
#[global_allocator]
static ALLOCATOR: LockedHeap = LockedHeap::empty();

/// Page-aligned backing storage for the heap. The array contents are only ever
/// addressed through `addr_of!` (as an opaque memory region), never read directly.
#[repr(align(4096))]
#[allow(dead_code)]
struct HeapStorage([u8; HEAP_SIZE]);

static mut HEAP: HeapStorage = HeapStorage([0; HEAP_SIZE]);

/// Initialise the heap. Must be called before any allocation.
pub fn init() {
    unsafe {
        let start = core::ptr::addr_of!(HEAP) as *mut u8;
        ALLOCATOR.lock().init(start, HEAP_SIZE);
    }
}

/// OOM handler: called by the `alloc` crate when an allocation fails.
#[alloc_error_handler]
fn alloc_error_handler(layout: Layout) -> ! {
    panic!("heap allocation failed: {:?}", layout);
}
