//! Scanner robustness across every shipped extractor (#133): long
//! unbalanced delimiter runs stay linear (closers are found with
//! `graph_core::scan::close_table`, not one `matching_close` scan per
//! opener), and nothing overflows the indexer's 2 MB stack.
use std::time::{Duration, Instant};

fn time_extract(ex: &dyn graph_core::Extractor, src: String) -> Duration {
    std::thread::scope(|s| {
        std::thread::Builder::new()
            .stack_size(2 << 20)
            .spawn_scoped(s, move || {
                let start = Instant::now();
                ex.extract(&src);
                start.elapsed()
            })
            .unwrap()
            .join()
            .unwrap()
    })
}

/// Rust nested too deep for `syn` (#245) is stored tokens only with a
/// warning, on a 2 MiB thread, instead of overflowing the stack. The shapes
/// are what crashed a release build on a 2 MiB thread: the Peano numerals
/// of rustc's `tests/ui/parser/survive-peano-lesson-queue.rs` (2005 nested
/// calls, synthesized here), and long prefix-operator, binary-operator and
/// method chains.
#[test]
fn rust_nested_too_deep_is_stored_tokens_only_with_a_warning() {
    let n = 100_000;
    let peano = format!(
        "fn two() -> u64 {{ {}0{} }}\n",
        "S(".repeat(2005),
        ")".repeat(2005)
    );
    let shapes = [
        ("peano.rs", peano),
        (
            "not.rs",
            format!("fn f() -> bool {{ {}true }}\n", "!".repeat(n)),
        ),
        (
            "plus.rs",
            format!("fn f() -> u32 {{ {} }}\n", vec!["1"; n].join(" + ")),
        ),
        ("calls.rs", format!("fn f() {{ x{}; }}\n", ".a()".repeat(n))),
    ];
    let dir = tempfile::tempdir().expect("tempdir");
    let store =
        graph_store::open_store(&dir.path().join("g.redb"), graph_cli::shipped_extractors())
            .expect("open store");
    let rust = graph_cli::shipped_extractors()
        .into_iter()
        .find(|e| e.language() == "rust")
        .expect("the rust extractor")
        .version();
    std::thread::scope(|s| {
        std::thread::Builder::new()
            .stack_size(2 << 20)
            .spawn_scoped(s, || {
                for (path, src) in &shapes {
                    let st = store
                        .index_bytes("o", "r", path, src.as_bytes(), None)
                        .expect("index");
                    assert_eq!((st.language.as_str(), st.symbols), ("rust", 0), "{path}");
                    assert!(st.tokens > 0, "{path}");
                    let w = st.span_warning.as_deref().expect("a warning");
                    assert!(
                        w.contains(&rust) && w.contains("skipped parsing"),
                        "{path}: {w}"
                    );
                }
                // Ordinary Rust next to them still gets its symbols.
                let st = store
                    .index_bytes("o", "r", "ok.rs", b"fn ok() {}", None)
                    .expect("index");
                assert_eq!((st.symbols, st.span_warning), (1, None));
            })
            .expect("spawn")
            .join()
            .expect("no stack overflow")
    });
}

/// The shapes QA found past the pre-scan (#245): keyword-led, postfix,
/// type and closure nesting that overflowed a 16 MiB thread (the first six)
/// or a 2 MiB one (the rest). The sizes are fixed literals so they do not
/// move with the extractor's limits. On a 2 MiB thread, each must index
/// without a crash and either keep its symbols or carry a warning.
#[test]
fn rust_nesting_past_the_pre_scan_never_overflows() {
    let e = |body: String| format!("fn f() {{ loop {{ {body}; }} }}\n");
    let shapes = [
        ("break.rs", e(format!("{}1", "break ".repeat(5_000)))),
        ("return.rs", e(format!("{}1", "return ".repeat(20_000)))),
        (
            "fntype.rs",
            format!("type T = {}u8;\n", "fn() -> ".repeat(5_000)),
        ),
        ("as.rs", e(format!("x{}", " as u8".repeat(100_000)))),
        ("index.rs", e(format!("x{}", "[0]".repeat(100_000)))),
        (
            "elseif.rs",
            e(format!("if a {{}} {}", "else if a {} ".repeat(1_000_000))),
        ),
        ("closure.rs", e(format!("{}1", "|a| ".repeat(511)))),
        (
            "refs.rs",
            format!("type T<'a> = {}u8;\n", "&'a ".repeat(1_000)),
        ),
        (
            "elseif2.rs",
            e(format!("if a {{}} {}", "else if a {} ".repeat(50_000))),
        ),
        ("return2.rs", e(format!("{}1", "return ".repeat(5_000)))),
    ];
    let dir = tempfile::tempdir().expect("tempdir");
    let store =
        graph_store::open_store(&dir.path().join("g.redb"), graph_cli::shipped_extractors())
            .expect("open store");
    std::thread::scope(|s| {
        std::thread::Builder::new()
            .stack_size(2 << 20)
            .spawn_scoped(s, || {
                for (path, src) in &shapes {
                    let st = store
                        .index_bytes("o", "r", path, src.as_bytes(), None)
                        .expect("index");
                    assert!(st.tokens > 0, "{path}");
                    assert!(
                        st.symbols > 0 || st.span_warning.is_some(),
                        "{path}: no symbols and no warning: {st:?}"
                    );
                }
            })
            .expect("spawn")
            .join()
            .expect("no stack overflow")
    });
}

