use super::*;
use graph_core::{SymbolKind, TokenClass};
use proptest::prelude::*;

/// (name, kind, lang_kind, source text of the span)
type Sym = (String, SymbolKind, String, String);

const LIBRARY: &str = include_str!("../tests/fixtures/library.proto");
const LEGACY: &str = include_str!("../tests/fixtures/legacy.proto");
const SCHEMA: &str = include_str!("../tests/fixtures/schema.graphql");
const OPERATIONS: &str = include_str!("../tests/fixtures/operations.graphql");

const PROTO_FIXTURES: &[&str] = &[LIBRARY, LEGACY];
const GRAPHQL_FIXTURES: &[&str] = &[SCHEMA, OPERATIONS];

fn ex(proto: bool) -> &'static dyn Extractor {
    if proto {
        &ProtoExtractor
    } else {
        &GraphqlExtractor
    }
}

fn run(proto: bool, src: &str) -> Extraction {
    let out = ex(proto).extract(src);
    check(proto, src, &out);
    out
}

fn syms_of(proto: bool, src: &str) -> Vec<Sym> {
    let out = run(proto, src);
    assert!(!out.has_errors, "{src}");
    out.symbols
        .iter()
        .map(|s| {
            (
                s.name.clone(),
                s.kind,
                s.lang_kind.clone().unwrap_or_default(),
                src[s.span.start as usize..s.span.end as usize].to_string(),
            )
        })
        .collect()
}

fn proto(src: &str) -> Vec<Sym> {
    syms_of(true, src)
}

fn gql(src: &str) -> Vec<Sym> {
    syms_of(false, src)
}

fn names(s: &[Sym]) -> Vec<&str> {
    s.iter().map(|x| x.0.as_str()).collect()
}

fn find<'a>(s: &'a [Sym], name: &str) -> &'a Sym {
    s.iter()
        .find(|x| x.0 == name)
        .unwrap_or_else(|| panic!("{name} not in {:?}", names(s)))
}

fn triples(s: &[Sym]) -> Vec<(&str, SymbolKind, &str)> {
    s.iter()
        .map(|x| (x.0.as_str(), x.1, x.2.as_str()))
        .collect()
}

fn errors(proto: bool, src: &str) -> bool {
    run(proto, src).has_errors
}

/// Line and column (1-based, Unicode scalars, BOM not counted) of every
/// byte offset of `src`.
fn line_cols(src: &str) -> Vec<(u32, u32)> {
    let mut v = Vec::with_capacity(src.len() + 1);
    let (mut line, mut col) = (1, 1);
    for c in src.chars() {
        for _ in 0..c.len_utf8() {
            v.push((line, col));
        }
        if c == '\n' {
            line += 1;
            col = 1;
        } else if c != '\u{feff}' {
            col += 1;
        }
    }
    v.push((line, col));
    v
}

/// Symbol spans checked to nest or be disjoint; each symbol's depth.
fn nesting(spans: &[graph_core::Span]) -> Vec<usize> {
    let mut order: Vec<usize> = (0..spans.len()).collect();
    order.sort_by_key(|&i| (spans[i].start, std::cmp::Reverse(spans[i].end)));
    let mut open: Vec<u32> = Vec::new();
    let mut depth = vec![0; spans.len()];
    for i in order {
        let sp = &spans[i];
        while open.last().is_some_and(|&end| end <= sp.start) {
            open.pop();
        }
        if let Some(&end) = open.last() {
            assert!(
                sp.end <= end,
                "{sp:?} partially overlaps a symbol ending at {end}"
            );
        }
        open.push(sp.end);
        depth[i] = open.len();
    }
    depth
}

/// Exact token and symbol spans; tokens in order, disjoint and covering
/// every character but whitespace; the tokens are exactly the tokenizer's
/// (keywords aside); symbols nested or disjoint, no token crossing a symbol
/// boundary, lang_kinds from the closed set, the caps respected.
fn check(proto: bool, src: &str, ex: &Extraction) {
    let lc = line_cols(src);
    let opts = if proto {
        PROTO_TOKENIZER
    } else {
        GRAPHQL_TOKENIZER
    };
    let plain = graph_core::tokenizer::tokenize_with(src, opts);
    assert_eq!(plain.len(), ex.tokens.len(), "{src:?}");
    for (a, b) in plain.iter().zip(&ex.tokens) {
        assert_eq!((&a.text, a.span), (&b.text, b.span));
        if a.class != b.class {
            assert!(
                a.class == TokenClass::Identifier && b.class == TokenClass::Keyword,
                "{a:?} became {b:?}"
            );
            assert!(!ex.has_errors);
        }
    }
    let mut prev_end = 0;
    for t in &ex.tokens {
        let (a, b) = (t.span.start as usize, t.span.end as usize);
        assert!(a >= prev_end, "tokens overlap at {a} in {src:?}");
        assert!(src[prev_end..a]
            .chars()
            .all(|c| c.is_whitespace() || c == '\u{feff}'));
        prev_end = b;
        assert_eq!(src.get(a..b), Some(t.text.as_str()), "{src:?}");
        assert_eq!(lc[a], (t.span.start_line, t.span.start_col));
        assert_eq!(lc[b], (t.span.end_line, t.span.end_col));
    }
    if ex.has_errors {
        assert!(ex.symbols.is_empty());
    }
    assert!(ex.symbols.len() <= MAX_SYMBOLS);
    let spans: Vec<graph_core::Span> = ex.symbols.iter().map(|s| s.span).collect();
    let depth = nesting(&spans);
    let crosses = |x: u32| {
        let k = ex.tokens.partition_point(|t| t.span.end <= x);
        ex.tokens.get(k).is_some_and(|t| t.span.start < x)
    };
    let kinds = if proto {
        PROTO_LANG_KINDS
    } else {
        GRAPHQL_LANG_KINDS
    };
    let mut last_start = 0;
    for (s, d) in ex.symbols.iter().zip(depth) {
        let sp = &s.span;
        let (a, b) = (sp.start as usize, sp.end as usize);
        assert!(a < b && src.get(a..b).is_some(), "{sp:?} in {src:?}");
        assert!(sp.start >= last_start, "symbols out of order");
        last_start = sp.start;
        assert_eq!(lc[a], (sp.start_line, sp.start_col));
        assert_eq!(lc[b], (sp.end_line, sp.end_col));
        assert!(!s.name.is_empty() && s.name.chars().count() <= MAX_NAME_CHARS);
        assert_eq!(s.name.trim(), s.name);
        let lk = s.lang_kind.as_deref().unwrap_or_default();
        assert!(kinds.contains(&lk), "lang_kind {lk:?} not in the set");
        assert!(
            !crosses(sp.start) && !crosses(sp.end),
            "a token crosses {s:?} in {src:?}"
        );
        assert!(d <= MAX_DEPTH, "{s:?} at depth {d}");
    }
}

