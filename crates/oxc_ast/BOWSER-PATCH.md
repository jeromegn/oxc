# Offscript Annex B call targets

Base: oxc_ast 0.157.0, Oxc commit
`f799f174b5db10f1fa9e136594e53de82d4f4f83` (MIT).

`SimpleAssignmentTarget::CallExpression` uses discriminant 5, inherited by
AssignmentTarget, AssignmentTargetMaybeDefault, and ForStatementLeft. This
preserves the entire callee/arguments subtree, including nested early errors.
It adds no larger payload or new allocation: it owns the parser's existing
boxed CallExpression. Existing target discriminants are unchanged.

Generated derives, node-ID helpers, matching macros, inheritance predicates,
and conversions include the variant. `vendor/oxc_ast_macros` carries the two
inherited-enum tables for SimpleAssignmentTarget and AssignmentTarget. All four
walkers in `vendor/oxc_ast_visit` visit the call normally. On upgrade regenerate
these from the schema change instead of copying generated files blindly.

Semantic checking (vendor/oxc_semantic/src/builder.rs) implements Annex B's
restrictions, then visits the call in read context. Tier 0's existing general
unsupported-target fallback leaves its execution to native lowering. No dummy
identifiers or erased expressions are used for validation.
