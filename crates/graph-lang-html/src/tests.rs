use super::*;
use proptest::prelude::*;

type Sym = (String, String, String);

fn syms(src: &str) -> Vec<Sym> {
    let ex = HtmlExtractor.extract(src);
    assert!(!ex.has_errors);
    assert_nested(&ex);
    ex.symbols
        .into_iter()
        .map(|s| {
            assert_eq!(s.kind, SymbolKind::Other);
            let text = src[s.span.start as usize..s.span.end as usize].to_string();
            (s.name, s.lang_kind.unwrap(), text)
        })
        .collect()
}

pub(crate) fn assert_nested(ex: &Extraction) {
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

#[test]
fn elements_with_ids_and_special_tags() {
    let src = r#"<!DOCTYPE html>
<html><body>
<div id="main" class='x'>
  <p>27" monitor, don't <b id=bold>b</b></p>
  <img id="logo" src="a.png">
  <br/>
  <form id='f1'><input id="q"></form>
</div>
<script>if (a < b && "</div>") { x(); }</script>
<style>p { color: red }</style>
<template><span id="t"></span></template>
</body></html>
"#;
    let s = syms(src);
    let get = |n: &str| {
        s.iter()
            .find(|x| x.0 == n)
            .unwrap_or_else(|| panic!("{n} in {s:#?}"))
    };
    assert_eq!(get("main").1, "element");
    assert!(get("main").2.starts_with("<div id=\"main\"") && get("main").2.ends_with("</div>"));
    assert_eq!(get("bold").2, "<b id=bold>b</b>");
    assert_eq!(get("logo").2, "<img id=\"logo\" src=\"a.png\">");
    assert_eq!(get("f1").1, "form");
    assert_eq!(get("q").2, "<input id=\"q\">");
    assert_eq!(get("script").1, "script");
    assert!(get("script").2.ends_with("</script>"));
    assert_eq!(get("style").1, "style");
    assert_eq!(get("template").1, "template");
    assert_eq!(get("t").1, "element");
    assert_eq!(s.len(), 9);
}

#[test]
fn mismatched_and_unclosed_tags() {
    // `<p>` is closed implicitly by `</div>`: it keeps only its start tag.
    let s = syms("<div id=a><p id=b>text</div><span id=c>open");
    assert_eq!(s[0].2, "<div id=a><p id=b>text</div>");
    assert_eq!(s[1].2, "<p id=b>");
    assert_eq!(s[2].2, "<span id=c>");
    // Close tag with no opener is ignored.
    let s = syms("</div><i id=x></i>");
    assert_eq!(s[0].2, "<i id=x></i>");
}

#[test]
fn bom_and_non_ascii_positions() {
    let src = "\u{feff}<p>é</p>\n  <div id=\"ü\"></div>";
    let ex = HtmlExtractor.extract(src);
    let d = &ex.symbols[0];
    assert_eq!(d.name, "ü");
    assert_eq!((d.span.start_line, d.span.start_col), (2, 3));
}

#[test]
fn malformed_input_degrades() {
    for src in [
        "<",
        "<div",
        "<div id=",
        "</",
        "<script>",
        "<a id='x",
        "<<>>",
        "<!-- <div id=a>",
        "",
    ] {
        let ex = HtmlExtractor.extract(src);
        assert!(!ex.has_errors, "{src}");
        assert_nested(&ex);
    }
    // Tags inside comments are not elements.
    assert!(syms("<!-- <div id=a></div> -->").is_empty());
}

proptest! {
    #[test]
    fn tag_soup_keeps_spans_valid(
        parts in proptest::collection::vec(
            prop_oneof![
                Just("<div id=a>"), Just("</div>"), Just("<p id='b'>"), Just("</p>"),
                Just("<br/>"), Just("<script>"), Just("</script>"), Just("<form>"),
                Just("</form>"), Just("<"), Just(">"), Just("\""), Just("'"), Just("x"),
                Just("<!--"), Just("-->"), Just("/"), Just("<img id=i>"), Just("\n"),
            ],
            0..40,
        )
    ) {
        let src = parts.concat();
        let ex = HtmlExtractor.extract(&src);
        prop_assert!(!ex.has_errors);
        for s in &ex.symbols {
            prop_assert!(s.span.start < s.span.end && s.span.end as usize <= src.len());
        }
        assert_nested(&ex);
    }
}

/// `scan_elements` as it was before it kept count of what is open: it
/// searches the stack at each end tag, and ahead at each raw-text element.
fn scan_by_search(
    tokens: &[TokenDecl],
    opaque: &[(&str, &str)],
    classify: impl Fn(&Tag) -> Option<(String, String)>,
) -> Vec<SymbolDecl> {
    // (lowercased name, start-tag token index, start-tag end index, symbol slot)
    let mut stack: Vec<(String, usize, usize, Option<usize>)> = Vec::new();
    let mut out: Vec<SymbolDecl> = Vec::new();
    let span = |a: usize, b: usize| span_between(&tokens[a].span, &tokens[b].span);
    let mut i = 0;
    while i < tokens.len() {
        if let Some(j) = skip_opaque(tokens, i, opaque) {
            i = j;
            continue;
        }
        let t = &tokens[i];
        if t.text != "<" || t.class == TokenClass::Comment {
            i += 1;
            continue;
        }
        // End tag: `<` `/` name ... `>`.
        if let Some(close) = end_tag(tokens, i, opaque) {
            let (name, end) = close;
            if let Some(pos) = stack.iter().rposition(|e| e.0 == name) {
                // Unmatched inner tags keep their start-tag spans.
                stack.truncate(pos + 1);
                let (_, start, _, slot) = stack.pop().unwrap();
                if let Some(s) = slot {
                    out[s].span = span(start, end);
                }
            }
            i = end + 1;
            continue;
        }
        let Some(tag) = start_tag(tokens, i, opaque) else {
            i += 1;
            continue;
        };
        let slot = classify(&tag).map(|(name, lang)| {
            out.push(SymbolDecl {
                owner: None,
                name,
                kind: SymbolKind::Other,
                lang_kind: Some(lang),
                span: span(tag.start, tag.end),
            });
            out.len() - 1
        });
        let lower = tag.name.to_ascii_lowercase();
        i = tag.end + 1;
        if tag.self_closing || VOID.contains(&lower.as_str()) {
            continue;
        }
        if RAW_TEXT.contains(&lower.as_str()) {
            // Jump to the matching close tag, if any; else treat as unclosed.
            let mut j = i;
            while j < tokens.len() {
                if let Some(k) = skip_opaque(tokens, j, opaque) {
                    j = k;
                    continue;
                }
                if tokens[j].text == "<" {
                    if let Some((name, end)) = end_tag(tokens, j, opaque) {
                        if name == lower {
                            if let Some(s) = slot {
                                out[s].span = span(tag.start, end);
                            }
                            i = end + 1;
                            break;
                        }
                    }
                }
                j += 1;
            }
            if j >= tokens.len() {
                i = tag.end + 1;
                // Unclosed raw-text element: keep scanning after its start tag.
            }
            continue;
        }
        stack.push((lower, tag.start, tag.end, slot));
    }
    out
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(2000))]

    /// Counting what is open changes no symbol.
    #[test]
    fn counting_changes_nothing(
        parts in proptest::collection::vec(
            "(<a id=a>|<b id=b>|<B id=c>|</a>|</b>|</B>|</c>|</a |<script>|<script id=d>|</script>|</SCRIPT>|<title>|</title>|<style>|</style>|<form>|</form>|<br>|<i id=e/>|<%|<%=|%>|<!--|-->|\"|'|<|>|x| )",
            0..60,
        )
    ) {
        let src = parts.concat();
        for dialect in [HTML_TOKENIZER, TokenizerOptions { aspx: true, ..HTML_TOKENIZER }] {
            let tokens = tokenize_with(&src, dialect);
            for opaque in [&[][..], &[("<%", "%>")][..]] {
                prop_assert_eq!(
                    scan_elements(&tokens, opaque, html_symbol),
                    scan_by_search(&tokens, opaque, html_symbol),
                    "{}", src
                );
            }
        }
    }
}

