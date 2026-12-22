use super::*;
use graph_core::{Span, SymbolKind, TokenClass};
use proptest::prelude::*;

/// (name, kind, lang_kind, source text of the span)
type S = (String, SymbolKind, String, String);

const SHAPES: &str = include_str!("../tests/fixtures/Shapes.psm1");

fn run(src: &str) -> Extraction {
    let out = PowerShellExtractor.extract(src);
    check(src, &out);
    out
}

fn syms(src: &str) -> Vec<S> {
    let out = run(src);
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

fn names(s: &[S]) -> Vec<&str> {
    s.iter().map(|x| x.0.as_str()).collect()
}

fn find<'a>(s: &'a [S], name: &str) -> &'a S {
    s.iter()
        .find(|x| x.0 == name)
        .unwrap_or_else(|| panic!("{name} not in {:?}", names(s)))
}

fn triples(s: &[S]) -> Vec<(&str, SymbolKind, &str)> {
    s.iter()
        .map(|x| (x.0.as_str(), x.1, x.2.as_str()))
        .collect()
}

fn errors(src: &str) -> bool {
    run(src).has_errors
}

/// Names of the symbols of `src`, in order.
fn n(src: &str) -> Vec<String> {
    syms(src).into_iter().map(|x| x.0).collect()
}

fn of_class(src: &str, class: TokenClass) -> Vec<String> {
    run(src)
        .tokens
        .iter()
        .filter(|t| t.class == class)
        .map(|t| t.text.clone())
        .collect()
}

fn literals(src: &str) -> Vec<String> {
    of_class(src, TokenClass::Literal)
}

fn comments(src: &str) -> Vec<String> {
    of_class(src, TokenClass::Comment)
}

fn idents(src: &str) -> Vec<String> {
    of_class(src, TokenClass::Identifier)
}

