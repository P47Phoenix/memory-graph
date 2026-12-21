use super::*;
use graph_core::{SymbolKind, TokenClass};
use proptest::prelude::*;

/// (name, kind, lang_kind, source text of the span)
type Sym = (String, SymbolKind, String, String);

const CSPROJ: &str = include_str!("../tests/fixtures/Sample.csproj");
const POM: &str = include_str!("../tests/fixtures/pom.xml");
const LAYOUT: &str = include_str!("../tests/fixtures/layout.xml");
const STRINGS: &str = include_str!("../tests/fixtures/strings.xml");
const XAML: &str = include_str!("../tests/fixtures/MainWindow.xaml");
const PLIST: &str = include_str!("../tests/fixtures/Info.plist");
const MAPPER: &str = include_str!("../tests/fixtures/mapper.xml");

const FIXTURES: &[&str] = &[CSPROJ, POM, LAYOUT, STRINGS, XAML, PLIST, MAPPER];

fn syms(src: &str) -> Vec<Sym> {
    let out = XmlExtractor.extract(src);
    check(src, &out);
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

fn names(s: &[Sym]) -> Vec<&str> {
    s.iter().map(|x| x.0.as_str()).collect()
}

fn find<'a>(s: &'a [Sym], name: &str) -> &'a Sym {
    s.iter()
        .find(|x| x.0 == name)
        .unwrap_or_else(|| panic!("{name} not in {:?}", names(s)))
}

fn errors(src: &str) -> bool {
    let out = XmlExtractor.extract(src);
    check(src, &out);
    out.has_errors
}

/// Line and column (1-based, Unicode scalars, BOM not counted) of every
/// byte offset of `src` (offsets inside a character repeat its start's).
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

/// Symbol spans sorted outermost first, checked to nest or be disjoint;
/// returns each symbol's nesting depth (1 = inside no other symbol).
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

/// Exact token and symbol spans, tokens in order and disjoint and covering
/// every character but whitespace, symbols nested or disjoint, no token
/// crossing a symbol boundary, symbols nested no deeper than `MAX_DEPTH`. Linear-ish, so large inputs can
/// be checked too.
fn check(src: &str, ex: &Extraction) {
    let lc = line_cols(src);
    let mut prev_end = 0;
    for t in &ex.tokens {
        let (a, b) = (t.span.start as usize, t.span.end as usize);
        assert!(a >= prev_end, "tokens overlap at {a} in {src:?}");
        let gap = &src[prev_end..a];
        assert!(
            gap.chars().all(|c| c.is_whitespace() || c == '\u{feff}'),
            "text {gap:?} before byte {a} has no token in {src:?}"
        );
        prev_end = b;
        assert_eq!(src.get(a..b), Some(t.text.as_str()), "{src:?}");
        assert!(!t.text.is_empty());
        assert_eq!(lc[a], (t.span.start_line, t.span.start_col));
        assert_eq!(lc[b], (t.span.end_line, t.span.end_col));
    }
    let tail = &src[prev_end..];
    assert!(
        tail.chars().all(|c| c.is_whitespace() || c == '\u{feff}'),
        "text {tail:?} at the end has no token in {src:?}"
    );
    if ex.has_errors {
        assert!(ex.symbols.is_empty());
    }
    assert!(ex.symbols.len() <= MAX_SYMBOLS);
    let spans: Vec<graph_core::Span> = ex.symbols.iter().map(|s| s.span).collect();
    let depth = nesting(&spans);
    // A token crosses position `x` when it starts before and ends after it.
    let crosses = |x: u32| {
        let k = ex.tokens.partition_point(|t| t.span.end <= x);
        ex.tokens.get(k).is_some_and(|t| t.span.start < x)
    };
    for (s, d) in ex.symbols.iter().zip(depth) {
        let sp = &s.span;
        let (a, b) = (sp.start as usize, sp.end as usize);
        assert!(a < b && src.get(a..b).is_some(), "{sp:?} in {src:?}");
        assert_eq!(lc[a], (sp.start_line, sp.start_col));
        assert_eq!(lc[b], (sp.end_line, sp.end_col));
        assert!(!s.name.is_empty() && s.name.chars().count() <= MAX_NAME_CHARS);
        let lk = s.lang_kind.as_deref().unwrap_or_default();
        assert!(
            LANG_KINDS.contains(&lk),
            "lang_kind {lk:?} not in LANG_KINDS"
        );
        assert_eq!(s.name.trim(), s.name);
        assert!(
            !crosses(sp.start) && !crosses(sp.end),
            "a token crosses {s:?} in {src:?}"
        );
        assert!(
            src[a..].starts_with('<') && src[..b].ends_with('>'),
            "{s:?}"
        );
        assert!(d <= MAX_DEPTH, "{s:?} at depth {d}");
    }
}

