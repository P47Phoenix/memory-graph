use super::*;
use proptest::prelude::*;

type Sym = (String, SymbolKind, String, String);

fn syms(src: &str) -> Vec<Sym> {
    let ex = TerraformExtractor.extract(src);
    assert!(!ex.has_errors, "unexpected has_errors");
    check_spans(src, &ex);
    assert_nested(&ex);
    ex.symbols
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

/// Every token's text is its source slice, tokens are ordered and disjoint,
/// and every span's line and column match its byte offsets.
fn check_spans(src: &str, ex: &Extraction) {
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
}

/// Every pair of spans nests or is disjoint (what the store requires).
fn assert_nested(ex: &Extraction) {
    for a in &ex.symbols {
        for b in &ex.symbols {
            let (a, b) = (&a.span, &b.span);
            let disjoint = a.end <= b.start || b.end <= a.start;
            let nested =
                (a.start <= b.start && b.end <= a.end) || (b.start <= a.start && a.end <= b.end);
            assert!(disjoint || nested, "partial overlap {a:?} {b:?}");
        }
    }
}

const MAIN_TF: &str = include_str!("../tests/fixtures/main.tf");
const VARIABLES_TF: &str = include_str!("../tests/fixtures/variables.tf");
const OUTPUTS_TF: &str = include_str!("../tests/fixtures/outputs.tf");

#[test]
fn main_tf_blocks() {
    let s = syms(MAIN_TF);
    let tf = find(&s, "terraform");
    assert_eq!((tf.1, tf.2.as_str()), (SymbolKind::Other, "terraform"));
    let p = find(&s, "aws");
    assert_eq!((p.1, p.2.as_str()), (SymbolKind::Other, "provider"));
    let b = find(&s, "aws_s3_bucket.logs");
    assert_eq!((b.1, b.2.as_str()), (SymbolKind::Variable, "resource"));
    assert!(b.3.starts_with("resource \"aws_s3_bucket\" \"logs\" {"));
    assert!(b.3.ends_with('}'));
    let cdn = find(&s, "aws_cloudfront_distribution.cdn");
    assert!(cdn.3.contains("origin {") && cdn.3.ends_with('}'));
    let d = find(&s, "aws_iam_policy_document.redirect");
    assert_eq!((d.1, d.2.as_str()), (SymbolKind::Variable, "data"));
    let m = find(&s, "maintenance_page");
    assert_eq!((m.1, m.2.as_str()), (SymbolKind::Module, "module"));
    let l = find(&s, "bucket_name");
    assert_eq!((l.1, l.2.as_str()), (SymbolKind::Variable, "local"));
    assert_eq!(l.3, "bucket_name = \"${var.prefix}-logs\"");
    let tags = find(&s, "common_tags");
    assert!(tags.3.starts_with("common_tags = {") && tags.3.ends_with('}'));
    let dy = find(&s, "ingress");
    assert_eq!((dy.1, dy.2.as_str()), (SymbolKind::Other, "dynamic"));
    // Unlabeled nested blocks are not symbols.
    assert!(!s.iter().any(|x| x.0 == "origin" || x.0 == "lifecycle"));
    // The heredoc body (with braces, quotes and `/*`) is one literal.
    let ud = find(&s, "aws_instance.web");
    assert!(ud.3.contains("EOT\n  tags"));
}

#[test]
fn variables_and_outputs() {
    let s = syms(VARIABLES_TF);
    let v = find(&s, "prefix");
    assert_eq!((v.1, v.2.as_str()), (SymbolKind::Variable, "variable"));
    assert!(v.3.starts_with("variable \"prefix\" {") && v.3.ends_with('}'));
    find(&s, "enable_cdn");
    let s = syms(OUTPUTS_TF);
    let o = find(&s, "cdn_domain");
    assert_eq!((o.1, o.2.as_str()), (SymbolKind::Other, "output"));
}

#[test]
fn exact_spans() {
    let src = "# c\nresource \"aws_s3_bucket\" \"logs\" {\n  bucket = \"x\"\n}\n";
    let ex = TerraformExtractor.extract(src);
    let s = &ex.symbols[0];
    assert_eq!(s.name, "aws_s3_bucket.logs");
    assert_eq!(
        s.span,
        Span {
            start: 4,
            end: src.len() as u32 - 1,
            start_line: 2,
            start_col: 1,
            end_line: 4,
            end_col: 2,
        }
    );
    // The labels are split so the bare names are identifier tokens.
    let t: Vec<(&str, TokenClass)> = ex
        .tokens
        .iter()
        .map(|t| (t.text.as_str(), t.class))
        .collect();
    assert_eq!(
        &t[..8],
        &[
            ("# c", TokenClass::Comment),
            ("resource", TokenClass::Identifier),
            ("\"", TokenClass::Punctuation),
            ("aws_s3_bucket", TokenClass::Identifier),
            ("\"", TokenClass::Punctuation),
            ("\"", TokenClass::Punctuation),
            ("logs", TokenClass::Identifier),
            ("\"", TokenClass::Punctuation),
        ]
    );
    let logs = &ex.tokens[6];
    assert_eq!(
        (logs.span.start_line, logs.span.start_col, logs.span.end_col),
        (2, 27, 31)
    );
    // A value string stays one literal with its quotes.
    assert!(ex
        .tokens
        .iter()
        .any(|t| t.text == "\"x\"" && t.class == TokenClass::Literal));
}

#[test]
fn templates_are_one_literal() {
    let src = "locals {\n  a = \"${lookup(var.m, \"k}\")}-x\"\n  b = \"%{ if var.c }y%{ endif }\"\n  c = \"$${not} {\"\n}\n";
    let ex = TerraformExtractor.extract(src);
    assert!(!ex.has_errors);
    check_spans(src, &ex);
    let lits: Vec<&str> = ex
        .tokens
        .iter()
        .filter(|t| t.class == TokenClass::Literal)
        .map(|t| t.text.as_str())
        .collect();
    assert_eq!(
        lits,
        [
            "\"${lookup(var.m, \"k}\")}-x\"",
            "\"%{ if var.c }y%{ endif }\"",
            "\"$${not} {\""
        ]
    );
    let names: Vec<&str> = ex.symbols.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, ["locals", "a", "b", "c"]);
}