/// 200k unbalanced openers. Linear scanners take well under a second here
/// even in debug; the quadratic path took tens of seconds at half this size
/// in release, so a generous bound separates the two without being flaky on
/// a loaded CI runner. (A doubling-ratio check was tried and was too noisy.)
#[test]
fn unbalanced_delimiter_runs_are_linear() {
    let n = 200_000;
    for ex in graph_cli::shipped_extractors() {
        for open in ["(", "[", "{"] {
            let took = time_extract(ex.as_ref(), open.repeat(n));
            let lang = ex.language();
            assert!(took < Duration::from_secs(20), "{lang} {open}: {took:?}");
        }
    }
}

/// Long runs of other openers that never close, each repeated 25k times
/// (#142, #146): keyword blocks (`keyword_close_table`), generic lists and
/// type aliases (`NestedEnds`, `TypeEnds`), and declarations with no
/// terminator that made the C-family scanners resynchronize one token at a
/// time, each resync scanning to the end of the file. Before the fix these
/// took minutes in release (Elixir `def f do` x 40k: 99.5 s; TypeScript
/// `type a = (` x 40k: 65.7 s; C# `<div>` x 40k: 23 s); linear scanners
/// take milliseconds per shape even in debug. Every extractor gets every
/// shape, so a quadratic path in any of them shows up here too.
///
/// Why an absolute bound at 25k rather than a doubling ratio: the ratio
/// check was tried for #133 and was too noisy on shared runners. At 25k a
/// linear shape takes ~0.1 s in debug, while the quadratic ones above take
/// 4-40 s at 25k even in release, so the 5 s bound separates them widely
/// and the whole test stays short in CI's debug run.
#[test]
fn unclosed_keyword_and_declaration_runs_are_linear() {
    let n = 25_000;
    let shapes = [
        "def f do\n",
        "class A ",
        "class A extends B<",
        "abstract class A ",
        "if x; then\n",
        "function f() {\n",
        "type a = (",
        "type a = <",
        "type a<",
        "template <",
        "a<",
        "x = ",
        "struct a {} ",
        "<div>",
        "\"",
        "`",
        "/*",
        "if ",
        "case ",
        "<%",
        "\"\\(",
        "fun f(",
        "class func ",
    ];
    for ex in graph_cli::shipped_extractors() {
        let lang = ex.language().to_string();
        for shape in shapes {
            let took = time_extract(ex.as_ref(), shape.repeat(n));
            assert!(took < Duration::from_secs(5), "{lang} {shape:?}: {took:?}");
        }
    }
}

/// A Rust file whose one top-level item is just under the parse stack cap
/// (#254): `syn` gets a dedicated thread of nearly `MAX_PARSE_STACK`, and the
/// `break` chain (the deepest shape per token measured, `stack.rs`) makes the
/// parse touch as much of it as any input can. `salt` varies the names so
/// two files differ. Sized for the build the test runs in (the debug cap is
/// smaller than release's).
#[cfg(feature = "lang-rust")]
fn near_cap_rust_source(salt: usize) -> String {
    use graph_lang_rust::{MAX_PARSE_STACK, STACK_BASE, STACK_PER_TOKEN};
    let cap = (MAX_PARSE_STACK - STACK_BASE) / STACK_PER_TOKEN;
    // `fn fN ( ) { loop { <breaks> 1 ; } }` is 12 tokens besides the breaks.
    let breaks = cap - 12 - 16;
    format!(
        "fn f{salt}() {{ loop {{ {}1; }} }}\n",
        "break ".repeat(breaks)
    )
}