fn triples(s: &[Sym]) -> Vec<(&str, SymbolKind, &str)> {
    s.iter()
        .map(|x| (x.0.as_str(), x.1, x.2.as_str()))
        .collect()
}

#[test]
fn msbuild_fixture() {
    let s = syms(CSPROJ);
    use SymbolKind::*;
    assert_eq!(
        triples(&s),
        [
            ("OutputType", Variable, "property"),
            ("TargetFramework", Variable, "property"),
            ("Nullable", Variable, "property"),
            ("Optimize", Variable, "property"),
            ("Newtonsoft.Json", Other, "item"),
            ("Serilog", Other, "item"),
            ("..\\Core\\Core.csproj", Other, "item"),
            ("Legacy\\**", Other, "item"),
            ("appsettings.json", Other, "item"),
            ("$(MSBuildThisFileDirectory)build.props", Other, "import"),
            ("Stamp", Other, "using_task"),
            ("Stamp", Function, "target"),
            ("Stamped", Variable, "property"),
        ]
    );
    assert_eq!(find(&s, "OutputType").3, "<OutputType>Exe</OutputType>");
    assert_eq!(
        find(&s, "Serilog").3,
        "<PackageReference Update=\"Serilog\">\n      <Version>3.1.1</Version>\n    </PackageReference>"
    );
    let target = &s.iter().find(|x| x.2 == "target").unwrap().3;
    assert!(target.starts_with("<Target Name=\"Stamp\"") && target.ends_with("</Target>"));
    // The `Message` element has no identifying attribute.
    assert!(s.iter().all(|x| x.0 != "high"));
}

#[test]
fn maven_fixture() {
    let s = syms(POM);
    use SymbolKind::*;
    assert_eq!(
        triples(&s),
        [
            (
                "org.springframework.boot:spring-boot-starter-parent",
                Other,
                "parent"
            ),
            ("core", Other, "module"),
            ("web", Other, "module"),
            ("java.version", Variable, "property"),
            ("org.mybatis:mybatis", Other, "dependency"),
            ("maven-surefire-plugin", Other, "plugin"),
        ]
    );
    assert!(find(&s, "org.mybatis:mybatis").3.ends_with("</dependency>"));
    assert_eq!(find(&s, "core").3, "<module>core</module>");
    // Comments and processing instructions in a name's text are left out,
    // CDATA gives its content; a child element gives no name.
    let s = syms("<project><modules><module>a<!-- c --></module><module><![CDATA[b]]></module><module><x/>c</module><module> clean<?p?> </module></modules></project>");
    assert_eq!(names(&s), ["a", "b", "clean"]);
    let s = syms("<project><dependencies><dependency><groupId>g</groupId><artifactId><!-- c -->z</artifactId></dependency></dependencies></project>");
    assert_eq!(names(&s), ["g:z"]);
    let s = syms("<project><dependencies><dependency><groupId>g<!-- c --></groupId><artifactId>z</artifactId></dependency></dependencies></project>");
    assert_eq!(names(&s), ["g:z"]);
    let s = syms("<plist><dict><key><![CDATA[x]]></key><string>1</string></dict></plist>");
    assert_eq!(names(&s), ["x"]);
}

