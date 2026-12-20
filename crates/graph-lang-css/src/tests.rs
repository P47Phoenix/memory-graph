use super::*;
use proptest::prelude::*;

type Sym = (String, SymbolKind, String, String);

fn syms(ex: &dyn Extractor, src: &str) -> Vec<Sym> {
    let out = ex.extract(src);
    assert!(!out.has_errors, "unexpected has_errors");
    check(src, &out);
    out.symbols
        .into_iter()
        .map(|s| {
            let text = src[s.span.start as usize..s.span.end as usize].to_string();
            (s.name, s.kind, s.lang_kind.unwrap(), text)
        })
        .collect()
}

fn find<'a>(s: &'a [Sym], name: &str) -> &'a Sym {
    s.iter()
        .find(|x| x.0 == name)
        .unwrap_or_else(|| panic!("{name} not found in {s:#?}"))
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

fn check_span(src: &str, s: &Span) {
    assert!(s.start <= s.end && (s.end as usize) <= src.len(), "{s:?}");
    assert_eq!(
        line_col(src, s.start as usize),
        (s.start_line, s.start_col),
        "{s:?}"
    );
    assert_eq!(
        line_col(src, s.end as usize),
        (s.end_line, s.end_col),
        "{s:?}"
    );
}

/// Exact token and symbol spans, tokens in order and disjoint, symbols
/// nested or disjoint, and no token leaving the symbol it starts in.
fn check(src: &str, ex: &Extraction) {
    let mut prev = 0;
    for t in &ex.tokens {
        check_span(src, &t.span);
        assert_eq!(&src[t.span.start as usize..t.span.end as usize], t.text);
        assert!(t.span.start >= prev, "overlap at {:?}", t.span);
        prev = t.span.end;
    }
    for s in &ex.symbols {
        check_span(src, &s.span);
    }
    for a in &ex.symbols {
        for b in &ex.symbols {
            let (a, b) = (&a.span, &b.span);
            let disjoint = a.end <= b.start || b.end <= a.start;
            let nested =
                (a.start <= b.start && b.end <= a.end) || (b.start <= a.start && a.end <= b.end);
            assert!(disjoint || nested, "partial overlap {a:?} {b:?}");
        }
        for t in &ex.tokens {
            let (s, t) = (&a.span, &t.span);
            if s.start <= t.start && t.start < s.end {
                assert!(t.end <= s.end, "token {t:?} leaves symbol {s:?}");
            }
        }
    }
}

const SITE_CSS: &str = include_str!("../tests/fixtures/site.css");
const THEME_SCSS: &str = include_str!("../tests/fixtures/theme.scss");

#[test]
fn css_fixture() {
    let s = syms(&CssExtractor, SITE_CSS);
    let got: Vec<(&str, &str)> = s.iter().map(|x| (x.0.as_str(), x.2.as_str())).collect();
    assert_eq!(
        got,
        [
            (":root", "rule"),
            ("--brand-color", "custom_property"),
            ("--spacing", "custom_property"),
            (".btn-primary, .btn-primary:hover", "rule"),
            ("@media (max-width: 600px)", "media"),
            (".nav > li a[href^=\"http\"]", "rule"),
            ("fade-in", "keyframes"),
            ("@font-face", "font_face"),
            ("@supports (display: grid)", "supports"),
            (".grid", "rule"),
        ]
    );
    let root = find(&s, ":root");
    assert_eq!(root.1, SymbolKind::Other);
    assert!(root.3.starts_with(":root {") && root.3.ends_with('}'));
    let p = find(&s, "--spacing");
    assert_eq!(
        (p.1, p.3.as_str()),
        (SymbolKind::Variable, "--spacing: calc(1rem + 2px)")
    );
    assert_eq!(find(&s, "--brand-color").3, "--brand-color: #3366ff");
    let btn = find(&s, ".btn-primary, .btn-primary:hover");
    assert!(btn.3.starts_with(".btn-primary,\n.btn-primary:hover {"));
    let media = find(&s, "@media (max-width: 600px)");
    assert_eq!(media.1, SymbolKind::Module);
    assert!(media.3.ends_with("}\n}"));
    assert!(find(&s, "fade-in").3.ends_with("to { opacity: 1; }\n}"));
    // Keyframe selectors are not rules.
    assert!(!s.iter().any(|x| x.0 == "from" || x.0 == "to"));
}

