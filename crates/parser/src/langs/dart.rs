//! Dart — onboarded via the parallel-safe registry (`crate::registry`).
//! This whole file is the entire surface: it declares the spec + queries +
//! grammar and self-registers with `inventory::submit!`. No shared file is
//! edited (build.rs discovers this module automatically).
//!
//! The name sits in a signature (`function_signature`, `getter_signature`, …)
//! beside the body, so the queries capture the declaration around both as
//! `@def`: the definition covers its body.
//!
//! CALLS caveat: Dart splits the signature (`function_signature`) from the body
//! (`function_body`) as siblings under the declaration, so the generic
//! ancestor-only call pass cannot attribute body callsites. The Dart bespoke
//! extractor repairs this by resolving the enclosing `function_declaration` /
//! `method_declaration`, then reading its sibling signature. Relative imports
//! are likewise emitted by that pass because this registry query remains empty.

use crate::registry::LangDef;
use crate::spec::{CallSpec, DefRule, DocStyle, ImportStrategy, LangSpec, NameStrategy};

/// `Owner::EnclosingName` decides Function vs Method by whether an
/// `owner_kinds` node encloses the declaration.
static DART_SPEC: LangSpec = LangSpec {
    name: NameStrategy::Capture,
    defs: &[
        DefRule::func("function_declaration"),
        DefRule::func("getter_declaration"),
        DefRule::func("setter_declaration"),
        DefRule::func("local_function_declaration"),
        DefRule::method("method_declaration"),
        DefRule::method("declaration"),
    ],
    owner_kinds: &[
        "class_declaration",
        "mixin_declaration",
        "extension_declaration",
        "enum_declaration",
    ],
    calls: CallSpec { skip_callees: &[] },
    // Dart imports (`import`/`export`/`part`) are not extracted yet
    // (import_query is empty); any variant is inert without a query.
    imports: ImportStrategy::JsTs,
    docs: DocStyle::LineSlashComment,
};

/// Functions, methods, getters and setters, functions within a body, and
/// constructors with a name of their own.
const DEFINITIONS: &str = r#"
    (function_declaration
      signature: (function_signature name: (identifier) @name)) @def

    (getter_declaration
      signature: (getter_signature name: (identifier) @name)) @def

    (setter_declaration
      signature: (setter_signature name: (identifier) @name)) @def

    (local_function_declaration
      (function_signature name: (identifier) @name)) @def

    (method_declaration
      signature: (method_signature [
        (function_signature name: (identifier) @name)
        (getter_signature name: (identifier) @name)
        (setter_signature name: (identifier) @name)
        (constructor_signature name: (identifier) . name: (identifier) @name)
        (factory_constructor_signature name: (identifier) . name: (identifier) @name)
      ])) @def

    (declaration [
        (function_signature name: (identifier) @name)
        (getter_signature name: (identifier) @name)
        (setter_signature name: (identifier) @name)
        (constructor_signature name: (identifier) . name: (identifier) @name)
        (constant_constructor_signature (identifier) . (identifier) @name)
      ]) @def
"#;

/// Direct `foo(...)` calls and method calls `recv.foo(...)` (including
/// null-aware `recv?.foo(...)`). The callee name is the bare identifier.
const CALLS: &str = r#"
    (call_expression
      function: (identifier) @callee)

    (call_expression
      function: (member_expression property: (identifier) @callee))

    (call_expression
      function: (null_aware_member_expression property: (identifier) @callee))
"#;

inventory::submit! {
    LangDef {
        name: "dart",
        extensions: &["dart"],
        filenames: &[],
        grammar: || tree_sitter_dart::LANGUAGE.into(),
        spec: &DART_SPEC,
        def_query: DEFINITIONS,
        call_query: CALLS,
        import_query: "",
    }
}
