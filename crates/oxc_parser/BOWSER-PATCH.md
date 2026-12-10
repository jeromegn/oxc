# Offscript parser fork

Base: oxc_parser 0.157.0, Oxc commit
`f799f174b5db10f1fa9e136594e53de82d4f4f83` (MIT).

- `ParseOptions::allow_new_target` initializes only the `NewTarget` grammar
  context. It does not allow return, await, imports, exports, or top-level
  using. Direct eval inherits this flag. Classic scripts use `SourceType::script`.
- Inherited strictness belongs to semantic checking, not the module goal:
  `SemanticBuilder::with_eval_context` in `vendor/oxc_semantic` sets root
  strictness without changing classic-script lexical grammar (await and HTML
  comments). The same API borrows the caller's super/arguments/private context.
- `js/grammar.rs` preserves non-optional call-expression assignment targets
  using the real AST variant described in `../oxc_ast/BOWSER-PATCH.md`.
  Semantic checking rejects these in strict code, destructuring patterns,
  and logical assignments. Ordinary sloppy assignment/update/for-in/of keeps
  the Annex B runtime ReferenceError behavior through native lowering.

Parser list construction uses movable `SmallVec` scratch (four inline entries)
and one exact-size arena allocation when each list finishes. Empty/singleton
delimited fast paths stay direct. Comments remain movable until token attachment
and annotation flags are final, then transfer to the program arena. Returned AST
field types and comment ordering are unchanged; see `docs/oxc-arena.md` in the
repository root for measurements and remaining costs.

Offscript enables `parse_regular_expression` and semantic syntax checking at
all production oxc entry points. Upstream defaults remain unchanged.

Upgrade: carry the parser option and grammar arm, regenerate the AST machinery,
and port the semantic context/target checks. Run the isolated source audit
(`early_errors::tests`) as well as execution tests. All production parsing and
preflight validation now use oxc.

`parse_with_statement_regions` optionally places first-level function-body
statements in separate arenas, leaving lexer spellings and parent vectors in
stable storage. Consumers may retire regions only after all whole-AST analysis
and each affected statement/descendant visit has finished; see the unsafe
contract in `statement_regions.rs` and `docs/mem-prep.md`.

`parse_statements` keeps general deferred-body preparsing enabled. Its statement
callback borrows that statement's sorted scope packets, deferred function ranges
and static names; the parser drops those buffers before resetting statement
scratch. Selected lists (including selected descendants of a preparsable parent)
remain eager. The callback must own any retained facts and discard speculative
results after diagnostics, a rewind or a missing selected list.

`ParseOptions::preparse_skip_function_start` preserves the function at one
explicit source offset while general preparsing summarizes its descendants.
First-call tier-0 emission uses it to keep the executing body and consume child
scope packets; unsupported emission retains the full-parser fallback. The option
is parser-local and disabled by default.