// ---------------------------------------------------------------- Protobuf

#[test]
fn proto3_fixture() {
    let s = proto(LIBRARY);
    use SymbolKind::*;
    assert_eq!(
        triples(&s),
        [
            ("example.library.v1", Module, "package"),
            ("LibraryService", Type, "service"),
            ("CreateShelf", Method, "rpc"),
            ("ListShelves", Method, "rpc"),
            ("WatchBooks", Method, "rpc"),
            ("Shelf", Type, "message"),
            ("name", Variable, "field"),
            ("theme", Variable, "field"),
            ("books", Variable, "field"),
            ("labels", Variable, "field"),
            ("Location", Type, "message"),
            ("floor", Variable, "field"),
            ("room", Variable, "field"),
            ("location", Variable, "field"),
            ("owner", Other, "oneof"),
            ("person", Variable, "field"),
            ("group_id", Variable, "field"),
            ("Book", Type, "message"),
            ("Format", Type, "enum"),
            ("FORMAT_UNSPECIFIED", Constant, "enum_value"),
            ("HARDCOVER", Constant, "enum_value"),
            ("PAPERBACK", Constant, "enum_value"),
            ("SOFTCOVER", Constant, "enum_value"),
            ("name", Variable, "field"),
            ("format", Variable, "field"),
            ("mask", Variable, "field"),
            ("message", Variable, "field"),
            ("service", Variable, "field"),
            ("option", Variable, "field"),
            ("CreateShelfRequest", Type, "message"),
            ("shelf", Variable, "field"),
            ("ListShelvesRequest", Type, "message"),
            ("page_size", Variable, "field"),
            ("page_token", Variable, "field"),
            ("ListShelvesResponse", Type, "message"),
            ("shelves", Variable, "field"),
            ("next_page_token", Variable, "field"),
            ("WatchRequest", Type, "message"),
            ("Genre", Type, "enum"),
            ("GENRE_UNSPECIFIED", Constant, "enum_value"),
            ("FICTION", Constant, "enum_value"),
            ("option", Constant, "enum_value"),
        ]
    );
    assert_eq!(
        find(&s, "example.library.v1").3,
        "package example.library.v1;"
    );
    let rpc = &find(&s, "CreateShelf").3;
    assert!(
        rpc.starts_with("rpc CreateShelf(") && rpc.ends_with("}"),
        "{rpc}"
    );
    assert_eq!(
        find(&s, "ListShelves").3,
        "rpc ListShelves(ListShelvesRequest) returns (ListShelvesResponse);"
    );
    assert_eq!(find(&s, "labels").3, "map<string, string> labels = 4;");
    assert_eq!(
        find(&s, "name").3,
        "string name = 1 [(google.api.field_behavior) = IDENTIFIER];"
    );
    assert_eq!(find(&s, "room").3, "optional string room = 2;");
    assert_eq!(
        find(&s, "PAPERBACK").3,
        "PAPERBACK = 2 [deprecated = true];"
    );
    assert_eq!(find(&s, "mask").3, ".google.protobuf.FieldMask mask = 3;");
    let shelf = &find(&s, "Shelf").3;
    assert!(shelf.starts_with("message Shelf {") && shelf.ends_with('}'));
    assert_eq!(find(&s, "WatchRequest").3, "message WatchRequest {}");
    // Recognized words are keywords; a field named `message` is not.
    let out = ProtoExtractor.extract(LIBRARY);
    let class = |text: &str| {
        out.tokens
            .iter()
            .filter(|t| t.text == text)
            .map(|t| t.class)
            .collect::<Vec<_>>()
    };
    use TokenClass::{Identifier, Keyword};
    assert_eq!(class("message")[0], Keyword);
    assert_eq!(
        class("message")
            .iter()
            .filter(|c| **c == Identifier)
            .count(),
        1
    );
    assert_eq!(class("service"), [Keyword, Identifier]);
    assert!(class("rpc").iter().all(|c| *c == Keyword));
    assert!(class("returns").iter().all(|c| *c == Keyword));
    assert_eq!(class("stream"), [Keyword, Keyword]);
    assert!(class("repeated").iter().all(|c| *c == Keyword));
    assert_eq!(class("map"), [Keyword]);
    assert_eq!(class("public"), [Keyword]);
    assert_eq!(class("string")[0], Identifier);
    // `option` statements are keywords, the field and the value are not.
    let opts = class("option");
    assert_eq!(opts.iter().filter(|c| **c == Identifier).count(), 2);
    assert_eq!(opts.len(), 8);
}

#[test]
fn proto2_fixture() {
    let s = proto(LEGACY);
    use SymbolKind::*;
    assert_eq!(
        triples(&s),
        [
            ("legacy", Module, "package"),
            ("SearchResponse", Type, "message"),
            ("total", Variable, "field"),
            ("Result", Variable, "group"),
            ("url", Variable, "field"),
            ("title", Variable, "field"),
            ("snippets", Variable, "field"),
            ("status", Variable, "field"),
            ("Status", Type, "enum"),
            ("OK", Constant, "enum_value"),
            ("FAILED", Constant, "enum_value"),
            ("Options", Other, "extend"),
            ("weight", Variable, "field"),
            ("Options", Type, "message"),
            ("google.protobuf.FieldOptions", Other, "extend"),
            ("legacy_name", Variable, "field"),
            (".google.protobuf.MessageOptions", Other, "extend"),
            ("legacy", Variable, "field"),
        ]
    );
    let group = &find(&s, "Result").3;
    assert!(group.starts_with("repeated group Result = 2 {") && group.ends_with('}'));
    // A `;` inside a string does not end the statement.
    assert_eq!(
        find(&s, "title").3,
        "optional string title = 4 [default = \"untitled; none\"];"
    );
}