#[test]
fn heredocs() {
    let src = "x = <<-EOF\n  {\"a\": \"b\n  rm /tmp/*\n  EOF\ny = <<EOT\nEOFX\nEOT\nz = 1\n";
    let ex = HclExtractor.extract(src);
    assert!(!ex.has_errors);
    check_spans(src, &ex);
    let s = syms_of(&ex, src);
    assert_eq!(
        s,
        [
            ("x", "x = <<-EOF\n  {\"a\": \"b\n  rm /tmp/*\n  EOF"),
            ("y", "y = <<EOT\nEOFX\nEOT"),
            ("z", "z = 1"),
        ]
    );
}

fn syms_of<'a>(ex: &'a Extraction, src: &'a str) -> Vec<(&'a str, &'a str)> {
    ex.symbols
        .iter()
        .map(|s| {
            (
                s.name.as_str(),
                &src[s.span.start as usize..s.span.end as usize],
            )
        })
        .collect()
}

#[test]
fn comment_styles() {
    let src = "# a {\n// b {\n/* c\n { */\nvariable \"v\" {} // {\n";
    let s = syms(src);
    assert_eq!(s.len(), 1);
    assert_eq!(s[0].3, "variable \"v\" {}");
    let ex = TerraformExtractor.extract(src);
    assert_eq!(
        ex.tokens
            .iter()
            .filter(|t| t.class == TokenClass::Comment)
            .count(),
        4
    );
}

#[test]
fn tfvars_attributes() {
    let src = "region = \"us-east-1\"\ntags = {\n  team = \"x\"\n}\ncount = 2 # n\n";
    let s = syms(src);
    let names: Vec<(&str, &str)> = s.iter().map(|x| (x.0.as_str(), x.2.as_str())).collect();
    assert_eq!(
        names,
        [
            ("region", "attribute"),
            ("tags", "attribute"),
            ("count", "attribute")
        ]
    );
    assert_eq!(s[1].3, "tags = {\n  team = \"x\"\n}");
    assert_eq!(s[2].3, "count = 2");
}

#[test]
fn hcl_generic_blocks() {
    let src = "source \"amazon-ebs\" \"ubuntu\" {\n  ami = \"x\"\n}\nbuild {\n  provisioner \"shell\" {\n    inline = [\"a\"]\n  }\n}\n";
    let ex = HclExtractor.extract(src);
    let s = syms_of(&ex, src);
    let names: Vec<&str> = s.iter().map(|x| x.0).collect();
    assert_eq!(names, ["amazon-ebs.ubuntu", "build", "shell"]);
}

#[test]
fn keywords() {
    let src = "a = true\nb = [for x in y : x if x != null]\nc = var.if\n";
    let ex = TerraformExtractor.extract(src);
    let kw: Vec<&str> = ex
        .tokens
        .iter()
        .filter(|t| t.class == TokenClass::Keyword)
        .map(|t| t.text.as_str())
        .collect();
    assert_eq!(kw, ["true", "for", "in", "if", "null"]);
}