fn texts(src: &str) -> Vec<String> {
    run(src).tokens.iter().map(|t| t.text.clone()).collect()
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
fn nesting(spans: &[Span]) -> Vec<usize> {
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
/// every character but whitespace; the tokens are exactly the lexer's
/// (keywords aside); symbols in order, nested or disjoint, no token
/// crossing a symbol boundary, lang_kinds from the closed set.
fn check(src: &str, ex: &Extraction) {
    let lc = line_cols(src);
    let (plain, error) = lex::tokenize(src);
    assert_eq!(error, ex.has_errors);
    assert_eq!(plain.len(), ex.tokens.len(), "{src:?}");
    for (a, b) in plain.iter().zip(&ex.tokens) {
        assert_eq!((&a.text, a.span), (&b.text, b.span));
        if a.class != b.class {
            assert!(
                a.class == TokenClass::Identifier && b.class == TokenClass::Keyword,
                "{a:?} became {b:?}"
            );
        }
    }
    let mut prev_end = 0;
    for t in &ex.tokens {
        let (a, b) = (t.span.start as usize, t.span.end as usize);
        assert!(a >= prev_end && a < b, "tokens overlap at {a} in {src:?}");
        assert!(
            src[prev_end..a]
                .chars()
                .all(|c| c.is_whitespace() || c == '\u{feff}'),
            "{src:?}"
        );
        prev_end = b;
        assert_eq!(src.get(a..b), Some(t.text.as_str()), "{src:?}");
        assert_eq!(lc[a], (t.span.start_line, t.span.start_col));
        assert_eq!(lc[b], (t.span.end_line, t.span.end_col));
        let first = t.text.chars().next().unwrap();
        let last = t.text.chars().next_back().unwrap();
        assert!(
            !first.is_whitespace() && !last.is_whitespace(),
            "{t:?} starts or ends with whitespace in {src:?}"
        );
    }
    assert!(src[prev_end..]
        .chars()
        .all(|c| c.is_whitespace() || c == '\u{feff}'));
    if ex.has_errors {
        assert!(ex.symbols.is_empty());
    }
    let spans: Vec<Span> = ex.symbols.iter().map(|s| s.span).collect();
    let depth = nesting(&spans);
    let crosses = |x: u32| {
        let k = ex.tokens.partition_point(|t| t.span.end <= x);
        ex.tokens.get(k).is_some_and(|t| t.span.start < x)
    };
    let mut last_start = 0;
    for (s, d) in ex.symbols.iter().zip(depth) {
        let sp = &s.span;
        let (a, b) = (sp.start as usize, sp.end as usize);
        assert!(a < b && src.get(a..b).is_some(), "{sp:?} in {src:?}");
        assert!(sp.start >= last_start, "symbols out of order in {src:?}");
        last_start = sp.start;
        assert_eq!(lc[a], (sp.start_line, sp.start_col));
        assert_eq!(lc[b], (sp.end_line, sp.end_col));
        assert!(!s.name.is_empty());
        assert_eq!(s.name.trim(), s.name);
        let lk = s.lang_kind.as_deref().unwrap_or_default();
        assert!(LANG_KINDS.contains(&lk), "lang_kind {lk:?} not in the set");
        assert!(
            !crosses(sp.start) && !crosses(sp.end),
            "a token crosses {s:?} in {src:?}"
        );
        assert!(d <= 2 * MAX_DEPTH + 2, "{s:?} at depth {d}");
        assert!(s.owner.is_none());
        // Every declaration with a body ends at its `}`.
        if !matches!(lk, "property" | "enum_member") {
            assert!(src[a..b].ends_with('}'), "{s:?} in {src:?}");
        }
    }
}

#[test]
fn fixture() {
    let s = syms(SHAPES);
    use SymbolKind::*;
    assert_eq!(
        triples(&s),
        [
            ("Color", Type, "enum"),
            ("Red", Constant, "enum_member"),
            ("Green", Constant, "enum_member"),
            ("Blue", Constant, "enum_member"),
            ("Alpha", Constant, "enum_member"),
            ("Sides", Type, "enum"),
            ("None", Constant, "enum_member"),
            ("Left", Constant, "enum_member"),
            ("Shape", Type, "class"),
            ("Name", Variable, "property"),
            ("Sides", Variable, "property"),
            ("Count", Variable, "property"),
            ("Tags", Variable, "property"),
            ("Shape", Method, "constructor"),
            ("Shape", Method, "constructor"),
            ("Area", Method, "method"),
            ("ToString", Method, "method"),
            ("Parse", Method, "method"),
            ("Reset", Method, "method"),
            ("Circle", Type, "class"),
            ("Radius", Variable, "property"),
            ("Circle", Method, "constructor"),
            ("Area", Method, "method"),
            ("Get-Area", Function, "function"),
            ("New-Circle", Function, "function"),
            ("Assert-Positive", Function, "function"),
            ("Select-Round", Function, "filter"),
            ("Reset-Shapes", Function, "function"),
            ("Invoke-Batch", Function, "workflow"),
            ("WebServer", Function, "configuration"),
        ]
    );
    assert_eq!(find(&s, "Green").3, "Green = 2");
    assert_eq!(find(&s, "Blue").3, "Blue");
    assert_eq!(find(&s, "Alpha").3, "Alpha = 8");
    assert_eq!(find(&s, "Name").3, "[string] $Name");
    assert_eq!(find(&s, "Count").3, "static [int] $Count = 0");
    assert!(find(&s, "Tags").3.starts_with("[ValidateNotNull()]"));
    assert!(find(&s, "Tags").3.ends_with("Kind = 'shape'\n    }"));
    assert_eq!(
        find(&s, "ToString").3,
        "[string] ToString() {\n        return \"$($this.Name): $($this.Area()) }\"\n    }"
    );
    assert!(find(&s, "Parse").3.starts_with("static [Shape] Parse("));
    assert_eq!(
        find(&s, "Reset").3,
        "hidden [void] Reset() { $this.Sides = 0 }"
    );
    assert!(find(&s, "Get-Area").3.ends_with("$Shape.Area()\n    }\n}"));
    assert!(find(&s, "Reset-Shapes")
        .3
        .starts_with("function global:Reset-Shapes {"));
    assert!(find(&s, "Reset-Shapes").3.ends_with("# reset }\n}"));
    assert_eq!(
        find(&s, "Select-Round").3,
        "filter Select-Round { if ($_ -is [Circle]) { $_ } }"
    );
    assert!(find(&s, "WebServer").3.ends_with("}\n    }\n}"));
    let circle = s.iter().filter(|x| x.0 == "Circle").collect::<Vec<_>>();
    assert!(circle[1]
        .3
        .starts_with("Circle([double] $radius) : base('circle', 0) {"));
}

#[test]
fn functions() {
    use SymbolKind::*;
    let src = "function Get-Thing { 1 }\nFunction Set-Thing($a, $b) { 2 }\nFILTER f { $_ }\nfunction Test.Dotted { }\nfunction a1-b2_c {}\nfunction _private {}\n";
    let s = syms(src);
    assert_eq!(
        triples(&s),
        [
            ("Get-Thing", Function, "function"),
            ("Set-Thing", Function, "function"),
            ("f", Function, "filter"),
            ("Test.Dotted", Function, "function"),
            ("a1-b2_c", Function, "function"),
            ("_private", Function, "function"),
        ]
    );
    assert_eq!(find(&s, "Get-Thing").3, "function Get-Thing { 1 }");
    assert_eq!(find(&s, "Set-Thing").3, "Function Set-Thing($a, $b) { 2 }");
    assert_eq!(find(&s, "f").3, "FILTER f { $_ }");
    // A name is a run of adjacent tokens: wildcard characters are legal
    // in one (Pester's Mock.Tests.ps1 has `function f[f]f`).
    assert_eq!(
        n("function f[f]f { }\nfunction cd.. { }\nfunction Test? { }\nfunction 7z { }\n"),
        ["f[f]f", "cd..", "Test?", "7z"]
    );
    // A backtick escape in a name is not read: no symbol, no error.
    assert!(n("function xy`u{2195}($p) { $p }\n").is_empty());
}

#[test]
fn scope_prefixes_are_not_part_of_the_name() {
    let src = "function global:Foo-Bar {}\nfunction Script:baz {}\nfunction private:p {}\nfunction local:l {}\nfunction other:x {}\nfunction global: {}\n";
    assert_eq!(n(src), ["Foo-Bar", "baz", "p", "l", "other:x", "global:"]);
}

#[test]
fn not_functions() {
    // A variable, member, parameter, drive, hashtable key or a word in the
    // middle of a statement declares nothing.
    let src = "$function = 1\n$x.function\nGet-Command -Function foo { }\nGet-Item function:foo { }\n@{ function = 1; filter = 2; class = 3; enum = 4 }\nWrite-Host the function foo { }\n$function:prompt = { 'x' }\nfunction\nfoo { }\nfunction $x { }\nfunction 'x' { }\nfunction foo\nfunction foo; { }\n";
    assert!(n(src).is_empty(), "{:?}", n(src));
    // A whole variable is no name.
    assert!(n("function $_ { }\nfunction ${x} { }\nclass $_ { }\nenum ${e} { A }\n").is_empty());
    assert_eq!(n("class C { $_() { } ${m}() { } }"), ["C"]);
    // An escaped `;` ends no statement.
    assert!(n("Write-Host a`; function x { }\n").is_empty());
    // The parts of a name are adjacent.
    assert!(n("function a - b { }\nfunction c .d { }\n").is_empty());
    // A backtick continues the line, so `-Filter x {` is no statement.
    assert!(n("Get-Thing `\n  filter x { }\n").is_empty());
    assert_eq!(n("Get-Thing\nfilter x { }\n"), ["x"]);
}

#[test]
fn nested_functions_and_blocks() {
    let src = "function Outer {\n  begin { function InBegin { } }\n  process { if ($x) { function InIf { } } }\n}\nDescribe 'x' {\n  function Helper { }\n  It 'y' { function Deep { } }\n}\n$sb = { function InBlock { } }\n";
    let s = syms(src);
    assert_eq!(
        names(&s),
        ["Outer", "InBegin", "InIf", "Helper", "Deep", "InBlock"]
    );
    assert!(find(&s, "Outer").3.ends_with("} }\n}"));
}

#[test]
fn classes() {
    use SymbolKind::*;
    let src = "class A { }\nclass B : A, System.IDisposable {\n  [void] Dispose() { }\n}\nclass C : System.Collections.Generic.List[string] { $x }\nCLASS D\n{\n  D() { }\n  d([int]$a) : base($a) { }\n  [int] Add([int]$a, [int]$b) { return $a + $b }\n}\n";
    let s = syms(src);
    assert_eq!(
        triples(&s),
        [
            ("A", Type, "class"),
            ("B", Type, "class"),
            ("Dispose", Method, "method"),
            ("C", Type, "class"),
            ("x", Variable, "property"),
            ("D", Type, "class"),
            ("D", Method, "constructor"),
            ("d", Method, "constructor"),
            ("Add", Method, "method"),
        ]
    );
    assert_eq!(find(&s, "A").3, "class A { }");
    assert_eq!(find(&s, "Dispose").3, "[void] Dispose() { }");
    assert_eq!(
        find(&s, "Add").3,
        "[int] Add([int]$a, [int]$b) { return $a + $b }"
    );
    assert_eq!(find(&s, "d").3, "d([int]$a) : base($a) { }");
}

#[test]
fn properties() {
    let src = "class P {\n  $Plain\n  [int] $Typed = 5; [string] $Second\n  hidden static [string[]] $Arr = @(\n    'a',\n    'b'\n  )\n  [ValidateRange(1, 10)] [int] $Ranged\n  [hashtable] $Map =\n    @{ a = 1 }\n  [scriptblock] $Block = { param($x) $x }\n  [void] M() { $local = 1 }\n}\n";
    let s = syms(src);
    assert_eq!(
        names(&s),
        ["P", "Plain", "Typed", "Second", "Arr", "Ranged", "Map", "Block", "M"]
    );
    assert_eq!(find(&s, "Plain").3, "$Plain");
    assert_eq!(find(&s, "Typed").3, "[int] $Typed = 5");
    assert_eq!(find(&s, "Second").3, "[string] $Second");
    assert_eq!(
        find(&s, "Arr").3,
        "hidden static [string[]] $Arr = @(\n    'a',\n    'b'\n  )"
    );
    assert_eq!(find(&s, "Ranged").3, "[ValidateRange(1, 10)] [int] $Ranged");
    assert_eq!(find(&s, "Map").3, "[hashtable] $Map =\n    @{ a = 1 }");
    assert_eq!(
        find(&s, "Block").3,
        "[scriptblock] $Block = { param($x) $x }"
    );
}

#[test]
fn enums() {
    use SymbolKind::*;
    let src = "enum E { A; B = 2; C }\n[Flags()] enum F : uint32 {\n  None = 0\n  One = 1 -shl 0\n  Both = One -bor 2\n}\nenum Empty { }\n";
    let s = syms(src);
    assert_eq!(
        triples(&s),
        [
            ("E", Type, "enum"),
            ("A", Constant, "enum_member"),
            ("B", Constant, "enum_member"),
            ("C", Constant, "enum_member"),
            ("F", Type, "enum"),
            ("None", Constant, "enum_member"),
            ("One", Constant, "enum_member"),
            ("Both", Constant, "enum_member"),
            ("Empty", Type, "enum"),
        ]
    );
    assert_eq!(find(&s, "E").3, "enum E { A; B = 2; C }");
    assert_eq!(find(&s, "B").3, "B = 2");
    assert_eq!(find(&s, "One").3, "One = 1 -shl 0");
    assert_eq!(find(&s, "Both").3, "Both = One -bor 2");
    assert!(find(&s, "F").3.starts_with("[Flags()] enum F : uint32 {"));
}

#[test]
fn workflows_and_configurations() {
    use SymbolKind::*;
    let src = "workflow W { parallel { } }\nConfiguration Cfg {\n  param($n)\n  Node $n { File F { } }\n}\ndotnet build --configuration Release { }\n$configuration = 1\n";
    let s = syms(src);
    assert_eq!(
        triples(&s),
        [
            ("W", Function, "workflow"),
            ("Cfg", Function, "configuration")
        ]
    );
}

#[test]
fn strings() {
    let lits = literals(
        "'a''b' \"c`\"d\" \"e\"\"f\" 'multi\nline' \"sub $(Get-X \"in)ner\" ')' ) done\" \"`$(not\" '$(raw'",
    );
    assert_eq!(
        lits,
        [
            "'a''b'",
            "\"c`\"d\"",
            "\"e\"\"f\"",
            "'multi\nline'",
            "\"sub $(Get-X \"in)ner\" ')' ) done\"",
            "\"`$(not\"",
            "'$(raw'",
        ]
    );
    // Typographic quotes are quotes, and close each other.
    assert_eq!(
        literals("\u{2018}a\u{2019} \u{201c}b\u{201d} 'c\u{2019} \u{201e}d\""),
        [
            "\u{2018}a\u{2019}",
            "\u{201c}b\u{201d}",
            "'c\u{2019}",
            "\u{201e}d\""
        ]
    );
    // An apostrophe in a double-quoted string, a quote in a single-quoted.
    assert_eq!(
        literals("\"it's\" 'say \"x\"'"),
        ["\"it's\"", "'say \"x\"'"]
    );
}

#[test]
fn subexpressions_are_lexed_as_code() {
    // Quotes, parentheses, comments and here-strings inside `$(...)`.
    for s in [
        "\"a $( 'x)' ) b\"",
        "\"a $( \"n $( \"deep )\" ) m\" ) b\"",
        "\"a $( foo # c )\n ) b\"",
        "\"a $( <# ) #> 1 ) b\"",
        "\"a $( @'\n)\"\n'@ ) b\"",
        "\"a $( (1 + (2)) ) b\"",
        "\"a $( '`' ) b\"",
        "\"$($x.y)$($z)\"",
        "\"$( (1) + \"x\" )\"",
    ] {
        let src = format!("function a {{ {s} }}\nfunction b {{ }}\n");
        assert_eq!(literals(&src), [s], "{src}");
        assert_eq!(n(&src), ["a", "b"], "{src}");
    }
    // Deeper than the bound: still no panic, and exact tokens.
    let mut deep = String::new();
    for _ in 0..lex::MAX_SUBEXPR_DEPTH + 3 {
        deep.push_str("\"$(");
    }
    run(&deep);
    let mut closed = deep.clone();
    for _ in 0..lex::MAX_SUBEXPR_DEPTH + 3 {
        closed.push_str(")\"");
    }
    run(&closed);
    // At the bound exactly, one literal; one deeper, the innermost `$(`
    // is text and its quote ends the string.
    let nested = |d: usize| format!("{}'\"'{}", "\"$(".repeat(d), ")\"".repeat(d));
    let at = nested(lex::MAX_SUBEXPR_DEPTH);
    assert_eq!(literals(&at), std::slice::from_ref(&at));
    let over = nested(lex::MAX_SUBEXPR_DEPTH + 1);
    assert_ne!(literals(&over), std::slice::from_ref(&over));
}

#[test]
fn unclosed_subexpression_is_text() {
    // The `$(` never closes: the string still ends at its quote, and the
    // file keeps its symbols.
    let src = "function a { \"x $( y\" }\nfunction b { \"z\" }\n";
    assert_eq!(literals(src), ["\"x $( y\"", "\"z\""]);
    assert_eq!(n(src), ["a", "b"]);
    assert!(!errors(src));
    // What the attempt lexed is dropped: no token from inside the string.
    assert!(!texts(src).contains(&"y".to_string()));
}

#[test]
fn here_strings() {
    let src = "function a {\n  $x = @'\n} ' \" $( {\n'@\n  $y = @\"\n} ' \" $( {\n\"@ + 'z'\n}\nfunction b { }\n";
    let s = syms(src);
    assert_eq!(names(&s), ["a", "b"]);
    assert_eq!(
        literals(src),
        ["@'\n} ' \" $( {\n'@", "@\"\n} ' \" $( {\n\"@", "'z'"]
    );
    // The closer must start a line and be of the opener's kind.
    let src = "$x = @'\n  '@ not\n\"@ nor\n'@\nfunction b { }\n";
    assert_eq!(literals(src), ["@'\n  '@ not\n\"@ nor\n'@"]);
    assert_eq!(n(src), ["b"]);
    // Spaces may follow the opener; CRLF and lone CR line ends.
    assert_eq!(literals("@\"  \r\nx\r\n\"@"), ["@\"  \r\nx\r\n\"@"]);
    assert_eq!(literals("@'\rx\r'@ 1"), ["@'\rx\r'@", "1"]);
    // Not a here-string: the opener does not end its line.
    assert_eq!(literals("@'a'\n'@'"), ["'a'", "'@'"]);
    assert!(!errors("@'a'\n'@'"));
    // Empty.
    assert_eq!(literals("@'\n'@"), ["@'\n'@"]);
}

#[test]
fn unterminated_here_string_is_an_error() {
    assert!(errors("function a { }\n$x = @'\nno end\n"));
    assert!(errors("$x = @\"\n'@\n"));
    let out = run("function a { }\n$x = @\"\nno end }\n  \n");
    assert!(out.symbols.is_empty());
    assert_eq!(out.tokens.last().unwrap().text, "@\"\nno end }");
    // At the very end there is no line to take: plain tokens.
    assert!(!errors("$x = @'"));
}

#[test]
fn comments_and_hash() {
    let src = "# one { \nfunction a { # two }\n  <# three }\n  } #> 1\n}#four\n$x#five\nC:\\dir\\#six a#b `#seven\n";
    assert_eq!(
        comments(src),
        ["# one {", "# two }", "<# three }\n  } #>", "#four"]
    );
    assert_eq!(n(src), ["a"]);
    // After Unicode whitespace or a BOM a `#` starts a comment.
    assert_eq!(
        comments("\u{feff}# a\n1\u{a0}# b\n2\u{3000}#c"),
        ["# a", "# b", "#c"]
    );
    // Lone CR ends a comment line.
    assert_eq!(comments("# a\rfunction f { }"), ["# a"]);
    assert_eq!(n("# a\rfunction f { }"), ["f"]);
    // A comment ends before trailing whitespace of any kind (two proptest
    // finds), and an unclosed `<#` before it is plain.
    assert_eq!(comments("<#\u{a0}"), ["#"]);
    assert_eq!(comments("x\u{a0}#\u{85}\r"), ["#"]);
    assert_eq!(comments("# a \u{3000}\t\nb"), ["# a"]);
    // `#requires` and `#region` are comments.
    assert_eq!(
        comments("#Requires -Version 5\n#region x"),
        ["#Requires -Version 5", "#region x"]
    );
}

#[test]
fn unclosed_forms_back_off() {
    // An unclosed quote is one punctuation token; the file keeps its
    // symbols and has no error.
    for src in [
        "function a { }\n$x = 'open\nfunction b { }\n",
        "function a { }\n$x = \"open\nfunction b { }\n",
        "function a { }\n<# open\nfunction b { }\n",
        "function a { }\n${open\nfunction b { }\n",
        "function a { }\n$x = \u{2018}open\nfunction b { }\n",
    ] {
        assert!(!errors(src), "{src}");
        assert_eq!(n(src), ["a", "b"], "{src}");
    }
    // After an unclosed `'`, a later `"` string still is one.
    assert_eq!(literals("'open \"x\" \"y\""), ["\"x\"", "\"y\""]);
    assert_eq!(literals("\"open 'x' 'y'"), ["'x'", "'y'"]);
    // An unclosed `<#`: its line is then a `#` comment.
    assert_eq!(comments("<# open\nx # y"), ["# open", "# y"]);
}

#[test]
fn variables() {
    let out = run("$name $script:counter $env:PATH @splat ${a b} ${env:ProgramFiles(x86)} $_ $$ $? $^ $1 $_x $x.y $($z)");
    let ids: Vec<&str> = out
        .tokens
        .iter()
        .filter(|t| t.class == TokenClass::Identifier)
        .map(|t| t.text.as_str())
        .collect();
    assert_eq!(
        ids,
        [
            "name",
            "script",
            "counter",
            "env",
            "PATH",
            "splat",
            "${a b}",
            "${env:ProgramFiles(x86)}",
            "$_",
            "$$",
            "$?",
            "$^",
            "$1",
            "_x",
            "x",
            "y",
            "z"
        ]
    );
    // The sigils are their own tokens, classed as the fallback tokenizer
    // has them.
    let class_of = |text: &str| out.tokens.iter().find(|t| t.text == text).unwrap().class;
    assert_eq!(class_of("$"), TokenClass::Punctuation);
    assert_eq!(class_of("@"), TokenClass::Operator);
    // Braced names: a backtick escapes, a line end or an empty name is no
    // variable, and a brace in one does not open a block.
    assert_eq!(idents("${a`}b} ${}"), ["${a`}b}"]);
    assert_eq!(n("function a { ${ odd { } }\nfunction b { }\n"), ["a", "b"]);
    assert_eq!(n("function a { ${x\n} }\nfunction b { }\n"), ["a", "b"]);
    // Longer than the window: plain tokens.
    let long = format!("${{{}}}", "a".repeat(lex::MAX_BRACED));
    assert!(texts(&long).contains(&"$".to_string()));
    let fits = format!("${{{}}}", "a".repeat(lex::MAX_BRACED - 1));
    assert_eq!(texts(&fits), std::slice::from_ref(&fits));
}

#[test]
fn backticks() {
    // An escaped quote opens no string; an escaped backtick escapes
    // nothing.
    let src = "function a { Write-Host `\"x`' ``\"s }\" }\nfunction b { }\n";
    assert_eq!(literals(src), ["\"s }\""]);
    assert_eq!(n(src), ["a", "b"]);
    let out = run("a `\n b");
    assert_eq!(
        out.tokens
            .iter()
            .map(|t| (t.text.as_str(), t.class))
            .collect::<Vec<_>>(),
        [
            ("a", TokenClass::Identifier),
            ("`", TokenClass::Punctuation),
            ("b", TokenClass::Identifier)
        ]
    );
    // A continued header.
    let s = syms("function a `\n{ 1 }\nclass C `\n  : Base `\n{ }\n");
    assert_eq!(names(&s), ["a", "C"]);
    // A backtick at the very end.
    run("x `");
    run("`");
}

#[test]
fn stop_parsing() {
    let src = "function a {\n  icacls --% C:\\x /grant \"a:(OI) } '\n}\nfunction b { }\n";
    assert_eq!(literals(src), ["C:\\x /grant \"a:(OI) } '"]);
    assert_eq!(n(src), ["a", "b"]);
    // Not the token: part of a word, or nothing after it.
    assert_eq!(literals("x--% 'a' b\n--%'c' d"), ["'a'", "'c'"]);
    // A brace in the rest of the line is text.
    assert_eq!(
        n("function a {\n  cmd --% {\n}\nfunction b { }\n"),
        ["a", "b"]
    );
    assert_eq!(
        n("function a {\n  cmd --% }\n}\nfunction b { }\n"),
        ["a", "b"]
    );
    run("--%");
    run("--% ");
}

#[test]
fn keywords_are_marked() {
    let out = run("function f { foreach ($i in $list) { if ($i) { return $i } } }\n$function = $x.end\nGet-Process -In 1 | ForEach-Object { }\n@{ Process = 1 }\n:loop while ($true) { break loop }\nGet-Item function:f\nSwitch ($x) { default { } }\nELSEIF");
    let kw: Vec<&str> = out
        .tokens
        .iter()
        .filter(|t| t.class == TokenClass::Keyword)
        .map(|t| t.text.as_str())
        .collect();
    assert_eq!(
        kw,
        ["function", "foreach", "in", "if", "return", "while", "break", "Switch", "ELSEIF"]
    );
}

#[test]
fn unbalanced_brackets_do_not_derail() {
    // An unbalanced `[` or `(` never unbalances the braces.
    for junk in ["[", "]", "(", ")", "[ (", ") ]", "@(", "$("] {
        let src = format!("function a {{ {junk} }}\nfunction b {{ }}\n");
        assert_eq!(n(&src), ["a", "b"], "{src}");
    }
    // A body that does not close is no symbol; later ones are found
    // inside it.
    assert_eq!(n("function a {\nfunction b { }\n"), ["b"]);
    assert_eq!(n("}\nfunction b { }\n"), ["b"]);
    assert!(!errors("function a {\n"));
    assert!(n("class C {\n [int] $x\n").is_empty());
}

#[test]
fn look_alikes() {
    // A console transcript.
    let transcript = "**********************\nWindows PowerShell transcript start\nStart time: 20200101120000\nUsername: HOST\\user\nMachine: HOST (Microsoft Windows NT 10.0.19041.0)\n**********************\nTranscript started, output file is C:\\t.txt\nPS C:\\> Get-ChildItem | Where-Object { $_.Length -gt 1kb }\n\n    Directory: C:\\\n\nMode                LastWriteTime         Length Name\n----                -------------         ------ ----\n-a----         1/1/2020  12:00 PM           2048 it's.txt\n\nPS C:\\> function prompt { 'PS> ' }\nPS C:\\> Stop-Transcript\n**********************\n";
    let out = run(transcript);
    assert!(!out.has_errors);
    assert!(out.symbols.is_empty(), "{:?}", out.symbols);
    // A module manifest and a localized data file: data, no symbols.
    let manifest = "@{\n    RootModule = 'Shapes.psm1'\n    ModuleVersion = '1.0.0'\n    GUID = '00000000-0000-0000-0000-000000000000'\n    FunctionsToExport = @('Get-Area', 'New-Circle')\n    PrivateData = @{ PSData = @{ Tags = @('class', 'function', 'enum') } }\n}\n";
    let out = run(manifest);
    assert!(!out.has_errors && out.symbols.is_empty());
    let data = "ConvertFrom-StringData @'\nfunction = Function {0}\nclass = Class {0}\n'@\n";
    let out = run(data);
    assert!(!out.has_errors && out.symbols.is_empty());
    // Prose, a batch file, a shell script, JSON.
    for src in [
        "The function foo { is not } here.\nA class of its own { }.\n",
        "@echo off\r\nset X=1\r\nif \"%X%\"==\"1\" ( echo function f { } )\r\n",
        "#!/bin/sh\nf() { echo 'x'; }\nfunction g { echo y; }\n",
        "{ \"function\": { \"class\": 1 }, \"enum\": [ ] }\n",
    ] {
        let out = run(src);
        assert!(!out.has_errors, "{src}");
        assert!(
            out.symbols.iter().all(|s| s.name == "g"),
            "{src}: {:?}",
            out.symbols
        );
    }
}

#[test]
fn tricky_but_valid() {
    let cases: &[(&str, &[&str])] = &[
        ("function a { }", &["a"]),
        ("function a{}", &["a"]),
        ("function a\n{\n}\n", &["a"]),
        ("function a()\n{\n}\n", &["a"]),
        ("function a { { { } } } function b { }", &["a", "b"]),
        ("function a { @{ k = '}' } }; function b { }", &["a", "b"]),
        ("function a { \"}\" }\nfunction b { }", &["a", "b"]),
        ("function a { '}' }\nfunction b { }", &["a", "b"]),
        ("function a { \"$(if ($x) { '}' })\" }\nfunction b { }", &["a", "b"]),
        ("function a { $x = @{ a = { param($p) } } }\nfunction b { }", &["a", "b"]),
        ("function a { $y = $x -replace '\\{', '}' }\nfunction b { }", &["a", "b"]),
        ("function a { if ($x -match \"^\\s*}\") { } }\nfunction b { }", &["a", "b"]),
        ("function a { ${function:b} = { } }\nfunction b { }", &["a", "b"]),
        ("function a { $x = [regex]::Escape('{') }\nfunction b { }", &["a", "b"]),
        ("function a { [char]'}' }\nfunction b { }", &["a", "b"]),
        ("function a { Write-Host `{ }\nfunction b { }", &["a", "b"]),
        ("function a { Write-Host `} `( `[ }\nfunction b { }", &["a", "b"]),
        ("function a { Write-Host ``{ } }\nfunction b { }", &["a", "b"]),
        ("function a { $x = 1 # }\n}\nfunction b { }", &["a", "b"]),
        ("function a { <# } #> }\nfunction b { }", &["a", "b"]),
        ("function a {\n  param(\n    [Parameter(Mandatory)]\n    [ValidateScript({ $_ -gt 0 })]\n    [int] $n\n  )\n}\nfunction b { }", &["a", "b"]),
        ("function a { $h = @{}; $h['}'] = 1 }\nfunction b { }", &["a", "b"]),
        ("function a { $s = \"a`\"}`\"\" }\nfunction b { }", &["a", "b"]),
        ("function a { $s = 'it''s }' }\nfunction b { }", &["a", "b"]),
        ("function a { $s = \"say \"\"}\"\"\" }\nfunction b { }", &["a", "b"]),
        ("function a { $x = $y[0] }\nfunction b { }", &["a", "b"]),
        ("function a { 1..10 | % { $_ * 2 } }\nfunction b { }", &["a", "b"]),
        ("function a { try { } catch [System.Exception] { } finally { } }\nfunction b { }", &["a", "b"]),
        ("function a { switch -Regex ($x) { '^}' { } default { } } }\nfunction b { }", &["a", "b"]),
        ("function a { $x = $env:PATH; $y = ${env:ProgramFiles(x86)} }\nfunction b { }", &["a", "b"]),
        ("function a { & $cmd @args; . $script }\nfunction b { }", &["a", "b"]),
        ("function a { $x = @\"\n$(foo) }\n\"@ }\nfunction b { }", &["a", "b"]),
        ("function a { cmd /c \"echo }\" 2>&1 }\nfunction b { }", &["a", "b"]),
        ("function a { $u = 'http://x/#y' }\nfunction b { }", &["a", "b"]),
        ("function a { $x = $y ?? '}' }\nfunction b { }", &["a", "b"]),
        ("function a { [pscustomobject]@{ Name = 'x' } }\nfunction b { }", &["a", "b"]),
        ("function a { $x = 0x1F; $y = 1kb; $z = 1.5e3 }\nfunction b { }", &["a", "b"]),
        ("function a { $x::Static; [int]::MaxValue }\nfunction b { }", &["a", "b"]),
        ("function a { Get-Item -Path C:\\x\\* -Filter *.ps1 }\nfunction b { }", &["a", "b"]),
        ("function a { $f = { function inner { } } }\nfunction b { }", &["a", "inner", "b"]),
        ("function Get-Über { }", &["Get-Über"]),
        ("function 名前 { }", &["名前"]),
        ("\u{feff}function a { }\r\nfunction b { }\r\n", &["a", "b"]),
        ("function a { }\rfunction b { }\r", &["a", "b"]),
        ("function a { };function b { }", &["a", "b"]),
        ("if ($x) { function a { } } else { function b { } }", &["a", "b"]),
        ("function a { \"$($h['}'])\" }\nfunction b { }", &["a", "b"]),
        ("function a { $t = \"a $(\"b $('c }')\")\" }\nfunction b { }", &["a", "b"]),
        ("function a { $x = '\u{201c}' }\nfunction b { }", &["a", "b"]),
        ("function a { $x = $y.Where({ $_ }) }\nfunction b { }", &["a", "b"]),
        ("function a { $ErrorActionPreference = 'Stop'; trap { } }\nfunction b { }", &["a", "b"]),
        ("function a {\n  [OutputType([string])]\n  param()\n  end { }\n}\nfunction b { }", &["a", "b"]),
        ("class A { [string] $s = \"}\"; [void] m() { } }", &["A", "s", "m"]),
        ("class A { [int] $x # }\n [void] m() { } }", &["A", "x", "m"]),
        ("class A {\n  static [A] $Instance = [A]::new()\n  hidden A() { }\n}", &["A", "Instance", "A"]),
        ("class A { [int] hidden $x }\nenum E { X }", &["A", "x", "E", "X"]),
        ("class A { [A] op_Addition([A] $o) { return $this } }", &["A", "op_Addition"]),
        ("enum E {\n  # comment\n  A = 1 # one\n  B\n}", &["E", "A", "B"]),
        ("using module X\nclass A : X { }\n", &["A"]),
        ("function a { $x = 5 -shl 2; $y = $x -band 0xFF }\nfunction b { }", &["a", "b"]),
        ("function a { Write-Output (\"{0}}}\" -f 1) }\nfunction b { }", &["a", "b"]),
        ("function a { $s = @'\n\"@\n'@ }\nfunction b { }", &["a", "b"]),
        ("function a { $r = [regex]'(?<n>\\d+)#\\{' }\nfunction b { }", &["a", "b"]),
    ];
    assert!(cases.len() >= 40);
    for (src, want) in cases {
        assert_eq!(n(src), want.to_vec(), "{src}");
        assert!(!errors(src), "{src}");
    }
}

#[test]
fn unicode_whitespace_and_line_ends() {
    // NBSP, U+3000, U+2028 and U+85 separate tokens; spans stay exact.
    let src = "function\u{a0}a\u{3000}{\u{2028}1\u{85}}\r\nfunction b { }\r";
    let s = syms(src);
    assert_eq!(names(&s), ["a", "b"]);
    assert_eq!(find(&s, "a").3, "function\u{a0}a\u{3000}{\u{2028}1\u{85}}");
    let src = "\u{feff}class C {\r\n  [int] $x\r\n  [void] m() { }\r\n}\r\n";
    let s = syms(src);
    assert_eq!(names(&s), ["C", "x", "m"]);
    assert_eq!(find(&s, "x").3, "[int] $x");
}

#[test]
fn deep_nesting_is_bounded() {
    let deep = format!(
        "{}{}",
        "{ function f { } ".repeat(300_000),
        "} ".repeat(300_000)
    );
    let h = std::thread::Builder::new()
        .stack_size(64 * 1024 * 1024)
        .spawn(move || PowerShellExtractor.extract(&deep).symbols.len())
        .unwrap();
    assert!(h.join().unwrap() <= MAX_DEPTH);
    // Nested functions at exactly the bound are kept.
    let nest = |d: usize| format!("{}{}", "function f { ".repeat(d), "} ".repeat(d));
    assert_eq!(n(&nest(MAX_DEPTH)).len(), MAX_DEPTH);
    assert_eq!(n(&nest(MAX_DEPTH + 5)).len(), MAX_DEPTH);
}

/// Extracts `src` on its own thread and returns how long it took, failing
/// after 20 s: a quadratic regression (minutes on 1 MB in a debug build)
/// then fails in seconds instead of hanging the run.
fn bounded(src: String) -> std::time::Duration {
    let label: String = src.chars().take(24).collect();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let t = std::time::Instant::now();
        PowerShellExtractor.extract(&src);
        let _ = tx.send(t.elapsed());
    });
    rx.recv_timeout(std::time::Duration::from_secs(20))
        .unwrap_or_else(|_| panic!("extraction took over 20 s: {label:?}"))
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
        "'",
        "`",
        "``",
        "`\"",
        "\u{2018}",
        "\u{201c}",
        "$(",
        "\"$(",
        "\"$(\"",
        "\"$( ",
        "$(\"",
        ")\"",
        "@\"",
        "@'",
        "@\"\n",
        "@'\n",
        "@'\n'@",
        "\"@\n",
        "'@\n",
        "<#",
        "#>",
        "<# #",
        "#",
        "# \n",
        "${",
        "${a",
        "${a}",
        "${\n",
        "$",
        "$$",
        "$_",
        "$1",
        "@",
        "--% ",
        "--% x\n",
        "function ",
        "function function ",
        "function f ",
        "function f(",
        "function f {",
        "function f-",
        "function f-g",
        "function global:",
        "filter ",
        "workflow w ",
        "configuration c {",
        "class ",
        "class class ",
        "class C ",
        "class C :",
        "class C : B,",
        "class C {",
        "class C { [",
        "class C { [a]",
        "class C { [a] $x",
        "class C { hidden ",
        "class C { m(",
        "class C { m()",
        "class C { m() :",
        "class C { m() : base(",
        "enum ",
        "enum E {",
        "enum E { A",
        "[a]",
        "hidden static ",
        "m() ",
        "m() : base() ",
        "$x = ",
        ";",
        "-",
        ":",
        "\u{a0}",
        "\r",
        "é",
        "\u{feff}",
        "\u{2028}",
        "\u{3000}",
        "\u{85}",
        "\r\n",
    ];
    for shape in shapes {
        let src = shape.repeat(1_048_576 / shape.len() + 1);
        let took = bounded(src);
        assert!(
            took < std::time::Duration::from_secs(5),
            "{shape:?}: {took:?}"
        );
    }
    let line = "function f($a) { \"$(g 'x') }\"; @{ k = 1 } } class C { [int] $x; m() { } } "
        .repeat(14_000);
    // Members of a class that are no members: one walk.
    let members = format!("class C {{ {} }}", "[a] hidden static x ".repeat(60_000));
    let props = format!("class C {{\n{}}}", "[int] $x = (1)\n".repeat(80_000));
    // Subexpressions: closed ones nested in one string, and a string of
    // many.
    let many_subs = format!("\"{}\"", "$(a 'b') ".repeat(120_000));
    let nested_strings = "\"$(\"$(\"$(1)\")\")\" ".repeat(60_000);
    let unclosed_sub = format!("\"{}", "$( 'a' ".repeat(150_000));
    let here_bodies = "@'\n} \" '\n'@\n".repeat(90_000);
    let here_opens = format!("{}\n'@\n", "@'\n".repeat(350_000));
    let unterminated_here = format!("@\"\n{}", "\"@x\n".repeat(300_000));
    let blocks = "<# } #>".repeat(150_000);
    let braced_line = format!("{}}}", "${".repeat(520_000));
    let deep_funcs = format!("{}{}", "function f { ".repeat(90_000), "} ".repeat(90_000));
    let deep_parens = format!("{}{}", "( [ { ".repeat(180_000), "} ] ) ".repeat(180_000));
    let enum_labels = format!("enum E {{\n{}}}", "A = 1\n".repeat(170_000));
    let names_run = format!("function {}", "a-".repeat(520_000));
    let headers = format!("class C {}", ": B, ".repeat(210_000));
    for src in [
        line,
        members,
        props,
        many_subs,
        nested_strings,
        unclosed_sub,
        here_bodies,
        here_opens,
        unterminated_here,
        blocks,
        braced_line,
        deep_funcs,
        deep_parens,
        enum_labels,
        names_run,
        headers,
    ] {
        assert!(src.len() >= 1_000_000, "{}", src.len());
        assert!(bounded(src) < std::time::Duration::from_secs(5));
    }
    let members: String = (0..100_000)
        .map(|i| format!("function f{i} {{ }}\n"))
        .collect();
    let s = PowerShellExtractor.extract(&members).symbols;
    assert_eq!(s.len(), 100_000);
    let members: String = (0..100_000)
        .map(|i| format!("[int] $p{i}\n[void] m{i}() {{ }}\n"))
        .collect();
    let s = PowerShellExtractor
        .extract(&format!("class C {{\n{members}}}"))
        .symbols;
    assert_eq!(s.len(), 200_001);
}

