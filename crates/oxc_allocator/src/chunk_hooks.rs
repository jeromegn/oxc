//! Process-wide hooks for allocating and freeing ordinary arena chunks.
//!
//! By default, [`Arena`](crate::arena::Arena) chunks are allocated and freed with the global
//! allocator. An embedder can register replacement functions with [`set_chunk_hooks`], e.g. to
//! recycle large chunk allocations through its own buffer pool.
//!
//! Hooks apply only to ordinary (growable) chunks. Fixed-size arenas and arenas created from
//! caller-supplied raw parts keep their original ownership contracts and never call the hooks.

use std::{alloc::Layout, ptr::NonNull, sync::OnceLock};

/// Allocate backing memory for an arena chunk.
///
/// Receives the chunk `Layout` the arena needs (always non-zero size), and returns
/// `(start_ptr, backing_alloc_ptr, backing_layout)`, or `None` on allocation failure:
///
/// * `start_ptr` - Start of the chunk. Must be aligned to `layout.align()`, and valid for reads and
///   writes of `layout.size()` bytes, exclusively owned by the arena until it is passed back to the
///   [`DeallocateChunkFn`] hook.
/// * `backing_alloc_ptr` / `backing_layout` - The actual allocation containing the chunk.
///   These are passed unchanged to the [`DeallocateChunkFn`] hook when the chunk is freed.
pub type AllocateChunkFn = fn(Layout) -> Option<(NonNull<u8>, NonNull<u8>, Layout)>;

/// Free backing memory for an arena chunk.
///
/// Receives the `backing_alloc_ptr` and `backing_layout` returned by the [`AllocateChunkFn`] hook.
///
/// # Safety
///
/// Called only with a pointer and layout previously returned by the paired [`AllocateChunkFn`]
/// hook, exactly once for each such allocation.
pub type DeallocateChunkFn = unsafe fn(*mut u8, Layout);

/// Registered hooks. Stored as a pair so allocation and deallocation always use matching functions.
static CHUNK_HOOKS: OnceLock<(AllocateChunkFn, DeallocateChunkFn)> = OnceLock::new();

/// Register process-wide hooks used to allocate and free ordinary arena chunks.
///
/// Hooks can be registered only once per process, and should be registered before any [`Allocator`]
/// allocates memory. A chunk is always freed via the hooks in effect *at the time it is freed*,
/// so a chunk allocated with the global allocator before registration will be freed by the
/// `deallocate` hook.
///
/// Returns `true` if the hooks were installed, or `false` if hooks were already registered
/// (in which case the existing hooks remain in effect).
///
/// The hooks must uphold the contracts documented on [`AllocateChunkFn`] and [`DeallocateChunkFn`].
/// In particular, `deallocate` must correctly free any allocation `allocate` returns, and must
/// also accept allocations made by the global allocator with `(ptr, layout)` if any arena chunks
/// were allocated before the hooks were registered.
///
/// [`Allocator`]: crate::Allocator
pub fn set_chunk_hooks(allocate: AllocateChunkFn, deallocate: DeallocateChunkFn) -> bool {
    CHUNK_HOOKS.set((allocate, deallocate)).is_ok()
}

/// Allocate a chunk via the registered hook, or the global allocator if no hook is registered.
#[inline]
pub(crate) fn allocate_chunk_hooked(layout: Layout) -> Option<(NonNull<u8>, NonNull<u8>, Layout)> {
    if let Some((allocate, _)) = CHUNK_HOOKS.get() {
        return allocate(layout);
    }
    if layout.size() == 0 {
        return None;
    }
    // SAFETY: `layout` has non-zero size.
    let ptr = NonNull::new(unsafe { std::alloc::alloc(layout) })?;
    Some((ptr, ptr, layout))
}

/// Free a chunk via the registered hook, or the global allocator if no hook is registered.
///
/// # Safety
///
/// `ptr` and `layout` must be a `backing_alloc_ptr` / `backing_layout` pair returned by
/// [`allocate_chunk_hooked`], and must not be freed more than once.
#[inline]
pub(crate) unsafe fn deallocate_chunk_hooked(ptr: *mut u8, layout: Layout) {
    if let Some((_, deallocate)) = CHUNK_HOOKS.get() {
        // SAFETY: Caller guarantees `ptr` / `layout` describe a chunk allocation, freed once.
        unsafe { deallocate(ptr, layout) };
    } else {
        // SAFETY: Caller guarantees `ptr` / `layout` describe a chunk allocation, freed once.
        // No hooks were registered, so it was allocated with the global allocator.
        unsafe { std::alloc::dealloc(ptr, layout) };
    }
}