/// Run the CLI's `index --json --stats` and return its summary.
#[cfg(feature = "lang-rust")]
fn index_stats(db: &std::path::Path, dir: &std::path::Path, extra: &[&str]) -> serde_json::Value {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_memory-graph"))
        .arg("--db")
        .arg(db)
        .args(["index", "--org", "o", "--repo", "r", "--json", "--stats"])
        .args(extra)
        .arg(dir)
        .output()
        .expect("run memory-graph");
    assert!(
        out.status.success(),
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("stdout is JSON")
}

/// Two near-cap files indexed in parallel under `--memory 1GiB` (#254):
/// each parse reserves the stack it may touch from the ingest budget before
/// it starts its thread, so the reserved parse stacks plus every other
/// budgeted byte never exceed the 1 GiB (the second file waits for the
/// first), and both files still get their symbols.
#[cfg(feature = "lang-rust")]
#[test]
fn parse_stack_reservations_stay_within_memory_budget() {
    let d = tempfile::tempdir().expect("tempdir");
    let src = d.path().join("src");
    std::fs::create_dir(&src).unwrap();
    for i in 0..2 {
        std::fs::write(src.join(format!("near{i}.rs")), near_cap_rust_source(i)).unwrap();
    }
    let sum = index_stats(
        &d.path().join("g.redb"),
        &src,
        &["--memory", "1GiB", "--jobs", "2"],
    );
    let stats = &sum["stats"];
    let cap = stats["memory_budget"].as_u64().unwrap();
    let peak = stats["peak_in_flight"].as_u64().unwrap();
    let scratch = stats["memory"]["scratch_peak"].as_u64().unwrap();
    assert_eq!(cap, 1 << 30, "{sum}");
    assert!(peak <= cap, "peak {peak} > budget {cap}: {sum}");
    // One stack of nearly 2 GiB / 3 was reserved, never both at once.
    let one = (graph_lang_rust::MAX_PARSE_STACK / 3) as u64;
    assert!(
        scratch > one / 2 && scratch <= one,
        "scratch peak {scratch}: {sum}"
    );
    assert_eq!(sum["files"], 2, "{sum}");
    assert_eq!(sum["symbols"], 2, "both parsed: {sum}");
}

/// The store does not depend on the budget or the jobs (#254): a run
/// that reserves near-cap parse stacks under a small `--memory` with one
/// job answers every query like one under a large `--memory` with four.
#[cfg(feature = "lang-rust")]
#[test]
fn parse_stack_budget_does_not_change_the_store() {
    let d = tempfile::tempdir().expect("tempdir");
    let src = d.path().join("src");
    std::fs::create_dir(&src).unwrap();
    for i in 0..2 {
        std::fs::write(src.join(format!("near{i}.rs")), near_cap_rust_source(i)).unwrap();
    }
    std::fs::write(src.join("ok.rs"), "fn ok() {}\nstruct S;\n").unwrap();
    let small = d.path().join("small.redb");
    let large = d.path().join("large.redb");
    index_stats(&small, &src, &["--memory", "1MiB", "--jobs", "1"]);
    index_stats(&large, &src, &["--memory", "4GiB", "--jobs", "4"]);
    let a = graph_store::open_store(&small, graph_cli::shipped_extractors()).expect("open");
    let b = graph_store::open_store(&large, graph_cli::shipped_extractors()).expect("open");
    graph_store::conformance::run_differential(&*a, &*b);
}

/// No shipped extractor panics on line-shaped soup of markup, adornments,
/// quotes, braces and Unicode whitespace (NBSP, U+3000, BOM), and every
/// token is the exact source text it spans (#429: an rst title indented
/// with NBSP once split a character). Deterministic (xorshift), so a
/// failure reproduces.
#[test]
fn line_soup_never_panics_and_tokens_are_exact() {
    let pieces = [
        "# h",
        "## h ##",
        "===",
        "=====",
        "---",
        "~~~~",
        "^^^^",
        "```",
        "\"\"\"\"\"",
        "'''''",
        "`x`",
        "\"q",
        "/*",
        "*/",
        "{",
        "}",
        "(",
        ")",
        "#{",
        "$v:",
        "--x:",
        "@media",
        ".. _t:",
        "== s",
        "----",
        "<!--",
        "-->",
        "\u{feff}",
        "\u{a0}",
        "\u{3000}",
        "é",
        "\u{a0}éa",
        "ifdef::x[]",
        "[[a]]",
        ".T",
        "\\",
        "url(",
        "\t",
        " ",
        "a",
        "",
        // Structured frames: titles indented with Unicode whitespace between
        // adornments (the rst panic), setext and two-line titles.
        "=====\n\u{a0}éa\n=====",
        "\"\"\"\"\"\n\u{3000}é\n\"\"\"\"\"",
        "\u{a0}é\n=====",
        "Tïtle\n-----",
        "`é` x\n~~~~~",
        // Config and data (#432): YAML, JSON, TOML and INI structure.
        "- ",
        "  - k: ",
        "k: ",
        "\"k\": ",
        "'k': ",
        ": ",
        "? ",
        "|-",
        ">2",
        "...",
        "&a ",
        "*a",
        "!!str ",
        "%YAML",
        "[t]",
        "[[t]]",
        "k = ",
        "=",
        ";",
        "[",
        "]",
        ",",
        "'",
        "'''",
        "\u{a0}k: v",
        "k:\n\t- x",
        "{\"k\": [1, {\"m\": 2}],}",
        // XML, Dockerfile and Makefile (#435).
        "<a id=\"x\">",
        "</a>",
        "<b name='é'/>",
        "<Project>",
        "<PropertyGroup>",
        "<P>1</P>",
        "<I Include=\"z\"/>",
        "<![CDATA[",
        "]]>",
        "<?xml?>",
        "<!DOCTYPE r [",
        "]>",
        "&amp;",
        "<",
        ">",
        "FROM a AS b",
        "ARG x=1",
        "ENV k v",
        "RUN <<EOF",
        "EOF",
        "# escape=`",
        "`",
        "t: d",
        "\techo $@",
        "v := $(x:.c=.o)",
        "define d",
        "endef",
        "ifeq (a,b)",
        "endif",
        ".RECIPEPREFIX = >",
        // Protobuf and GraphQL (#438).
        "message M {",
        "enum E {",
        "A = 0;",
        "rpc R(A) returns (B);",
        "service S {",
        "option (x) = {",
        "map<a,b> m = 1;",
        "oneof o {",
        "extend T {",
        "repeated group G = 1 {",
        "package a.b;",
        "type T {",
        "a(x: Int = 1): [T!]!",
        "implements A & B",
        "union U = A | B",
        "@d(",
        "$v",
        "!",
        "|",
        "&",
        "...",
        "\"\"\"",
        "query Q {",
        "fragment F on T {",
        // Kotlin, Swift and Dart (#440).
        "\"${",
        "${ \"}\" }",
        "\\(",
        "\"\\(\")\")",
        "#\"",
        "\"#",
        "#/",
        "/#",
        "r'",
        "'${",
        "/* /*",
        "`a b`",
        "'\"'",
        "#if X",
        "#endif",
        "fun interface I {",
        "class func f()",
        "companion object {",
        "factory A.b() =>",
        "extension on T {",
        "extension A.B {",
        "data class D(val a: Int)",
        "fun A.b() = 1",
        "case a, b(Int)",
        "_$x",
        // Ruby, Lua and Perl (#446).
        "def ",
        "def self.",
        "end",
        "class << self",
        "<<~EOS",
        "EOS",
        "%w[",
        "%q(",
        "#{",
        "=begin",
        "=end",
        "__END__",
        "?a",
        ":sym",
        "@iv",
        "Struct.new(:a) do",
        "function M.f(",
        "function M:g(",
        "local function f(",
        "local t = {",
        "[==[",
        "]==]",
        "--[[",
        "]]",
        "--",
        "repeat",
        "until",
        "package A;",
        "package B {",
        "sub f {",
        "sub A::g($$) {",
        "use constant {",
        "our $v",
        "q{",
        "qw(",
        "s{a}{b}",
        "tr/a/b/",
        "m!x!",
        "<<\"EOF\"",
        "EOF",
        "=head1 X",
        "=cut",
        "$'",
        "$#",
        "$$",
        "Foo'Bar",
        "format F =",
        "-s $f",
        // PHP, Groovy and PowerShell (#447).
        "<?php",
        "<?=",
        "?>",
        "<?php namespace A\\B;",
        "namespace C {",
        "final class A extends B {",
        "enum E: int {",
        "case A = 1;",
        "public function __construct(private int $x) {",
        "abstract protected function f(): ?A;",
        "public static ?int $p = 1, $q;",
        "const X = 1, Y = 2;",
        "define('Z', 1);",
        "return new class {",
        "#[Attr]",
        "\"{$a['k']} ${b}",
        "<<<EOT",
        "<<<'RAW'",
        "EOT;",
        "__halt_compiler();",
        "use T { f as g; }",
        "class A { def x = \"${ \"${ /}/ }\" }\" }",
        "def s = $/ ${ \"}\" } /$ /$",
        "x = \"${ ''' }\"",
        "x = \"\"\"${ \"\"\" }",
        "task task task(",
        "task('a', type: ",
        "tasks.register(tasks.register(",
        "def t = tasks.create(name: ",
        "enum E { A(, B { , E( }",
        "@A(@B(@C( class",
        "class A<T extends B<T class C {",
        "def \"spec ${\"(",
        "static <T> <U> T f(",
        "x = a / b /* / $/ /$ '''",
        "package package a..b.",
        "interface I { default void f() throws , { } }",
        "\"\\\r\n'\\\n/\\/",
        "trait T { abstract def (a, b) = }",
        "function Get-Thing {",
        "function global:Set-Thing($a) {",
        "filter f { $_ }",
        "class C : Base {",
        "[int] $x = 5",
        "hidden static [void] M() {",
        "C() : base(1) {",
        "enum E { A; B = 2 }",
        "\"text $( \"inner $(",
        "@\"",
        "\"@",
        "@'",
        "'@",
        "<# block",
        "#>",
        "# comment }",
        "${braced name}",
        "${unclosed",
        "`{ `\" `'",
        "--% rest { \"",
        "$( @( [",
        "} ) ]",
        "\u{201c}smart\u{201d} \u{2018}quotes\u{2019}",
        "workflow W { configuration K {",
        // Razor, Visual Basic and Objective-C (#449).
        "@{ <p id='a'>",
        "@if (x) { <b> } else {",
        "@section S { <i>",
        "@code { int A; void F() { <p>@(",
        "@*",
        "*@",
        "@:text }",
        "@onclick=\"F\"",
        "@page \"/a\"\n",
        "@inject A b\n",
        "$@\"{",
        "\"\"\" raw",
        "x = @<li id='b'>",
        "Class A : Inherits B",
        "End Class\n",
        "Public Sub F() Handles x.Y\n",
        "End Sub\n",
        "Property P As X = <a><%= 1 %></a>\n",
        "Dim x = Sub() y, z = Function(",
        "#If X Then\n",
        "#If False Then\n",
        "#Else\n",
        "#End If\n",
        "#1/1/2026#",
        "Enum E\n",
        "REM it's \"\n",
        "[End] = $\"{",
        "#import <a.h>\n",
        "@interface A (B) <C>\n",
        "@implementation A {",
        "@end\n",
        "- (void)a:(int)b c:(id)d {",
        "+ (id)e;\n",
        "@property (copy) void (^f)(int), *g;",
        "typedef NS_ENUM(int, H) { I,",
        "@\"s\\\"",
        "R\"(",
        "1'0",
        "@protocol P;",
        // Zig, Nim and Julia (#456).
        "const A = struct {\n",
        "pub fn F(T: type) type { return struct {",
        "a: enum { b, c },",
        "error{X} || Y;",
        "\\\\ multi \"line\n",
        "@\"a b\"",
        "test \"t\" {",
        "blk: { break :blk 1; }",
        ".{ .a = 1 }",
        "type A* = ref object of B\n",
        "  case k*: K of x: y: int\n",
        "proc `+`*(a: A): int =\n",
        "when x: let a = 1; let b = 2\n",
        "#[ a #[ b",
        "]#",
        "##[",
        "]##",
        "fmt\"{x}\\\"",
        "1'u8",
        "{.pragma.}",
        "tuple[a, b: int]",
        "module M\n",
        "function Base.:+(a, b)\n",
        "f(x)::T where {T} = ",
        "a[end]'",
        "[x for x in y if ",
        "@inline ",
        "@enum E a b = 1\n",
        "\"$(f(\"",
        "#= a",
        "=#",
        "mutable struct S\n",
        ":end",
        "\u{2207}f!",
        "\u{2028}",
        "\u{85}",
        // Erlang, Clojure and OCaml (#461).
        "-define(A(X), case X of).\n",
        "-record(r, {a = 1 :: b(), c}).\n",
        "-spec f(a) -> b.\n",
        "f('a b', $\") ->",
        "-ifdef(T).\n",
        "?M(x)",
        "<<\"a\", 1:8>>",
        "~b\"x\"",
        "\"\"\"\n",
        "$\\",
        "(ns a.b\n",
        "(defn f [x]",
        "(defmethod m :k [",
        "^{:a 1}",
        "#?(:clj ",
        "#_ ",
        "\\( ",
        "#\"[\"",
        "(s/def ::a",
        "{:a {:b [1]}}",
        "module M = struct\n",
        "module type S = sig\n",
        "let rec f x = ",
        "let ( + ) a b =",
        "type t = A of { b : int } |",
        "| B of 'a",
        "class c = object (s)\n",
        "method m = ",
        "external e : a -> b",
        "let%test _ = ",
        "{id|\"|}",
        "|id}",
        "(* \"*)\" ",
        "*)",
        "x'",
        "'\"'",
        "[@@a]",
        "[%%b ",
        "struct let a = 1 end",
    ];
    let mut state = 0x9e37_79b9_7f4a_7c15u64;
    let mut next = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    let extractors = graph_cli::shipped_extractors();
    for _ in 0..400 {
        let mut src = String::new();
        for _ in 0..(next() % 40) {
            for _ in 0..(next() % 3 + 1) {
                src.push_str(pieces[(next() % pieces.len() as u64) as usize]);
            }
            src.push_str(if next() % 5 == 0 { "\r\n" } else { "\n" });
        }
        for ex in &extractors {
            let out = ex.extract(&src);
            let lang = ex.language();
            for sym in &out.symbols {
                let sp = &sym.span;
                let (a, b) = (sp.start as usize, sp.end as usize);
                assert!(
                    a <= b && src.get(a..b).is_some(),
                    "{lang}: symbol {sp:?} in {src:?}"
                );
                assert_eq!(
                    line_col(&src, a),
                    (sp.start_line, sp.start_col),
                    "{lang}: {src:?}"
                );
                assert_eq!(
                    line_col(&src, b),
                    (sp.end_line, sp.end_col),
                    "{lang}: {src:?}"
                );
                for other in &out.symbols {
                    let o = &other.span;
                    let disjoint = sp.end <= o.start || o.end <= sp.start;
                    let nested = (sp.start <= o.start && o.end <= sp.end)
                        || (o.start <= sp.start && sp.end <= o.end);
                    assert!(disjoint || nested, "{lang}: {sp:?} {o:?} in {src:?}");
                }
            }
            for t in &out.tokens {
                assert_eq!(
                    src.get(t.span.start as usize..t.span.end as usize),
                    Some(t.text.as_str()),
                    "{}: {src:?}",
                    ex.language()
                );
            }
        }
    }
}

/// Line and column (1-based, Unicode scalars, BOM not counted) of byte `at`.
fn line_col(src: &str, at: usize) -> (u32, u32) {
    let (mut line, mut col) = (1, 1);
    for c in src[..at].chars() {
        if c == '\n' {
            line += 1;
            col = 1;
        } else if c != '\u{feff}' {
            col += 1;
        }
    }
    (line, col)
}

/// `n` files of up to `most` random pieces each, every one
/// followed by `after`; fixed seed.
fn generated(seed: u64, n: usize, most: usize, pieces: &[&str], after: &str) -> Vec<String> {
    let mut seed = seed;
    let mut next = |n: usize| {
        // xorshift64
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed >> 16) as usize % n
    };
    (0..n)
        .map(|_| {
            let n = 1 + next(most);
            let mut src: String = (0..n).map(|_| pieces[next(pieces.len())]).collect();
            src.push_str(after);
            src
        })
        .collect()
}

