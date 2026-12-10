//! Statement-at-a-time parsing for consumers with a separate whole-list scope pass.
use std::cell::{Cell, RefCell};

use oxc_allocator::Allocator;
use oxc_ast::{ast::{Directive, Statement}, preparse::ScopeSummary};
use oxc_diagnostics::Diagnostics;
use oxc_span::Span;

use crate::{Parser, ParserImpl, diagnostics, parser_parse::UniquePromise};

pub const MAX_AUTOMATIC_STREAM_BODIES: usize = 16;

/// The root list is `None`; function lists are identified by their opening `{`.
/// Selected function bodies are empty in their enclosing statement event.
pub enum StatementEvent<'s> {
    /// A simple selected header, before its body begins. The enclosing
    /// statement still validates the complete header after the list ends.
    Header { body: u32, arrow: bool },
    Begin { body: Option<u32> },
    Directive { body: Option<u32>, directive: &'s Directive<'s> },
    Statement {
        body: Option<u32>,
        statement: &'s Statement<'s>,
        /// Complete bounded group, beginning with `statement`. Ordinary
        /// statement APIs always publish a one-element group.
        group: &'s [Statement<'s>],
        /// Sorted scope packets belonging to this statement, including children.
        scopes: &'s [ScopeSummary<'s>],
        /// Deferred function ranges, node estimates and sharing eligibility.
        functions: &'s [(Span, usize, bool)],
        /// Static-name spellings from deferred interiors.
        names: &'s [&'s str],
    },
    End { body: Option<u32> },
}

/// No AST escapes the callback. Successful parsing still requires a consumer's
/// whole-list binding/early-error pass before emitted output can be published.
pub struct StatementParseReturn {
    pub diagnostics: Diagnostics,
    /// A grammar rewind crossed an event, or a requested body was not visited.
    /// Discard callback output and use the ordinary whole-file parser.
    pub needs_full_parse: bool,
    pub statements: usize,
    pub peak_statement_bytes: usize,
    pub peak_statement_capacity: usize,
    pub preparsed_functions: usize,
}

pub(super) struct Streaming<'a> {
    pub(super) group: usize,
    bodies: &'a [u32],
    automatic: bool,
    automatic_bodies: RefCell<Vec<u32>>,
    callback: RefCell<&'a mut dyn for<'s> FnMut(StatementEvent<'s>)>,
    visited: Cell<usize>,
    last_end: Cell<u32>,
    rewound: Cell<bool>,
    statements: Cell<usize>,
    peak_bytes: Cell<usize>,
    peak_capacity: Cell<usize>,
    preparsed: Cell<usize>,
}

impl Streaming<'_> {
    pub(super) fn selects(&self, body: Option<u32>) -> bool {
        body.is_none_or(|start| self.bodies.binary_search(&start).is_ok()
            || self.automatic_bodies.borrow().contains(&start))
    }

    pub(super) fn select_automatic(&self, start: u32) -> bool {
        if !self.automatic { return false; }
        let mut bodies = self.automatic_bodies.borrow_mut();
        if bodies.contains(&start) { return true; }
        if bodies.len() == MAX_AUTOMATIC_STREAM_BODIES { return false; }
        bodies.push(start);
        true
    }

    /// A selected list must remain eager, even inside a preparsable ancestor.
    pub(super) fn intersects(&self, span: Span) -> bool {
        let at = self.bodies.partition_point(|&start| start < span.start);
        self.bodies.get(at).is_some_and(|&start| start < span.end)
            || self.automatic_bodies.borrow().iter().any(|&start| span.start <= start && start < span.end)
    }

    pub(super) fn event(&self, event: StatementEvent<'_>) {
        (self.callback.borrow_mut())(event);
    }

    pub(super) fn begin(&self, body: Option<u32>) {
        if let Some(start) = body {
            self.visited.set(self.visited.get() + 1);
            // Even an empty list produces events. A rewind across its begin
            // must invalidate speculative consumer state.
            self.last_end.set(self.last_end.get().max(start + 1));
        }
        self.event(StatementEvent::Begin { body });
    }

    pub(super) fn rewind(&self, position: u32) {
        if position < self.last_end.get() { self.rewound.set(true); }
    }
}