#[test]
fn ant_targets() {
    let src = "<project name=\"app\" default=\"jar\">\n  <property name=\"src.dir\" value=\"src\"/>\n  <target name=\"compile\">\n    <javac srcdir=\"src\"/>\n  </target>\n  <target name=\"jar\" depends=\"compile\"/>\n</project>\n";
    let s = syms(src);
    use SymbolKind::*;
    assert_eq!(
        triples(&s),
        [
            ("src.dir", Variable, "property"),
            ("compile", Function, "target"),
            ("jar", Function, "target"),
        ]
    );
}

#[test]
fn android_fixtures() {
    let s = syms(LAYOUT);
    assert_eq!(names(&s), ["root", "title", "ok"]);
    assert_eq!(s[0].2, "element");
    assert!(s[0].3.ends_with("</LinearLayout>"));
    assert_eq!(
        find(&s, "title").3,
        "<TextView\n        android:id=\"@+id/title\"\n        android:text=\"@string/app_name\" />"
    );
    let s = syms(STRINGS);
    use SymbolKind::*;
    assert_eq!(
        triples(&s),
        [
            ("app_name", Other, "element"),
            ("greeting", Other, "element"),
            ("items", Other, "element"),
            ("accent", Other, "element"),
        ]
    );
}

#[test]
fn xaml_fixture() {
    let s = syms(XAML);
    assert_eq!(names(&s), ["AccentBrush", "LayoutRoot", "OkButton"]);
    assert_eq!(s[1].2, "element");
    assert!(s[1].3.contains("OkButton") && s[1].3.ends_with("</Grid>"));
}

#[test]
fn plist_keys() {
    let s = syms(PLIST);
    assert_eq!(names(&s), ["CFBundleName", "CFBundleVersion"]);
    assert!(s
        .iter()
        .all(|x| x.1 == SymbolKind::Variable && x.2 == "key"));
    assert_eq!(s[0].3, "<key>CFBundleName</key>");
}

#[test]
fn mybatis_mapper() {
    let s = syms(MAPPER);
    assert_eq!(names(&s), ["user", "findByName"]);
    assert!(find(&s, "findByName").3.ends_with("</select>"));
    // CDATA is punctuation around text tokens; a `<` that starts no tag
    // (`<>`) is text.
    let out = XmlExtractor.extract(MAPPER);
    assert!(out.tokens.iter().any(|t| t.text == "<![CDATA["));
    assert!(out.tokens.iter().any(|t| t.text == "]]>"));
}

#[test]
fn identifying_attribute_priority() {
    let s = syms("<r><a name=\"n\" id=\"i\"/><b key=\"k\" Name=\"N\"/><c Include=\"x\" Update=\"y\"/><d xmlns:id=\"z\" data-id=\"q\"/><e id=\"  \" name=\"m\"/></r>");
    assert_eq!(names(&s), ["i", "N", "x", "m"]);
    // Whitespace in a value collapses; entity references stay as written.
    let s = syms("<r><a id=\"x\n  y\"/><b id='&amp;c'/></r>");
    assert_eq!(names(&s), ["x y", "&amp;c"]);
}

#[test]
fn comments_cdata_pi_doctype() {
    let src = "<?xml version=\"1.0\"?>\n<!DOCTYPE r [\n  <!ENTITY e \"<a id='no'>\">\n  <!-- ] > -->\n  <!ELEMENT r ANY>\n]>\n<r>\n<!-- <a id=\"no\"/> -->\n<![CDATA[ <a id=\"no\"> ]]>\n<?pi <a id=\"no\"/> ?>\n<a id=\"yes\">t</a>\n</r>\n";
    let s = syms(src);
    assert_eq!(names(&s), ["yes"]);
    let out = XmlExtractor.extract(src);
    assert!(out
        .tokens
        .iter()
        .any(|t| t.class == TokenClass::Comment && t.text == "<!-- <a id=\"no\"/> -->"));
}

