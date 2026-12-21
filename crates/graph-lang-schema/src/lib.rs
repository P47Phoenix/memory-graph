//! Schema and API files: Protobuf and GraphQL. Declaration scanners over
//! the shared tokenizer's tokens (as the Go and Java extractors are), not
//! parsers.
//!
//! | Extractor | language | extensions |
//! |---|---|---|
//! | [`ProtoExtractor`] | `proto` | `proto` |
//! | [`GraphqlExtractor`] | `graphql` | `graphql`, `graphqls`, `gql` |
//!
//! `.proto` and `.graphql` files keep their language names; `.graphqls`
//! and `.gql` files move from `graphqls` / `gql` to `graphql` on re-index.
//!
//! # Protobuf
//!
//! | Declaration | `SymbolKind` | `lang_kind` | name |
//! |---|---|---|---|
//! | `package a.b;` | Module | `package` | the dotted name |
//! | `message M { ... }` (nested messages nest) | Type | `message` | `M` |
//! | `enum E { ... }` | Type | `enum` | `E` |
//! | each enum value `NAME = 1;` | Constant | `enum_value` | `NAME` |
//! | `service S { ... }` | Type | `service` | `S` |
//! | each `rpc R (A) returns (B)` | Method | `rpc` | `R` |
//! | `oneof o { ... }` | Other | `oneof` | `o` |
//! | each field (`[label] Type name = N;`, `map<K, V> name = N;`) | Variable | `field` | `name` |
//! | proto2 `[label] group G = N { ... }` | Variable | `group` | `G` |
//! | `extend T { ... }` | Other | `extend` | `T` as written (`google.protobuf.FieldOptions`) |
//!
//! Edition 2024 `export` / `local` before `message` or `enum` belongs to the
//! declaration. `lang_kind` is one of the closed set [`PROTO_LANG_KINDS`]. A service is
//! a `Type` (as Go and Java interfaces are), so `--grain class` rolls an
//! rpc up to its service. Spans run from the keyword (or a field's label or
//! type) through the closing `}` or `;`; comments before a declaration are
//! not part of it. Declarations nest by braces, so qualified names read
//! `Outer::Inner::field`; a oneof is a symbol of its own, so its fields
//! read `Message::choice::field` (protobuf itself scopes them
//! `Message.field`). The package is a symbol over its own statement only,
//! not a container: it takes the first level like the top-level messages.
//! `syntax`, `edition`, `import`, `option`, `reserved` and `extensions`
//! statements are not symbols; option values (`{ ... }` aggregates, field
//! options in `[...]`) and rpc bodies are skipped, never scanned.
//! Declaration words are recognized by shape (`message NAME {`) at the
//! start of a statement, so `string message = 1;` is a field named
//! `message`; only the words recognized are classed `keyword`.
//!
//! Errors (`has_errors`, tokens only): unbalanced brackets, an unterminated
//! string or block comment, a string with a line break, a statement with no
//! `;`, and anything at the top level other than `syntax`, `edition`,
//! `package`, `import`, `option`, `message`, `enum`, `service`, `extend` or
//! `;`, so a text-format file named `.proto` (`name: "x" layer { ... }`)
//! gets no symbols. Tokens are exactly the default tokenizer's, so a
//! single-quoted string (`'a;b'`) is several tokens, and a `;` or bracket
//! in it can end a statement early or flag `has_errors`.
//!
//! # GraphQL
//!
//! | Definition | `SymbolKind` | `lang_kind` | name |
//! |---|---|---|---|
//! | `type T`, `interface I`, `input In`, `enum E`, `union U`, `scalar S` | Type | `type`, `interface`, `input`, `enum`, `union`, `scalar` | the name |
//! | `extend type T` (and `extend interface` / `input` / `enum` / `union` / `scalar`) | Type | `extend_type`, `extend_interface`, `extend_input`, `extend_enum`, `extend_union`, `extend_scalar` | the name |
//! | `schema { ... }` / `extend schema` | Other | `schema` / `extend_schema` | `schema` |
//! | `directive @d(...) on ...` | Other | `directive` | `d` |
//! | each field of a type, interface or input (with or without arguments) | Variable | `field` | the field name |
//! | each enum value | Constant | `enum_value` | the value |
//! | `query Q`, `mutation M`, `subscription S` | Function | `query`, `mutation`, `subscription` | the operation name |
//! | `fragment F on T` (also with experimental fragment arguments, `fragment F($v: Int) on T`) | Function | `fragment` | `F` |
//!
//! `lang_kind` is one of the closed set [`GRAPHQL_LANG_KINDS`]. Anonymous
//! operations (`{ ... }`, `query { ... }`) are not symbols, and selection
//! sets, arguments and variable definitions are skipped. Spans run from
//! the definition's keyword (or a field's name) through its closing `}` or
//! its last token (`union U = A | B`, `scalar S @d`); a description
//! (`"..."` or `"""..."""`) before a definition is not part of it, as doc
//! comments are not part of declarations in the code extractors. Directives
//! (`@deprecated(reason: "...")`) are skipped wherever they appear, and
//! keywords are recognized by position, so a field named `type` or `input`
//! is a field. Commas are ignored, as GraphQL ignores them.
//!
//! Errors (`has_errors`, tokens only): unbalanced brackets, an unterminated
//! string or block string, a `"..."` string with a line break, a
//! definition that does not parse, and anything at the top level other
//! than a definition keyword, `extend`, `{` or a description; so a `.gql`
//! file holding an ISO GQL or Gremlin query (`MATCH (n) RETURN n`) gets no
//! symbols. Tokens: the default tokenizer with `#` comments and
//! `"""..."""` block strings, and without `//` and `/* */` comments. Known
//! limit: in a block string, `\\"""` reads as an escaped backslash
//! followed by the closing quotes (GraphQL reads `\"""` there as an escaped
//! triple quote after a plain backslash).
//!
//! # Caps
//!
//! At most [`MAX_SYMBOLS`] (20,000) symbols per file, above the largest
//! real schemas measured (about 16,000 in googleapis' `compute.proto`):
//! first every declaration (messages, enums, services, rpcs, oneofs,
//! groups, extends, the package; GraphQL definitions and operations), then
//! fields and enum values at any depth, each in document order. So a file
//! over the cap keeps all its declarations before it drops a field, and no
//! symbol is kept without the declarations around it. There is no
//! separate budget for deeper levels: the fields of a nested message, the
//! members of a oneof and
//! the values of a nested enum count like any other. Declaration bodies
//! nested deeper than [`MAX_DEPTH`] are not scanned. Names are cut to
//! [`MAX_NAME_CHARS`] characters.
use graph_core::tokenizer::TOKENIZER_VERSION;
use graph_core::{Extraction, Extractor};

