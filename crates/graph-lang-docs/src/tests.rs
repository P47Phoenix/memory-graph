use super::*;
use proptest::prelude::*;

/// `(name, lang_kind, covered text)` of every symbol, after checking spans.
fn syms(ex: &dyn Extractor, src: &str) -> Vec<(String, String, String)> {
    let out = ex.extract(src);
    assert!(!out.has_errors);
    check(src, &out);
    out.symbols
        .into_iter()
        .map(|s| {
            let text = src[s.span.start as usize..s.span.end as usize].to_string();
            (s.name, s.lang_kind.unwrap(), text)
        })
        .collect()
}

fn names(ex: &dyn Extractor, src: &str) -> Vec<(String, String)> {
    syms(ex, src).into_iter().map(|(n, k, _)| (n, k)).collect()
}

fn pairs(v: &[(&str, &str)]) -> Vec<(String, String)> {
    v.iter()
        .map(|(a, b)| (a.to_string(), b.to_string()))
        .collect()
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
/// nested or disjoint, and no token leaving the symbol it starts in (what
/// the store's `validate_spans` requires).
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

const GUIDE_MD: &str = include_str!("../tests/fixtures/guide.md");
const GUIDE_RST: &str = include_str!("../tests/fixtures/guide.rst");
const GUIDE_ADOC: &str = include_str!("../tests/fixtures/guide.adoc");

// ---------------------------------------------------------------------------
// Markdown
// ---------------------------------------------------------------------------

#[test]
fn markdown_fixture() {
    let s = syms(&MarkdownExtractor, GUIDE_MD);
    let got: Vec<(&str, &str)> = s.iter().map(|x| (x.0.as_str(), x.1.as_str())).collect();
    assert_eq!(
        got,
        [
            ("Memory graph guide", "h1"),
            ("Install", "h2"),
            ("Options", "h3"),
            ("Querying", "h2"),
            ("Reference", "h1"),
            ("FAQ", "h2"),
        ]
    );
    // h1 runs to the next h1, past its h2s and the commented-out and fenced
    // headings.
    let guide = &s[0].2;
    assert!(guide.starts_with("# Memory graph guide\n"));
    assert!(guide.ends_with("#hashtag is text"), "{guide:?}");
    assert!(s[1].2.starts_with("## Install ##") && s[1].2.contains("## also not a heading"));
    assert!(s[1]
        .2
        .ends_with("    # indented code, not a heading\n\n<!--\n# commented out\n-->"));
    assert!(s[3].2.starts_with("Querying\n--------"));
    assert_eq!(s[5].2, "## FAQ");
}

#[test]
fn markdown_exact_span() {
    let src = "intro\n\n## Café ☕\n\ntext\n# Next\n";
    let ex = MarkdownExtractor.extract(src);
    let s = &ex.symbols[0];
    assert_eq!((s.name.as_str(), s.kind), ("Café ☕", SymbolKind::Module));
    assert_eq!(
        s.span,
        Span {
            start: 7,
            end: 25,
            start_line: 3,
            start_col: 1,
            end_line: 5,
            end_col: 5,
        }
    );
    assert_eq!(&src[7..25], "## Café ☕\n\ntext");
}

#[test]
fn markdown_atx_rules() {
    let src = "#5 not\n####### seven\n   ### three spaces\n    # code\n# closing # ##\n# C# #\n#\n## \\# x\n";
    assert_eq!(
        names(&MarkdownExtractor, src),
        pairs(&[
            ("three spaces", "h3"),
            ("closing #", "h1"),
            ("C#", "h1"),
            ("\\# x", "h2"),
        ])
    );
}

#[test]
fn markdown_setext() {
    let src = "Line one\nline two\n===\n\n---\n\n- item\n---\n\nSub\n-\n| a | b |\n---\n";
    let s = syms(&MarkdownExtractor, src);
    let got: Vec<(&str, &str)> = s.iter().map(|x| (x.0.as_str(), x.1.as_str())).collect();
    assert_eq!(got, [("Line one line two", "h1"), ("Sub", "h2")]);
    assert!(s[0].2.starts_with("Line one\nline two\n==="));
}

#[test]
fn markdown_fences() {
    let src = "````md\n```\n# inside\n```\n````\n# after\n~~~ x\n# in tilde\n``` \n# still\n~~~~\n``` a`b\n# open fence is text\n# end\n";
    assert_eq!(
        names(&MarkdownExtractor, src),
        pairs(&[("after", "h1"), ("open fence is text", "h1"), ("end", "h1")])
    );
    // An unclosed fence runs to the end.
    assert!(names(&MarkdownExtractor, "```\n# a\n").is_empty());
}

#[test]
fn markdown_front_matter() {
    let src = "---\ntitle: x\n---\nBody\n---\n";
    assert_eq!(names(&MarkdownExtractor, src), pairs(&[("Body", "h2")]));
    let toml = "+++\ntitle = 'x'\n+++\n# A\n";
    assert_eq!(names(&MarkdownExtractor, toml), pairs(&[("A", "h1")]));
    // Unclosed: `---` is a thematic break, so `a` is a paragraph, then `#`.
    let open = "---\na\n# B\n";
    assert_eq!(names(&MarkdownExtractor, open), pairs(&[("B", "h1")]));
}

#[test]
fn markdown_crlf_and_bom() {
    let src = "\u{feff}# Tïtle\r\n\r\nText\r\n## Sub ##\r\nUnder\r\n=====\r\n";
    let s = syms(&MarkdownExtractor, src);
    assert_eq!(s[0].0, "Tïtle");
    assert_eq!(s[0].2, "# Tïtle\r\n\r\nText\r\n## Sub ##");
    assert_eq!(s[1].0, "Sub");
    assert_eq!(s[2].0, "Under");
    let ex = MarkdownExtractor.extract(src);
    assert_eq!(
        (ex.symbols[0].span.start, ex.symbols[0].span.start_col),
        (3, 1)
    );
}

/// An unmatched quote, backtick or `/*` would make one token run to the end
/// of the file; each section is tokenized on its own instead.
#[test]
fn tokens_stay_inside_sections() {
    let src = "# A\nsee crates/*/src and \"open and `tick\n## B\ntext */ \"\n# C\nend\n";
    let s = syms(&MarkdownExtractor, src);
    assert_eq!(s.len(), 3);
    assert_eq!(
        s[0].2,
        "# A\nsee crates/*/src and \"open and `tick\n## B\ntext */ \"\n"
    );
    assert_eq!(s[2].2, "# C\nend");
}

#[test]
fn no_headings_means_unchanged_tokens() {
    for (ex, src) in [
        (
            &MarkdownExtractor as &dyn Extractor,
            "plain *text* with \"quotes\n/* and more\n",
        ),
        (&RstExtractor, "Just a paragraph.\n\n----\n\nAnother.\n"),
        (&AsciiDocExtractor, "----\n== listing\n----\n"),
    ] {
        let out = ex.extract(src);
        assert!(out.symbols.is_empty());
        assert_eq!(out.tokens, tokenize_with(src, TokenizerOptions::DEFAULT));
    }
}

// ---------------------------------------------------------------------------
// reStructuredText
// ---------------------------------------------------------------------------

#[test]
fn rst_fixture() {
    let s = syms(&RstExtractor, GUIDE_RST);
    let got: Vec<(&str, &str)> = s.iter().map(|x| (x.0.as_str(), x.1.as_str())).collect();
    assert_eq!(
        got,
        [
            ("User Guide", "section"),
            ("install", "target"),
            ("Installation", "section"),
            ("Configuration", "section"),
            ("config-file", "target"),
            ("Files", "section"),
            ("Usage", "section"),
        ]
    );
    let ex = RstExtractor.extract(GUIDE_RST);
    let kinds: Vec<SymbolKind> = ex.symbols.iter().map(|s| s.kind).collect();
    assert_eq!(kinds[1], SymbolKind::Other);
    assert!(kinds.iter().filter(|&&k| k == SymbolKind::Module).count() == 5);
    // The overline title holds everything; `Installation` (level 2) holds
    // `Configuration` and `Files` (level 3) and ends before `Usage`.
    assert!(
        s[0].2
            .starts_with("=============\n User Guide\n=============")
            && s[0].2.ends_with("=====")
    );
    assert!(s[2].2.starts_with("Installation\n============") && s[2].2.ends_with("Files\n-----"));
    assert_eq!(s[1].2, ".. _install:");
    assert!(s[3]
        .2
        .ends_with("Options are read from a file.\n\n.. _config-file:"));
    assert!(s[6].2.starts_with("Usage\n=====") && s[6].2.ends_with("=====  ====="));
}

#[test]
fn rst_rules() {
    // Too-short underline is text; a long-enough short one is a title.
    let src = "Title\n---\n\nAbc\n----\n\n  Indented\n  ========\n\n----\n\nText\n";
    assert_eq!(names(&RstExtractor, src), pairs(&[("Abc", "section")]));
    // Levels by first use: `-` first is level 1 here.
    let src = "A\n-\n\nB\n=\n\nC\n-\n";
    let ex = RstExtractor.extract(src);
    check(src, &ex);
    let spans: Vec<&str> = ex
        .symbols
        .iter()
        .map(|s| &src[s.span.start as usize..s.span.end as usize])
        .collect();
    assert_eq!(spans, ["A\n-\n\nB\n=", "B\n=", "C\n-"]);
    // Overline and underline styles of one character are different levels.
    let src = "====\nTop\n====\n\nSub\n===\n\n====\nTop2\n====\n";
    let ex = RstExtractor.extract(src);
    let names: Vec<&str> = ex.symbols.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, ["Top", "Sub", "Top2"]);
    assert_eq!(
        &src[ex.symbols[0].span.start as usize..ex.symbols[0].span.end as usize],
        "====\nTop\n====\n\nSub\n==="
    );
}

