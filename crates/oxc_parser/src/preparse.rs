//! Isolated, bounded parse-then-discard driver. Summaries own their data.
//! Unsupported bodies cross the scratch lifetime only through a deep clone
//! into the main arena.
use oxc_allocator::{ArenaBox, ArenaVec, GetAllocator};
use oxc_ast::ast::*;
use oxc_span::{GetSpan, Span};
use oxc_str::Ident;

use crate::{Context, ParserConfig, ParserImpl, js::FunctionKind};

mod syntax;

pub struct SummaryDeclaration {
    pub span: Span,
    pub name: Option<String>,
    pub flags: oxc_syntax::symbol::SymbolFlags,
}
pub struct SummaryReference {
    pub span: Span,
    pub name: Option<String>,
    pub read: bool,
    pub write: bool,
}
/// Validated subtree facts: a root binding environment, compact lexical
/// regions and independent child headers. Unsupported syntax stays eager.
pub struct FunctionBodySummary {
    pub span: Span,
    pub declarations: Vec<SummaryDeclaration>,
    pub references: Vec<SummaryReference>,
    pub names: Vec<SummaryName>,
    pub strict: Option<Span>,
    pub this: bool,
    pub new_target: bool,
    pub nodes: usize,
    pub shareable: bool,
    pub children: Vec<SummaryChild>,
    pub scopes: Vec<SummaryScope>,
}

pub struct SummaryName { pub span: Span, pub name: Option<String> }
impl SummaryName {
    pub fn new(span: Span, name: &str, source: &str) -> Self {
        Self { span, name: (source.get(span.start as usize..span.end as usize) != Some(name)).then(|| name.to_owned()) }
    }
}
pub struct SummaryScope {
    pub span: Span,
    /// Zero is the function root; other values index the earlier scope + 1.
    pub parent: u32,
    pub declarations: Vec<SummaryDeclaration>,
}
pub struct SummaryChild {
    pub scope: u32,
    pub span: Span,
    pub name: Option<SummaryName>,
    pub params_span: Span,
    pub params: Vec<SummaryName>,
    pub arrow: bool,
    pub declaration: bool,
    pub body: FunctionBodySummary,
}

// One failed syntax window at a time (at most 32 KiB of source). Entries
// transfer ownership; successful parents consume their children without copies.
// The cache is owned by this script's parser and never enters the warm pool.
#[derive(Default)]
pub(crate) struct SummaryCache {
    children: rustc_hash::FxHashMap<u32, SummaryChild>,
    end: u32,
}
impl SummaryCache {
    fn take(&mut self, body: u32, start: u32, arrow: bool) -> Option<FunctionBodySummary> {
        let child = self.children.remove(&body)?;
        (child.span.start == start && child.arrow == arrow).then_some(child.body)
    }
}