/// End tags that match nothing and raw-text elements that never close stay
/// linear: with a search for each, 1 MB takes minutes.
#[test]
fn unmatched_tags_are_linear() {
    let n = 1_048_576 / 8;
    for (a, b) in [("<a>", "</b>"), ("<a>", "<script>"), ("<title>", "<style>")] {
        let src = format!("{}{}", a.repeat(n), b.repeat(n));
        let start = std::time::Instant::now();
        HtmlExtractor.extract(&src);
        let took = start.elapsed();
        assert!(
            took < std::time::Duration::from_secs(10),
            "{a} {b}: {took:?}"
        );
    }
}

/// At most `MAX_DEPTH` symbols nest, and what follows a deeper nest is found, in
/// the right declaration (#463).
#[test]
fn symbols_nest_to_a_limit() {
    for (open, close) in [("<div id=\"a\">", "</div>"), ("<form id=\"a\">", "</form>")] {
        for n in [MAX_DEPTH - 2, MAX_DEPTH - 1, MAX_DEPTH, 3 * MAX_DEPTH] {
            let src = format!(
                "<div id=\"outer\">{}{}<p id=\"w\"></p></div><p id=\"z\"></p>",
                open.repeat(n),
                close.repeat(n)
            );
            let s = syms(&src);
            let count = |name: &str| s.iter().filter(|x| x.0 == name).count();
            assert_eq!(count("a"), n.min(MAX_DEPTH - 1), "{open:?} {n}");
            let text = |name: &str| &s.iter().find(|x| x.0 == name).expect(name).2;
            assert!(text("outer").contains(text("w").as_str()), "{open:?} {n}");
            assert!(!text("outer").contains(text("z").as_str()), "{open:?} {n}");
        }
    }
}

/// Elements left open span their start tag only, so any number of them nest
/// in nothing.
#[test]
fn unclosed_elements_do_not_count_as_nesting() {
    let src = "<p id=\"a\">".repeat(3 * MAX_DEPTH) + "<b id=\"z\"></b>";
    assert_eq!(syms(&src).len(), 3 * MAX_DEPTH + 1);
}