#[test]
fn errors_give_tokens_only() {
    for src in [
        "<a id=\"x\"></b>",
        "<a id=\"x\"><b></a></b>",
        "<A id=\"x\"></a>",
        "</a>",
        "<a id=\"x\">",
        "<a id=\"x\" <b/></a>",
        "<a id=\"x <b/></a>",
        "<a><!-- x</a>",
        "<a><![CDATA[ x</a>",
        "<a><?pi x</a>",
        "<!DOCTYPE a [ <a id=\"x\"/>",
        "<html><br><p id=\"x\">text</p></html>",
    ] {
        assert!(errors(src), "{src}");
    }
    // Well-formed variants are fine.
    for src in [
        "<a id=\"x\"></a >",
        "<a id=\"x\"/>",
        "<a\n id='x'\n/>",
        "<r/><r/>",
    ] {
        assert!(!errors(src), "{src}");
    }
    assert!(!errors("<a>1 < 2 &lt; 3</a>"));
    // A quoted value cut off by a `<` does not swallow the next tag: `<b`
    // starts a tag of its own.
    let src = "<a id=\"x <b c=\"y\"/></a>";
    let out = XmlExtractor.extract(src);
    check(src, &out);
    assert!(out.has_errors);
    let b = out
        .tokens
        .iter()
        .position(|t| t.text == "b")
        .expect("a `b` token");
    assert_eq!(out.tokens[b - 1].text, "<");
    assert!(out.tokens.iter().all(|t| !t.text.contains("<b")));
}

#[test]
fn not_xml_gets_fallback_tokens() {
    for src in [
        "[section]\nkey = value\n",
        "CONFIG_X86=y\n# CONFIG_DEBUG is not set\n",
        "plain text with <tags> later\n",
        "",
        "\u{feff}  \n",
    ] {
        let out = XmlExtractor.extract(src);
        assert_eq!(out.tokens, graph_core::tokenizer::tokenize(src), "{src}");
        assert!(out.symbols.is_empty() && !out.has_errors);
    }
    // A BOM and blank lines before the first tag are fine.
    assert_eq!(names(&syms("\u{feff}\r\n  <r><a id=\"x\"/></r>")), ["x"]);
}

#[test]
fn bom_crlf_unicode_and_odd_whitespace() {
    let src = "\u{feff}<r>\r\n  <ä id=\"é\"\r\n/>\r\n  <b\u{a0}id=\"x\"/>\r\n  <c id=\"\u{3000}y\u{2028}z\u{85}\"/>\r</r>";
    let out = XmlExtractor.extract(src);
    check(src, &out);
    let s = syms(src);
    assert_eq!(names(&s)[0], "é");
    assert_eq!(s[0].2, "element");
    assert!(names(&s).contains(&"y z"));
}

#[test]
fn depth_limit_and_deep_nesting() {
    // 20 nested symbols: only MAX_DEPTH levels are symbols.
    let src = format!(
        "{}{}",
        (0..20)
            .map(|i| format!("<e id=\"d{i}\">"))
            .collect::<String>(),
        "</e>".repeat(20)
    );
    let s = syms(&src);
    assert_eq!(s.len(), MAX_DEPTH);
    // Elements that are not symbols take no level.
    let src = format!(
        "<r>{}<e id=\"deep\"/>{}</r>",
        "<g>".repeat(50),
        "</g>".repeat(50)
    );
    assert_eq!(names(&syms(&src)), ["deep"]);
    // Past MAX_ELEMENT_DEPTH: tokens only.
    let n = MAX_ELEMENT_DEPTH + 1;
    let src = format!("{}{}", "<g>".repeat(n), "</g>".repeat(n));
    assert!(errors(&src));
    let n = MAX_ELEMENT_DEPTH;
    let src = format!(
        "{}<e id=\"x\"/>{}",
        "<g>".repeat(n - 1),
        "</g>".repeat(n - 1)
    );
    assert_eq!(names(&syms(&src)), ["x"]);
}