// Each active selected list has one scratch arena. Nested selected bodies do
// not reset their parent's still-live header/expressions. Normal-sized chunks
// are reused; an oversized statement cannot pin capacity for the rest of a file.
pub(super) struct StatementArena {
    arena: Box<Allocator>,
}

impl StatementArena {
    pub(super) fn full(&self) -> bool { self.arena.used_bytes() >= 128 * 1024 }
    pub(super) fn new() -> Self {
        Self { arena: Box::new(Allocator::new()) }
    }

    /// The caller restores its AST allocator and removes all parser-owned
    /// references to the completed statement before reset or owner destruction.
    pub(super) unsafe fn allocator<'a>(&self) -> &'a Allocator {
        unsafe { &*(&*self.arena as *const Allocator) }
    }

    pub(super) fn reset(&mut self, stream: &Streaming<'_>, end: u32) {
        stream.last_end.set(stream.last_end.get().max(end));
        stream.peak_bytes.set(stream.peak_bytes.get().max(self.arena.used_bytes()));
        stream.peak_capacity.set(stream.peak_capacity.get().max(self.arena.capacity()));
        self.arena.reset();
        if self.arena.capacity() > 2 * 1024 * 1024 { self.arena = Box::new(Allocator::new()); }
    }
}

impl Parser<'_> {
    /// Parse the script root and selected function bodies one statement at a
    /// time, resetting scratch storage before parsing the next statement.
    ///
    /// `body_starts` is a sorted, unique list of opening-brace offsets supplied
    /// by the consumer's pre-scan. Other function bodies use the normal parser.
    /// The callback may collect owned facts or emit speculative bytecode; it
    /// must discard these if diagnostics or `needs_full_parse` are returned.
    /// Whole-list hoisting and semantic early errors are the consumer's job.
    /// This API deliberately returns no partial Program suitable for semantic
    /// checking. The callback's higher-ranked lifetime prevents retaining ASTs.
    ///
    /// Returns `None` without callbacks for non-JavaScript-script goals or
    /// unsorted/duplicate/out-of-range body offsets. Deferred-body preparsing
    /// remains enabled; each statement event borrows its packets until return.
    /// Literal-only preparsing and allocation profiling are disabled.
    pub fn parse_statements(
        self,
        body_starts: &[u32],
        callback: &mut dyn for<'s> FnMut(StatementEvent<'s>),
    ) -> Option<StatementParseReturn> {
        self.parse_statements_impl(body_starts, false, 1, callback)
    }

    /// Stream large simple anonymous functions directly owned by the script.
    /// Discovery reuses a failed bounded preparser window; it never scans the
    /// whole source ahead of emission. At most sixteen bodies are selected.
    pub fn parse_statements_automatically(
        self,
        callback: &mut dyn for<'s> FnMut(StatementEvent<'s>),
    ) -> Option<StatementParseReturn> {
        self.parse_statements_impl(&[], true, 1, callback)
    }

    /// Publish bounded groups to amortize a consumer's semantic setup. The
    /// group ends after at most `count` statements or 128 KiB of live syntax;
    /// a single oversized statement retains the ordinary large-statement bound.
    pub fn parse_statement_groups(self, body_starts: &[u32], automatic: bool, count: usize,
        callback: &mut dyn for<'s> FnMut(StatementEvent<'s>),
    ) -> Option<StatementParseReturn> {
        self.parse_statements_impl(body_starts, automatic, count.clamp(1, 256), callback)
    }

    fn parse_statements_impl(
        self,
        body_starts: &[u32],
        automatic: bool,
        group: usize,
        callback: &mut dyn for<'s> FnMut(StatementEvent<'s>),
    ) -> Option<StatementParseReturn> {
        if !self.source_type.is_script() || self.source_type.is_typescript()
            || body_starts.windows(2).any(|pair| pair[0] >= pair[1])
            || body_starts.iter().any(|&start| self.source_text.as_bytes().get(start as usize) != Some(&b'{'))
        { return None; }
        let stream = Streaming {
            group,
            bodies: body_starts, callback: RefCell::new(callback), visited: Cell::new(0),
            automatic, automatic_bodies: RefCell::new(Vec::new()),
            last_end: Cell::new(0), rewound: Cell::new(false), statements: Cell::new(0),
            peak_bytes: Cell::new(0), peak_capacity: Cell::new(0),
            preparsed: Cell::new(0),
        };
        let mut options = self.options;
        options.preparse_literal_functions = false;
        options.measure_function_bodies = false;
        let mut parser = ParserImpl::new(self.allocator, self.source_text, self.source_type,
            options, self.config, UniquePromise::new());
        parser.streaming = Some(&stream);
        let parsed = parser.parse();
        Some(StatementParseReturn {
            diagnostics: parsed.diagnostics,
            needs_full_parse: stream.rewound.get() || stream.visited.get() != body_starts.len() + stream.automatic_bodies.borrow().len(),
            statements: stream.statements.get(), peak_statement_bytes: stream.peak_bytes.get(),
            peak_statement_capacity: stream.peak_capacity.get(),
            preparsed_functions: stream.preparsed.get(),
        })
    }
}