#[test]
fn proto_nesting_reads_outer_inner_field() {
    let src = "message A { message B { message C { int32 x = 1; } C c = 1; } }";
    let out = run(true, src);
    let spans: Vec<_> = out.symbols.iter().map(|s| s.span).collect();
    let depth = nesting(&spans);
    let named: Vec<(&str, usize)> = out
        .symbols
        .iter()
        .map(|s| s.name.as_str())
        .zip(depth)
        .collect();
    assert_eq!(named, [("A", 1), ("B", 2), ("C", 3), ("x", 4), ("c", 3)]);
}

#[test]
fn proto_statement_forms() {
    // Empty statements, editions, weak imports, top-level options with
    // aggregates holding `;` and braces, rpc bodies holding text-format.
    let src = "edition = \"2023\";;\nimport weak \"a.proto\";\noption (x) = { a: 1; b: { c: \"}\" } };\nservice S { rpc R (A) returns (B) { option (y) = { message: \"m\" body: \"*\" }; }; option (z) = 1; }\nmessage M { option (m) = { f: 1 }; int32 a = 1 [(o) = { k: 2 }]; ; extensions 10 to 20 [declaration = { number: 10 }]; }";
    let s = proto(src);
    assert_eq!(names(&s), ["S", "R", "M", "a"]);
    assert_eq!(find(&s, "a").3, "int32 a = 1 [(o) = { k: 2 }];");
    // Not fields: no `name = N` shape, or a reserved word first.
    let s = proto("message M { foo; int32 = 1; x = 1; option (a).b = 1; reserved 1 to 3; int32 y = z; stream Foo { int32 q = 1; } int32 ok = 2; }");
    assert_eq!(names(&s), ["M", "ok"]);
    // A field whose type starts with a reserved word is a field.
    let s = proto("message M { option.Type a = 1; reserved.R b = 2; }");
    assert_eq!(names(&s), ["M", "a", "b"]);
    // `repeated message x` is a field whose type is named `message`.
    let s = proto("message M { message message {} repeated message x = 1; optional enum y = 2; }");
    assert_eq!(
        s.iter()
            .map(|x| (x.0.as_str(), x.2.as_str()))
            .collect::<Vec<_>>(),
        [
            ("M", "message"),
            ("message", "message"),
            ("x", "field"),
            ("y", "field")
        ]
    );
    // A `;` in a single-quoted option value inside `[...]` does not end
    // the statement.
    let s = proto("enum E { A = 0 [(o) = 'a;b']; B = 1; }");
    assert_eq!(names(&s), ["E", "A", "B"]);
    assert_eq!(find(&s, "A").3, "A = 0 [(o) = 'a;b'];");
    // A type named like a keyword is a field type: `option x = 1;` has a
    // shape no option statement has.
    let s = proto(
        "message M { option x = 1; reserved y = 2 [deprecated = true]; extensions z = 3; option deprecated = true; option (o) = 4; option q = 5 6; message message {} message m = 2; oneof o { enum e = 3; } }",
    );
    assert_eq!(names(&s), ["M", "x", "y", "z", "message", "m", "o", "e"]);
    let out = ProtoExtractor.extract("message M { option deprecated = true; option x = 1; }");
    let opts: Vec<_> = out
        .tokens
        .iter()
        .filter(|t| t.text == "option")
        .map(|t| t.class)
        .collect();
    assert_eq!(opts, [TokenClass::Keyword, TokenClass::Identifier]);
    // An enum value may carry options; enum options and reserved ranges
    // are skipped.
    let s = proto(
        "enum E { option (e) = { a: 1 }; reserved 2, 3; reserved \"X\"; A = 0; B = -1 [(v) = 2]; }",
    );
    assert_eq!(names(&s), ["E", "A", "B"]);
    // A service with stray statements keeps its rpcs.
    let s = proto("service S { stream Old (A) returns (B); rpc Bad; rpc R(A) returns (B); }");
    assert_eq!(names(&s), ["S", "R"]);
    // Edition 2024 visibility words; option imports.
    let s = proto("edition = \"2024\";\nimport option \"o.proto\";\nlocal message A { export enum E { X = 0; } }\nexport message B {}\n");
    assert_eq!(names(&s), ["A", "E", "X", "B"]);
    assert!(find(&s, "A").3.starts_with("local message A {"));
    assert_eq!(find(&s, "B").3, "export message B {}");
    // Only before `message` and `enum`; `local` alone is a field type.
    assert!(errors(true, "local service S {}"));
    assert!(errors(true, "export extend T {}"));
    let s = proto("message M { local Foo f = 1; export oneof o { int32 a = 1; } }");
    assert_eq!(names(&s), ["M", "f"]);
    // An unrecognized block in a message does not swallow later fields.
    let s = proto("message M { weird thing { int32 a = 1; } int32 b = 2; }");
    assert_eq!(names(&s), ["M", "b"]);
}

#[test]
fn proto_errors_give_tokens_only() {
    for src in [
        "message M {",
        "message M { int32 a = 1; }}",
        "message M { int32 a = (1]; }",
        "message M { string a = 1 [default = \"x]; }",
        "message M { string a = 1 [default = \"x\ny\"]; }",
        "/* open\nmessage M {}",
        "message M { int32 a = 1 }",
        "syntax = \"proto3\"",
        "package a.b",
        "package ;",
        "message { }",
        "message M int32;",
        "M { }",
        "int32 a = 1;",
        "service S { rpc R(A) returns (B) }",
        "enum E { A = 0 }",
        "extend { }",
        "{}",
        "\"x\";",
        // Stray closers the grammar would step over.
        "syntax = \"proto3\" );",
        "message M { int32 a = 1 ); }",
    ] {
        assert!(errors(true, src), "{src}");
    }
    for src in [
        "",
        "\u{feff}",
        "// only a comment\n",
        ";",
        "/* c */ message M {}",
    ] {
        assert!(!errors(true, src), "{src}");
    }
}

#[test]
fn proto_lookalikes_get_no_symbols() {
    // Text-format protos (some repos name them `.proto`), Caffe-style
    // prototxt, templates.
    for src in [
        "name: \"VGG\"\nlayer {\n  name: \"conv1\"\n  type: \"Convolution\"\n}\n",
        "message: \"hello\"\nmessage { text: \"x\" }\n",
        "items { id: 1; name: \"a\"; }\n",
        "syntax = \"proto3\";\nmessage {{ .Name }} {\n  {{ range .Fields }}string {{ .Name }} = {{ .Number }};{{ end }}\n}\n",
        "# a shell script\necho hi\n",
        "[section]\nkey = value\n",
    ] {
        let out = run(true, src);
        assert!(out.symbols.is_empty(), "{src}: {:?}", out.symbols);
        assert!(out.has_errors, "{src}");
    }
}