/// Forms found by QA of #447.
#[test]
fn qa_retest_forms() {
    // A `param(...)` that is not the first of its block ends a statement
    // all the same.
    assert_eq!(
        n("function Z { . param($a) function Gap1 { } }"),
        ["Z", "Gap1"]
    );
    // Hyphens and the minus sign inside a name; no name starts with a
    // dash character.
    assert_eq!(
        n("function a\u{2010}b { }\nfunction c\u{2011}d { }\nfunction e\u{2212}f { }"),
        ["a\u{2010}b", "c\u{2011}d", "e\u{2212}f"]
    );
    for src in [
        "function \u{2013}x { }",
        "function -x { }",
        "function \u{2010}x { }",
    ] {
        assert_eq!(n(src), [""; 0], "{src}");
    }
}

/// Shapes of the review fixes of #447, at >= 1 MB in the bounded test below
/// and at 1, 2, 4 and 8 MB in `review_shapes_timing`.
const REVIEW_SHAPES: &[&str] = &[
    "[A()]",
    "[A()] ",
    "[A()]\n",
    "[A()] class X { }\n",
    "[A()] enum ",
    "[A()] class ",
    "class X { } [A()]",
    "a#",
    "function a#b ",
    "function a#",
    "function a\u{2013}b { }\n",
    "\u{2013}",
    "a\u{2013}",
    "param() ",
    "param($a) function f { }\n",
    "param(",
    "param() function ",
    "){ param() function f { } }\n",
];