#[test]
fn depth_aware_caps() {
    // A legacy csproj: thousands of Compile items before its targets. Items
    // stop at MAX_ITEM_SYMBOLS; the targets and properties are kept.
    let items: String = (0..6_000)
        .map(|i| format!("    <Compile Include=\"F{i}.cs\" />\n"))
        .collect();
    let src = format!(
        "<Project>\n  <ItemGroup>\n{items}  </ItemGroup>\n  <PropertyGroup><Late>1</Late></PropertyGroup>\n  <Target Name=\"Build\" />\n  <Target Name=\"Pack\" />\n</Project>\n"
    );
    let s = syms(&src);
    let compile = s.iter().filter(|x| x.2 == "item").count();
    assert_eq!(compile, MAX_ITEM_SYMBOLS);
    assert!(names(&s).contains(&"Build") && names(&s).contains(&"Pack"));
    assert!(names(&s).contains(&"Late"));
    // 4,500 level-1 elements (a large strings.xml) are all kept.
    let strings: String = (0..4_500)
        .map(|i| format!("<string name=\"s{i}\">x</string>\n"))
        .collect();
    let s = syms(&format!("<resources>\n{strings}</resources>\n"));
    assert_eq!(s.len(), 4_500);
    assert_eq!(s.last().unwrap().0, "s4499");
    // A data file: levels 1 and 2 up to MAX_SYMBOLS, level 3 only below
    // MAX_DEEP_SYMBOLS.
    let rows: String = (0..3_000)
        .map(|i| format!("<row id=\"r{i}\"><cell id=\"c{i}\"><v id=\"v{i}\"/></cell></row>"))
        .collect();
    let s = syms(&format!("<data>{rows}</data>"));
    let level3 = s.iter().filter(|x| x.0.starts_with('v')).count();
    assert!(level3 < MAX_DEEP_SYMBOLS / 2, "{level3}");
    assert_eq!(s.len(), MAX_SYMBOLS);
    // Targets up to MAX_SYMBOLS.
    let targets: String = (0..MAX_SYMBOLS + 10)
        .map(|i| format!("<Target Name=\"T{i}\"/>"))
        .collect();
    let s = syms(&format!("<Project>{targets}</Project>"));
    assert_eq!(s.len(), MAX_SYMBOLS);
    assert!(crate::core::within_caps(2, MAX_ITEM_SYMBOLS, false));
    assert!(!crate::core::within_caps(2, MAX_ITEM_SYMBOLS, true));
    assert!(crate::core::within_caps(2, MAX_SYMBOLS - 1, false));
    assert!(!crate::core::within_caps(3, MAX_DEEP_SYMBOLS, false));
}

#[test]
fn long_names_are_capped() {
    let long = "é".repeat(MAX_NAME_CHARS + 10);
    let s = syms(&format!("<a id=\"{long}\"/>"));
    assert_eq!(s[0].0.chars().count(), MAX_NAME_CHARS);
    let s = syms(&format!(
        "<project><modules><module>{long}</module></modules></project>"
    ));
    assert_eq!(s[0].0.chars().count(), MAX_NAME_CHARS);
    // Text past MAX_TEXT_NAME bytes is no name.
    let s = syms(&format!(
        "<project><modules><module>{}</module></modules></project>",
        "a".repeat(2000)
    ));
    assert!(s.is_empty());
}

#[test]
fn html_named_xml_gives_no_junk() {
    let html = "<!DOCTYPE html>\n<html>\n<head><meta charset=\"utf-8\"><title>x</title></head>\n<body><div id=\"main\"><img src=a.png></div></body>\n</html>\n";
    assert!(errors(html));
}