#[test]
fn proto_bom_crlf_unicode_and_odd_whitespace() {
    let src = "\u{feff}syntax = \"proto3\";\r\nmessage Ünï {\r\n\u{a0}string é = 1;\u{3000}\r\n  int32 b\u{2028}= 2;\u{85}\r}\r\nenum E {\rA = 0;\r}\r";
    let s = proto(src);
    assert_eq!(names(&s), ["Ünï", "é", "b", "E", "A"]);
    assert_eq!(find(&s, "é").3, "string é = 1;");
    // A lone trailing `\r`, CR-only line ends.
    assert_eq!(names(&proto("message M {}\r")), ["M"]);
    // A BOM is whitespace to the tokenizer: never part of a span or name.
    for src in [
        "\u{feff}message M {}",
        "message\u{feff}M {}",
        "message M\u{feff}{}",
    ] {
        let s = proto(src);
        assert_eq!(names(&s), ["M"], "{src:?}");
        assert!(!s[0].3.starts_with('\u{feff}'));
    }
    let s = gql("\u{feff}type\u{feff}T\u{feff}{ \u{feff}a: Int }");
    assert_eq!(names(&s), ["T", "a"]);
    assert!(s.iter().all(|x| !x.3.starts_with('\u{feff}')));
    assert_eq!(names(&proto("message M {\rint32 a = 1;\r}")), ["M", "a"]);
}

#[test]
fn proto_depth_limit() {
    let n = MAX_DEPTH + 8;
    let src = format!(
        "{}{}",
        (0..n)
            .map(|i| format!("message M{i} {{ "))
            .collect::<String>(),
        "}".repeat(n)
    );
    let s = proto(&src);
    assert_eq!(s.len(), MAX_DEPTH);
    // Very deep nesting finishes on a small stack.
    let deep = format!("{}{}", "message a { ".repeat(200_000), "}".repeat(200_000));
    let h = std::thread::Builder::new()
        .stack_size(256 * 1024)
        .spawn(move || ProtoExtractor.extract(&deep).symbols.len())
        .unwrap();
    assert_eq!(h.join().unwrap(), MAX_DEPTH);
}

#[test]
fn proto_caps_keep_declarations() {
    // 16,000 symbols (the size of the largest real schemas): everything,
    // nested enum values included.
    let src: String = (0..1_000)
        .map(|i| {
            let fields: String = (0..9)
                .map(|j| format!("int32 f{i}_{j} = {};", j + 1))
                .collect();
            format!("message M{i} {{ enum E {{ A = 0; B = 1; C = 2; D = 3; F = 4; }} {fields} }}\n")
        })
        .collect();
    let s = proto(&src);
    assert_eq!(s.len(), 16_000);
    assert_eq!(s.iter().filter(|x| x.2 == "enum_value").count(), 5_000);
    // 30,000 symbols: every message is kept, then fields in document order
    // up to MAX_SYMBOLS.
    let src: String = (0..2_000)
        .map(|i| {
            let fields: String = (0..14)
                .map(|j| format!("int32 f{i}_{j} = {};", j + 1))
                .collect();
            format!("message M{i} {{ {fields} }}\n")
        })
        .collect();
    let s = proto(&src);
    assert_eq!(s.len(), MAX_SYMBOLS);
    assert_eq!(s.iter().filter(|x| x.2 == "message").count(), 2_000);
    assert!(names(&s).contains(&"f0_0"));
    assert!(!names(&s).contains(&"f1999_13"));
    let fields = MAX_SYMBOLS - 2_000;
    assert!(names(&s).contains(&format!("f{}_{}", (fields - 1) / 14, (fields - 1) % 14).as_str()));
    // A late service and its rpcs survive a giant first message.
    let big: String = (0..MAX_SYMBOLS + 10)
        .map(|i| format!("int32 f{i} = {};\n", i + 1))
        .collect();
    let s = proto(&format!(
        "message Big {{\n{big}}}\nmessage Late {{ int32 x = 1; }}\nservice S {{ rpc R(A) returns (B); }}\n"
    ));
    assert_eq!(s.len(), MAX_SYMBOLS);
    for n in ["Big", "Late", "S", "R"] {
        find(&s, n);
    }
    assert!(!names(&s).contains(&"x"));
    // Declarations alone over the cap: the first MAX_SYMBOLS.
    let many: String = (0..MAX_SYMBOLS + 100)
        .map(|i| format!("message M{i} {{}}\n"))
        .collect();
    let s = proto(&many);
    assert_eq!(s.len(), MAX_SYMBOLS);
    assert_eq!(s.last().unwrap().0, format!("M{}", MAX_SYMBOLS - 1));
    // Fields in document order whatever their depth: a nested message's
    // declaration is kept, its field after a big message's fields is not.
    let fields: String = (0..MAX_SYMBOLS)
        .map(|i| format!("int32 f{i} = {};", i + 1))
        .collect();
    let s = proto(&format!(
        "message A {{ {fields} }} message B {{ message C {{ int32 deep = 1; }} }}"
    ));
    for n in ["A", "B", "C", "f0"] {
        find(&s, n);
    }
    assert!(!names(&s).contains(&"deep"));
    let s = proto(&format!(
        "message B {{ message C {{ int32 deep = 1; }} }} message A {{ {fields} }}"
    ));
    find(&s, "deep");
    assert!(!names(&s).contains(&format!("f{}", MAX_SYMBOLS - 1).as_str()));
    // Enum values are values, not declarations: a late message survives.
    let values: String = (0..MAX_SYMBOLS + 10)
        .map(|i| format!("V{i} = {i};"))
        .collect();
    let s = proto(&format!("enum E {{ {values} }} message Late {{}}"));
    assert_eq!(s.len(), MAX_SYMBOLS);
    find(&s, "Late");
    // A oneof member is a field of its message, not a deeper symbol: in a
    // file with many symbols it is kept like the plain field next to it.
    let many: String = (0..3_000)
        .map(|i| format!("message M{i} {{ int32 a = 1; }}\n"))
        .collect();
    let s = proto(&format!(
        "{many}message Small {{ int32 plain = 1; oneof choice {{ int32 opt_a = 2; }} }}"
    ));
    for n in ["plain", "choice", "opt_a"] {
        find(&s, n);
    }
    // Declarations nested in a oneof or group come before any field.
    let fields: String = (0..MAX_SYMBOLS)
        .map(|i| format!("int32 f{i} = {};", i + 1))
        .collect();
    let s = proto(&format!(
        "message A {{ {fields} }} message B {{ oneof o {{ int32 a = 1; }} optional group G = 2 {{ message N {{}} }} }}"
    ));
    for n in ["B", "o", "G", "N"] {
        find(&s, n);
    }
}
#[test]
fn proto_long_names_are_capped() {
    let long = "é".repeat(MAX_NAME_CHARS + 10);
    let s = proto(&format!("message {long} {{}}"));
    assert_eq!(s[0].0.chars().count(), MAX_NAME_CHARS);
    let pkg = (0..200)
        .map(|i| format!("p{i}"))
        .collect::<Vec<_>>()
        .join(".");
    let s = proto(&format!("package {pkg};"));
    assert_eq!(s[0].0.chars().count(), MAX_NAME_CHARS);
}

