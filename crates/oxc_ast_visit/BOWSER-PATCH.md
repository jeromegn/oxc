On top of the existing oxc_ast_visit 0.157.0 compiler visitors, all four generated
walkers visit SimpleAssignmentTarget::CallExpression through visit_call_expression.
This preserves nested semantic checks for Annex B call targets. See
../oxc_ast/BOWSER-PATCH.md for the schema and regeneration requirements.