impl<'a, C: crate::ParserConfig> ParserImpl<'a, C> {
    pub(super) fn publish_streamed_statement(&mut self, body: Option<u32>, group: &[Statement<'a>], marks: (usize, usize, usize)) {
        let stream = self.streaming.unwrap();
        let (scopes, functions, names) = marks;
        self.preparsed_scopes[scopes..].sort_unstable_by_key(|packet| packet.span.start);
        self.preparsed_functions[functions..].sort_unstable_by_key(|(span, ..)| span.start);
        stream.event(StatementEvent::Statement { body, statement: &group[0], group,
            scopes: &self.preparsed_scopes[scopes..],
            functions: &self.preparsed_functions[functions..],
            names: &self.preparsed_names[names..],
        });
        stream.preparsed.set(stream.preparsed.get() + self.preparsed_functions.len() - functions);
        // Packets contain statement-owned headers/references. They must die
        // before scratch resets; parent packets preceding these marks survive.
        self.preparsed_scopes.truncate(scopes);
        self.preparsed_functions.truncate(functions);
        self.preparsed_names.truncate(names);
        // A single large statement must not pin oversized packet index buffers
        // for the rest of the script. Never remove the live parent prefix.
        if self.preparsed_scopes.capacity() > (2 << 20) / std::mem::size_of::<ScopeSummary<'_>>() { self.preparsed_scopes.shrink_to_fit(); }
        if self.preparsed_functions.capacity() > (2 << 20) / std::mem::size_of::<(Span, usize, bool)>() { self.preparsed_functions.shrink_to_fit(); }
        if self.preparsed_names.capacity() > (2 << 20) / std::mem::size_of::<&str>() { self.preparsed_names.shrink_to_fit(); }
    }

    pub(super) fn finish_streamed_statement(&mut self, span: Span) {
        let stream = self.streaming.unwrap();
        stream.statements.set(stream.statements.get() + 1);
        // Cover initializers are the only parser-state AST roots. At a complete
        // statement boundary they cannot become assignment patterns anymore.
        // Preserve any outer cover still being parsed around a selected body.
        self.state.cover_initialized_name.retain(|&start, cover| {
            if span.start <= start && start < span.end {
                self.errors.push(diagnostics::cover_initialized_name(cover.span));
                false
            } else { true }
        });
        // Error payloads can borrow statement-created strings (e.g. templates).
        // Own them on the cold error path before releasing the region.
        for error in self.errors.iter_mut().chain(self.deferred_script_errors.iter_mut()) {
            if !matches!(error, diagnostics::ParserDiagnostic::Eager(_)) {
                *error = diagnostics::ParserDiagnostic::Eager(Box::new(error.clone().into_diagnostic()));
            }
        }
        if let Some(fatal) = &mut self.fatal_error {
            fatal.error = diagnostics::ParserDiagnostic::Eager(Box::new(fatal.error.clone().into_diagnostic()));
        }
    }

}