#[test]
fn proto_tokens_are_the_default_tokenizers() {
    for src in PROTO_FIXTURES {
        let out = ProtoExtractor.extract(src);
        let plain = graph_core::tokenizer::tokenize(src);
        assert_eq!(plain.len(), out.tokens.len());
        for (a, b) in plain.iter().zip(&out.tokens) {
            assert_eq!((&a.text, a.span), (&b.text, b.span));
        }
    }
}

// ----------------------------------------------------------------- GraphQL

#[test]
fn graphql_schema_fixture() {
    let s = gql(SCHEMA);
    use SymbolKind::*;
    assert_eq!(
        triples(&s),
        [
            ("schema", Other, "schema"),
            ("Query", Type, "type"),
            ("book", Variable, "field"),
            ("books", Variable, "field"),
            ("search", Variable, "field"),
            ("type", Variable, "field"),
            ("input", Variable, "field"),
            ("Mutation", Type, "type"),
            ("addBook", Variable, "field"),
            ("Node", Type, "interface"),
            ("id", Variable, "field"),
            ("Named", Type, "interface"),
            ("id", Variable, "field"),
            ("name", Variable, "field"),
            ("Book", Type, "type"),
            ("id", Variable, "field"),
            ("name", Variable, "field"),
            ("genre", Variable, "field"),
            ("author", Variable, "field"),
            ("Author", Type, "type"),
            ("id", Variable, "field"),
            ("name", Variable, "field"),
            ("SearchResult", Type, "union"),
            ("Genre", Type, "enum"),
            ("FICTION", Constant, "enum_value"),
            ("NONFICTION", Constant, "enum_value"),
            ("POETRY", Constant, "enum_value"),
            ("BookFilter", Type, "input"),
            ("genre", Variable, "field"),
            ("tags", Variable, "field"),
            ("minPages", Variable, "field"),
            ("AddBookInput", Type, "input"),
            ("name", Variable, "field"),
            ("genre", Variable, "field"),
            ("DateTime", Type, "scalar"),
            ("cached", Other, "directive"),
            ("Book", Type, "extend_type"),
            ("published", Variable, "field"),
            ("schema", Other, "extend_schema"),
        ]
    );
    let q = &find(&s, "Query").3;
    assert!(q.starts_with("type Query {") && q.ends_with('}'), "{q}");
    assert_eq!(find(&s, "book").3, "book(id: ID!): Book");
    assert_eq!(
        find(&s, "books").3,
        "books(first: Int = 10, after: String, filter: BookFilter = {genre: FICTION}): [Book!]!"
    );
    assert_eq!(
        find(&s, "type").3,
        "type: String @deprecated(reason: \"Use `kind`.\")"
    );
    assert_eq!(
        find(&s, "SearchResult").3,
        "union SearchResult = | Book | Author"
    );
    assert_eq!(find(&s, "NONFICTION").3, "NONFICTION @deprecated");
    assert_eq!(find(&s, "minPages").3, "minPages: Int = -1");
    assert_eq!(find(&s, "tags").3, "tags: [String!] = [\"a\", \"b\"]");
    assert_eq!(
        find(&s, "DateTime").3,
        "scalar DateTime @specifiedBy(url: \"https://tools.ietf.org/html/rfc3339\")"
    );
    assert_eq!(
        find(&s, "cached").3,
        "directive @cached(ttl: Int = 60) repeatable on FIELD_DEFINITION | OBJECT"
    );
    let ext = s.iter().find(|x| x.2 == "extend_type").unwrap();
    assert!(ext.3.starts_with("extend type Book {"));
    assert_eq!(
        s.last().unwrap().3,
        "extend schema @link(url: \"https://specs.apollo.dev/federation/v2.0\")"
    );
    // Keywords by position: `type` as a field name stays an identifier.
    let out = GraphqlExtractor.extract(SCHEMA);
    let class = |text: &str| {
        out.tokens
            .iter()
            .filter(|t| t.text == text)
            .map(|t| t.class)
            .collect::<Vec<_>>()
    };
    use TokenClass::{Comment, Identifier, Keyword, Literal};
    assert_eq!(class("type")[0], Keyword);
    assert_eq!(class("type")[1], Identifier);
    assert_eq!(class("input")[0], Identifier);
    assert!(class("implements").iter().all(|c| *c == Keyword));
    assert_eq!(class("repeatable"), [Keyword]);
    assert_eq!(class("on"), [Keyword]);
    assert_eq!(class("extend"), [Keyword, Keyword]);
    // `query` in the schema body is a field name of the schema, not a keyword.
    assert_eq!(class("query"), [Identifier]);
    // `#` comments, descriptions as literals.
    assert!(out
        .tokens
        .iter()
        .any(|t| t.class == Comment && t.text.starts_with("# A small")));
    assert!(out
        .tokens
        .iter()
        .any(|t| t.class == Literal && t.text.starts_with("\"\"\"\nThe root")));
}