/// The review shapes stay linear: >= 1 MB each, well under 5 s.
#[test]
fn review_shapes_are_linear() {
    for shape in REVIEW_SHAPES {
        let src = shape.repeat(1_048_576 / shape.len() + 1);
        let took = bounded(src);
        assert!(
            took < std::time::Duration::from_secs(5),
            "{shape:?}: {took:?}"
        );
    }
}

/// Prints the time each review shape takes at 1, 2, 4 and 8 MB (run with
/// `--release -- --ignored --nocapture review_shapes_timing`): each
/// doubling should take about twice as long.
#[test]
#[ignore]
fn review_shapes_timing() {
    for shape in REVIEW_SHAPES {
        let t: Vec<f64> = [1usize, 2, 4, 8]
            .iter()
            .map(|mb| {
                let src = shape.repeat(mb * 1_048_576 / shape.len() + 1);
                (0..3)
                    .map(|_| bounded(src.clone()).as_secs_f64() * 1000.0)
                    .fold(f64::MAX, f64::min)
            })
            .collect();
        println!(
            "{:>8.1} {:>8.1} {:>8.1} {:>8.1} ms  x{:.2} x{:.2} x{:.2}  {shape:?}",
            t[0],
            t[1],
            t[2],
            t[3],
            t[1] / t[0].max(0.01),
            t[2] / t[1].max(0.01),
            t[3] / t[2].max(0.01),
        );
    }
}