/// Indexes `files` through the store, each as language `lang` by its
/// extension, requires that every one passes the span validation, and
/// returns the number of symbols.
fn index_generated(files: &[String], ext: &str, lang: &str) -> usize {
    let dir = tempfile::tempdir().expect("tempdir");
    let store =
        graph_store::open_store(&dir.path().join("g.redb"), graph_cli::shipped_extractors())
            .expect("open store");
    let names: Vec<String> = (0..files.len()).map(|i| format!("{i}.{ext}")).collect();
    let batch: Vec<graph_store::BatchFile<'_>> = files
        .iter()
        .zip(&names)
        .map(|(src, path)| graph_store::BatchFile {
            path,
            bytes: src.as_bytes(),
            language: None,
            origin: None,
            encoding: None,
            strict_encoding: false,
        })
        .collect();
    let stats = store
        .index_batch("o", "r", &batch, Default::default())
        .expect("index");
    let mut symbols = 0;
    for (st, src) in stats.into_iter().zip(files) {
        let st = st.unwrap_or_else(|e| panic!("{e}: {src:?}"));
        assert_eq!(st.language, lang);
        assert_eq!(st.span_warning, None, "{src:?}");
        symbols += st.symbols;
    }
    symbols
}

/// The deepest nests the Erlang, Clojure, EDN and OCaml extractors can emit,
/// through the real store (#461): its work for a symbol grows with the depth
/// of the symbol, so without a cap on the depth 40k nested OCaml modules took
/// 10 s in release (and blocked the other writers of a server), minutes in
/// debug. What follows a nest is still found.
#[test]
fn deep_nests_are_linear_through_the_store() {
    let n = 40_000;
    let nest = |open: &str, middle: &str, close: &str, after: &str| {
        format!("{}{middle}{}{after}", open.repeat(n), close.repeat(n))
    };
    let z = "\nlet z = 1\n";
    #[rustfmt::skip]
    let files = [
        ("ocaml", "ml", nest("module M = struct ", "let a = 1 ", "end ", z)),
        ("ocaml", "ml", nest("module F (X : S) = struct ", "type t = A ", "end ", z)),
        ("ocaml", "ml", nest("module M = struct include struct ", "", "end end ", z)),
        ("ocaml", "ml", nest("module M = G(struct ", "", "end) ", z)),
        ("ocaml", "mli", nest("module type M = sig ", "val a : t ", "end ", "\nval z : t\n")),
        ("ocaml", "ml", nest("class c = object method m = object ", "", "end end ", z)),
        ("clojure", "clj", nest("(do (defrecord R [a] P (m [x] 1)) ", "", ")", "\n(def z 1)\n")),
        ("clojure", "clj", nest("(deftype T [a] P (m [x] ", "1", "))", "\n(def z 1)\n")),
        ("edn", "edn", nest("{:a ", "1", "}", "")),
        ("erlang", "erl", nest("-record(r, {a = fun() -> begin ", "a", " end end}).\n", "z() -> ok.\n")),
        ("erlang", "erl", format!("-module(m).\n{}", nest("-record(r, {a, b}).\n", "", "", "z() -> ok.\n"))),
    ];
    for (lang, ext, src) in files {
        let shape = src[..src.len().min(40)].to_string();
        let start = std::time::Instant::now();
        let symbols = index_generated(&[src], ext, lang);
        let took = start.elapsed();
        assert!(symbols > 0, "{lang} {shape:?}");
        assert!(took < Duration::from_secs(20), "{lang} {shape:?}: {took:?}");
    }
}

