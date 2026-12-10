Oxc allocator 0.157.0 (upstream commit f799f174b5db10f1fa9e136594e53de82d4f4f83), MIT.

Offscript changes:

- `src/chunk_hooks.rs` adds `set_chunk_hooks(allocate, deallocate)`, re-exported at the crate
  root together with the `AllocateChunkFn` / `DeallocateChunkFn` types. When hooks are registered,
  ordinary (growable) arena chunks are allocated and freed through them; otherwise the global
  allocator is used exactly as upstream. Fixed-size arenas and caller-supplied raw parts retain
  their original ownership contracts and never use the hooks.
- An allocate hook returns `(start_ptr, backing_alloc_ptr, backing_layout)`. `ChunkFooter` already
  records a separate backing pointer and `Layout`; destruction passes those to the deallocate hook,
  so a hook may place the chunk inside a larger (e.g. pooled, byte-aligned) backing allocation.
- `src/arena/alloc_impl.rs`: the logical growth size of the next chunk is measured from the
  chunk's start pointer to its footer, excluding alignment padding and any spare capacity of a
  recycled backing buffer.

Offscript registers its preparation-buffer pool via these hooks; this crate has no dependency
on Offscript.