#[test]
fn rst_targets() {
    let src =
        ".. _plain:\n.. _`with space`: https://x.org\n.. __: anonymous\n.. _a:b: x\n.. note:: no\n";
    assert_eq!(
        names(&RstExtractor, src),
        pairs(&[
            ("plain", "target"),
            ("with space", "target"),
            ("a:b", "target")
        ])
    );
}

/// Quote and backtick adornments would swallow the title as one literal;
/// the title line is tokenized on its own.
#[test]
fn rst_quote_adornments_keep_title_tokens() {
    for src in [
        "\"\"\"\"\"\nTitle\n\"\"\"\"\"\n\nbody\n",
        "Title\n'''''\n\nbody\n",
        "```````\n Title\n```````\n\nbody\n",
        "Title\n\"\"\"\"\"\n\nbody\n",
    ] {
        let ex = RstExtractor.extract(src);
        check(src, &ex);
        assert_eq!(ex.symbols[0].name, "Title", "{src:?}");
        for word in ["Title", "body"] {
            assert!(
                ex.tokens.iter().any(|t| t.text == word),
                "{src:?} {word}: {:?}",
                ex.tokens
            );
        }
    }
}

/// An rst target cuts tokenization too, so a file with only targets is
/// tokenized in pieces.
#[test]
fn rst_targets_cut_tokens() {
    let src = "see \"quote\n.. _x:\nmore\" text\n";
    let ex = RstExtractor.extract(src);
    check(src, &ex);
    assert_eq!(ex.symbols.len(), 1);
    assert_ne!(ex.tokens, tokenize_with(src, TokenizerOptions::DEFAULT));
    let s = &ex.symbols[0].span;
    assert_eq!(&src[s.start as usize..s.end as usize], ".. _x:");
}