/// Every Razor file the extractor reads passes the store's span validation
/// (#449): a directive that ended inside a token cost the file all its
/// symbols. Generated files, mostly directive lines; fixed seed.
#[test]
fn generated_razor_files_pass_the_span_validation() {
    #[rustfmt::skip]
    let pieces = [
        "\n", "\n", "\n", " ", " ", "\r\n", "@page ", "@model ", "@using ", "@inject ",
        "\n@page ", "\n@model ", "\n@using ", "\n@inject ", "\n@attribute ", "\n@inherits ",
        "A", "b", "List<", ">", ",", ";", "=", "(", ")", "[", "]", "{", "}",
        "\"", "\"", "'", "'\"'", "'\\''", "\\\"", "`", "//", "/* k */", "/*", "*/", "$\"", "$\"{", "@\"", "\"\"\"",
        "\"/a\\\"//b\"", "\"x // y\"", "\"a`b\"", "@*", "*@", "@code {", "@functions {", "int c;", "void F() {",
        "@section S {", "@if (x) {", "@{", "<p id=\"z\">", "</p>", "<p @onclick=\"", "<b ", "<Title>", "</Title>",
        "<title>", "</TITLE>", "<SCRIPT id=\"s\">", "</script>", "<br>", "\u{e9}", "\u{a0}", "\u{feff}",
    ];
    let mut files = vec![
        "@page \"/a\\\"//b\"\n<p id=\"z\"></p>\n".to_string(),
        "@inject A b '\"' \"x // y\"\n<p id=\"z\"></p>\n".to_string(),
    ];
    files.extend(generated(0x449, 6000, 24, &pieces, "\n<p id=\"z\"></p>\n"));
    let symbols = index_generated(&files, "cshtml", "razor");
    assert!(symbols > files.len(), "{symbols}");
}