#[test]
fn css_strings_urls_and_comments_are_lexed() {
    let ex = CssExtractor.extract(SITE_CSS);
    let lits: Vec<&str> = ex
        .tokens
        .iter()
        .filter(|t| {
            t.class == TokenClass::Literal && !t.text.starts_with(|c: char| c.is_ascii_digit())
        })
        .map(|t| t.text.as_str())
        .collect();
    assert!(
        lits.contains(&"http://fonts.example.com/css?family=Open+Sans"),
        "{lits:?}"
    );
    assert!(lits.contains(&"data:image/png;base64,iVBOR//w0KGgo="));
    assert!(lits.contains(&"'Open Sans'") && lits.contains(&"\"Helvetica Neue\""));
    assert!(lits.contains(&"'brand.woff2'"));
    let comments: Vec<&str> = ex
        .tokens
        .iter()
        .filter(|t| t.class == TokenClass::Comment)
        .map(|t| t.text.as_str())
        .collect();
    assert_eq!(comments, ["/* .commented { } */"]);
    // `-` joins names.
    assert!(ex.tokens.iter().any(|t| t.text == "btn-primary"));
    assert!(ex.tokens.iter().any(|t| t.text == "font-family"));
}

#[test]
fn scss_fixture() {
    let s = syms(&ScssExtractor, THEME_SCSS);
    let got: Vec<(&str, SymbolKind, &str)> = s
        .iter()
        .map(|x| (x.0.as_str(), x.1, x.2.as_str()))
        .collect();
    assert_eq!(
        got,
        [
            ("$primary", SymbolKind::Variable, "variable"),
            ("$breakpoints", SymbolKind::Variable, "variable"),
            ("%button-base", SymbolKind::Other, "placeholder"),
            ("respond", SymbolKind::Function, "mixin"),
            (
                "@media (min-width: map-get($breakpoints, $size))",
                SymbolKind::Module,
                "media"
            ),
            ("rem", SymbolKind::Function, "function"),
            (".card", SymbolKind::Other, "rule"),
            ("$local", SymbolKind::Variable, "variable"),
            ("&__title", SymbolKind::Other, "rule"),
            ("&:hover", SymbolKind::Other, "rule"),
            (".icon-#{$name}", SymbolKind::Other, "rule"),
            (".inner", SymbolKind::Other, "rule"),
        ]
    );
    assert_eq!(find(&s, "$primary").3, "$primary: #336699 !default");
    assert_eq!(
        find(&s, "$breakpoints").3,
        "$breakpoints: (small: 576px, large: 992px)"
    );
    assert!(find(&s, "respond").3.starts_with("@mixin respond($size) {"));
    assert!(find(&s, ".card").3.ends_with("margin: 0; }\n  }\n}"));
    assert!(find(&s, ".icon-#{$name}")
        .3
        .ends_with("content: \"#{$name}\";\n  }"));
    // `font: { ... }` is a nested property, not a rule.
    assert!(!s.iter().any(|x| x.0.starts_with("font")));
}

#[test]
fn scss_comments_and_urls() {
    let src = "// a { b\n.x { background: url(http://e.com/a.png); } // c\n/* d { */\n";
    let ex = ScssExtractor.extract(src);
    assert!(!ex.has_errors);
    check(src, &ex);
    let comments: Vec<&str> = ex
        .tokens
        .iter()
        .filter(|t| t.class == TokenClass::Comment)
        .map(|t| t.text.as_str())
        .collect();
    assert_eq!(comments, ["// a { b", "// c", "/* d { */"]);
    assert_eq!(ex.symbols.len(), 1);
}

#[test]
fn css_has_no_line_comments() {
    // In CSS `//` is not a comment, so `}` after it still closes.
    let src = ".a{background:url(http://x/y)}.b{c:d}";
    let s = syms(&CssExtractor, src);
    let names: Vec<&str> = s.iter().map(|x| x.0.as_str()).collect();
    assert_eq!(names, [".a", ".b"]);
    assert_eq!(s[0].3, ".a{background:url(http://x/y)}");
}