/// Pathological shapes stay linear: >= 1 MB each, well under 5 s.
#[test]
fn pathological_inputs_are_linear() {
    let shapes = [
        "<",
        "<a",
        "<a ",
        "<a b=\"",
        "<a b='",
        "<a b=",
        "</",
        "</a",
        "<!--",
        "<![CDATA[",
        "<?",
        "<!",
        "<!DOCTYPE [",
        "\"",
        "'",
        ">",
        "&",
        "&amp;",
        "<a>",
        "</a>",
        "<a/>",
        "<a id=\"x\">",
        "<a b=\"<\">",
        "-->",
        "]]>",
        "?>",
        "[",
        "]",
        "\u{a0}",
        "\r",
        "<\u{a0}",
        "<é",
        "<!DOCTYPE a [<!--",
        "<!DOCTYPE a [\"",
    ];
    for shape in shapes {
        let src = format!("<r>{}", shape.repeat(1_048_576 / shape.len() + 1));
        let t = std::time::Instant::now();
        let out = XmlExtractor.extract(&src);
        let took = t.elapsed();
        assert!(
            took < std::time::Duration::from_secs(5),
            "{shape:?}: {took:?}"
        );
        assert!(out.symbols.len() <= MAX_SYMBOLS);
    }
    // Deep nesting, wide flat data, and one 3 MB line.
    let deep = format!("{}{}", "<a>".repeat(300_000), "</a>".repeat(300_000));
    let mismatched = format!("{}{}", "<a>".repeat(3_000), "</b>".repeat(300_000));
    let flat = format!(
        "<r>{}</r>",
        (0..100_000)
            .map(|i| format!("<e id=\"{i}\" v='x'/>"))
            .collect::<String>()
    );
    let line = format!("<r>{}</r>", "<e a=\"1\" b='2'>t</e>".repeat(150_000));
    for src in [deep, mismatched, flat, line] {
        let t = std::time::Instant::now();
        let out = XmlExtractor.extract(&src);
        assert!(t.elapsed() < std::time::Duration::from_secs(5));
        assert!(out.symbols.len() <= MAX_SYMBOLS);
    }
}

#[test]
fn metadata() {
    assert_eq!(XmlExtractor.language(), "xml");
    assert_eq!(XmlExtractor.extensions(), XML_EXTENSIONS);
    assert!(XmlExtractor.version().starts_with("xml-scan-1+tok"));
}

#[test]
fn fixtures_have_no_errors() {
    for src in FIXTURES {
        let out = XmlExtractor.extract(src);
        check(src, &out);
        assert!(!out.has_errors);
        assert!(!out.symbols.is_empty());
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

    /// Any input: exact token and symbol spans, nested symbols, no token
    /// leaving a symbol, no panic.
    #[test]
    fn spans_match_source(src in "<[a-zA-Z0-9<>/!?=\"'\\[\\]\\-:&;# \t\n\ré\u{feff}\u{a0}\u{3000}\u{2028}\u{85}]{0,200}") {
        check(&src, &XmlExtractor.extract(&src));
    }

    /// Element soup: start, end and self-closing tags with identifying
    /// attributes, comments, CDATA, PIs, text.
    #[test]
    fn element_soup(parts in proptest::collection::vec(
        "(<a id=\"[a-zé]{1,2}\">|<b name='x'>|</a>|</b>|<c id=\"y\"/>|<Project>|</Project>|<PropertyGroup>|</PropertyGroup>|<ItemGroup>|<I Include=\"z\"/>|<Target Name=\"t\">|</Target>|<project>|<dependency>|</dependency>|<groupId>g</groupId>|<artifactId>a</artifactId>|<module>m</module>|<!-- c -->|<!--|-->|<!\\[CDATA\\[ x |\\]\\]>|<\\?p \\?>|<!DOCTYPE r \\[|\\]>|\"|'|<|>|&amp;|text|\u{a0}|\u{3000}|\u{feff}|\u{2028}|\u{85}|é|\r|\n|\t| )",
        0..40,
    )) {
        let src: String = parts.concat();
        check(&src, &XmlExtractor.extract(&src));
    }

    /// Fixtures with random noise inserted keep exact spans.
    #[test]
    fn fixture_mutations(which in 0usize..7, at in 0usize..1100, noise in "[<>/!?=\"'\\[\\]\\-&;\t\n\r\u{feff}\u{a0}é]{0,4}") {
        let mut src = FIXTURES[which].to_string();
        let mut at = at.min(src.len());
        while !src.is_char_boundary(at) { at -= 1; }
        src.insert_str(at, &noise);
        check(&src, &XmlExtractor.extract(&src));
    }
}
