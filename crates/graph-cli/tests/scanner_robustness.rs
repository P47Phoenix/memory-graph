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
        "\"${",
    ];
    for ex in graph_cli::shipped_extractors() {
        let lang = ex.language().to_string();
        for shape in shapes {
            let took = time_extract(ex.as_ref(), shape.repeat(n));
            assert!(took < Duration::from_secs(5), "{lang} {shape:?}: {took:?}");
        }
    }
}

/// The same bound for what #470 and #471 added, in the languages that read it:
/// Flow types that never end, shell escapes and unclosed `${`, and shell value
/// lists that hold more declarations.
#[test]
fn flow_and_shell_escape_runs_are_linear() {
    let n = 25_000;
    let extractors = graph_cli::shipped_extractors();
    for (lang, shapes) in [
        (
            "javascript",
            &[
                "type a = is ",
                "declare function is(): ",
                "class A<T> extends B<{",
                "const is: ",
                "static ",
                "component A(",
                "opaque type a: ",
                "hook useA(): a |\n",
                "component A() renders a.\n",
                "const a = b => c +\n",
            ][..],
        ),
        (
            "shell",
            &[
                "\\\"",
                "\\${",
                "${",
                "export A=(",
                "export A={export B=$(",
                "a \\\n",
                "\"$(\\\"",
                "\nf() {)",
                "<<'a' ",
                "f() (",
                "export A=$(",
                "readonly A=(",
                "<<''",
                "<<\"\"",
                "cat <<'A'; ",
                "=(export -",
                "<<$'\\''",
                "<<a$'\\''",
                "export -{",
                "{export -",
                "function a do ",
            ][..],
        ),
    ] {
        let ex = extractors.iter().find(|e| e.language() == lang).unwrap();
        for shape in shapes {
            // `@flow`: Flow is read only in files that show it. An open group
            // has the shell scanner match brackets the loose way.
            let sign = if lang == "javascript" {
                "// @flow\n"
            } else {
                "f() { "
            };
            let took = time_extract(ex.as_ref(), format!("{sign}{}(", shape.repeat(n)));
            assert!(took < Duration::from_secs(5), "{lang} {shape:?}: {took:?}");
        }
    }
}