impl<'a, C: ParserConfig> ParserImpl<'a, C> {
    fn summary_ident(&self, span: Span, decoded: Option<&str>) -> Ident<'a> {
        // Most spellings already belong to the caller's source. Only escaped
        // identifiers need an independently owned decoded copy in the main arena.
        let raw = &self.source_text[span.start as usize..span.end as usize];
        let decoded = decoded.unwrap_or(raw);
        match Some(raw) {
            Some(raw) if raw == decoded => Ident::from(raw),
            _ => Ident::from_str_in(decoded, &self.stable_allocator),
        }
    }

    pub(crate) fn preparse_general_function_body(
        &mut self,
        start: u32,
        params: &FormalParameters<'a>,
        id: Option<&BindingIdentifier<'a>>,
        kind: FunctionKind,
        context: Context,
        arrow: bool,
    ) -> Option<ArenaBox<'a, FunctionBody<'a>>> {
        let callback = self.options.preparse_function_body?;
        if self.options.preparse_skip_function_start == Some(start) { return None; }
        if let Some(stream) = self.streaming.filter(|stream| stream.selects(Some(self.cur_start()))) {
            stream.event(crate::StatementEvent::Header { body: self.cur_start(), arrow });
            return None;
        }
        // A prefix, not a copied substring: all spans retain original offsets.
        // EOF within a token/production fails speculation and uses eager parsing.
        let limit = self.source_text.floor_char_boundary((start as usize).saturating_add(32 * 1024).min(self.source_text.len()));
        if self.cur_start() as usize >= limit { return None; }
        if start >= self.summary_cache.end {
            self.summary_cache.children.clear();
            self.summary_cache.end = limit as u32;
        }
        if let Some(summary) = self.summary_cache.take(self.cur_start(), start, arrow) {
            if self.streaming.is_some_and(|stream| stream.intersects(summary.span)) { return None; }
            self.seek_summary_end(summary.span.end);
            let before = self.preparsed_functions.len();
            let body = self.materialize_summary(Span::new(start, summary.span.end), summary);
            self.preparsed_syntax_only += self.preparsed_functions.len() - before;
            return Some(body);
        }
        // Empty bodies need neither scope packets nor speculative parser state.
        // Let the normal parser build its single body header. Deferred emission
        // will still recognize the same leaf without retaining extra metadata.
        if self.source_text.as_bytes().get(self.cur_start() as usize + 1) == Some(&b'}') {
            return None;
        }
        let main_allocated = self.options.measure_function_bodies.then(|| self.allocator().used_bytes());
        let mut scratch = self.function_scratch.take().unwrap_or_default();
        let summary = crate::parser_parse::summarize_function(&scratch, &self.ast, &self.source_text[..limit],
            self.source_type, self.options, context, start, self.cur_start(), params, id, kind, arrow, callback, &mut self.summary_cache);
        scratch.reset();
        // Script-local reuse only. No additional thread-local roots or idle
        // timers: this arena dies with ParserImpl at the end of the script.
        if scratch.capacity() <= 2 * 1024 * 1024 { self.function_scratch = Some(scratch); }
        let Some((span, mut summary, syntax_only)) = summary else {
            // A failed 32 KiB window already identifies a large outer body.
            // Continue with per-statement storage in this same parser instead
            // of parsing a separate whole-file declaration pre-scan.
            if self.statement_depth == 1 && id.is_none() && kind == FunctionKind::Expression
                && let Some(stream) = self.streaming.filter(|stream| stream.select_automatic(self.cur_start()))
            {
                stream.event(crate::StatementEvent::Header { body: self.cur_start(), arrow });
            }
            return None;
        };
        if self.streaming.is_some_and(|stream| stream.intersects(span)) { return None; }
        // A startup IIFE will execute immediately. Keep its executable AST,
        // reusing the already validated child summaries rather than scanning
        // every cold descendant again on first entry. Bound both eager syntax
        // and lookahead; false positives merely use the general eager parser.
        if self.options.preparse_eager_invocations && !arrow && self.statement_depth == 1
            && kind == FunctionKind::Expression && span.end - start <= 32 * 1024
            && self.apparently_invoked(span.end)
        {
            if let Ok(summary) = &mut summary {
                for child in summary.children.drain(..) {
                    self.summary_cache.children.insert(child.body.span.start, child);
                }
                return None;
            }
        }
        // Leave outside-body lexing to the main lexer: the next token can own
        // an escaped spelling which must live in the main allocator.
        self.seek_summary_end(span.end);

        // A valid but unsupported leaf has already been parsed. Transfer its
        // cloned full AST rather than paying for lexing/grammar a second time.
        let summary = match summary {
            Ok(summary) => summary,
            Err(body) => {
                if let Some(allocated) = main_allocated {
                    self.function_body_allocations.push((span, self.allocator().used_bytes() - allocated));
                }
                return Some(body);
            }
        };
        let before = self.preparsed_functions.len();
        let body = self.materialize_summary(Span::new(start, span.end), summary);
        if syntax_only { self.preparsed_syntax_only += self.preparsed_functions.len() - before; }
        Some(body)
    }

    fn apparently_invoked(&self, end: u32) -> bool {
        let bytes = self.source_text.as_bytes();
        let limit = (end as usize + 128).min(bytes.len());
        let mut at = end as usize;
        while at < limit && (bytes[at].is_ascii_whitespace() || bytes[at] == b')') { at += 1; }
        let tail = &bytes[at..limit];
        tail.starts_with(b"(") || tail.starts_with(b".call(") || tail.starts_with(b".apply(")
    }

    fn seek_summary_end(&mut self, end: u32) {
        self.lexer.seek_offset(end);
        self.prev_token_end = end;
        self.token = self.lexer.next_token();
    }

    fn materialize_summary(&mut self, function_span: Span, summary: FunctionBodySummary) -> ArenaBox<'a, FunctionBody<'a>> {
        let span = summary.span;
        let mut directives = ArenaVec::with_capacity_in(usize::from(summary.strict.is_some()), self);
        if let Some(span) = summary.strict {
            directives.push(Directive::new(span, StringLiteral::new(span, "use strict", None, self), "use strict", self));
        }
        use oxc_syntax::reference::ReferenceFlags;
        let declarations = summary.declarations.into_iter().map(|declaration| {
            let name = self.summary_ident(declaration.span, declaration.name.as_deref());
            (declaration.span, name, declaration.flags)
        }).collect();
        let references = summary.references.into_iter().map(|reference| {
            let name = self.summary_ident(reference.span, reference.name.as_deref());
            let mut flags = ReferenceFlags::empty();
            if reference.read { flags |= ReferenceFlags::Read; }
            if reference.write { flags |= ReferenceFlags::Write; }
            (IdentifierReference::new(reference.span, name, self), flags)
        }).collect();
        self.preparsed_scopes.push(oxc_ast::preparse::ScopeSummary {
            span, declarations, references, this: summary.this, new_target: summary.new_target,
        });
        for name in summary.names {
            let name = match name.name {
                Some(decoded) => self.stable_allocator.alloc_str(&decoded),
                None => &self.source_text[name.span.start as usize..name.span.end as usize],
            };
            self.preparsed_names.push(name);
        }
        self.preparsed_functions.push((function_span, summary.nodes, summary.shareable));
        // The summary already knows every retained child and scope boundary.
        // Allocate each arena list once: geometric growth cannot reclaim old
        // statement buffers until the whole script arena is released.
        let mut counts = Vec::new();
        let root_count = if summary.scopes.is_empty() {
            summary.children.len()
        } else {
            counts.resize(summary.scopes.len() + 1, 0);
            for child in &summary.children { counts[child.scope as usize] += 1; }
            for scope in &summary.scopes { counts[scope.parent as usize] += 1; }
            counts[0]
        };
        let mut statements = ArenaVec::with_capacity_in(root_count, self);
        let mut scope_statements: Vec<_> = counts.iter().skip(1)
            .map(|&count| ArenaVec::with_capacity_in(count, self)).collect();
        for child in summary.children {
            let scope = child.scope as usize;
            let body = self.materialize_summary(child.span, child.body);
            let mut parameters = ArenaVec::with_capacity_in(child.params.len(), self);
            for param in child.params {
                let name = self.summary_ident(param.span, param.name.as_deref());
                let id = BindingIdentifier::boxed(param.span, name, self);
                parameters.push(FormalParameter::new_plain(param.span, BindingPattern::BindingIdentifier(id), self));
            }
            let params = FormalParameters::boxed(child.params_span,
                if child.arrow { FormalParameterKind::ArrowFormalParameters } else { FormalParameterKind::FormalParameter }, parameters, None, self);
            let statement = if child.arrow {
                let expression = Expression::new_arrow_function_expression(child.span, false, None, params, None,
                    ArrowFunctionBody::FunctionBody(body), self);
                Statement::ExpressionStatement(ExpressionStatement::boxed(child.span, expression, self))
            } else {
                let id = child.name.map(|id| BindingIdentifier::new(id.span, self.summary_ident(id.span, id.name.as_deref()), self));
                let function = Function::boxed(child.span,
                    if child.declaration { FunctionType::FunctionDeclaration } else { FunctionType::FunctionExpression },
                    id, false, false, false, None, None, params, None, Some(body), self);
                if child.declaration { Statement::FunctionDeclaration(function) }
                else { Statement::ExpressionStatement(ExpressionStatement::boxed(child.span, Expression::FunctionExpression(function), self)) }
            };
            if scope == 0 { statements.push(statement); }
            else { scope_statements[scope - 1].push(statement); }
        }
        // Materialize only scope boundaries and child headers, in source order.
        // References to the function's own locals were resolved by the handler.
        for (index, scope) in summary.scopes.into_iter().enumerate().rev() {
            let declarations = scope.declarations.into_iter().map(|declaration| {
                let name = self.summary_ident(declaration.span, declaration.name.as_deref());
                (declaration.span, name, declaration.flags)
            }).collect();
            self.preparsed_scopes.push(oxc_ast::preparse::ScopeSummary {
                span: scope.span, declarations, references: Vec::new(), this: false, new_target: false,
            });
            let mut body = std::mem::replace(&mut scope_statements[index], ArenaVec::new_in(self));
            body.sort_unstable_by_key(|statement| statement.span().start);
            let block = BlockStatement::boxed(scope.span, body, self);
            let statement = Statement::BlockStatement(block);
            if scope.parent == 0 { statements.push(statement); }
            else { scope_statements[scope.parent as usize - 1].push(statement); }
        }
        statements.sort_unstable_by_key(|statement| statement.span().start);
        FunctionBody::boxed(span, directives, statements, self)
    }
}
