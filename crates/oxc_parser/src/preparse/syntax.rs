//! A deliberately closed syntax-handler grammar. Tokens and flat name records
//! are the only intermediates; no expression, statement or semantic nodes are
//! built. Every unsupported production rewinds into the full grammar. In
//! particular, strict-sensitive spellings are never accepted speculatively.
use std::cell::Cell;

use oxc_ast::ast::{BindingIdentifier, BindingPattern, FormalParameters};
use oxc_span::Span;
use oxc_syntax::symbol::SymbolFlags;
use rustc_hash::FxHashMap;

use super::{FunctionBodySummary, SummaryChild, SummaryDeclaration, SummaryName, SummaryReference, SummaryScope};
use crate::{ParserConfig, ParserImpl, js::FunctionKind, lexer::Kind};

#[derive(Clone, Copy)]
enum Binding {
    Parameter,
    Var(Span, SymbolFlags),
    Lexical(Span, SymbolFlags),
}

#[derive(Clone, Copy)]
enum Expr {
    Name(Span),
    Member,
    // A chain is a value, never an assignment/update target. Parentheses
    // preserve that restriction; a new outer member can be a target again.
    Chain,
    String(Span),
    Literal,
    Value,
    Arrow,
    Logical(bool), // true for ??; false for &&/|| (parentheses erase this).
}

