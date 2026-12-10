//! Validated, non-executable body facts for engine-only lazy parsing.
//! Names borrow the main parse arena; no scratch pointers survive.
use crate::ast::IdentifierReference;
use oxc_span::Span;
use oxc_str::Ident;
use oxc_syntax::{reference::ReferenceFlags, symbol::SymbolFlags};

/// Borrowed syntax selected for one semantic fragment.
#[derive(Clone, Copy)]
pub enum Statements<'a> {
    /// A complete contiguous statement list.
    Slice(&'a [crate::ast::Statement<'a>]),
    /// A sparse subset whose other statements have closed validated facts.
    Refs(&'a [&'a crate::ast::Statement<'a>]),
}
/// Iterator over a borrowed semantic fragment.
pub enum StatementIter<'a> {
    /// Contiguous syntax.
    Slice(std::slice::Iter<'a, crate::ast::Statement<'a>>),
    /// Sparse syntax.
    Refs(std::slice::Iter<'a, &'a crate::ast::Statement<'a>>),
}
impl<'a> Iterator for StatementIter<'a> {
    type Item = &'a crate::ast::Statement<'a>;
    fn next(&mut self) -> Option<Self::Item> {
        match self { Self::Slice(it) => it.next(), Self::Refs(it) => it.next().copied() }
    }
}
impl<'a> IntoIterator for Statements<'a> {
    type Item = &'a crate::ast::Statement<'a>;
    type IntoIter = StatementIter<'a>;
    fn into_iter(self) -> Self::IntoIter {
        match self { Self::Slice(items) => StatementIter::Slice(items.iter()), Self::Refs(items) => StatementIter::Refs(items.iter()) }
    }
}

pub struct ScopeSummary<'a> {
    pub span: Span,
    pub declarations: Vec<(Span, Ident<'a>, SymbolFlags)>,
    pub references: Vec<(IdentifierReference<'a>, ReferenceFlags)>,
    pub this: bool,
    pub new_target: bool,
}