/// The same bound for JavaScript's regexes and nested template literals
/// (#472): 256 KB of `[/` took over 5 s, each `/` reading on to the end of
/// its line. And for interface headers without a body. (300 KB; a shape takes
/// well under a second in debug, tens of seconds before the fix.)
#[test]
fn regex_and_template_runs_are_linear() {
    let extractors = graph_cli::shipped_extractors();
    for lang in ["javascript", "typescript"] {
        let Some(ex) = extractors.iter().find(|e| e.language() == lang) else {
            continue;
        };
        for shape in [
            "[/",
            "/[",
            "[\\/",
            "`${",
            "`${`",
            "`${[/",
            "`${'",
            "`${{",
            "`${\n/[",
            "`${`}`",
            "interface A ",
            "interface A <",
        ] {
            let took = time_extract(ex.as_ref(), shape.repeat(300_000 / shape.len()));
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
        // JavaScript and TypeScript (#472, #475, #476).
        "x = `${`",
        "`}` } `",
        "`${ '`' + /[`}]/ }`",
        "const f = a => b.default",
        "const f = () => [a] as const",
        "function g() {}",
        "class A enum B { default c",
        "export default interface I {",
        "// @flow\ntype A = B.async",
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

/// A way to nest declarations: the opener, and the closer.
type Nest = (&'static str, &'static str);

/// What nests, or might, in each language.
struct Nests {
    language: &'static str,
    ext: &'static str,
    /// Nesting is by indentation: a newline of an opener is followed by the
    /// level's number of spaces.
    layout: bool,
    /// Goes before the nest.
    before: &'static str,
    nests: &'static [Nest],
    /// Openers of `nests` whose extraction is quadratic itself (#469): the
    /// store test nests them less deep.
    slow: &'static [&'static str],
    /// Follows the closed nest, and declares `z` (if anything).
    after: &'static str,
}

const fn nests(
    language: &'static str,
    ext: &'static str,
    nests: &'static [Nest],
    after: &'static str,
) -> Nests {
    Nests {
        language,
        ext,
        layout: false,
        before: "",
        nests,
        slow: &[],
        after,
    }
}

const fn layout(
    language: &'static str,
    ext: &'static str,
    nests: &'static [Nest],
    after: &'static str,
) -> Nests {
    Nests {
        layout: true,
        ..self::nests(language, ext, nests, after)
    }
}

/// Every shipped extractor has an entry here ([`nests_of`] checks it). A new
/// one lists all it can find in another declaration.
#[rustfmt::skip]
const NESTS: &[Nests] = &[
    // Nested deeper than `syn` is let: tokens only (see the test below).
    nests("rust", "rs", &[("mod a { ", "} "), ("fn f() { ", "} ")], ""),
    nests("csharp", "cs", &[("namespace A { ", "} "), ("class A { ", "} "), ("class A { void M() { ", "} } "), ("enum E { A = ", "} ")], "class z {}"),
    nests("javascript", "js", &[("function a() { ", "} "), ("const f = function g() { ", "}; "), ("const f = () => { ", "}; "), ("class A { m() { ", "} } "), ("export component A(a: T) { ", "} "), ("declare module 'm' { ", "} ")], "function z() {}"),
    nests("typescript", "ts", &[("namespace A { ", "} "), ("declare module \"m\" { ", "} "), ("function a() { ", "} "), ("class A { m() { ", "} } "), ("interface A { a: { ", "} } "), ("type A = { a: ", "}; "), ("enum A { B = ", "} "), ("const f = () => { ", "}; ")], "\nfunction z() {}"),
    nests("aspx", "aspx", &[("<div id=\"a\">", "</div>"), ("<asp:Panel runat=\"server\" id=\"a\">", "</asp:Panel>"), ("<form>", "</form>")], "<p id=\"z\"></p>"),
    Nests { before: "<script language=\"C#\" runat=\"server\">", ..nests("aspx", "aspx", &[("class A { ", "} "), ("namespace A { ", "} ")], "</script><p id=\"z\"></p>") },
    nests("html", "html", &[("<div id=\"a\">", "</div>"), ("<form>", "</form>"), ("<template>", "</template>")], "<p id=\"z\"></p>"),
    nests("razor", "razor", &[("<div id=\"a\">", "</div>"), ("<form>", "</form>"), ("@section S { ", "} "), ("@if (x) { ", "} "), ("@functions { class A { ", "} } ")], "<p id=\"z\"></p>"),
    Nests { before: "@code { ", ..nests("razor", "razor", &[("class A { ", "} "), ("void F() { <div id=\"a\">", "</div> } "), ("RenderFragment F() { return @<p id=\"a\">", "</p>; } ")], "} <p id=\"z\"></p>") },
    layout("python", "py", &[("\nclass A:", ""), ("\ndef f():", ""), ("\n@d\nclass A:", "")], "\nz = lambda: 1\n"),
    nests("java", "java", &[("class A { ", "} "), ("interface A { ", "} "), ("enum A { B; ", "} "), ("class A { void m() { ", "} } ")], "class z {}"),
    // `slow`: quadratic in the extractor (#469).
    Nests { slow: &["CREATE FUNCTION f() AS $$ "], ..nests("sql", "sql", &[("CREATE PACKAGE p AS ", "END p; "), ("CREATE PACKAGE BODY p AS PROCEDURE q IS BEGIN ", "END; END p; "), ("CREATE PROCEDURE p AS BEGIN ", "END; "), ("CREATE FUNCTION f() AS $$ ", "$$; ")], "\nGO\nCREATE TABLE z (a int);") },
    nests("shell", "sh", &[("f() { ", "; }; "), ("function f { ", "; }; "), ("export A=$(", ") "), ("if x; then f() { ", "; }; fi; ")], "\nz() { :; }\n"),
    nests("r", "R", &[("f <- function(x) { ", "}; "), ("A <- setRefClass(\"A\", methods = list(f = function() { ", "})); "), ("setMethod(\"a\", \"b\", function(x) { ", "}); ")], "\nz <- function() 1\n"),
    layout("fsharp", "fs", &[("\nmodule A =", ""), ("\ntype A() =\n member x.M() =", ""), ("\nlet f x =", "")], "\nlet z = 1\n"),
    layout("haskell", "hs", &[("\nclass A a where", ""), ("\ninstance A a where", ""), ("\nf x = y where", "")], "\nz = 1\n"),
    nests("elixir", "ex", &[("defmodule A do\n", "\nend\n"), ("defimpl A, for: B do\n", "\nend\n"), ("def f do\n", "\nend\n")], "\ndefmodule z do\nend\n"),
    layout("gdscript", "gd", &[("\nclass A:", ""), ("\nfunc f():", "")], "\nvar z = 1\n"),
    nests("tf", "tf", &[("resource \"a\" \"b\" {\n", "\n}\n"), ("dynamic \"a\" {\n", "\n}\n"), ("a = {\n", "\n}\n")], "\nvariable \"z\" {}\n"),
    nests("hcl", "hcl", &[("resource \"a\" \"b\" {\n", "\n}\n"), ("dynamic \"a\" {\n", "\n}\n"), ("a = {\n", "\n}\n")], "\nvariable \"z\" {}\n"),
    nests("md", "md", &[("# a\n\n", ""), ("###### a\n\n", ""), ("a\n---\n\n", "")], "# z\n"),
    nests("rst", "rst", &[("a\n=\n\n", ""), ("a\n-\n\n", ""), ("=\na\n=\n\n", "")], "z\n=\n"),
    nests("adoc", "adoc", &[("= a\n\n", ""), ("====== a\n\n", "")], "== z\n"),
    nests("css", "css", &[("a { ", "} "), ("@media x { ", "} "), ("@layer a { ", "} ")], "z { --a: 1 }"),
    nests("scss", "scss", &[("a { ", "} "), ("@mixin a { ", "} "), ("@media x { ", "} "), ("&:b { ", "} ")], "z { --a: 1 }"),
    layout("yaml", "yaml", &[("\na:", ""), ("\n- a:", "")], "\nz: 1\n"),
    nests("json", "json", &[("{\"a\": ", "}"), ("[{\"a\": ", "}]")], ""),
    nests("json5", "json5", &[("{a: ", "}"), ("[{a: ", "}]")], ""),
    // A file keeps 5,000 symbols of the languages below, so no `z` after them.
    nests("toml", "toml", &[("[a]\n", ""), ("[[a]]\n", ""), ("a = {b = ", "}\n")], ""),
    nests("ini", "ini", &[("[a]\n", ""), ("a = 1\n", "")], ""),
    nests("xml", "xml", &[("<a id=\"x\">", "</a>"), ("<Target Name=\"x\">", "</Target>")], ""),
    nests("dockerfile", "dockerfile", &[("FROM a AS b\n", ""), ("ARG A=1\n", "")], ""),
    nests("make", "mk", &[("define A\n", "\nendef\n"), ("a: b\n\tc\n", ""), ("ifdef A\n", "\nendif\n")], ""),
    nests("proto", "proto", &[("message A { ", "} "), ("message A { oneof b { ", "} } "), ("message A { optional group B = 1 { ", "} } ")], "message z {}"),
    nests("graphql", "graphql", &[("query A { ", "} "), ("type A { a(b: C = { ", "}): D } ")], ""),
    nests("kotlin", "kt", &[("class A { ", "} "), ("class A { fun f() { ", "} } "), ("companion object { ", "} ")], "\nclass z {}"),
    nests("swift", "swift", &[("class A { ", "} "), ("struct A { func f() { ", "} } "), ("extension A { ", "} ")], "\nclass z {}"),
    nests("dart", "dart", &[("class A { ", "} "), ("enum A { b; ", "} "), ("class A { void f() { ", "} } ")], "\nclass z {}"),
    nests("ruby", "rb", &[("module A\n", "\nend\n"), ("class << self; ", "end; "), ("A = Class.new do\n", "\nend\n"), ("def f\n", "\nend\n")], "\nmodule z; end\ndef z; end\n"),
    nests("lua", "lua", &[("function f() ", " end "), ("local f = function() ", " end "), ("a = { ", "} "), ("local a = { f = function() ", " end } ")], "\nfunction z() end\n"),
    nests("perl", "pl", &[("package A { ", "} "), ("sub f { ", "} "), ("package A { sub f { ", "} } ")], "\nsub z { }\n"),
    Nests { before: "<?php\n", ..nests("php", "php", &[("class A { ", "} "), ("function f() { ", "} "), ("class A { function f() { ", "} } "), ("$a = new class { function f() { ", "} }; ")], "\nclass z { }\n") },
    nests("groovy", "groovy", &[("class A { ", "} "), ("enum A { B; ", "} "), ("class A { def f() { ", "} } ")], "\nclass z { }\n"),
    nests("gradle", "gradle", &[("class A { ", "} "), ("task a { ", "} "), ("tasks.register('a') { ", "} ")], "\nclass z { }\n"),
    nests("powershell", "ps1", &[("function f { ", "} "), ("class A { m() { ", "} } "), ("configuration A { ", "} ")], "\nfunction z { }\n"),
    nests("vb", "vb", &[("Class A\n", "\nEnd Class\n"), ("Namespace A\n", "\nEnd Namespace\n"), ("Class A\nSub F()\n", "\nEnd Sub\nEnd Class\n")], "\nClass z\nEnd Class\n"),
    nests("objc", "m", &[("struct A { ", "}; "), ("typedef struct A { ", "} B; "), ("@interface A\n", "\n@end\n"), ("@implementation A\n- (void)m { ", "}\n@end\n")], "\nvoid z(void) { }\n"),
    nests("zig", "zig", &[("const A = struct { ", "}; "), ("fn G(comptime T: type) type { return struct { ", "}; } "), ("a: struct { ", "}, "), ("const A = struct { fn f() void { ", "} }; ")], "\nconst z = 1;\n"),
    nests("zon", "zon", &[(".{ .a = ", "}"), (".{ .{ .a = ", "} }")], ""),
    layout("nim", "nim", &[("\ntype A = object", ""), ("\nproc f() =", ""), ("\nwhen x:", ""), ("\ntype\n A = object\n  a:", "")], "\nproc z() = discard\n"),
    nests("julia", "jl", &[("module A\n", "\nend\n"), ("struct A\n", "\nend\n"), ("@m baremodule A\n", "\nend\n"), ("function f()\n", "\nend\n")], "\nz(x) = 1\n"),
    nests("erlang", "erl", &[("-record(r, {a = fun() -> begin ", " end end}).\n"), ("-record(r, {a, b}).\n", ""), ("-ifdef(A).\n", "-endif.\n")], "z() -> ok.\n"),
    nests("clojure", "clj", &[("(do (defrecord R [a] P (m [x] 1)) ", ")"), ("(deftype T [a] P (m [x] ", "))"), ("(ns a ", ")")], "\n(def z 1)\n"),
    nests("edn", "edn", &[("{:a ", "}"), ("[{:a ", "}]")], ""),
    nests("ocaml", "ml", &[("module M = struct ", "end "), ("module F (X : S) = struct ", "end "), ("module M = struct include struct ", "end end "), ("module M = G(struct ", "end) "), ("class c = object method m = object ", "end end ")], "\nlet z = 1\n"),
    nests("ocaml", "mli", &[("module type M = sig ", "end ")], "\nval z : t\n"),
    nests("c", "c", &[("struct A { ", "}; "), ("typedef struct A { ", "} B; "), ("union A { ", "}; ")], "\nvoid z(void) { }\n"),
    nests("cpp", "cpp", &[("namespace a { ", "} "), ("class A { ", "}; "), ("class A { void f() { ", "} }; ")], "\nvoid z() { }\n"),
    Nests { before: "package a\n", ..nests("go", "go", &[("func f() { ", "}\n"), ("type A struct { a struct { ", "} }\n"), ("type (", ")\n")], "\nfunc z() {}\n") },
    nests("scala", "scala", &[("object A { ", "} "), ("package a { ", "} "), ("class A { def f = { ", "} } ")], "\nobject z { }\n"),
    layout("scala", "scala", &[("\nobject A:", ""), ("\nclass A:", "")], "\nobject z:\n"),
    nests("cobol", "cob", &[("       IDENTIFICATION DIVISION.\n       PROGRAM-ID. A.\n", "       END PROGRAM A.\n"), ("       PROGRAM-ID. A.\n", "       END PROGRAM A.\n"), ("       A SECTION.\n", "")], "       PROGRAM-ID. z.\n"),
    Nests { before: "**FREE\n", ..nests("rpg", "rpgle", &[("dcl-proc a;\n", "end-proc;\n"), ("dcl-ds a;\n", "end-ds;\n"), ("begsr a;\n", "endsr;\n")], "dcl-s z int(10);\n") },
    nests("asm", "asm", &[("a PROC\n", "a ENDP\n"), ("a MACRO\n", "ENDM\n"), ("a SEGMENT\n", "a ENDS\n"), ("a STRUCT\n", "a ENDS\n"), (".macro a\n", ".endm\n"), ("struc a\n", "endstruc\n")], "z:\n nop\n"),
];

/// How deep the symbols of a language nest at most, in [`NESTS`].
fn deepest(language: &str) -> usize {
    match language {
        // Tokens only past its limit, which has a test of its own.
        "rust" => 0,
        "make" => 1,
        "adoc" | "clojure" | "dockerfile" | "erlang" | "go" | "graphql" | "haskell" | "ini"
        | "md" | "nim" | "rpg" | "sql" | "toml" => 2,
        "edn" | "json" | "json5" | "rst" | "yaml" | "zon" => 3,
        "xml" => 10,
        "proto" => 32,
        "asm" | "aspx" | "cobol" | "cpp" | "fsharp" | "gradle" | "groovy" | "html"
        | "javascript" | "julia" | "kotlin" | "lua" | "ocaml" | "perl" | "php" | "python" | "r"
        | "razor" | "ruby" | "scala" | "shell" | "swift" | "typescript" => 64,
        "css" | "dart" | "elixir" | "gdscript" | "hcl" | "scss" | "tf" | "vb" => 65,
        "c" | "objc" | "powershell" | "zig" => 128,
        "csharp" => 256,
        "java" => 257,
        other => panic!("how deep do the symbols of {other} nest at most?"),
    }
}

impl Nests {
    /// `n` nests, each of `pattern` in turn, and what follows them.
    fn source(&self, pattern: &[Nest], n: usize) -> String {
        let mut src = self.before.to_string();
        let mut level = 0;
        let nest: Vec<Nest> = pattern.iter().copied().cycle().take(n).collect();
        for (open, _) in &nest {
            if self.layout {
                src.push_str(&open.replace('\n', &format!("\n{}", " ".repeat(level))));
                level += 1 + open.matches("\n ").count();
            } else {
                src.push_str(open);
            }
        }
        if self.layout {
            src.push_str(&format!("\n{}pass", " ".repeat(level)));
        }
        for (_, close) in nest.iter().rev() {
            src.push_str(close);
        }
        src + self.after
    }
}

/// Every shipped extractor with an entry of [`NESTS`].
fn nests_of(
    extractors: &[Box<dyn graph_core::Extractor>],
) -> Vec<(&dyn graph_core::Extractor, &'static Nests)> {
    let mut out = Vec::new();
    for ex in extractors {
        let before = out.len();
        let entries = NESTS.iter().filter(|n| n.language == ex.language());
        out.extend(entries.map(|n| (&**ex, n)));
        assert!(
            out.len() > before,
            "no entry of NESTS for {}",
            ex.language()
        );
    }
    out
}

/// How deep `symbols` nest.
fn depth(symbols: &[graph_core::SymbolDecl]) -> usize {
    let mut spans: Vec<_> = symbols
        .iter()
        .map(|s| (s.span.start, std::cmp::Reverse(s.span.end)))
        .collect();
    spans.sort_unstable();
    let mut open: Vec<u32> = Vec::new();
    let mut deepest = 0;
    for (start, std::cmp::Reverse(end)) in spans {
        while open.last().is_some_and(|&e| e <= start) {
            open.pop();
        }
        open.push(end);
        deepest = deepest.max(open.len());
    }
    deepest
}

/// No extractor nests symbols without a limit (#463), whatever is nested in
/// what: each construct alone, and every two in turn. The limit is exact, so
/// that a change of it is a decision (and a new extractor version).
#[test]
fn symbols_nest_to_a_limit_in_every_extractor() {
    let extractors = graph_cli::shipped_extractors();
    let mut found = std::collections::BTreeMap::new();
    for (ex, nests) in nests_of(&extractors) {
        for a in nests.nests {
            for b in nests.nests {
                // Twice as deep as the highest limit.
                let src = nests.source(&[*a, *b], 520);
                let d = depth(&ex.extract(&src).symbols);
                let most = found.entry(ex.language()).or_insert((d, a, b));
                if d > most.0 {
                    *most = (d, a, b);
                }
            }
        }
    }
    for (language, (d, a, b)) in found {
        assert_eq!(d, deepest(language), "{language}: {a:?} and {b:?}");
    }
}

/// Deep nests through the real store (#461, #463): its work for a token
/// grows with the depth of the token, so with no limit on the depth 40,000
/// nested TypeScript namespaces took 6 s in release (and blocked the other
/// writers of a server). What follows a nest is still found, and not in it.
#[test]
fn deep_nests_are_linear_through_the_store() {
    let next = std::sync::atomic::AtomicUsize::new(0);
    let work = || {
        let extractors = graph_cli::shipped_extractors();
        let all = nests_of(&extractors);
        while let Some((ex, nests)) =
            all.get(next.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
        {
            index_deep_nests(*ex, nests);
        }
    };
    // 201 nests.
    std::thread::scope(|s| {
        for _ in 0..4 {
            s.spawn(work);
        }
    });
}

/// Indexes a file of each of `nests` alone, and finds what follows it.
fn index_deep_nests(ex: &dyn graph_core::Extractor, nests: &Nests) {
    let language = ex.language();
    // Indentation makes the source grow with the square of the depth.
    let n = if nests.layout { 1_000 } else { 10_000 };
    let dir = tempfile::tempdir().expect("tempdir");
    let store =
        graph_store::open_store(&dir.path().join("g.redb"), graph_cli::shipped_extractors())
            .expect("open store");
    for (i, nest) in nests.nests.iter().enumerate() {
        let n = if nests.slow.contains(&nest.0) {
            2_000
        } else {
            n
        };
        let src = nests.source(&[*nest], n);
        // What makes it linear; the time below is too coarse to tell each
        // extractor without a limit.
        let found = depth(&ex.extract(&src).symbols);
        assert!(
            found <= deepest(language),
            "{language} {nest:?}: {found} deep"
        );
        let start = std::time::Instant::now();
        let (repo, path) = (format!("r{i}"), format!("a.{}", nests.ext));
        let stats = store
            .index_bytes("o", &repo, &path, src.as_bytes(), Some(language))
            .expect("index");
        let took = start.elapsed();
        if language != "rust" {
            assert_eq!(stats.span_warning, None, "{language} {nest:?}");
        }
        assert!(
            took < Duration::from_secs(20),
            "{language} {nest:?}: {took:?}"
        );
        if nests.after.is_empty() {
            continue;
        }
        let hits = store
            .search_symbols(&graph_store::SymbolQuery {
                repo: Some(repo),
                ..graph_store::SymbolQuery::new("z")
            })
            .expect("search");
        let z = hits.iter().rfind(|h| h.name == "z");
        let z = z.unwrap_or_else(|| panic!("{language} {nest:?}: no z"));
        // In nothing, or in the one module of the file.
        let within = z.qualified.matches("::").count();
        assert!(within <= 1, "{language} {nest:?}: {}", z.qualified);
    }
}

/// Rust is parsed by `syn`, which recurses: nested deeper than its limit a
/// file is tokens only (#245), so that limit is also the one of its symbols.
#[cfg(feature = "lang-rust")]
#[test]
fn rust_symbols_nest_as_deep_as_syn_is_let() {
    use graph_core::Extractor;
    let nest = |n: usize| {
        let src = format!("{}{}fn z() {{}}", "mod a { ".repeat(n), "} ".repeat(n));
        graph_lang_rust::RustExtractor.extract_noted(&src)
    };
    let max = graph_lang_rust::MAX_NESTING_DEPTH;
    let (deepest, note) = nest(max);
    assert_eq!((depth(&deepest.symbols), note), (max, None));
    let (deeper, note) = nest(max + 1);
    assert!(deeper.symbols.is_empty() && note.is_some());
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

/// The same for JavaScript with Flow (#470) and shell with escapes (#471),
/// whose tokens are read from a copy of the source.
#[test]
fn generated_flow_and_shell_files_pass_the_span_validation() {
    #[rustfmt::skip]
    let flow = [
        "type A = ", "\nexport type B<+T: {a: C} = D> = ", "\nopaque type E: F = ", "\ndeclare opaque type G;", "\ninterface H extends I<{a: T}> {", "\ndeclare module 'm' {", "\ndeclare class J$K<T> {",
        "\ndeclare function f(a: T): U;", "\ndeclare export default function g<T>(", "\nfunction h<T>(a: T, b?: U = 1): ", "\nasync function* k(", "\ncomponent L(a: T) renders M {", "\nhook useN(a: T): U {", "\nclass O<T> extends P<{| a: T |}> {",
        "\n  static async m<T>(a: T): U {", "\n  +p: T = ", "\n  get q(): T {", "\n  #r: T;", "\nconst s = (a: T): ", "\nconst t: T = async <T>(a) => ", "\nconst u = function (a): ", " => ", "{| a: T |}", "?T", "Array<", "$ReadOnly<", "React$Node",
        "boolean %checks", "(x) => implies x is T", "typeof a.b", "'c'", " | ", " & ", "import type { V } from 'v';", "import typeof W from 'w';", "(x: any)", "/type X = '/", "`a ${b}`", "`", "// type Y = 'z\n", "/* : T */", "<p>it's</p>",
        "{", "{", "}", "}", "}", "(", ")", "[", "]", "<", ">", ":", ";", ";", ",", "=", "\n", "\n", " ", "\u{e9}", "\u{a0}", "\u{feff}", "\r\n",
    ];
    #[rustfmt::skip]
    let shell = [
        "\nf() {", "\nfunction g {", "\nfunction h-i::j() (", "\nexport A=1 ", "\nreadonly B=(", "\ndeclare -rx C=$(", "D=\\\"x ", "\\\"", "\\\"", "\\'", "\\`", "\\\\", "\\\n", "\\\r\n", "\\ ", "\\ #", "\\#", "\\$k", "\\${", "\\{", "\\}", "\\(", "\\)", "\\;", "\\|", "\\\u{e9}", "\\",
        "\"", "\"", "'", "'", "`", "$'\\''", "$\"\\\"\"", "\"$(a \"\\\"\")\"", "\"$(", "${l}", "${m#\\}}", "${n:-\n", "${n#*{", "${n:-'}'}", "\"${n:-\"}\"}\"", "${(s:\":)n}", "${ ", "$((1<<o))", "<<EOF\n", "<<\\EOF\n", "<<-'EOF'\n", "\nEOF\n", "\n\tEOF\n", "<<E-F\n", "<<E\"-\"F\n", "<<''\n", "\nE-F\n", "\nfunction r s t {", "\n(a|b) export E=4", " a) ", "# p\\\"\n",
        "\ncase $q in ", "\n  \\)|{) ", ";;", " esac", "if x; then ", " fi", "{", "}", "\n}", "\n}", "(", ")", ";", "&&", " | ", "\n", "\n", " ", " ", "\u{e9}", "\u{a0}", "\u{feff}", "\r\n",
    ];
    for (ext, lang, pieces, after) in [
        ("js", "javascript", &flow[..], "\nfunction z() {}\n"),
        ("sh", "shell", &shell[..], "\nz() { :; }\n"),
    ] {
        let mut files = generated(0x470, 6000, 30, pieces, after);
        if lang == "javascript" {
            // Flow is read only in files that show it.
            for f in files.iter_mut().step_by(2) {
                f.insert_str(0, "// @flow\n");
            }
        }
        let symbols = index_generated(&files, ext, lang);
        // An unclosed quote hides the rest of many shell files.
        assert!(symbols > files.len() / 2, "{lang}: {symbols}");
    }
}