struct Syntax<'p, 'a, C: ParserConfig> {
    parser: &'p mut ParserImpl<'a, C>,
    end: u32,
    bindings: FxHashMap<&'a str, Binding>,
    references: FxHashMap<(&'a str, u32), (Span, bool, bool, u32)>,
    // Lexical regions retain bindings and child ownership directly. Scope zero
    // is the function root; region IDs index `scopes` + 1.
    block_bindings: FxHashMap<(&'a str, u32), (Span, SymbolFlags)>,
    scopes: Vec<SummaryScope>,
    var_scopes: Vec<(&'a str, u32)>,
    block_scope: u32,
    switches: usize,
    labels: Vec<(&'a str, bool)>,
    rejection: &'p Cell<&'static str>,
    names: FxHashMap<&'a str, Span>,
    children: Vec<SummaryChild>,
    private_name: Option<&'p str>,
    base_depth: usize,
    no_in: bool,
    nodes: usize,
    this: bool,
    strict: Option<Span>,
    shareable: bool,
}

impl<C: ParserConfig> Drop for Syntax<'_, '_, C> {
    fn drop(&mut self) {
        // Only failed handlers still own children. A lexer/parser error makes
        // the speculative window untrustworthy; the eager retry reports it.
        if self.parser.errors_count() == 0 && self.parser.fatal_error.is_none() {
            for child in self.children.drain(..) {
                if child.span.end <= self.parser.summary_cache.end {
                    self.parser.summary_cache.children.insert(child.body.span.start, child);
                }
            }
        }
    }
}

struct ArrowHeader<'a> {
    start: u32,
    params_span: Span,
    params: Vec<SummaryName>,
    bindings: FxHashMap<&'a str, Binding>,
}

impl<'a, C: ParserConfig> ParserImpl<'a, C> {
    pub(crate) fn syntax_only_summary(
        &mut self,
        start: u32,
        params: &FormalParameters<'_>,
        id: Option<&BindingIdentifier<'_>>,
        kind: FunctionKind,
        arrow: bool,
        rejection: &Cell<&'static str>,
    ) -> Option<FunctionBodySummary> {
        if !self.at(Kind::LCurly) {
            return None;
        }
        let body_start = self.cur_start();
        let mut syntax = Syntax {
            parser: self,
            end: start.saturating_add(32 * 1024),
            bindings: FxHashMap::default(),
            references: FxHashMap::default(),
            block_bindings: FxHashMap::default(),
            block_scope: 0,
            scopes: Vec::new(),
            var_scopes: Vec::new(),
            switches: 0,
            labels: Vec::new(),
            rejection,
            names: FxHashMap::default(),
            children: Vec::new(),
            base_depth: 0,
            no_in: false,
            private_name: kind
                .is_expression()
                .then(|| id.map(|id| id.name.as_str()))
                .flatten(),
            nodes: 2,
            this: false,
            strict: None,
            shareable: !arrow && id.is_none() && params.items.is_empty(),
        };
        // Headers stay in the real AST and receive enclosing-context validation
        // there. Only their local-name membership is needed for leaf free uses.
        for param in &params.items {
            let BindingPattern::BindingIdentifier(id) = &param.pattern else {
                return None;
            };
            let raw = syntax
                .parser
                .source_text
                .get(id.span.start as usize..id.span.end as usize)?;
            if raw != id.name.as_str() || matches!(raw, "eval" | "arguments") {
                return None;
            }
            if syntax.bindings.insert(raw, Binding::Parameter).is_some() {
                return None;
            }
        }
        syntax.body(body_start)
    }
}

impl<'a, C: ParserConfig> Syntax<'_, 'a, C> {
    fn body(mut self, body_start: u32) -> Option<FunctionBodySummary> {
        self.no_in = false;
        self.bump()?;
        let mut prologue = true;
        while !self.parser.at(Kind::RCurly) {
            if prologue && self.parser.at(Kind::Str) {
                let expression = self.expression(1, 0)?;
                if let Expr::String(span) = expression {
                    self.asi()?;
                    if self.string(span) == "use strict" {
                        self.strict = Some(Span::new(span.start, self.parser.prev_token_end));
                    }
                    continue;
                }
                self.read(expression)?;
                self.asi()?;
                self.shareable = false;
            } else {
                self.statement(0, 0, true)?;
            }
            prologue = false;
        }
        self.bump()?;
        let span = Span::new(body_start, self.parser.prev_token_end);
        self.finish(span)
    }

    fn finish(mut self, span: Span) -> Option<FunctionBodySummary> {
        // Var declarations cross lexical regions. Check their enclosing
        // lexical declarations even when the var appeared first in source.
        for &(name, mut scope) in &self.var_scopes {
            while scope != 0 {
                if self.block_bindings.contains_key(&(name, scope)) {
                    self.rejection.set("lexical-var-conflict");
                    return None;
                }
                scope = self.scopes[scope as usize - 1].parent;
            }
        }
        let mut references: Vec<_> = std::mem::take(&mut self.references)
            .into_iter()
            .filter(|((name, scope), _)| !self.resolves_local(name, *scope))
            .map(|(_, (span, read, write, _))| SummaryReference {
                span,
                name: None,
                read,
                write,
            })
            .collect();
        references.sort_unstable_by_key(|r| r.span.start);
        let mut declarations = Vec::new();
        if !self.children.is_empty() {
            for binding in self.bindings.values().copied() {
                if let Binding::Var(span, flags) | Binding::Lexical(span, flags) = binding {
                    declarations.push(SummaryDeclaration {
                        span,
                        flags,
                        name: None,
                    });
                }
            }
            declarations.sort_unstable_by_key(|d| d.span.start);
        }
        let scopes = if self.children.is_empty() { Vec::new() } else if self.block_bindings.is_empty() {
            for child in &mut self.children { child.scope = 0; }
            Vec::new()
        } else {
            // Only a region containing a descendant can expose its locals.
            // Empty boundaries and leaf-only regions need no semantic scope,
            // packet or AST block. Own-body uses were resolved above.
            let mut descendants = vec![false; self.scopes.len() + 1];
            for child in &self.children { descendants[child.scope as usize] = true; }
            for index in (1..descendants.len()).rev() {
                if descendants[index] {
                    descendants[self.scopes[index - 1].parent as usize] = true;
                }
            }
            for ((_, scope), (span, flags)) in self.block_bindings.drain() {
                if descendants[scope as usize] {
                    self.scopes[scope as usize - 1].declarations.push(SummaryDeclaration { span, flags, name: None });
                }
            }
            let mut owners = vec![0; descendants.len()];
            let (mut original, mut retained) = (0, 0);
            self.scopes.retain_mut(|scope| {
                original += 1;
                scope.parent = owners[scope.parent as usize];
                let keep = !scope.declarations.is_empty();
                owners[original] = if keep { retained += 1; retained } else { scope.parent };
                if keep { scope.declarations.sort_unstable_by_key(|declaration| declaration.span.start); }
                keep
            });
            for child in &mut self.children { child.scope = owners[child.scope as usize]; }
            std::mem::take(&mut self.scopes)
        };
        // Leaves cannot have captured locals; parents keep root declarations
        // for child resolution. First-call parsing reconstructs executable code.
        Some(FunctionBodySummary {
            span,
            declarations,
            scopes,
            references,
            names: self
                .names
                .drain()
                .map(|(name, span)| SummaryName::new(span, name, self.parser.source_text))
                .collect(),
            strict: self.strict,
            this: self.this,
            new_target: false,
            nodes: self.nodes,
            shareable: self.shareable,
            children: std::mem::take(&mut self.children),
        })
    }

    fn bump(&mut self) -> Option<()> {
        if self.parser.cur_token().end() > self.end || self.parser.at(Kind::Eof) {
            return None;
        }
        self.nodes += 1;
        self.parser.bump_any();
        Some(())
    }

    fn eat(&mut self, kind: Kind) -> Option<bool> {
        if !self.parser.at(kind) {
            return Some(false);
        }
        self.bump()?;
        Some(true)
    }

    fn expect(&mut self, kind: Kind) -> Option<()> {
        self.eat(kind)?.then_some(())
    }

    fn asi(&mut self) -> Option<()> {
        if self.eat(Kind::Semicolon)? || self.parser.can_insert_semicolon() {
            Some(())
        } else {
            None
        }
    }

    fn text(&self, span: Span) -> &'a str {
        &self.parser.source_text[span.start as usize..span.end as usize]
    }

    fn string(&self, span: Span) -> &'a str {
        &self.parser.source_text[span.start as usize + 1..span.end as usize - 1]
    }

    fn identifier(&mut self) -> Option<Span> {
        let token = self.parser.cur_token();
        if !token.kind().is_identifier()
            || token.escaped()
            || matches!(
                token.kind(),
                Kind::Implements
                    | Kind::Interface
                    | Kind::Let
                    | Kind::Package
                    | Kind::Private
                    | Kind::Protected
                    | Kind::Public
                    | Kind::Static
            )
        {
            return None;
        }
        let span = token.span();
        self.bump()?;
        Some(span)
    }