#[test]
fn errors_give_tokens_only() {
    for src in [
        "resource \"a\" \"b\" {\n",
        "resource \"a\" \"b\" {}\n}\n",
        "x = \"open\ny = 1\n",
        "x = <<EOF\nnever closed\n",
        "x = (1]\n",
    ] {
        let ex = TerraformExtractor.extract(src);
        assert!(ex.has_errors, "{src:?}");
        assert!(ex.symbols.is_empty(), "{src:?}");
        check_spans(src, &ex);
    }
}

#[test]
fn unicode_and_bom_positions() {
    let src = "\u{feff}variable \"é\" {\n  d = \"ü\"\n}\nresource \"t\" \"名\" {}\n";
    let s = syms(src);
    assert_eq!(find(&s, "t.名").3, "resource \"t\" \"名\" {}");
    find(&s, "é");
}

#[test]
fn deep_nesting_is_bounded() {
    let mut src = String::new();
    for i in 0..200 {
        src.push_str(&format!("b \"l{i}\" {{\n"));
    }
    src.push_str(&"}\n".repeat(200));
    let ex = HclExtractor.extract(&src);
    assert!(!ex.has_errors);
    assert_eq!(ex.symbols.len(), MAX_DEPTH + 1);
}

#[test]
fn metadata() {
    assert_eq!(TerraformExtractor.language(), "tf");
    assert_eq!(TerraformExtractor.extensions(), ["tf", "tfvars"]);
    assert_eq!(HclExtractor.language(), "hcl");
    assert_eq!(HclExtractor.extensions(), ["hcl"]);
    assert!(TerraformExtractor
        .version()
        .starts_with("hcl-tf-scan-1+tok"));
    assert!(HclExtractor.version().starts_with("hcl-scan-1+tok"));
}

/// Unclosed interpolations and heredocs, and long runs of words, stay
/// linear (each would rescan the rest of the file otherwise).
#[test]
fn pathological_runs_are_linear() {
    for shape in ["x = \"${", "<<A\n", "a ", "\"${\"", "a b = "] {
        let src = shape.repeat(40_000);
        let t = std::time::Instant::now();
        let ex = HclExtractor.extract(&src);
        assert!(t.elapsed() < std::time::Duration::from_secs(5), "{shape:?}");
        for tok in &ex.tokens {
            assert_eq!(
                &src[tok.span.start as usize..tok.span.end as usize],
                tok.text
            );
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

/// A BOM inside a label is not a column (as in the shared tokenizer).
#[test]
fn bom_inside_label() {
    let src = "data \"ab\u{feff}c\" \"d\" {}\n";
    let ex = TerraformExtractor.extract(src);
    check_spans(src, &ex);
    assert_eq!(ex.symbols[0].name, "ab\u{feff}c.d");
}

/// Only a line that is exactly the delimiter closes a heredoc.
#[test]
fn heredoc_needs_whole_delimiter_line() {
    let src = "x = <<EOF\nEOFX\nEOF_MORE\n  EOF  \ny = 1\n";
    let ex = HclExtractor.extract(src);
    assert!(!ex.has_errors);
    let s = syms_of(&ex, src);
    assert_eq!(
        s,
        [("x", "x = <<EOF\nEOFX\nEOF_MORE\n  EOF"), ("y", "y = 1")]
    );
}

/// CRLF line ends: heredoc closed by `EOT\r\n`, attribute values end at `\r\n`.
#[test]
fn crlf_line_ends() {
    let src = "a = <<-EOT\r\n  body {\r\n  EOT\r\nb = \"x\"\r\nresource \"t\" \"n\" {\r\n  c = 1\r\n}\r\n";
    let ex = TerraformExtractor.extract(src);
    assert!(!ex.has_errors);
    check_spans(src, &ex);
    let s = syms_of(&ex, src);
    assert_eq!(
        s,
        [
            ("a", "a = <<-EOT\r\n  body {\r\n  EOT"),
            ("b", "b = \"x\""),
            ("t.n", "resource \"t\" \"n\" {\r\n  c = 1\r\n}"),
        ]
    );
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(cases()))]

    /// Any input: exact token and symbol spans, nested symbols, no panic.
    #[test]
    fn spans_match_source(src in "[a-z\"{}()\\[\\]=$%<#/*\\\\\n \t.é\u{feff}-]{0,120}") {
        let ex = TerraformExtractor.extract(&src);
        check_spans(&src, &ex);
        assert_nested(&ex);
    }

    /// Spliced fixtures with random noise inserted keep exact spans.
    #[test]
    fn fixture_mutations(at in 0usize..2000, noise in "[\"{}$<#\n]{0,4}") {
        let mut src = MAIN_TF.to_string();
        let mut at = at.min(src.len());
        while !src.is_char_boundary(at) { at -= 1; }
        src.insert_str(at, &noise);
        let ex = TerraformExtractor.extract(&src);
        check_spans(&src, &ex);
        assert_nested(&ex);
    }
}