/// Escaped characters in selectors (Tailwind utilities) are not quotes or
/// braces.
#[test]
fn escapes_outside_strings() {
    let src = ".sm\\:flex{a:b}.content-\\[\\'\\'\\]{c:d}.x\\{y{e:f}";
    for scss in [false, true] {
        let ex = extract(src, scss);
        assert!(!ex.has_errors, "{scss}");
        check(src, &ex);
        let names: Vec<&str> = ex.symbols.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, [".sm\\:flex", ".content-\\[\\'\\'\\]", ".x\\{y"]);
    }
}

#[test]
fn exact_spans() {
    let src = "/* c */\n.a,\n  .b {\n  --x: 1;\n}\n";
    let ex = CssExtractor.extract(src);
    let r = &ex.symbols[0];
    assert_eq!(r.name, ".a, .b");
    assert_eq!(
        r.span,
        Span {
            start: 8,
            end: src.len() as u32 - 1,
            start_line: 2,
            start_col: 1,
            end_line: 5,
            end_col: 2,
        }
    );
    let p = &ex.symbols[1];
    assert_eq!(p.name, "--x");
    assert_eq!(
        (
            p.span.start_line,
            p.span.start_col,
            p.span.end_line,
            p.span.end_col
        ),
        (4, 3, 4, 9)
    );
}

#[test]
fn unicode_crlf_and_bom() {
    let src = "\u{feff}.café::after {\r\n  content: \"→\";\r\n}\r\n@media print {\r\n  .é { x: y }\r\n}\r\n";
    let s = syms(&CssExtractor, src);
    assert_eq!(s[0].0, ".café::after");
    assert_eq!(s[0].3, ".café::after {\r\n  content: \"→\";\r\n}");
    assert_eq!(find(&s, ".é").3, ".é { x: y }");
    let ex = CssExtractor.extract(src);
    assert_eq!(
        (ex.symbols[0].span.start, ex.symbols[0].span.start_col),
        (3, 1)
    );
}

#[test]
fn errors_give_tokens_only() {
    for (ex, src) in [
        (&CssExtractor as &dyn Extractor, ".a {\n"),
        (&CssExtractor, ".a {}\n}\n"),
        (&CssExtractor, ".a { content: \"open\n}\n"),
        (&CssExtractor, ".a { } /* open\n"),
        (&CssExtractor, ".a { b: (c] }\n"),
        (&ScssExtractor, ".a { b: #{$c }\n"),
    ] {
        let out = ex.extract(src);
        assert!(out.has_errors, "{src:?}");
        assert!(out.symbols.is_empty(), "{src:?}");
        check(src, &out);
    }
}

#[test]
fn interpolation_is_not_a_block() {
    let src = "#{$sel} .x-#{$i} { a: b; }\n.y { width: calc(#{$w} - 1px); }\n";
    let s = syms(&ScssExtractor, src);
    let names: Vec<&str> = s.iter().map(|x| x.0.as_str()).collect();
    assert_eq!(names, ["#{$sel} .x-#{$i}", ".y"]);
    // `#{` is interpolation only in SCSS: in CSS `#` then a block.
    let css = syms(&CssExtractor, "#{ a: b }\n");
    assert_eq!(css[0].0, "#");
}

#[test]
fn long_selectors_are_capped() {
    let sel: Vec<String> = (0..200).map(|i| format!(".c{i}")).collect();
    let src = format!("{} {{ a: b }}\n", sel.join(",\n"));
    let s = syms(&CssExtractor, &src);
    assert_eq!(s[0].0.chars().count(), MAX_NAME_CHARS);
    assert!(s[0].0.starts_with(".c0, .c1, .c2"));
}

#[test]
fn minified_file_is_capped_and_linear() {
    let src = ".a{b:c}".repeat(MAX_SYMBOLS + 5_000);
    let t = std::time::Instant::now();
    let ex = CssExtractor.extract(&src);
    assert!(t.elapsed() < std::time::Duration::from_secs(5));
    assert!(!ex.has_errors);
    assert_eq!(ex.symbols.len(), MAX_SYMBOLS);
    assert_eq!(ex.tokens.len(), 7 * (MAX_SYMBOLS + 5_000));
}

#[test]
fn deep_nesting_is_bounded() {
    let mut src = String::new();
    for i in 0..200 {
        src.push_str(&format!(".l{i} {{\n"));
    }
    src.push_str(&"}\n".repeat(200));
    let ex = ScssExtractor.extract(&src);
    assert!(!ex.has_errors);
    assert_eq!(ex.symbols.len(), MAX_DEPTH + 1);
}