mod core;
mod graphql;
mod proto;

pub use crate::core::{MAX_DEPTH, MAX_NAME_CHARS, MAX_SYMBOLS};
pub use crate::graphql::GRAPHQL_TOKENIZER;
pub use crate::proto::PROTO_TOKENIZER;

/// Every `lang_kind` the Protobuf extractor emits.
pub const PROTO_LANG_KINDS: &[&str] = &[
    "package",
    "message",
    "enum",
    "enum_value",
    "service",
    "rpc",
    "oneof",
    "field",
    "group",
    "extend",
];

/// Every `lang_kind` the GraphQL extractor emits.
pub const GRAPHQL_LANG_KINDS: &[&str] = &[
    "type",
    "interface",
    "input",
    "enum",
    "union",
    "scalar",
    "extend_type",
    "extend_interface",
    "extend_input",
    "extend_enum",
    "extend_union",
    "extend_scalar",
    "extend_schema",
    "schema",
    "directive",
    "field",
    "enum_value",
    "query",
    "mutation",
    "subscription",
    "fragment",
];

/// Protobuf, language `proto`.
pub struct ProtoExtractor;

/// GraphQL, language `graphql`.
pub struct GraphqlExtractor;

impl Extractor for ProtoExtractor {
    fn language(&self) -> &str {
        "proto"
    }

    fn extensions(&self) -> &[&str] {
        &["proto"]
    }

    fn version(&self) -> String {
        format!("proto-scan-1+tok{TOKENIZER_VERSION}")
    }

    fn extract(&self, source: &str) -> Extraction {
        proto::extract(source)
    }
}

impl Extractor for GraphqlExtractor {
    fn language(&self) -> &str {
        "graphql"
    }

    fn extensions(&self) -> &[&str] {
        &["graphql", "graphqls", "gql"]
    }

    fn version(&self) -> String {
        format!("graphql-scan-1+tok{TOKENIZER_VERSION}")
    }

    fn extract(&self, source: &str) -> Extraction {
        graphql::extract(source)
    }
}

#[cfg(test)]
mod tests;