/// The same for Zig, Nim and Julia (#456), whose declarations end where the
/// token list says.
#[test]
fn generated_zig_nim_and_julia_files_pass_the_span_validation() {
    #[rustfmt::skip]
    let zig = [
        "const A = ", "pub const B: T = ", "var c", "fn f(", "fn f() void {", "pub fn G(T: type) type {", "return ",
        "struct {", "extern struct {", "enum(u8) {", "union(enum) {", "error{", "opaque {", "a: u8", "b", " = 1", ", ", ", ",
        ";", ";", ";\n", "\n", "\n", "\n    ", " ", "{", "}", "}", "};", "(", ")", "[", "]", "|| E", "if (x) ", "else ",
        "switch (x) {", ".a => ", "blk: {", "break :blk ", "comptime ", "extern \"c\" ", "test \"t\" {", "test {", "@\"q r\"",
        "@import(\"x\")", "'\"'", "'\\''", "\"a\\\"//\"", "\\\\ \"x\n", "// \"c\n", "/// d'\n", "0..n", ".{ .x = 1 }", "\u{e9}", "\u{a0}", "\u{feff}", "\r\n",
    ];
    #[rustfmt::skip]
    let nim = [
        "type\n", "type A = ", "\n  B* = ", "object\n", "ref object of C", "enum ", "tuple[", "concept x\n", "distinct int",
        "\n    a*, b: int", "\n    case k: K", "\n    of x: ", "\n    else: ", "\n    when y: ", "\n    c = 1, d", "proc f*(x: A) = ",
        "\nproc `+`(a, b: A): A =\n", "\nmethod m(", "\nfunc g[T]", "\niterator i", "\ntemplate t", "const ", "\nlet x = 1; ", "var\n", "\n  v, w*: int",
        "\nwhen z: ", "\nelse:\n", "\nblock:\n", "\ntask u, ", "\n", "\n", "\n  ", "\n  ", " ", ", ", ":", "=", ";", "(", ")", "[", "]", "{.", ".}", "`", "`q`",
        "\"a\\\"#\"", "r\"\\\"", "fmt\"{a}\"\"\"", "\"\"\"\"x\"#\n\"\"\"", "'\"'", "1'u8", "0..n", "# \"c\n", "#[ \" #[ ]# ]#", "##[ x ]##", "\u{e9}", "\u{a0}", "\u{feff}", "\r\n",
    ];
    #[rustfmt::skip]
    let julia = [
        "\nmodule M\n", "\nfunction f(x)", "\nfunction Base.:+(", "\nf(x) = ", "\n(f::F)(x) = ", "\nf(x)::T where T = ", "\nmacro m(x)", "\nstruct S{T} <: A\n",
        "\nmutable struct R\n", "\n  a::Int", "\n  b", "\nabstract type A end", "\nprimitive type P 8 end", "\nconst c = ", "\nconst d, e", "\n@enum E a b = 1 ", "\n@enum E begin\n",
        "\n@inline ", "\nBase.@kwdef ", "\n@testset \"x\" begin\n", "\nif x\n", "\nelse\n", "\nlet y = 1\n", " do z\n", " begin ", "quote ", "\nend\n", "\nend\n", " end ", " end", "a[end]", "a[",
        "[x for x in y if z]", "(", ")", "]", ", ", ";", "\n", "\n", " ", " + ", "=", "::T", "x'", "'a'", "'\"'", "\"s$(f(\"b\", 'c'))\"", "\"\"\"\n\"d\"\n\"\"\"", "r\"\\\"$(\"i", "`c $x`",
        "# \"c\n", "#= \" #= =# =#", ":end", ":(x)", "v!", "\u{2207}", "\u{2218}", "2x",
        "\u{2202}end", "v!end", "\u{2207}end\n", "end\u{2032}", "\n@a\n", "\n@a :b ", "\n@a(x)\n", "\ntype isa T\n", "\ntype in ", "\ntype A\n", "\ntype ", "\nglobal f(x) = ", "\nglobal function g",
        "\nconst V{T} = ", "\nconst \u{2245} = ", "\nfunction @main(a)", "\n@main(a) = ", "typegroup\n", "\n@variables ", "\nM.@variables begin\n", "\u{e9}", "\u{a0}", "\u{feff}", "\r\n",
    ];
    for (ext, lang, pieces, after) in [
        ("zig", "zig", &zig[..], "\npub const z = 1;\n"),
        ("nim", "nim", &nim[..], "\nproc z() = discard\n"),
        ("jl", "julia", &julia[..], "\nz(x) = 1\n"),
    ] {
        let files = generated(0x456, 6000, 30, pieces, after);
        let symbols = index_generated(&files, ext, lang);
        assert!(symbols > files.len(), "{lang}: {symbols}");
    }
}