/// Unclosed strings, comments, URLs and long runs of openers stay linear.
#[test]
fn pathological_runs_are_linear() {
    for (scss, shape) in [
        (false, "url("),
        (false, "\"a"),
        (false, "{"),
        (false, "("),
        (true, "#{"),
        (true, "\"#{"),
        (false, "/*"),
        (true, "a b c "),
        (false, "--x:"),
    ] {
        let src = shape.repeat(40_000);
        let t = std::time::Instant::now();
        let ex = extract(&src, scss);
        assert!(t.elapsed() < std::time::Duration::from_secs(5), "{shape:?}");
        for tok in &ex.tokens {
            assert_eq!(
                &src[tok.span.start as usize..tok.span.end as usize],
                tok.text
            );
        }
    }
}

/// Unclosed `#{` inside SCSS strings on one long line (each one used to
/// rescan the rest of the line): >= 1 MB, linear.
#[test]
fn unclosed_string_interpolations_are_linear() {
    let nested = format!("\"{}\"", "#{".repeat(50));
    for shape in ["\"#{", nested.as_str()] {
        let src = shape.repeat(1_048_576 / shape.len() + 1);
        let t = std::time::Instant::now();
        let ex = extract(&src, true);
        let took = t.elapsed();
        eprintln!("{} bytes of {shape:.12?}: {took:?}", src.len());
        assert!(
            took < std::time::Duration::from_secs(5),
            "{shape:?}: {took:?}"
        );
        assert!(!ex.tokens.is_empty());
    }
}

#[test]
fn names_drop_comments_and_kinds_are_snake_case() {
    let src = "a /* c */ b,/*d*/.e { x: y }\n@starting-style { .f { o: 0 } }\n";
    let s = syms(&CssExtractor, src);
    assert_eq!(s[0].0, "a b, .e");
    assert_eq!(
        (s[1].0.as_str(), s[1].2.as_str()),
        ("@starting-style", "starting_style")
    );
    let s = syms(
        &ScssExtractor,
        "@keyframes #{$n}-in { to { o: 1 } }\n@keyframes \"q\" {}\n",
    );
    let k: Vec<&str> = s.iter().map(|x| x.0.as_str()).collect();
    assert_eq!(k, ["#{$n}-in", "\"q\""]);
}

/// A last declaration without `;` ends at its value, not at the `}`.
#[test]
fn last_declaration_without_semicolon() {
    let s = syms(&CssExtractor, "a{--x:red}");
    assert_eq!(find(&s, "--x").3, "--x:red");
    let s = syms(&ScssExtractor, ".b { $v: 1px + 2px }");
    assert_eq!(find(&s, "$v").3, "$v: 1px + 2px");
}

#[test]
fn metadata() {
    assert_eq!(CssExtractor.language(), "css");
    assert_eq!(CssExtractor.extensions(), ["css"]);
    assert_eq!(ScssExtractor.language(), "scss");
    assert_eq!(ScssExtractor.extensions(), ["scss"]);
    assert!(CssExtractor.version().starts_with("css-scan-1+tok"));
    assert!(ScssExtractor.version().starts_with("scss-scan-1+tok"));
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

    /// Any input: exact token and symbol spans, nested symbols, no token
    /// leaving a symbol, no panic.
    #[test]
    fn spans_match_source(src in "[a-z{}();:\"'/*#$%@&.,\\-\n\r \t`\\\\é\u{feff}\u{a0}\u{3000}]{0,160}") {
        for scss in [false, true] {
            let ex = extract(&src, scss);
            check(&src, &ex);
        }
    }

    /// Spliced fixtures with random noise inserted keep exact spans.
    #[test]
    fn fixture_mutations(at in 0usize..1200, noise in "[\"'{}();/*#$\n\r\u{feff}]{0,4}") {
        for (scss, fixture) in [(false, SITE_CSS), (true, THEME_SCSS)] {
            let mut src = fixture.to_string();
            let mut at = at.min(src.len());
            while !src.is_char_boundary(at) { at -= 1; }
            src.insert_str(at, &noise);
            check(&src, &extract(&src, scss));
        }
    }
}