#[test]
fn graphql_operations_fixture() {
    let s = gql(OPERATIONS);
    use SymbolKind::*;
    assert_eq!(
        triples(&s),
        [
            ("GetBook", Function, "query"),
            ("AddBook", Function, "mutation"),
            ("OnBook", Function, "subscription"),
            ("BookFields", Function, "fragment"),
        ]
    );
    let q = &find(&s, "GetBook").3;
    assert!(q.starts_with("query GetBook(") && q.ends_with('}'));
    let f = &find(&s, "BookFields").3;
    assert!(f.starts_with("fragment BookFields on Book @noinline {"));
}

#[test]
fn graphql_definition_forms() {
    // Legacy `implements A, B` and `implements A B`; bodyless types; a
    // legacy list stops at the next definition.
    let s = gql("type A implements B, C { x: Int }\ntype D implements E F\ntype G implements H\ninterface I");
    assert_eq!(names(&s), ["A", "x", "D", "G", "I"]);
    assert_eq!(find(&s, "D").3, "type D implements E F");
    // Descriptions on fields, values and arguments; commas anywhere.
    let s = gql("\"d\" type T { \"f\" a(\"arg\" x: Int = 1,): Int, \"\"\"b\"\"\" b: [[T!]!] }");
    assert_eq!(names(&s), ["T", "a", "b"]);
    assert_eq!(find(&s, "T").3.chars().next(), Some('t'));
    // Extensions of every kind; directives without parentheses.
    let s = gql("extend scalar S @a\nextend union U = X\nextend enum E { V }\nextend input In { f: Int }\nextend interface I @b @c(d: 1)\nextend type T implements I");
    assert_eq!(names(&s), ["S", "U", "E", "V", "In", "f", "I", "T"]);
    let kinds: Vec<&str> = s
        .iter()
        .filter(|x| x.1 == SymbolKind::Type)
        .map(|x| x.2.as_str())
        .collect();
    assert_eq!(
        kinds,
        [
            "extend_scalar",
            "extend_union",
            "extend_enum",
            "extend_input",
            "extend_interface",
            "extend_type"
        ]
    );
    // Numbers with exponents (split by the tokenizer at the sign) as input,
    // argument and variable defaults.
    let s = gql("input I { a: Float = 0.5e-3 b: Float = -0.5e-3 c: Float = 1.5E+3 d: Float = 1e10 e: Float = -1.5 f: Int = -0 g: [Float] = [1e-3, -2E+4] }\ntype T { f(x: Float = 0.5e-3, y: Float = -1.5E+3): Int g: Int }\nquery Q($v: Float = -0.5e-3, $w: Float = 1.5E+3) { a }");
    assert_eq!(
        names(&s),
        ["I", "a", "b", "c", "d", "e", "f", "g", "T", "f", "g", "Q"]
    );
    assert_eq!(find(&s, "b").3, "b: Float = -0.5e-3");
    assert_eq!(find(&s, "c").3, "c: Float = 1.5E+3");
    // A sign that does not continue a number is not taken.
    assert!(errors(false, "input I { a: Float = 1e -3 }"));
    assert!(errors(false, "input I { a: Float = 1e- 3 }"));
    assert!(errors(false, "input I { a: Int = 1 -3 }"));
    // Experimental fragment arguments.
    let s = gql("fragment F($n: Int = 1) on T @d { a }");
    assert_eq!(names(&s), ["F"]);
    assert!(errors(false, "fragment F($n: Int) { a }"));
    // A union without members, a directive without arguments.
    let s = gql("union U @d\ndirective @x on QUERY\nunion V");
    assert_eq!(names(&s), ["U", "x", "V"]);
    // Keyword names everywhere.
    let s = gql("type type { type: type query: query } enum enum { enum type } input input { input: input }");
    assert_eq!(
        names(&s),
        ["type", "type", "query", "enum", "enum", "type", "input", "input"]
    );
    // Operations: variables, directives, keyword names.
    let s = gql("query query($a: Int = 1 @d) @e { a } mutation { b } subscription S @x { c }");
    assert_eq!(names(&s), ["query", "S"]);
}

#[test]
fn graphql_errors_give_tokens_only() {
    for src in [
        "type T {",
        "type T { a: Int }}",
        "type T { a: Int ]",
        "type T { a: \"x }",
        "type T { a: Int @d(r: \"x\ny\") }",
        "\"\"\" open\ntype T { a: Int }",
        "type { a: Int }",
        "type T { a Int }",
        "type T { a: }",
        "type T { a: Int = }",
        "type T { 1: Int }",
        "type T implements { a: Int }",
        "type T implements A & { a: Int }",
        "enum E { \"x\" 1 }",
        "union U = | ",
        "union U = A |",
        "scalar",
        "directive @d",
        "directive d on QUERY",
        "extend directive @d on QUERY",
        "extend schema",
        "schema { query }",
        // The spec has no description before a root operation type.
        "schema { \"d\" query: Q }",
        "query Q",
        "fragment F { a }",
        "fragment F on { a }",
        "fragment F of T { a }",
        "\"description\"",
        "\"description\" { a }",
        "Query { a }",
        "MATCH (n:Person) RETURN n",
        "g.V().has('name', 'marko')",
    ] {
        assert!(errors(false, src), "{src}");
    }
    for src in ["", "\u{feff}", "# only a comment\n", "{ a }", "query { a }"] {
        assert!(!errors(false, src), "{src}");
    }
}

#[test]
fn graphql_lookalikes_get_no_symbols() {
    for src in [
        // ISO GQL / Cypher, Gremlin.
        "MATCH (p:Person)-[:KNOWS]->(f)\nWHERE p.name = 'Ann'\nRETURN f\n",
        "g.V().hasLabel('person').out('knows').values('name')\n",
        // Templates.
        "type {{ .Name }} {\n  {{ range .Fields }}{{ .Name }}: {{ .Type }}\n{{ end }}}\n",
        "{{#each types}}type {{name}} { id: ID }{{/each}}\n",
        // JSON introspection saved as `.graphql` and SQL.
        "SELECT * FROM t WHERE a = 1;\n",
    ] {
        let out = run(false, src);
        assert!(out.symbols.is_empty(), "{src}: {:?}", out.symbols);
    }
    // A Handlebars template whose top level is `{{ ... }}` reads as an
    // anonymous query (no symbols, no error).
    assert!(!errors(false, "{{ field }}"));
}