#[test]
fn rst_crlf_bom_unicode() {
    let src = "\u{feff}Überblick\r\n=========\r\n\r\nText \"open\r\n\r\nTeil\r\n----\r\n";
    let s = syms(&RstExtractor, src);
    assert_eq!(s[0].0, "Überblick");
    assert_eq!(
        s[0].2,
        "Überblick\r\n=========\r\n\r\nText \"open\r\n\r\nTeil\r\n----"
    );
    assert_eq!(s[1].0, "Teil");
}

// ---------------------------------------------------------------------------
// AsciiDoc
// ---------------------------------------------------------------------------

#[test]
fn asciidoc_fixture() {
    let s = syms(&AsciiDocExtractor, GUIDE_ADOC);
    let got: Vec<(&str, &str)> = s.iter().map(|x| (x.0.as_str(), x.1.as_str())).collect();
    assert_eq!(
        got,
        [
            ("Document Title", "h1"),
            ("Getting started", "h2"),
            ("Details", "h3"),
            ("Reference", "h2"),
            ("Markdown style", "h2"),
        ]
    );
    assert!(s[0].2.starts_with("= Document Title") && s[0].2.ends_with("## Markdown style"));
    assert!(s[1].2.ends_with("== in a comment block\n////"));
    assert_eq!(s[4].2, "## Markdown style");
}