/// The same for Erlang, Clojure, EDN and OCaml (#461).
#[test]
fn generated_erlang_clojure_and_ocaml_files_pass_the_span_validation() {
    #[rustfmt::skip]
    let erlang = [
        "-module(m).\n", "-behaviour(b).\n", "-export([f/1]).\n", "-define(A, ", "-define(B(X), case X of", "-record(r, {", "a = 1 :: b()", "'q r' = #r{a = 2}", "-type t() :: ",
        "-opaque o(A) :: ", "-callback c(x) -> y", "-spec f(a) -> b.\n", "-spec f(a, b) -> c;", "-doc \"d\".\n", "-ifdef(X).\n", "-else.\n", "-endif.\n", "f(X) ->", "f(X, Y) when X > 1.5 ->", "\nf() -> ok",
        "'g h'(", "'g'(X) ->", "?M(x)", "?MODULE", ";\n", ";\n", ".\n", ".\n", ".\n", ".", "..", "...", ",", ", ", "(", ")", "[", "]", "{", "}", "<<", ">>", "||", "fun ", "fun f/1", "case X of ", " end", "a@b",
        "$\"", "$'", "$\\\\", "$\\s", "$ ", "\"a\\\"%\"", "\"\"\"\n \"x\n \"\"\"", "~b\"x\"", "~S(\\)", "'it\\'s'", "% 'c\n", "%% \"d\n", "16#ff", "1.0e-3", "1.", " ", "\n", "\u{e9}", "\u{a0}", "\u{feff}", "\r\n",
    ];
    #[rustfmt::skip]
    let clojure = [
        "(ns a.b)", "\n(def x ", "\n(def ^:private y ", "\n(defn f [a] ", "\n(defn- g ([] ", "\n(defmacro m ", "\n(defmulti u ", "\n(defmethod u :k [", "\n(defmethod u [:a #{b}] ",
        "\n(defprotocol P ", "\n(defrecord R [a ^:b c] ", "\n(deftype T ", "\n(extend-type T ", "\n(extend-protocol P nil ", "(area [this] ", "\n(s/def ::x ", "\n(defstate st ", "\n(rum/defc w < [", "\n(deftest t ",
        "\n(do ", "\n(let [a 1] ", "\n(when-not b ", "\n(comment ", "#?(:clj ", "#?@(:cljs [", "#_", "#_ #_ ", "^", "^{:a 1} ", "^String ", "'", "`", "~", "~@", "@", "#", "#'", "#(", "#{", "#:a{", "#inst ",
        "(", "(", ")", ")", ")", "[", "]", "{", "}", ":k ", "::a/b ", "a/b ", "/ ", "+ ", "x' ", "->x ", "1/2 ", "2r01 ", "\\a ", "\\( ", "\\\" ", "\\newline ", "\"a\\\"(\" ", "#\"[\\\"(]\" ", "; c \"\n", "#! d\n", ",", " ", "\n", "\u{e9}", "\u{a0}", "\u{feff}", "\r\n",
    ];
    #[rustfmt::skip]
    let edn = [
        ":a ", ":b/c ", "{", "{", "{:x ", "}", "}", "[", "]", "#{", "(", ")", "sym ", "\"s\\\"\" ", "1 ", "nil ", "#inst \"2020\" ", "#_ ", "#_{:y 1} ", "#a/b {", "\\c ", "; d }\n", ",", "\n", "^:m ", "\u{e9} ", "\u{a0}", "\u{feff}", "\r\n",
    ];
    #[rustfmt::skip]
    let ocaml = [
        "\nlet x = ", "\nlet f a = ", "\nlet rec g = function ", "\nlet a, (b, _) = ", "\nlet ( + ) a = ", "\nlet () = ", "let y = 1 in ", "\nand z = ", "\nlet%test \"t\" = ", "\nlet[@a] w = ",
        "\ntype t = ", "\ntype 'a u = { ", "\ntype v += ", "A of int", "| B of { a : int }", "| C", "mutable a : < m : int; ..>; ", "\nmodule M = ", "\nmodule F (X : S) = ", "\nmodule type S = ", "\nmodule _ : ", "struct ", "sig ", " end", " end", " end\n",
        "\nexception E of ", "\nexternal e : a -> b = \"c\"", "\nval v : a -> b", "\ninclude ", "\nopen M", "\nclass c = ", "\nclass type d = ", "object (self) ", "method m = ", "method virtual n : ", "val mutable i = ", "inherit j ",
        "begin ", "match x with ", "fun x -> ", "(module ", "with type t = u ", ";;", ";", "; ", "(", ")", "[", "]", "{", "}", "[|", "|]", "[@@a]", "[@b ", "[%%c ", "[%d]", "%lwt ", "=", ":", ".", "..", "|", ">", "`T ", "'a ", "'a'", "'\"'", "'\\''", "x' ",
        "\"a\\\"(*\"", "{|\"|}", "{i|(*|i}", "(* \" *) \" *)", "(* '\"' (* *) *)", "1.", "1.e-3", "#if A\n", "#endif\n", "true ", "1 ", " ", "\n", "\u{e9}", "\u{a0}", "\u{feff}", "\r\n",
    ];
    for (ext, lang, pieces, after) in [
        ("erl", "erlang", &erlang[..], ".\nz() -> ok.\n"),
        ("clj", "clojure", &clojure[..], "\n(def z 1)\n"),
        ("edn", "edn", &edn[..], "\n"),
        ("ml", "ocaml", &ocaml[..], "\nlet z = 1\n"),
    ] {
        let files = generated(0x461, 6000, 30, pieces, after);
        let symbols = index_generated(&files, ext, lang);
        // Few generated EDN files have a root map that closes.
        let least = if lang == "edn" { 100 } else { files.len() };
        assert!(symbols > least, "{lang}: {symbols}");
    }
}