    fn reference(&mut self, span: Span, read: bool, write: bool) -> Option<()> {
        let name = self.text(span);
        if name == "eval" || Some(name) == self.private_name || (write && name == "arguments") {
            return None;
        }
        // A function-root binding makes this an own-body local even when a
        // nested lexical region shadows it. Such uses cannot become free:
        // avoid retaining them only to resolve and discard them in finish.
        // Forward declarations still resolve in finish, as do block locals.
        if self.bindings.contains_key(name) {
            return Some(());
        }
        self.references
            .entry((name, self.block_scope))
            .and_modify(|(_, r, w, last)| {
                *last = span.end;
                *r |= read;
                *w |= write;
            })
            .or_insert((span, read, write, span.end));
        Some(())
    }

    fn read(&mut self, expression: Expr) -> Option<()> {
        if let Expr::Name(span) = expression {
            self.reference(span, true, false)?;
        }
        Some(())
    }

    fn write(&mut self, expression: Expr, read: bool) -> Option<()> {
        match expression {
            Expr::Name(span) => self.reference(span, read, true),
            Expr::Member => Some(()),
            _ => None,
        }
    }

    fn value(&mut self, precedence: u8, depth: usize) -> Option<()> {
        let expression = self.expression(precedence, depth)?;
        self.read(expression)
    }

    fn bind(&mut self, span: Span, flags: SymbolFlags, lexical: bool) -> Option<()> {
        let name = self.text(span);
        if matches!(name, "eval" | "arguments") {
            return None;
        }
        if lexical && self.block_scope != 0 {
            if self.block_bindings.insert((name, self.block_scope), (span, flags)).is_some() {
                return None;
            }
            self.names.insert(name, span);
            return Some(());
        }
        if !lexical && self.block_scope != 0 {
            self.var_scopes.push((name, self.block_scope));
        }
        if let Some(previous) = self.bindings.get_mut(name) {
            if lexical || matches!(previous, Binding::Lexical(..)) {
                return None;
            }
            if let Binding::Var(_, previous_flags) = previous {
                *previous_flags |= flags;
            }
        } else {
            self.bindings.insert(
                name,
                if lexical {
                    Binding::Lexical(span, flags)
                } else {
                    Binding::Var(span, flags)
                },
            );
            self.names.insert(name, span);
        }
        Some(())
    }

    fn function(&mut self, declaration: bool, depth: usize) -> Option<()> {
        if self.base_depth + depth > 64 {
            return None;
        }
        self.shareable = false;
        let start = self.parser.cur_start();
        self.expect(Kind::Function)?;
        // Generators, async functions and non-simple/escaped headers use the
        // full grammar. Headers here are strict-compatible in every context.
        let id = if self.parser.cur_kind().is_identifier() {
            Some(self.identifier()?)
        } else {
            None
        };
        if declaration {
            self.bind(id?, SymbolFlags::Function, false)?;
        }
        if id.is_some_and(|span| matches!(self.text(span), "eval" | "arguments")) {
            return None;
        }
        let params_start = self.parser.cur_start();
        self.expect(Kind::LParen)?;
        let mut params = Vec::new();
        let mut bindings = FxHashMap::default();
        while !self.parser.at(Kind::RParen) {
            if params.len() == 32 {
                return None;
            }
            let span = self.identifier()?;
            let name = self.text(span);
            if matches!(name, "eval" | "arguments")
                || bindings.insert(name, Binding::Parameter).is_some()
            {
                return None;
            }
            params.push(SummaryName { span, name: None });
            if !self.eat(Kind::Comma)? {
                break;
            }
        }
        self.expect(Kind::RParen)?;
        let params_span = Span::new(params_start, self.parser.prev_token_end);
        if !self.parser.at(Kind::LCurly) {
            return None;
        }
        let body_start = self.parser.cur_start();
        let cached = self.parser.summary_cache.take(body_start, start, false);
        let child = if let Some(child) = cached {
            self.parser.seek_summary_end(child.span.end);
            child
        } else { Syntax {
            end: self.end,
            bindings,
            references: FxHashMap::default(),
            block_bindings: FxHashMap::default(),
            block_scope: 0,
            scopes: Vec::new(),
            var_scopes: Vec::new(),
            switches: 0,
            labels: Vec::new(),
            rejection: self.rejection,
            names: FxHashMap::default(),
            children: Vec::new(),
            private_name: if declaration {
                None
            } else {
                id.map(|span| self.text(span))
            },
            base_depth: self.base_depth + depth + 1,
            no_in: false,
            nodes: 2,
            this: false,
            strict: None,
            shareable: id.is_none() && params.is_empty(),
            parser: &mut *self.parser,
        }
        .body(body_start)? };
        self.children.push(SummaryChild {
            scope: self.block_scope,
            span: Span::new(start, child.span.end),
            name: id.map(|span| SummaryName { span, name: None }),
            params_span,
            params,
            arrow: false,
            declaration,
            body: child,
        });
        Some(())
    }