#[test]
fn asciidoc_blocks() {
    let src = "====\n== in example\n====\n|===\n| == cell\n|===\n--\n== in open\n--\n```ruby\n== code\n```\n======= seven\n==no space\n\n== Real ==\n";
    assert_eq!(names(&AsciiDocExtractor, src), pairs(&[("Real", "h2")]));
}

#[test]
fn asciidoc_two_line_titles() {
    let src = "Document Title\n==============\nAuthor\n\nSection A\n---------\n\nSome text:\n----\ncode\n== in listing\n----\n\nDeep\n~~~~\n";
    let s = syms(&AsciiDocExtractor, src);
    let got: Vec<(&str, &str)> = s.iter().map(|x| (x.0.as_str(), x.1.as_str())).collect();
    assert_eq!(
        got,
        [
            ("Document Title", "h1"),
            ("Section A", "h2"),
            ("Deep", "h3")
        ]
    );
    assert!(s[1].2.starts_with("Section A\n---------") && s[1].2.ends_with("Deep\n~~~~"));
}

#[test]
fn asciidoc_titles_start_blocks() {
    // Mid-paragraph lines are text; `----` after text opens a listing.
    let src = "First line of a paragraph\nnext\n----\n== in listing\n----\n\nPara\n== not a title\n\n[[anchor]]\n[discrete]\n== Real\n\nCode\n----\nfoo\n----\n";
    let s = syms(&AsciiDocExtractor, src);
    let got: Vec<(&str, &str)> = s.iter().map(|x| (x.0.as_str(), x.1.as_str())).collect();
    // As in Asciidoctor, `Code` over `----` is a two-line title, and so is
    // `foo` over the next `----` (each starts a block, lengths within one).
    assert_eq!(got, [("Real", "h2"), ("Code", "h2"), ("foo", "h2")]);
}

/// Asciidoctor's two-line title rule: any line with a letter or digit that
/// does not start with `.`; otherwise the underline would open a block that
/// never closes and hide every later heading.
#[test]
fn asciidoc_two_line_titles_with_punctuation() {
    let src = "= Doc\n\n`git status` matters\n--------------------\n\n\"git bisect\" overview\n~~~~~~~~~~~~~~~~~~~~~\n\n`commit`\n^^^^^^^^\n\n.Not a title\n------------\nlisting\n------------\n\n== Later\n";
    let s = syms(&AsciiDocExtractor, src);
    let got: Vec<(&str, &str)> = s.iter().map(|x| (x.0.as_str(), x.1.as_str())).collect();
    assert_eq!(
        got,
        [
            ("Doc", "h1"),
            ("`git status` matters", "h2"),
            ("\"git bisect\" overview", "h3"),
            ("`commit`", "h4"),
            ("Later", "h2"),
        ]
    );
}

