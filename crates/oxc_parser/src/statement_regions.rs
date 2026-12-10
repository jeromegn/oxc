//! Optional statement allocation regions for consumers which finish all whole-AST
//! analysis before destructively consuming function-body statements.
use std::cell::{Cell, RefCell};
use oxc_allocator::Allocator;
use oxc_span::Span;

// Leave space for the final statement rather than growing the arena at the
// retirement boundary. Oversized single statements retain the general path.
// Multi-megabyte scripts use ordinary allocator large extents. Tiny regions
// free their nodes but can leave a heap's entire brk segment resident through
// subsequent bytecode allocations. This size also crosses the CLI allocator's
// oversize boundary. There is no global allocator setting or purge here.
const RESERVE: usize = 4 * 1024 * 1024;

struct Region {
    // Box keeps the allocator's address stable when the index grows.
    arena: Option<Box<Allocator>>,
    span: Span,
}

pub struct StatementRegions {
    regions: RefCell<Vec<Region>>,
    reserve: usize,
    ordered: Cell<bool>,
    first_live: Cell<usize>,
}

impl Default for StatementRegions {
    fn default() -> Self {
        Self { regions: RefCell::new(Vec::new()), reserve: RESERVE, ordered: Cell::new(true), first_live: Cell::new(0) }
    }
}

impl StatementRegions {
    pub fn with_capacity(reserve: usize) -> Self {
        Self { regions: RefCell::new(Vec::new()), reserve: reserve.max(4096), ordered: Cell::new(true), first_live: Cell::new(0) }
    }

    pub(crate) fn statement(&self, start: u32) -> &Allocator {
        let mut regions = self.regions.borrow_mut();
        // A grammar rewind can leave allocations from a discarded attempt.
        // Keep all regions until AST destruction if source order is ambiguous;
        // the consumer then uses its ordinary, non-destructive traversal.
        if regions.last().is_some_and(|region| start < region.span.end) { self.ordered.set(false); }
        if regions.last().is_none_or(|r| r.arena.as_ref().is_none_or(|a| a.used_bytes() >= self.reserve / 4 * 3)) {
            regions.push(Region { arena: Some(Box::new(Allocator::with_capacity(self.reserve))), span: Span::new(start, start) });
        }
        let arena = &**regions.last().unwrap().arena.as_ref().unwrap() as *const Allocator;
        // SAFETY: the boxed allocator never moves. Parsing only appends regions;
        // the caller must uphold retire's contract before removing an arena.
        unsafe { &*arena }
    }

    pub(crate) fn finish(&self, end: u32) {
        self.regions.borrow_mut().last_mut().unwrap().span.end = end;
    }

    pub fn contains(&self, span: Span) -> bool {
        if !self.ordered.get() { return false; }
        let regions = self.regions.borrow();
        let first = regions.partition_point(|r| r.span.start < span.start);
        regions.get(first).is_some_and(|r| r.span.end <= span.end && r.arena.is_some())
    }

    /// Release regions whose final statement has been consumed, and regions
    /// contained in a completely consumed (possibly native/deferred) subtree.
    ///
    /// # Safety
    /// No AST node or spelling allocated in a retired region may be read again.
    /// All whole-program visitors must have finished. The consumer must finish
    /// the statement and all reachable descendants, own any retained spellings,
    /// and never walk the consumed subtree again. The AST's arena boxes are raw
    /// owning pointers without destructors; dropping them does not read nodes.
    pub unsafe fn retire(&self, span: Span) {
        if !self.ordered.get() { return; }
        let mut regions = self.regions.borrow_mut();
        // Regions are source ordered. Reverse traversal usually examines only
        // the current region; the retained empty index is bounded by this parse.
        let end = regions.partition_point(|r| r.span.start <= span.end);
        let first = self.first_live.get();
        if end <= first { return; }
        for region in regions[first..end].iter_mut().rev() {
            if region.span.end < span.start { break; }
            if region.span.end == span.end || region.span.start >= span.start && region.span.end <= span.end {
                region.arena.take();
            }
        }
        // Prefix retirement is amortized: subsequent root statements never
        // scan the completed region index again.
        let mut first = first;
        while first < regions.len() && regions[first].arena.is_none() { first += 1; }
        self.first_live.set(first);
    }

    pub fn memory(&self) -> (usize, usize) {
        self.regions.borrow().iter().filter_map(|r| r.arena.as_ref())
            .fold((0, 0), |(used, capacity), a| (used + a.used_bytes(), capacity + a.capacity()))
    }
}