/// One long run inside a declaration: `(before, repeated, after)`.
const REVIEW_RUNS: &[(&str, &str, &str)] = &[
    ("", "[A()]", " class X { }"),
    ("", "[A()]\n", "enum E { a }"),
    ("", "[A(1, 2)] ", "class X { }"),
    ("", "[A()]", "class class class X { }"),
    ("function ", "a#", " { }"),
    ("function ", "#", " { }"),
    ("function ", "a\u{2013}", " { }"),
    ("function ", "\u{2014}\u{2013}", " { }"),
    ("function a", "#\u{2013}-", " { }"),
    ("class X { [A()] ", "[B()]", " $p }"),
    ("param(", "[A()]", ") class X { }"),
    ("param() ", "[A()]", " class X { }"),
];

fn review_run(bytes: usize, (before, unit, after): (&str, &str, &str)) -> String {
    format!("{before}{}{after}", unit.repeat(bytes / unit.len() + 1))
}

/// A long run inside one declaration stays linear: >= 1 MB each, well
/// under 5 s.
#[test]
fn review_runs_are_linear() {
    for &run in REVIEW_RUNS {
        let took = bounded(review_run(1_048_576, run));
        assert!(
            took < std::time::Duration::from_secs(5),
            "{run:?}: {took:?}"
        );
    }
}