/// Preprocessor directives, includes, anchors and block titles do not hide
/// the heading after them.
#[test]
fn asciidoc_metadata_lines_before_headings() {
    let src = "= Doc\n\nifdef::env-github[]\n:tip-caption: x\nendif::[]\n== After ifdef\n\ninclude::a.adoc[]\n== After include\n\ntext\n[[anchor]]\n== After anchor\n\n.Block title\n== After block title\n\ntext\ninclude::b.adoc[]\n== After include in para\n";
    let names: Vec<String> = syms(&AsciiDocExtractor, src)
        .into_iter()
        .map(|x| x.0)
        .collect();
    assert_eq!(
        names,
        [
            "Doc",
            "After ifdef",
            "After include",
            "After anchor",
            "After block title",
            "After include in para"
        ]
    );
}

/// A title indented with Unicode whitespace (trimmed, but not by `indent`)
/// must not split a character.
#[test]
fn rst_unicode_whitespace_before_title() {
    for src in [
        "=====\n\u{a0}éa\n=====\nbody\n",
        "======\n\u{3000}éa\n======\nbody\n",
    ] {
        let ex = RstExtractor.extract(src);
        check(src, &ex);
        assert_eq!(ex.symbols[0].name, "éa");
    }
}

/// git/git `rev-list-options.adoc`: a two-line title after stacked
/// conditional directives.
#[test]
fn asciidoc_two_line_title_after_stacked_conditionals() {
    let src = "== Options\n\ntext\n\nifndef::git-shortlog[]\nifdef::git-rev-list[]\nBisection Helpers\n~~~~~~~~~~~~~~~~~\n\nmore\nendif::git-rev-list[]\n\nifdef::env-github[]\n== After ifdef\nendif::[]\n== After endif\n\ninclude::x.adoc[]\n== After include\n";
    let got: Vec<(String, String)> = syms(&AsciiDocExtractor, src)
        .into_iter()
        .map(|x| (x.0, x.1))
        .collect();
    assert_eq!(
        got,
        pairs(&[
            ("Options", "h2"),
            ("Bisection Helpers", "h3"),
            ("After ifdef", "h2"),
            ("After endif", "h2"),
            ("After include", "h2"),
        ])
    );
}

/// Only a whole `[...]` line is block metadata, and a `.Title` line inside a
/// paragraph is text: neither lets a following `==` line become a heading.
#[test]
fn asciidoc_paragraph_text_that_looks_like_metadata() {
    for src in [
        "Para\n[1] a footnote\n== x\n",
        "Para\n[link](x)\n== x\n",
        "Para\n.5 seconds later\n== x\n",
    ] {
        assert!(names(&AsciiDocExtractor, src).is_empty(), "{src:?}");
    }
}

#[test]
fn asciidoc_crlf_bom() {
    let src = "\u{feff}= Tïtle\r\n\r\n== Ünder\r\ntext\r\n";
    let s = syms(&AsciiDocExtractor, src);
    assert_eq!(s[0].2, "= Tïtle\r\n\r\n== Ünder\r\ntext");
    assert_eq!(s[1].2, "== Ünder\r\ntext");
}

// ---------------------------------------------------------------------------
// Shared
// ---------------------------------------------------------------------------

#[test]
fn long_names_are_capped() {
    let long = "x".repeat(MAX_NAME_CHARS + 50);
    let s = syms(&MarkdownExtractor, &format!("# {long}\n"));
    assert_eq!(s[0].0.chars().count(), MAX_NAME_CHARS);
}

#[test]
fn metadata() {
    assert_eq!(MarkdownExtractor.language(), "md");
    assert_eq!(MarkdownExtractor.extensions(), ["md", "markdown", "mdx"]);
    assert_eq!(RstExtractor.language(), "rst");
    assert_eq!(RstExtractor.extensions(), ["rst"]);
    assert_eq!(AsciiDocExtractor.language(), "adoc");
    assert_eq!(AsciiDocExtractor.extensions(), ["adoc", "asciidoc"]);
    assert!(MarkdownExtractor.version().starts_with("md-scan-1+tok"));
    assert!(RstExtractor.version().starts_with("rst-scan-1+tok"));
    assert!(AsciiDocExtractor.version().starts_with("adoc-scan-1+tok"));
}