#[test]
fn graphql_bom_crlf_unicode_and_odd_whitespace() {
    let src = "\u{feff}type Ünï {\r\n\u{a0}é: Int\u{3000}\r\n  b\u{2028}:\u{85}String\r}\r\n\"\"\"\r\nä\r\n\"\"\"\renum E {\rA\r}\r";
    let s = gql(src);
    assert_eq!(names(&s), ["Ünï", "é", "b", "E", "A"]);
    assert_eq!(find(&s, "b").3, "b\u{2028}:\u{85}String");
    assert_eq!(names(&gql("type T\r")), ["T"]);
    // A `"..."` string with a CR-only line break is an error.
    assert!(errors(false, "type T { a: Int @d(x: \"a\rb\") }"));
}

#[test]
fn graphql_caps_keep_types() {
    // 16,000 symbols: everything.
    let src: String = (0..1_000)
        .map(|i| {
            let fields: String = (0..10).map(|j| format!("f{i}_{j}: Int ")).collect();
            format!("type T{i} {{ {fields} }}\nenum E{i} {{ A B C D }}\n")
        })
        .collect();
    let s = gql(&src);
    assert_eq!(s.len(), 16_000);
    // 30,000 symbols: every type, then fields in document order.
    let src: String = (0..2_000)
        .map(|i| {
            let fields: String = (0..14).map(|j| format!("f{i}_{j}: Int ")).collect();
            format!("type T{i} {{ {fields} }}\n")
        })
        .collect();
    let s = gql(&format!("{src}query Q {{ a }}\n"));
    assert_eq!(s.len(), MAX_SYMBOLS);
    assert_eq!(s.iter().filter(|x| x.2 == "type").count(), 2_000);
    find(&s, "Q");
    assert!(names(&s).contains(&"f0_0"));
    assert!(!names(&s).contains(&"f1999_13"));
    // Enum values over the cap: a late type survives.
    let values: String = (0..MAX_SYMBOLS + 10).map(|i| format!("V{i} ")).collect();
    let s = gql(&format!("enum E {{ {values} }} type Late {{ a: Int }}"));
    assert_eq!(s.len(), MAX_SYMBOLS);
    find(&s, "Late");
}
#[test]
fn graphql_long_names_are_capped() {
    let long = "a".repeat(MAX_NAME_CHARS + 10);
    let s = gql(&format!("type {long} {{ {long}: Int }}"));
    assert!(s.iter().all(|x| x.0.chars().count() == MAX_NAME_CHARS));
}

// ------------------------------------------------------------------- Both

/// The lexical checks on their own: the grammar would reject most of these
/// inputs anyway, so the checks are tested directly.
#[test]
fn lexical_checks() {
    use crate::core::{brackets_balanced, quote_closed};
    for (text, open, closed) in [
        ("\"abc\"", "\"", true),
        ("\"\"", "\"", true),
        ("\"abc", "\"", false),
        ("\"", "\"", false),
        ("\"a\\\"", "\"", false),
        ("\"a\\\\\"", "\"", true),
        ("\"\"\"a\"\"\"", "\"\"\"", true),
        ("\"\"\"a\\\"\"\"\"", "\"\"\"", true),
        ("\"\"\"a\"\"", "\"\"\"", false),
        ("\"\"\"a\\\"\"\"", "\"\"\"", false),
        ("\"\"\"", "\"\"\"", false),
        ("'x'", "\"", true),
    ] {
        assert_eq!(quote_closed(text, open), closed, "{text}");
    }
    let lex = |proto: bool, src: &str| {
        let opts = if proto {
            PROTO_TOKENIZER
        } else {
            GRAPHQL_TOKENIZER
        };
        let tokens = graph_core::tokenizer::tokenize_with(src, opts);
        let code = graph_core::scan::code_index(&tokens, &[TokenClass::Comment]);
        assert_eq!(
            brackets_balanced(&tokens, &code),
            !src.contains("BAD-BRACKETS"),
            "{src}"
        );
        if proto {
            crate::proto::lexically_ok(&tokens, &code)
        } else {
            crate::graphql::lexically_ok(&tokens, &code)
        }
    };
    for src in ["a { b ( c [ d ] ) } \"s\" /* c */", "", "\"\" 'x'"] {
        assert!(lex(true, src) && lex(false, src), "{src}");
    }
    for src in [
        "a \"open",
        "a \"x\ny\"",
        "a \"x\ry\"",
        "a ) BAD-BRACKETS",
        "( BAD-BRACKETS",
        "{ ] BAD-BRACKETS",
    ] {
        assert!(!lex(true, src) && !lex(false, src), "{src}");
    }
    assert!(!lex(true, "a /* open"));
    assert!(!lex(false, "a \"\"\" open"));
    assert!(lex(false, "a \"\"\" x\ny \"\"\" /* not a comment"));
}

/// Pathological shapes stay linear: >= 1 MB each, well under 5 s.
#[test]
fn pathological_inputs_are_linear() {
    let shapes = [
        "{",
        "}",
        "(",
        ")",
        "[",
        "]",
        "\"",
        "\"\"\"",
        "'",
        "/*",
        "*/",
        "//",
        "#",
        "@",
        ".",
        ";",
        "=",
        "<",
        ">",
        "!",
        "$",
        "|",
        "&",
        "...",
        "message ",
        "message M {",
        "message M { int32 a = 1;",
        "rpc R(A) returns (B);",
        "option (x) = {",
        "enum E {",
        "A = 0;",
        "type T {",
        "a: Int ",
        "@d(",
        "implements A ",
        "query Q {",
        "fragment F on T {",
        "\u{a0}",
        "\r",
        "é",
        "\u{feff}",
    ];
    for shape in shapes {
        let src = shape.repeat(1_048_576 / shape.len() + 1);
        for proto in [true, false] {
            let t = std::time::Instant::now();
            let out = ex(proto).extract(&src);
            let took = t.elapsed();
            assert!(
                took < std::time::Duration::from_secs(5),
                "{shape:?} proto={proto}: {took:?}"
            );
            assert!(out.symbols.len() <= MAX_SYMBOLS);
        }
    }
    // Deep nesting, wide flat files, 100k fields in one message, one 3 MB
    // line.
    let big_message = format!(
        "message M {{ {} }}",
        (0..100_000)
            .map(|i| format!("int32 f{i} = {};\n", i + 1))
            .collect::<String>()
    );
    let big_type = format!(
        "type T {{ {} }}",
        (0..100_000)
            .map(|i| format!("f{i}: Int\n"))
            .collect::<String>()
    );
    let line_proto = "message M { int32 a = 1 [(o) = { k: \"v\" }]; } ".repeat(70_000);
    let line_gql = "type T @d(a: \"b\") { a(x: Int = 1): [T!]! } ".repeat(70_000);
    let deep_proto = format!("{}{}", "message a { ".repeat(300_000), "}".repeat(300_000));
    let deep_gql = format!("query Q {}{}", "{ a ".repeat(300_000), "}".repeat(300_000));
    let unclosed = format!("message M {{ {}", "int32 a = 1; ".repeat(100_000));
    for (proto, src) in [
        (true, big_message),
        (false, big_type),
        (true, line_proto),
        (false, line_gql),
        (true, deep_proto),
        (false, deep_gql),
        (true, unclosed),
    ] {
        let t = std::time::Instant::now();
        let out = ex(proto).extract(&src);
        assert!(t.elapsed() < std::time::Duration::from_secs(5));
        assert!(out.symbols.len() <= MAX_SYMBOLS);
    }
}