    fn arrow_header(&mut self, parenthesized: bool) -> Option<ArrowHeader<'a>> {
        let start = self.parser.cur_start();
        if parenthesized {
            self.expect(Kind::LParen)?;
        }
        let mut params = Vec::new();
        let mut bindings = FxHashMap::default();
        if !parenthesized || !self.parser.at(Kind::RParen) {
            loop {
                if params.len() == 32 {
                    return None;
                }
                let span = self.identifier()?;
                let name = self.text(span);
                if matches!(name, "eval" | "arguments")
                    || bindings.insert(name, Binding::Parameter).is_some()
                {
                    return None;
                }
                params.push(SummaryName { span, name: None });
                if !parenthesized || !self.eat(Kind::Comma)? || self.parser.at(Kind::RParen) {
                    break;
                }
            }
        }
        if parenthesized {
            self.expect(Kind::RParen)?;
        }
        let params_span = Span::new(start, self.parser.prev_token_end);
        if self.parser.cur_token().is_on_new_line() {
            return None;
        }
        self.expect(Kind::Arrow)?;
        Some(ArrowHeader {
            start,
            params_span,
            params,
            bindings,
        })
    }

    fn arrow(&mut self, header: ArrowHeader<'a>, depth: usize) -> Option<()> {
        if self.base_depth + depth > 64 {
            return None;
        }
        self.shareable = false;
        let body_start = self.parser.cur_start();
        let mut child = Syntax {
            end: self.end,
            bindings: header.bindings,
            references: FxHashMap::default(),
            block_bindings: FxHashMap::default(),
            block_scope: 0,
            scopes: Vec::new(),
            var_scopes: Vec::new(),
            switches: 0,
            labels: Vec::new(),
            rejection: self.rejection,
            names: FxHashMap::default(),
            children: Vec::new(),
            private_name: None,
            base_depth: self.base_depth + depth + 1,
            no_in: self.no_in,
            nodes: 2,
            this: false,
            strict: None,
            shareable: false,
            parser: &mut *self.parser,
        };
        let body = if child.parser.at(Kind::LCurly) {
            child.body(body_start)?
        } else {
            child.value(2, 0)?;
            let span = Span::new(body_start, child.parser.prev_token_end);
            child.finish(span)?
        };
        self.children.push(SummaryChild {
            scope: self.block_scope,
            span: Span::new(header.start, body.span.end),
            name: None,
            params_span: header.params_span,
            params: header.params,
            arrow: true,
            declaration: false,
            body,
        });
        Some(())
    }

    fn variables(&mut self, depth: usize, in_for: bool) -> Option<(usize, bool, bool)> {
        let kind = self.parser.cur_kind();
        self.bump()?;
        let mut count = 0;
        let mut all_initialized = true;
        let mut any_initialized = false;
        let flags = match kind {
            Kind::Var => SymbolFlags::FunctionScopedVariable,
            Kind::Const => SymbolFlags::BlockScopedVariable | SymbolFlags::ConstVariable,
            _ => SymbolFlags::BlockScopedVariable,
        };
        // A simple array binding in an iterator head needs only bound names.
        // Other patterns/defaults keep the full grammar's assignment cover and
        // initializer rules; do not accept a partial pattern as a declaration.
        if in_for && self.eat(Kind::LBrack)? {
            while !self.parser.at(Kind::RBrack) {
                if self.eat(Kind::Comma)? { continue; }
                let span = self.identifier()?;
                self.bind(span, flags, kind != Kind::Var)?;
                if !self.eat(Kind::Comma)? { break; }
            }
            self.expect(Kind::RBrack)?;
            return matches!(self.parser.cur_kind(), Kind::In | Kind::Of)
                .then_some((1, false, false));
        }
        loop {
            let span = self.identifier()?;
            count += 1;
            self.bind(span, flags, kind != Kind::Var)?;
            let initializer = self.eat(Kind::Eq)?;
            all_initialized &= initializer;
            any_initialized |= initializer;
            if initializer {
                self.value(2, depth + 1)?;
            } else if kind == Kind::Const && !in_for {
                return None;
            }
            if !self.eat(Kind::Comma)? {
                break;
            }
        }
        Some((count, all_initialized, any_initialized))
    }

    fn resolves_local(&self, name: &str, mut scope: u32) -> bool {
        while scope != 0 {
            if self.block_bindings.contains_key(&(name, scope)) { return true; }
            scope = self.scopes[scope as usize - 1].parent;
        }
        self.bindings.contains_key(name)
    }

    fn open_block(&mut self, start: u32) -> u32 {
        let previous = self.block_scope;
        self.scopes.push(SummaryScope {
            span: Span::new(start, 0), parent: previous, declarations: Vec::new(),
        });
        self.block_scope = self.scopes.len() as u32;
        previous
    }

    fn close_block(&mut self, start: u32, previous: u32) {
        let scope = &mut self.scopes[self.block_scope as usize - 1];
        debug_assert_eq!(scope.span.start, start);
        scope.span.end = self.parser.prev_token_end;
        self.block_scope = previous;
    }

    fn statement(&mut self, depth: usize, loops: usize, list_item: bool) -> Option<()> {
        if self.base_depth + depth > 64 {
            return None;
        }
        // Labels are local to each function handler. Chained labels retain
        // the full parser's iteration-target propagation and Annex B rules.
        if self.parser.cur_kind().is_identifier()
            && self.parser.lexer.peek_token().kind() == Kind::Colon
        {
            self.shareable = false;
            let span = self.identifier()?;
            let name = self.text(span);
            if self.labels.iter().any(|&(label, _)| label == name) { return None; }
            self.expect(Kind::Colon)?;
            if self.parser.cur_kind().is_identifier()
                && self.parser.lexer.peek_token().kind() == Kind::Colon { return None; }
            let iteration = matches!(self.parser.cur_kind(), Kind::For | Kind::While | Kind::Do);
            self.labels.push((name, iteration));
            self.statement(depth + 1, loops, false)?;
            self.labels.pop();
            return Some(());
        }
        match self.parser.cur_kind() {
            Kind::Semicolon => self.bump(),
            Kind::Return => {
                self.bump()?;
                if !self.parser.cur_token().is_on_new_line()
                    && !matches!(self.parser.cur_kind(), Kind::Semicolon | Kind::RCurly)
                {
                    let expression = self.expression(1, depth + 1)?;
                    self.shareable &= matches!(expression, Expr::Literal | Expr::String(_));
                    self.read(expression)?;
                }
                self.asi()
            }
            Kind::Throw => {
                self.shareable = false;
                self.bump()?;
                if self.parser.cur_token().is_on_new_line() {
                    return None;
                }
                self.value(1, depth + 1)?;
                self.asi()
            }
            Kind::Var | Kind::Let | Kind::Const => {
                self.shareable = false;
                let kind = self.parser.cur_kind();
                if !list_item && kind != Kind::Var {
                    return None;
                }
                self.variables(depth, false)?;
                self.asi()
            }
            Kind::Function if depth == 0 => self.function(true, depth + 1),
            // A block/Annex B declaration must not enter the expression grammar.
            Kind::Function => None,
            Kind::LCurly => {
                self.shareable = false;
                let start = self.parser.cur_start();
                let previous = self.open_block(start);
                self.bump()?;
                while !self.parser.at(Kind::RCurly) {
                    self.statement(depth + 1, loops, true)?;
                }
                self.bump()?;
                self.close_block(start, previous);
                Some(())
            }
            Kind::If => {
                self.shareable = false;
                self.bump()?;
                self.expect(Kind::LParen)?;
                self.value(1, depth + 1)?;
                self.expect(Kind::RParen)?;
                self.statement(depth + 1, loops, false)?;
                if self.eat(Kind::Else)? {
                    self.statement(depth + 1, loops, false)?;
                }
                Some(())
            }
            Kind::While | Kind::Do => {
                self.shareable = false;
                let do_loop = self.parser.at(Kind::Do);
                self.bump()?;
                if do_loop {
                    self.statement(depth + 1, loops + 1, false)?;
                    self.expect(Kind::While)?;
                }
                self.expect(Kind::LParen)?;
                self.value(1, depth + 1)?;
                self.expect(Kind::RParen)?;
                if do_loop {
                    self.eat(Kind::Semicolon)?;
                } else {
                    self.statement(depth + 1, loops + 1, false)?;
                }
                Some(())
            }
            Kind::For => {
                self.shareable = false;
                let start = self.parser.cur_start();
                let previous = self.block_scope;
                self.bump()?;
                self.expect(Kind::LParen)?;
                let declaration = self.parser.cur_kind();
                let lexical = matches!(declaration, Kind::Let | Kind::Const);
                if lexical {
                    self.open_block(start);
                }
                self.no_in = true;
                let mut variables = None;
                let mut target = None;
                if !self.parser.at(Kind::Semicolon) {
                    if matches!(declaration, Kind::Var | Kind::Let | Kind::Const) {
                        variables = Some(self.variables(depth + 1, true)?);
                    } else {
                        target = Some(self.expression(1, depth + 1)?);
                    }
                }
                self.no_in = false;
                if matches!(self.parser.cur_kind(), Kind::In | Kind::Of) {
                    let of = self.parser.at(Kind::Of);
                    if let Some((count, _, initialized)) = variables {
                        if count != 1 || initialized {
                            return None;
                        }
                    } else {
                        let target = target?;
                        if of && matches!(target, Expr::Name(span) if self.text(span) == "async") {
                            return None;
                        }
                        self.write(target, false)?;
                    }
                    self.bump()?;
                    self.value(if of { 2 } else { 1 }, depth + 1)?;
                    self.expect(Kind::RParen)?;
                } else {
                    if declaration == Kind::Const && variables.is_some_and(|(_, all, _)| !all) {
                        return None;
                    }
                    if let Some(target) = target {
                        self.read(target)?;
                    }
                    self.expect(Kind::Semicolon)?;
                    if !self.parser.at(Kind::Semicolon) {
                        self.value(1, depth + 1)?;
                    }
                    self.expect(Kind::Semicolon)?;
                    if !self.parser.at(Kind::RParen) {
                        self.value(1, depth + 1)?;
                    }
                    self.expect(Kind::RParen)?;
                }
                self.statement(depth + 1, loops + 1, false)?;
                if lexical {
                    self.close_block(start, previous);
                }
                Some(())
            }
            Kind::Try => {
                self.shareable = false;
                self.bump()?;
                if !self.parser.at(Kind::LCurly) { return None; }
                self.statement(depth + 1, loops, true)?;
                let handler = self.eat(Kind::Catch)?;
                if handler {
                    let parameter = if self.eat(Kind::LParen)? {
                        let span = self.identifier()?;
                        self.expect(Kind::RParen)?;
                        Some(span)
                    } else { None };
                    if !self.parser.at(Kind::LCurly) { return None; }
                    let start = self.parser.cur_start();
                    let previous = self.open_block(start);
                    if let Some(span) = parameter {
                        // The catch binding belongs to its body region. A var
                        // of the same name uses Annex B's special alias rules;
                        // finish conservatively sends that case to full parsing.
                        self.bind(span, SymbolFlags::FunctionScopedVariable | SymbolFlags::CatchVariable, true)?;
                    }
                    self.bump()?;
                    while !self.parser.at(Kind::RCurly) {
                        self.statement(depth + 1, loops, true)?;
                    }
                    self.bump()?;
                    self.close_block(start, previous);
                }
                if self.eat(Kind::Finally)? {
                    if !self.parser.at(Kind::LCurly) { return None; }
                    self.statement(depth + 1, loops, true)?;
                } else if !handler { return None; }
                Some(())
            }
            Kind::Switch => {
                self.shareable = false;
                self.bump()?;
                self.expect(Kind::LParen)?;
                self.value(1, depth + 1)?;
                self.expect(Kind::RParen)?;
                let start = self.parser.cur_start();
                let previous = self.open_block(start);
                self.expect(Kind::LCurly)?;
                self.switches += 1;
                let mut clause = false;
                let mut default = false;
                while !self.parser.at(Kind::RCurly) {
                    if self.eat(Kind::Case)? {
                        self.value(1, depth + 1)?;
                        self.expect(Kind::Colon)?;
                        clause = true;
                    } else if self.eat(Kind::Default)? {
                        if default {
                            return None;
                        }
                        default = true;
                        clause = true;
                        self.expect(Kind::Colon)?;
                    } else {
                        if !clause {
                            return None;
                        }
                        self.statement(depth + 1, loops, true)?;
                    }
                }
                self.bump()?;
                self.switches -= 1;
                self.close_block(start, previous);
                Some(())
            }
            Kind::Break | Kind::Continue => {
                self.shareable = false;
                let continuation = self.parser.at(Kind::Continue);
                self.bump()?;
                if !self.parser.cur_token().is_on_new_line()
                    && self.parser.cur_kind().is_identifier()
                {
                    let span = self.identifier()?;
                    let name = self.text(span);
                    if !self.labels.iter().any(|&(label, iteration)|
                        label == name && (!continuation || iteration)) { return None; }
                } else if loops == 0 && (continuation || self.switches == 0) {
                    return None;
                }
                self.asi()
            }
            _ => {
                self.shareable = false;
                self.value(1, depth + 1)?;
                self.asi()
            }
        }
    }

    // Pratt grammar. `**`, patterns and
    // contextual/private syntax deliberately have no production here.
    fn expression(&mut self, min: u8, depth: usize) -> Option<Expr> {
        if self.base_depth + depth > 64 {
            return None;
        }
        let mut left = self.primary(depth + 1, min <= 2)?;
        loop {
            let kind = self.parser.re_lex_right_angle();
            if self.no_in && kind == Kind::In {
                break;
            }
            // ArrowFunction is a complete AssignmentExpression, rather than
            // a primary value that can become a binary/conditional left side.
            if matches!(left, Expr::Arrow) && kind != Kind::Comma {
                break;
            }
            let precedence = match kind {
                Kind::Comma => 1,
                kind if kind.is_assignment_operator()
                    && kind != Kind::Star2Eq =>
                {
                    2
                }
                Kind::Question => 3,
                Kind::Pipe2 | Kind::Question2 => 4,
                Kind::Amp2 => 5,
                Kind::Pipe => 6,
                Kind::Caret => 7,
                Kind::Amp => 8,
                Kind::Eq2 | Kind::Eq3 | Kind::Neq | Kind::Neq2 => 9,
                Kind::LAngle
                | Kind::LtEq
                | Kind::RAngle
                | Kind::GtEq
                | Kind::In
                | Kind::Instanceof => 10,
                Kind::ShiftLeft | Kind::ShiftRight | Kind::ShiftRight3 => 11,
                Kind::Plus | Kind::Minus => 12,
                Kind::Star | Kind::Slash | Kind::Percent => 13,
                _ => break,
            };
            if precedence < min {
                break;
            }
            self.bump()?;
            if precedence == 2 {
                self.write(left, kind != Kind::Eq)?;
                self.value(2, depth + 1)?;
            } else {
                if kind == Kind::In
                    && let Expr::String(span) = left
                {
                    // A string on the left of `in` enters the static-name ABI.
                    // Escapes are excluded here, so the content can borrow
                    // source directly rather than allocate a decoded copy.
                    self.names
                        .insert(self.string(span), Span::new(span.start + 1, span.end - 1));
                }
                self.read(left)?;
                if kind == Kind::Question {
                    self.value(2, depth + 1)?;
                    self.expect(Kind::Colon)?;
                    self.value(2, depth + 1)?;
                } else {
                    let right = self.expression(precedence + 1, depth + 1)?;
                    self.read(right)?;
                    if matches!(kind, Kind::Question2 | Kind::Pipe2 | Kind::Amp2) {
                        let nullish = kind == Kind::Question2;
                        if [left, right].into_iter().any(|value|
                            matches!(value, Expr::Logical(other) if other != nullish)) {
                            return None;
                        }
                        left = Expr::Logical(nullish);
                        continue;
                    }
                }
            }
            left = Expr::Value;
        }
        Some(left)
    }

    fn arguments(&mut self, depth: usize) -> Option<()> {
        self.expect(Kind::LParen)?;
        while !self.parser.at(Kind::RParen) {
            self.eat(Kind::Dot3)?;
            self.value(2, depth + 1)?;
            if !self.eat(Kind::Comma)? {
                break;
            }
        }
        self.expect(Kind::RParen)
    }

    fn object(&mut self, depth: usize) -> Option<()> {
        self.expect(Kind::LCurly)?;
        let mut prototype = false;
        while !self.parser.at(Kind::RCurly) {
            if self.eat(Kind::Dot3)? {
                self.value(2, depth + 1)?;
            } else if self.eat(Kind::LBrack)? {
                let key = self.expression(1, depth + 1)?;
                if let Expr::String(span) = key {
                    self.names
                        .insert(self.string(span), Span::new(span.start + 1, span.end - 1));
                }
                self.read(key)?;
                self.expect(Kind::RBrack)?;
                self.expect(Kind::Colon)?;
                self.value(2, depth + 1)?;
            } else {
                let token = self.parser.cur_token();
                let span = token.span();
                let name = if token.kind() == Kind::Str {
                    if self.text(span).contains('\\') {
                        return None;
                    }
                    self.bump()?;
                    let name = self.string(span);
                    self.names
                        .insert(name, Span::new(span.start + 1, span.end - 1));
                    Some(name)
                } else if token.kind().is_identifier_name() && !token.escaped() {
                    if self.parser.lexer.peek_token().kind() != Kind::Colon {
                        let span = self.identifier()?;
                        self.names.insert(self.text(span), span);
                        self.reference(span, true, false)?;
                        if !self.eat(Kind::Comma)? {
                            break;
                        }
                        continue;
                    }
                    self.bump()?;
                    let name = self.text(span);
                    self.names.insert(name, span);
                    Some(name)
                } else if matches!(
                    token.kind(),
                    Kind::Decimal
                        | Kind::Float
                        | Kind::Binary
                        | Kind::Octal
                        | Kind::Hex
                        | Kind::PositiveExponential
                        | Kind::NegativeExponential
                ) {
                    let raw = self.text(span).as_bytes();
                    if raw.len() > 1 && raw[0] == b'0' && raw[1].is_ascii_digit() {
                        return None;
                    }
                    self.bump()?;
                    None
                } else {
                    return None;
                };
                // Methods/accessors retain their creation/home-object context
                // in the complete parser. Only data properties reach the colon.
                self.expect(Kind::Colon)?;
                if name == Some("__proto__") {
                    if prototype {
                        return None;
                    }
                    prototype = true;
                }
                self.value(2, depth + 1)?;
            }
            if !self.eat(Kind::Comma)? {
                break;
            }
        }
        self.expect(Kind::RCurly)
    }

    // Untagged quasis need no AST or decoded strings. Escaped/invalid quasis
    // keep the full parser's cooked-value and early-error handling.
    fn template(&mut self, depth: usize) -> Option<()> {
        loop {
            let kind = self.parser.cur_kind();
            if self.parser.cur_token().escaped() { return None; }
            let tail = matches!(kind, Kind::NoSubstitutionTemplate | Kind::TemplateTail);
            self.bump()?;
            if tail { return Some(()); }
            let previous = std::mem::replace(&mut self.no_in, false);
            let value = self.value(1, depth + 1);
            self.no_in = previous;
            value?;
            self.parser.re_lex_template_substitution_tail();
            if !matches!(self.parser.cur_kind(), Kind::TemplateMiddle | Kind::TemplateTail) {
                return None;
            }
        }
    }

    fn primary(&mut self, depth: usize, allow_arrow: bool) -> Option<Expr> {
        self.primary_with_calls(depth, allow_arrow, true)
    }

    fn primary_with_calls(&mut self, depth: usize, allow_arrow: bool, calls: bool) -> Option<Expr> {
        if self.base_depth + depth > 64 {
            return None;
        }
        let kind = self.parser.cur_kind();
        let possible_arrow = allow_arrow
            && (kind == Kind::LParen
                || (kind.is_identifier() && {
                    let next = self.parser.lexer.peek_token();
                    next.kind() == Kind::Arrow && !next.is_on_new_line()
                }));
        if possible_arrow {
            let checkpoint = self.parser.checkpoint();
            let nodes = self.nodes;
            if let Some(header) = self.arrow_header(kind == Kind::LParen) {
                // Once `=>` is seen, a body failure aborts this entire attempt.
                // Arrows only occur at AssignmentExpression precedence, and
                // cannot take call/member suffixes without parentheses.
                self.arrow(header, depth + 1)?;
                return Some(Expr::Arrow);
            }
            self.parser.rewind(checkpoint);
            self.nodes = nodes;
        }
        if !calls
            && matches!(
                kind,
                Kind::Plus
                    | Kind::Minus
                    | Kind::Bang
                    | Kind::Tilde
                    | Kind::Typeof
                    | Kind::Void
                    | Kind::Delete
                    | Kind::Plus2
                    | Kind::Minus2
            )
        {
            return None;
        }
        let mut expression = match kind {
            Kind::New => {
                self.bump()?;
                // new.target needs the enclosing lexical function context.
                if self.parser.at(Kind::Dot) {
                    return None;
                }
                let constructor = self.primary_with_calls(depth + 1, false, false)?;
                // An unparenthesized optional chain cannot be a new callee.
                if self.parser.at(Kind::QuestionDot) { return None; }
                self.read(constructor)?;
                if self.parser.at(Kind::LParen) {
                    self.arguments(depth + 1)?;
                }
                Expr::Value
            }
            Kind::LCurly => {
                self.object(depth + 1)?;
                Expr::Value
            }
            Kind::Plus | Kind::Minus | Kind::Bang | Kind::Tilde | Kind::Typeof | Kind::Void => {
                self.bump()?;
                let value = self.primary(depth + 1, false)?;
                self.read(value)?;
                // Unary expressions cannot become call/member/update targets.
                return Some(Expr::Value);
            }
            Kind::Delete => {
                self.bump()?;
                let value = self.primary(depth + 1, false)?;
                // Bare names are strict-sensitive; let the full checker decide.
                if matches!(value, Expr::Name(_)) { return None; }
                self.read(value)?;
                return Some(Expr::Value);
            }
            Kind::Plus2 | Kind::Minus2 => {
                self.bump()?;
                let value = self.primary(depth + 1, false)?;
                self.write(value, true)?;
                return Some(Expr::Value);
            }
            Kind::LParen => {
                self.bump()?;
                let value = self.expression(1, depth + 1)?;
                self.expect(Kind::RParen)?;
                match value {
                    Expr::String(_) | Expr::Literal | Expr::Arrow | Expr::Logical(_) => Expr::Value,
                    value => value,
                }
            }
            Kind::This => {
                self.this = true;
                self.bump()?;
                Expr::Value
            }
            Kind::True | Kind::False | Kind::Null => {
                self.bump()?;
                Expr::Literal
            }
            Kind::NoSubstitutionTemplate | Kind::TemplateHead => {
                self.template(depth + 1)?;
                Expr::Value
            }
            Kind::Str => {
                let span = self.parser.cur_token().span();
                if self.text(span).contains('\\') {
                    return None;
                }
                self.bump()?;
                Expr::String(span)
            }
            Kind::Decimal
            | Kind::Float
            | Kind::Binary
            | Kind::Octal
            | Kind::Hex
            | Kind::PositiveExponential
            | Kind::NegativeExponential => {
                let raw = self.parser.cur_src().as_bytes();
                if raw.len() > 1 && raw[0] == b'0' && raw[1].is_ascii_digit() {
                    return None;
                }
                self.bump()?;
                Expr::Literal
            }
            Kind::LBrack => {
                self.bump()?;
                while !self.parser.at(Kind::RBrack) {
                    if !self.eat(Kind::Comma)? {
                        self.eat(Kind::Dot3)?;
                        self.value(2, depth + 1)?;
                        if !self.eat(Kind::Comma)? {
                            break;
                        }
                    }
                }
                self.expect(Kind::RBrack)?;
                Expr::Value
            }
            Kind::Function => {
                self.function(false, depth + 1)?;
                Expr::Value
            }
            kind if kind.is_identifier() => Expr::Name(self.identifier()?),
            _ => return None,
        };
        let mut optional = false;
        loop {
            match self.parser.cur_kind() {
                // A following template is a tag suffix even across a newline.
                // Do not let statement ASI split an unsupported tag into two
                // accepted expression statements (especially after a chain).
                Kind::NoSubstitutionTemplate | Kind::TemplateHead => return None,
                Kind::QuestionDot if calls => {
                    self.read(expression)?;
                    self.bump()?;
                    match self.parser.cur_kind() {
                        Kind::LParen => self.arguments(depth + 1)?,
                        Kind::LBrack => {
                            self.bump()?;
                            self.value(1, depth + 1)?;
                            self.expect(Kind::RBrack)?;
                        }
                        _ => {
                            let token = self.parser.cur_token();
                            if !token.kind().is_identifier_name() || token.escaped() {
                                return None;
                            }
                            self.names.insert(self.text(token.span()), token.span());
                            self.bump()?;
                        }
                    }
                    optional = true;
                    expression = Expr::Chain;
                }
                Kind::Dot => {
                    self.read(expression)?;
                    self.bump()?;
                    let token = self.parser.cur_token();
                    if !token.kind().is_identifier_name() || token.escaped() {
                        return None;
                    }
                    self.names.insert(self.text(token.span()), token.span());
                    self.bump()?;
                    expression = Expr::Member;
                }
                Kind::LBrack => {
                    self.read(expression)?;
                    self.bump()?;
                    self.value(1, depth + 1)?;
                    self.expect(Kind::RBrack)?;
                    expression = Expr::Member;
                }
                Kind::LParen if calls => {
                    self.read(expression)?;
                    self.arguments(depth + 1)?;
                    expression = Expr::Value;
                }
                Kind::Plus2 | Kind::Minus2
                    if calls && !self.parser.cur_token().is_on_new_line() =>
                {
                    if optional { return None; }
                    self.write(expression, true)?;
                    self.bump()?;
                    return Some(Expr::Value);
                }
                _ => break,
            }
        }
        Some(if optional { Expr::Chain } else { expression })
    }
}