/// Many headings, deep nesting, and long runs of fences, adornments or
/// quotes stay linear.
#[test]
fn pathological_inputs_are_linear() {
    let shapes: &[(&dyn Extractor, &str)] = &[
        (&MarkdownExtractor, "# a\n"),
        (
            &MarkdownExtractor,
            "# a\n## b\n### c\n#### d\n##### e\n###### f\n",
        ),
        (&MarkdownExtractor, "a\n=\n"),
        (&MarkdownExtractor, "```\n"),
        (&MarkdownExtractor, "\" /* `\n# x\n"),
        (&MarkdownExtractor, "line\n"),
        (&RstExtractor, "T\n=\n\n"),
        (&RstExtractor, "====\nx\n====\n\n"),
        (&RstExtractor, ".. _a:\n"),
        (&RstExtractor, "=\n"),
        (&AsciiDocExtractor, "== a\n"),
        (&AsciiDocExtractor, "----\n"),
    ];
    for (ex, shape) in shapes {
        let src = shape.repeat(200_000 / shape.len() + 1);
        let t = std::time::Instant::now();
        let out = ex.extract(&src);
        assert!(t.elapsed() < std::time::Duration::from_secs(5), "{shape:?}");
        assert!(out.tokens.len() <= src.len());
    }
}

/// Proptest cases: `PROPTEST_CASES` if set, else 512.
fn cases() -> u32 {
    std::env::var("PROPTEST_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(512)
}

const ALPHABET: &str = "[a-z#=\\-~`\"*/._: \t\n\r>|<!+é\u{feff}\u{a0}\u{3000}]{0,160}";

proptest! {
    #![proptest_config(ProptestConfig::with_cases(cases()))]

    /// Any input: exact spans, nested symbols, no token leaving a symbol.
    #[test]
    fn markdown_spans(src in ALPHABET) {
        check(&src, &MarkdownExtractor.extract(&src));
    }

    #[test]
    fn rst_spans(src in ALPHABET) {
        check(&src, &RstExtractor.extract(&src));
    }

    #[test]
    fn asciidoc_spans(src in ALPHABET) {
        check(&src, &AsciiDocExtractor.extract(&src));
    }

    /// Line-shaped soup, so headings, fences and adornments actually occur.
    #[test]
    fn line_soup(lines in proptest::collection::vec(
        prop_oneof![
            Just("# h".to_string()), Just("## h2 ##".to_string()), Just("===".to_string()),
            Just("---".to_string()), Just("```".to_string()), Just("~~~".to_string()),
            Just("".to_string()), Just("text \"q".to_string()), Just("a /* b".to_string()),
            Just(".. _t:".to_string()), Just("== s".to_string()), Just("----".to_string()),
            Just("<!--".to_string()), Just("-->".to_string()), Just("\u{feff}é`".to_string()),
            Just("    # code".to_string()), Just("\u{a0}é\u{3000}a".to_string()), Just("- item".to_string()), Just("\r".to_string()),
        ],
        0..40,
    )) {
        let src = lines.join("\n");
        for ex in [&MarkdownExtractor as &dyn Extractor, &RstExtractor, &AsciiDocExtractor] {
            check(&src, &ex.extract(&src));
        }
    }

    /// Spliced fixtures with random noise inserted keep exact spans.
    #[test]
    fn fixture_mutations(at in 0usize..800, noise in "[#=\\-`\"\n\r\u{feff}]{0,4}") {
        for (ex, fixture) in [
            (&MarkdownExtractor as &dyn Extractor, GUIDE_MD),
            (&RstExtractor, GUIDE_RST),
            (&AsciiDocExtractor, GUIDE_ADOC),
        ] {
            let mut src = fixture.to_string();
            let mut at = at.min(src.len());
            while !src.is_char_boundary(at) { at -= 1; }
            src.insert_str(at, &noise);
            check(&src, &ex.extract(&src));
        }
    }
}