/// As `review_shapes_timing`, for the runs (`review_runs_timing`).
#[test]
#[ignore]
fn review_runs_timing() {
    for &run in REVIEW_RUNS {
        let t: Vec<f64> = [1usize, 2, 4, 8]
            .iter()
            .map(|mb| {
                let src = review_run(mb * 1_048_576, run);
                (0..3)
                    .map(|_| bounded(src.clone()).as_secs_f64() * 1000.0)
                    .fold(f64::MAX, f64::min)
            })
            .collect();
        println!(
            "{:>8.1} {:>8.1} {:>8.1} {:>8.1} ms  x{:.2} x{:.2} x{:.2}  {run:?}",
            t[0],
            t[1],
            t[2],
            t[3],
            t[1] / t[0].max(0.01),
            t[2] / t[1].max(0.01),
            t[3] / t[2].max(0.01),
        );
    }
}

#[test]
fn metadata() {
    assert_eq!(PowerShellExtractor.language(), "powershell");
    assert_eq!(PowerShellExtractor.extensions(), ["ps1", "psm1", "psd1"]);
    assert!(PowerShellExtractor
        .version()
        .starts_with("powershell-scan-1+tok"));
}

/// Proptest cases: `PROPTEST_CASES` if set, else 512.
fn cases() -> u32 {
    std::env::var("PROPTEST_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(512)
}

/// QA of #447 (S-1): a statement starts after a `param(...)` block.
#[test]
fn a_statement_starts_after_a_param_block() {
    assert_eq!(
        n("function Outer1 { param($a) function Inner1 { } }"),
        ["Outer1", "Inner1"]
    );
    assert_eq!(
        n("$sb = { param($p) function After-Param { } }"),
        ["After-Param"]
    );
    assert_eq!(
        n("function O { [CmdletBinding()] Param([string]$a, [int]$b = (1 + 2)) filter F { } class C { } enum E { A } }"),
        ["O", "F", "C", "E", "A"]
    );
    assert_eq!(n("param() function Top { }"), ["Top"]);
    // Not after any other `)`, nor after a member, variable, parameter or
    // command named `param`.
    for src in [
        "foo(1) function No { }",
        "if ($x) function No { }",
        "$o.param(1) function No { }",
        "$param(1) function No { }",
        "x -param(1) function No { }",
        "param ($a) + (1) function No { }",
        "myparam(1) function No { }",
        "Write-Host (param) function No { }",
        "$h = @{ a = (1) function No { } }",
    ] {
        assert_eq!(n(src), [] as [&str; 0], "{src}");
    }
    // An unclosed param block starts nothing.
    assert_eq!(n("param($a function No { }"), [] as [&str; 0]);
}

/// QA of #447 (S-2): a `#` inside a function name is part of it, and the
/// en dash, em dash and horizontal bar are dashes.
#[test]
fn hash_and_typographic_dashes_in_function_names() {
    let s = syms("function Get-Hash#Not { }\nfunction Use-#Reserved { 1 }\nfunction After { }");
    assert_eq!(names(&s), ["Get-Hash#Not", "Use-#Reserved", "After"]);
    assert_eq!(find(&s, "Get-Hash#Not").3, "function Get-Hash#Not { }");
    assert_eq!(
        n("function Get\u{2013}EnDash { }\nfunction Get\u{2014}EmDash { }\nfunction Get\u{2015}Bar { }\nfunction a#b#c { }"),
        ["Get\u{2013}EnDash", "Get\u{2014}EmDash", "Get\u{2015}Bar", "a#b#c"]
    );
    // The name's tokens tile it: `#` starts no comment inside a word.
    assert_eq!(
        texts("function Get-Hash#Not { }"),
        ["function", "Get", "-", "Hash", "#", "Not", "{", "}"]
    );
    assert_eq!(
        comments("function Get-Hash#Not { }\nfunction Use-#Reserved { }"),
        [] as [&str; 0]
    );
    // Where a word can start it still does: the name ends before it.
    assert_eq!(n("function Get-Thing #c { }\n"), [] as [&str; 0]);
    assert_eq!(n("function Get-Thing #c\n{ }"), ["Get-Thing"]);
    assert_eq!(
        comments("$x = 1 # note\nfoo #c\nfunction f { } # end"),
        ["# note", "#c", "# end"]
    );
    assert_eq!(n("function f {#c\n}\nfunction g(){ }#d"), ["f", "g"]);
}

/// QA of #447 (N2): a class or enum spans from its first attribute.
#[test]
fn a_type_spans_from_its_attributes() {
    let s = syms("[DscResource()]\nclass FileRes {\n  [DscProperty(Key)] [string] $Path\n}\n[Flags()] enum Perm { Read = 1; Write = 2 }\n");
    assert_eq!(
        triples(&s),
        [
            ("FileRes", SymbolKind::Type, "class"),
            ("Path", SymbolKind::Variable, "property"),
            ("Perm", SymbolKind::Type, "enum"),
            ("Read", SymbolKind::Constant, "enum_member"),
            ("Write", SymbolKind::Constant, "enum_member"),
        ]
    );
    assert!(find(&s, "FileRes")
        .3
        .starts_with("[DscResource()]\nclass FileRes {"));
    assert_eq!(
        find(&s, "Perm").3,
        "[Flags()] enum Perm { Read = 1; Write = 2 }"
    );
    // Several attributes, on lines of their own or after `;` / `}`.
    let s = syms(
        "$a = 1; [A()]\n[B(1, 'x')] [C()]\nclass K { }\nfunction f { } [Flags()] enum E { X }",
    );
    assert!(find(&s, "K")
        .3
        .starts_with("[A()]\n[B(1, 'x')] [C()]\nclass K"));
    assert_eq!(find(&s, "E").3, "[Flags()] enum E { X }");
    // Not an index or a cast of the statement before, and not when the
    // brackets do not start a statement.
    let s = syms(
        "$a = $b[0]\n[Flags()] enum E { X }\n$c = $d[1]\nclass K { }\n$e = [int] enum F { Y }\n$g = $h[f()]\n[A()] class L { }\n$i = $j[k()] class M { }\n[int]\n[A()] class N { }",
    );
    assert_eq!(find(&s, "E").3, "[Flags()] enum E { X }");
    assert_eq!(find(&s, "K").3, "class K { }");
    assert_eq!(find(&s, "F").3, "enum F { Y }");
    assert_eq!(find(&s, "L").3, "[A()] class L { }");
    assert_eq!(find(&s, "N").3, "[A()] class N { }");
    assert_eq!(find(&s, "M").3, "class M { }");
    // A symbol found inside an attribute keeps the order: no extension.
    let s = syms("[A({ function g { } })] class K { }");
    assert_eq!(names(&s), ["g", "K"]);
    assert_eq!(find(&s, "K").3, "class K { }");
    // In a nested block, the attribute is not looked for outside it.
    let s = syms("function f { [Flags()] enum E { X } }\nif ($x) {[A()] class K { } }");
    assert_eq!(find(&s, "E").3, "[Flags()] enum E { X }");
    assert_eq!(find(&s, "K").3, "[A()] class K { }");
    // Brackets that cross the block: the opener is outside it.
    let s = syms("\n[A( { )] class K { } }");
    assert_eq!(find(&s, "K").3, "class K { }");
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(cases()))]

    /// Any input: exact spans, nested symbols, no panic.
    #[test]
    fn spans_match_source(src in "[a-zA-Z0-9{}()\\[\\]<>;=\"'`$#/*@!~|&%?^.,:\\\\\\- \t\n\rré名\u{feff}\u{a0}\u{3000}\u{2028}\u{85}\u{2018}\u{201c}]{0,200}") {
        check(&src, &PowerShellExtractor.extract(&src));
    }

    /// Declaration soup.
    #[test]
    fn declaration_soup(parts in proptest::collection::vec(
        "(function f |function global:g-h |filter |workflow w |configuration c |class C |class D : C |enum E |param\\(|\\[A\\(\\)\\] |\\[Flags\\(\\)\\]\n|n#m |\u{2013}|\\{|\\}|\\(|\\)|\\[|\\]|\\[int\\] |hidden |static |\\$x|\\$_|\\$\\$|\\$\\{a b\\}|\\$\\{|\\$\\(|@\\(|@\\{|m\\(\\) |: base\\(\\) |A = 1|@'|'@|@\"|\"@|<#|#>|#c|'|\"|`|--% |-|:|;|,|=|\u{2018}|\u{201d}|\u{a0}|\u{3000}|\u{feff}|\u{2028}|\u{85}|é|\r|\n|\t| )",
        0..40,
    )) {
        let src: String = parts.concat();
        check(&src, &PowerShellExtractor.extract(&src));
    }

    /// The fixture with random noise inserted keeps exact spans.
    #[test]
    fn fixture_mutations(at in 0usize..2400, noise in "[{}()\\[\\]<>;=\"'`$#@!|&.\\\\\t\n\r\u{feff}\u{a0}\u{2028}\u{85}\u{2019}é:-]{0,4}") {
        let mut src = SHAPES.to_string();
        let mut at = at.min(src.len());
        while !src.is_char_boundary(at) { at -= 1; }
        src.insert_str(at, &noise);
        check(&src, &PowerShellExtractor.extract(&src));
    }
}