#[test]
fn metadata() {
    assert_eq!(ProtoExtractor.language(), "proto");
    assert_eq!(ProtoExtractor.extensions(), ["proto"]);
    assert!(ProtoExtractor.version().starts_with("proto-scan-1+tok"));
    assert_eq!(GraphqlExtractor.language(), "graphql");
    assert_eq!(
        GraphqlExtractor.extensions(),
        ["graphql", "graphqls", "gql"]
    );
    assert!(GraphqlExtractor.version().starts_with("graphql-scan-1+tok"));
    // The cap is a decision (sized above the largest real schemas, about
    // 16,000 symbols), not just a bound: changing it changes what is kept.
    assert_eq!(MAX_SYMBOLS, 20_000);
}

#[test]
fn fixtures_have_no_errors() {
    for (proto, set) in [(true, PROTO_FIXTURES), (false, GRAPHQL_FIXTURES)] {
        for src in set {
            let out = run(proto, src);
            assert!(!out.has_errors);
            assert!(!out.symbols.is_empty());
        }
    }
}

/// Proptest cases: `PROPTEST_CASES` if set, else 512.
fn cases() -> u32 {
    std::env::var("PROPTEST_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(512)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(cases()))]

    /// Any input: exact spans, nested symbols, no panic.
    #[test]
    fn spans_match_source(src in "[a-zA-Z0-9{}()\\[\\]<>;=\"'#/*@$!|&.,:\\- \t\n\ré\u{feff}\u{a0}\u{3000}\u{2028}\u{85}]{0,200}") {
        check(true, &src, &ProtoExtractor.extract(&src));
        check(false, &src, &GraphqlExtractor.extract(&src));
    }

    /// Protobuf statement soup.
    #[test]
    fn proto_soup(parts in proptest::collection::vec(
        "(message M \\{|message é \\{|\\}|enum E \\{|A = 0;|service S \\{|rpc R\\(A\\) returns \\(B\\);|rpc R\\(stream A\\) returns \\(B\\) \\{|oneof o \\{|int32 f = 1;|repeated string g = 2 \\[deprecated = true\\];|map<a, b> m = 3;|optional group G = 4 \\{|extend T \\{|option \\(x\\) = \\{|option y = 1;|reserved 1 to 3;|package a\\.b;|syntax = \"proto3\";|import \"x\";|//c|/\\* c \\*/|/\\*|\"|'|;|\\{|\\(|\\)|\u{a0}|\u{3000}|\u{feff}|\u{2028}|\u{85}|é|\r|\n|\t| )",
        0..40,
    )) {
        let src: String = parts.concat();
        check(true, &src, &ProtoExtractor.extract(&src));
    }

    /// GraphQL definition soup.
    #[test]
    fn graphql_soup(parts in proptest::collection::vec(
        "(type T \\{|type é implements A & B \\{|\\}|a: Int|b\\(x: Int = 1\\): \\[T!\\]!|interface I \\{|input In \\{|enum E \\{|V|union U = A \\| B|scalar S|directive @d on FIELD|schema \\{|query: Q|extend type T|query Q \\{|mutation \\{|fragment F on T \\{|fragment F\\(\\$a: Int = 1\\) on T \\{|extend input I \\{|c: Float = 0\\.5e-3|d: Float = -1\\.5E\\+3|= 1e|-|\\+|\\.\\.\\.F|@d\\(r: \"x\"\\)|\"desc\"|\"\"\"doc\"\"\"|\"\"\"|\"|#c|,|\\{|\\(|\\)|\\$v|\u{a0}|\u{3000}|\u{feff}|\u{2028}|\u{85}|é|\r|\n|\t| )",
        0..40,
    )) {
        let src: String = parts.concat();
        check(false, &src, &GraphqlExtractor.extract(&src));
    }

    /// Every GraphQL number form is one default value.
    #[test]
    fn graphql_numbers_are_values(
        neg in proptest::bool::ANY,
        int in "(0|[1-9][0-9]{0,5})",
        frac in proptest::option::of("[0-9]{1,4}"),
        exp in proptest::option::of("[eE][+-]?[0-9]{1,3}"),
    ) {
        let num = format!(
            "{}{int}{}{}",
            if neg { "-" } else { "" },
            frac.map(|f| format!(".{f}")).unwrap_or_default(),
            exp.unwrap_or_default()
        );
        let src = format!("input I {{ a: Float = {num} b: Int }}\ntype T {{ f(x: Float = {num}): Int }}\nquery Q($v: Float = {num}) {{ a }}");
        let s = gql(&src);
        prop_assert_eq!(names(&s), ["I", "a", "b", "T", "f", "Q"]);
        prop_assert_eq!(&find(&s, "a").3, &format!("a: Float = {num}"));
    }

    /// Fixtures with random noise inserted keep exact spans.
    #[test]
    fn fixture_mutations(which in 0usize..4, at in 0usize..2500, noise in "[{}()\\[\\]<>;=\"'#/*@!|&.\t\n\r\u{feff}\u{a0}é]{0,4}") {
        let (proto, base) = match which {
            0 => (true, LIBRARY),
            1 => (true, LEGACY),
            2 => (false, SCHEMA),
            _ => (false, OPERATIONS),
        };
        let mut src = base.to_string();
        let mut at = at.min(src.len());
        while !src.is_char_boundary(at) { at -= 1; }
        src.insert_str(at, &noise);
        check(proto, &src, &ex(proto).extract(&src));
    }
}
