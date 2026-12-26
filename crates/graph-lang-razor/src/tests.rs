use super::*;
use graph_core::{Span, SymbolKind, TokenClass};
use proptest::prelude::*;

/// (name, kind, lang_kind, source text of the span)
type S = (String, SymbolKind, String, String);

const CART: &str = include_str!("../tests/fixtures/Cart.razor");

fn run(src: &str) -> Extraction {
    let out = RazorExtractor.extract(src);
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
/// (keywords aside), or the fallback's in a look-alike; symbols in order, nested or disjoint, no token
/// crossing a symbol boundary, lang_kinds from the closed set.
fn check(src: &str, ex: &Extraction) {
    let lc = line_cols(src);
    assert!(!ex.has_errors);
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
    let spans: Vec<Span> = ex.symbols.iter().map(|s| s.span).collect();
    nesting(&spans);
    let crosses = |x: u32| {
        let k = ex.tokens.partition_point(|t| t.span.end <= x);
        ex.tokens.get(k).is_some_and(|t| t.span.start < x)
    };
    let mut last_start = 0;
    for s in &ex.symbols {
        let sp = &s.span;
        let (a, b) = (sp.start as usize, sp.end as usize);
        assert!(a < b && src.get(a..b).is_some(), "{sp:?} in {src:?}");
        assert!(sp.start >= last_start, "symbols out of order in {src:?}");
        last_start = sp.start;
        assert_eq!(lc[a], (sp.start_line, sp.start_col));
        assert_eq!(lc[b], (sp.end_line, sp.end_col));
        assert!(!s.name.is_empty(), "{s:?} in {src:?}");
        assert_eq!(s.name.trim(), s.name);
        let lk = s.lang_kind.as_deref().unwrap_or_default();
        assert!(LANG_KINDS.contains(&lk), "lang_kind {lk:?} not in the set");
        assert!(
            !crosses(sp.start) && !crosses(sp.end),
            "a token crosses {s:?} in {src:?}"
        );
        assert!(s.owner.is_none());
    }
}

#[test]
fn fixture() {
    use SymbolKind::*;
    let s = syms(CART);
    assert_eq!(
        triples(&s),
        [
            ("/cart/{Id:int}", Other, "page"),
            ("/basket", Other, "page"),
            ("Shop.Data", Other, "using"),
            ("System.Math", Other, "using"),
            ("D", Other, "using"),
            ("Shop.Data.Cart<Item>", Other, "model"),
            ("Log", Variable, "inject"),
            ("Nav", Variable, "inject"),
            ("in-block", Other, "element"),
            ("main", Other, "element"),
            ("list", Other, "element"),
            ("qty", Other, "element"),
            ("none", Other, "element"),
            ("pay", Other, "form"),
            ("script", Other, "script"),
            ("Scripts", Other, "section"),
            ("js", Other, "script"),
            ("style", Other, "style"),
            ("Twice", Method, "method"),
            ("Id", Variable, "property"),
            ("items", Variable, "field"),
            ("Raw", Constant, "const"),
            ("row", Variable, "field"),
            ("frag", Other, "element"),
            ("OnInitializedAsync", Method, "method"),
            ("Render", Method, "method"),
            ("inner", Other, "element"),
            ("deep", Other, "element"),
            ("line", Other, "element"),
            ("Kinds", Type, "enum"),
            ("A", Constant, "enum_member"),
            ("B", Constant, "enum_member"),
            ("Row", Type, "class"),
            ("Name", Variable, "field"),
            ("last", Other, "element"),
        ]
    );
    assert!(find(&s, "main").3.ends_with("</form>\n</div>"));
    assert!(find(&s, "list").3.ends_with("</ul>"));
    assert!(find(&s, "Scripts").3.ends_with("</style>\n}"));
    assert!(find(&s, "Render").3.ends_with(">x\n    }"));
    assert_eq!(find(&s, "Nav").3, "@inject   NavigationManager Nav");
}

/// The texts of the tokens, spaced.
fn t(src: &str) -> String {
    texts(src).join(" ")
}

/// The identifiers and keywords of the C# pieces of `src`.
fn code(src: &str) -> Vec<String> {
    run(src);
    lex::lex(src)
        .segs
        .iter()
        .filter(|s| s.kind == Kind::Code)
        .map(|s| src[s.start..s.end].trim().to_string())
        .collect()
}

#[test]
fn expressions() {
    for (src, want) in [
        ("<p>@a.b.c.</p>", vec!["a.b.c"]),
        ("@a?.b!.c", vec!["a?.b!.c"]),
        ("@a ?.b", vec!["a"]),
        ("@a? b", vec!["a"]),
        ("@a! b", vec!["a"]),
        ("@a::B.c", vec!["a::B.c"]),
        ("@a: b", vec!["a"]),
        ("@a(1)(2)[3].b (4)", vec!["a", "(1)", "(2)", "[3]", ".b"]),
        ("@a?[1] @a![1]", vec!["a?", "[1]", "a!", "[1]"]),
        ("@a<b>", vec!["a"]),
        ("@a-b @a_1", vec!["a", "a_1"]),
        ("@await a.B() c", vec!["await a.B", "()"]),
        ("@await", vec!["await"]),
        ("@(a + (b)) c", vec!["(a + (b))"]),
        ("@(a", vec![]),
        ("@a.b(c", vec!["a.b"]),
        ("@\u{e9}t.\u{540d}x\u{a0}y", vec!["\u{e9}t.\u{540d}x"]),
        ("@1 @ a @- @", vec![]),
        ("a@b.c 1@b \u{e9}@b", vec![]),
        ("a@(b) >@b", vec!["(b)", "b"]),
        ("@@a @@@b", vec!["b"]),
        (
            "@a(\")\", ')', @\"\"\")\", /* ) */ 1) z",
            vec!["a", "(", ",", ",", ",", "1)"],
        ),
    ] {
        assert_eq!(code(src), want, "{src}");
    }
}

#[test]
fn statements() {
    // What follows each statement is markup, with an apostrophe.
    for src in [
        "@{ a(); }",
        "@{ }",
        "@if (a) { b(); }",
        "@if(a){ } else if (b) { } else { }",
        "@if (a)\n{\n}\n@* c *@",
        "@for (int i = 0; i < n; i++) { }",
        "@foreach (var x in y) { }",
        "@await foreach (var x in y) { }",
        "@while (a) { }",
        "@do { } while (a);",
        "@do { } while (a)",
        "@switch (a) { case 1: b(); break; default: break; }",
        "@lock (a) { }",
        "@using (a.B()) { }",
        "@try { } catch (E e) when (e.X(1)) { } catch { } finally { }",
    ] {
        let page = format!("<p id=\"a\">{src} it's {{ </p><p id=\"b\"></p>");
        let s = syms(&page);
        assert_eq!(names(&s), ["a", "b"], "{src}");
        assert!(
            t(&page).contains(" it ' s { < / p >"),
            "{src}: {}",
            t(&page)
        );
        assert!(find(&s, "a").3.ends_with("</p>"));
    }
    assert_eq!(
        of_class(
            "@if (a) { } else { } @do { } while (b); if @{ if (c) { @while (d) { } } }",
            TokenClass::Keyword
        ),
        ["if", "else", "do", "while", "if", "while"]
    );
    // One that is no statement after all.
    assert_eq!(code("@if x"), ["if"]);
    assert_eq!(code("@while (a) b"), ["while"]);
    assert_eq!(code("@using x"), ["x"]);
    assert_eq!(code("<p>@using x</p>"), ["using"]);
}

#[test]
fn markup_in_code() {
    let ids = |src: &str| n(&format!("@{{ {src} }}<i id=\"z\"></i>"));
    assert_eq!(ids("<p id='a'>it's } </p> x(\"</p>\");"), ["a", "z"]);
    assert_eq!(
        ids("if (x) { <p id='a'><p id='b'>}</p> } </p> }"),
        ["a", "b", "z"]
    );
    assert_eq!(ids("<br id='a'> x('}');"), ["a", "z"]);
    assert_eq!(ids("<br id='a'></br> x('}');"), ["a", "z"]);
    assert_eq!(ids("<a id='a'/> x('}');"), ["a", "z"]);
    assert_eq!(ids("<text>} it's <b id='a'>}</b></text> x();"), ["a", "z"]);
    assert_eq!(ids("<!-- } it's --> x('}');"), ["z"]);
    assert_eq!(ids("<p id='a'><!-- </p> --> } </p>"), ["a", "z"]);
    assert_eq!(ids("\n@: } it's <b id='a'>\n x('}');\n@:}\r\n"), ["a", "z"]);
    assert_eq!(ids("case 1: <p id='a'>}</p> break;"), ["a", "z"]);
    assert_eq!(ids("F(@<p id='a'>} @item</p>, 1);"), ["a", "z"]);
    assert_eq!(
        ids("<P id='a'><script>if (a<b) '}'</script></p>"),
        ["a", "script", "z"]
    );
    assert_eq!(ids("@Html.Raw(\"}\") <p id='a'>}</p>"), ["a", "z"]);
    assert_eq!(
        ids("@(x) <p id='a'>}</p> @* } *@ <p id='b'>}</p>"),
        ["a", "b", "z"]
    );
    assert_eq!(ids("<a-b.c:d id='a'>}</a-b.c:d>"), ["a", "z"]);
    // Comparisons and generics are not markup.
    assert_eq!(ids("a <b; x = a <b> c; List<p> d = e<f>(); (g) <h;"), ["z"]);
    // Without its end tag, an element is a line.
    assert_eq!(ids("<p id='a'>it's\n x('}');\n"), ["a", "z"]);
    assert_eq!(ids("</p> it's\n x('}');\n"), ["z"]);
    assert_eq!(ids("<b><p id='a'></i></b> it's\n x('}');\n"), ["a", "z"]);
}

#[test]
fn raw_text_and_void_elements_in_code() {
    // Tags in a script's strings neither open nor close an element, inside
    // code as outside.
    for body in [
        "var a = \"<div>\";",
        "var a = \"</div>\";",
        "if (a < b) { c(\"<p id='no'>\") }",
    ] {
        let s = n(&format!(
            "@if (x) {{ <script id=\"s\">{body}</script> y(); }}<i id='z'></i>"
        ));
        assert_eq!(s, ["s", "z"], "{body}");
        let src = format!(
            "@if (x) {{ <div id=\"d\"><script>{body}</script>it's</div> y(\"a b\"); }}<i id='z'></i>"
        );
        // The code goes on after the element.
        assert!(literals(&src).contains(&"\"a b\"".to_string()), "{body}");
        assert_eq!(n(&src), ["d", "script", "z"], "{body}");
    }
    // A void element, and one that closes itself, end with their tag: the
    // rest is code.
    for tag in [
        "<br>",
        "<br/>",
        "<br />",
        "<p/>",
        "<Row />",
        "<img src=\"a\">",
    ] {
        let src = format!("@if (x) {{ {tag} it(\"a b\"); }} <i id='z'></i>");
        assert!(literals(&src).contains(&"\"a b\"".to_string()), "{tag}");
        assert_eq!(n(&src), ["z"], "{tag}");
        let src = format!("@if (x) {{ <div>{tag} it's</div> it(\"a b\"); }}<i id='z'></i>");
        assert!(literals(&src).contains(&"\"a b\"".to_string()), "{tag}");
        assert_eq!(n(&src), ["z"], "{tag}");
    }
}

#[test]
fn await_foreach() {
    let src = "@await foreach (var a in b) { <p id='p'>it's</p> }<i id='z'></i>";
    assert_eq!(n(src), ["p", "z"]);
    let k = of_class(src, TokenClass::Keyword);
    assert!(k.contains(&"foreach".to_string()), "{k:?}");
    let src = "@await foreach (var a in b) { x(\"a b\"); }<i id='z'></i>";
    assert!(literals(src).contains(&"\"a b\"".to_string()));
    // `@await F()` is an expression.
    let src = "@await F() { it's }<i id='z'></i>";
    assert_eq!(n(src), ["z"]);
    assert_eq!(texts(src)[..4], ["@", "await", "F", "("]);
}

#[test]
fn strings_and_comments_in_code() {
    for s in [
        "\"a\\\"}\"",
        "@\"a\\\"",
        "@\"a\"\"}\n}\"",
        "$\"{a[\"}\"]} {{ }} }\"",
        "$\"{(a ? '}' : \"{\")}\"",
        "$@\"{a}\n\"\"}\"",
        "@$\"}{$\"{b}\"}\"",
        "\"\"\"a \" \"\" }\"\"\"",
        "\"\"\"\"a \"\"\" }\"\"\"\"",
        "$$\"\"\"{ {{a}} \"}\"\"\"",
        "'}'",
        "'\\''",
        "'\\U0001F600'",
        "\"\"",
        "$\"{a\"",
    ] {
        let src = format!("@{{ x = {s}; }}<i id=\"z\"></i>");
        assert!(
            literals(&src).contains(&s.to_string()),
            "{s}: {:?}",
            literals(&src)
        );
        assert_eq!(n(&src), ["z"], "{s}");
    }
    let c = comments("@{ // } it's  \n /* } \n*/ @* } *@ x /* y }");
    assert_eq!(c, ["// } it's", "/* } \n*/", "@* } *@"]);
    // A stray quote ends with its line; `#region` lines hold prose.
    assert_eq!(
        n("@{\n#region it's \"x\n#endregion\n}<i id=\"z\"></i>"),
        ["z"]
    );
    assert_eq!(n("@{ x ` y }<i id=\"z\"></i>"), ["z"]);
}

#[test]
fn comments_in_markup() {
    assert_eq!(
        comments("a @* @{ <p id='x'> \n*@ b <!-- @c --> @* d"),
        ["@* @{ <p id='x'> \n*@", "<!-- @c -->"]
    );
    assert_eq!(
        n("@* <p id='x'> *@<p @* id='c' *@ id='a'>@* </p> *@</p>"),
        ["a"]
    );
    // What does not close is text, also when an attempt has seen that.
    assert_eq!(n("@* <p id='a'></p>"), ["a"]);
    assert_eq!(n("@{ <p id='a'> @* b *@ </p> @* c"), ["a"]);
    assert_eq!(comments("@{ @* b *@ /* d */ @* c"), ["@* b *@"]);
    assert_eq!(comments("@{ <!-- b --> <!-- c"), ["<!-- b -->", "<!-- c"]);
}

#[test]
fn attributes() {
    assert_eq!(
        t("<a b=\"x @c.D y\" e='@(f(\"'\"))'>"),
        "< a b = \"x @ c . D y\" e = ' @ ( f ( \"'\" ) ) ' >"
    );
    assert_eq!(
        t("<a @b=\"C\" @d:e=\"() => f<g>(1)\" @h='@I' @j:k @l>"),
        "< a @ b = \" C \" @ d:e = \" ( ) = > f < g > ( 1 ) \" @ h = ' @ I ' @ j:k @ l >"
    );
    assert_eq!(
        code("<a @b=\"C\" @d = 'E' @(f) @g:h @i @j==\"k\" @l=m>"),
        ["C", "E", "(f)", "i", "j"]
    );
    // An id with code in it names nothing, one after it does.
    assert_eq!(
        n("<a id='@b'></a><a id='c-@d'></a><form id='@e'></form><a b='@c' id='d'></a>"),
        ["form", "d"]
    );
    // Quotes hide `>`, a transition's own quotes do not end the value.
    assert_eq!(
        n("@{ <a b='>' c=\"@(\"}\\\">\")\" id='d'>}</a> }<i id='z'></i>"),
        ["d", "z"]
    );
}

#[test]
fn directives() {
    use SymbolKind::*;
    let s = syms("\u{feff}@page\r\n@model   List<A.B>?  \r\n  @using A.B;\r\n@using X = A.B<int>\n@inject A<B> \u{e9}\n@inherits P<Q>\n@layout L\n@namespace N\n@implements I\n@typeparam T where T : class\n@addTagHelper *, It's\n@inject\n@model\n@page \"/a b\"\n");
    assert_eq!(
        triples(&s),
        [
            ("List<A.B>?", Other, "model"),
            ("A.B", Other, "using"),
            ("X", Other, "using"),
            ("\u{e9}", Variable, "inject"),
            ("/a b", Other, "page"),
        ]
    );
    assert_eq!(find(&s, "A.B").3, "@using A.B;");
    assert_eq!(
        of_class(
            "@page\n@model A\n@layout B\n@inherits C",
            TokenClass::Keyword
        ),
        ["page", "model", "layout", "inherits"]
    );
    // A comment after it is no part of it.
    let s = syms("@page \"http://x/{a}\" // r\n@page // none\n@inject Foo Bar // x\n@model Foo // the \"model\"\n@using A.B; /* y */\n@using // z\n");
    assert_eq!(names(&s), ["http://x/{a}", "Bar", "Foo", "A.B"]);
    assert_eq!(find(&s, "Bar").3, "@inject Foo Bar");
    assert_eq!(find(&s, "A.B").3, "@using A.B;");
    assert_eq!(comments("@model Foo // the model\n<p>"), ["// the model"]);
    // Not at the start of a line, in code, or with another meaning.
    for src in [
        "a @model B",
        "<p>@using A</p>",
        "@{\n<p>\n@model B</p> }",
        "@model.Name",
        "@model <b>x</b>",
        "@page.Url",
        "@page 1",
        "@using (A) { }",
        "@model",
        "@inject",
        "@modelx y",
    ] {
        assert_eq!(n(src), Vec::<String>::new(), "{src}");
    }
}

/// A directive ends at its last token that is no comment, and never in one.
#[test]
fn comments_and_quotes_in_directives() {
    let one = |line: &str, name: &str, text: &str| {
        let s = syms(&format!("{line}\n<p id=\"z\"></p>\n"));
        assert_eq!(names(&s), [name, "z"], "{line}");
        assert_eq!(s[0].3, text, "{line}");
    };
    one("@page \"/a\\\"//b\"", "/a\\\"//b", "@page \"/a\\\"//b\"");
    one("@page \"/a\" /* b */", "/a", "@page \"/a\"");
    // A comment in the middle is a blank, or nothing before `,` or `>`.
    one("@inject Foo /* a */ Baz", "Baz", "@inject Foo /* a */ Baz");
    one("@inject Foo/* a */Baz // c", "Baz", "@inject Foo/* a */Baz");
    let list = "@model List<A /* k */, B /* l */>";
    one(list, "List<A, B>", list);
    one("@model /* k */ A /* b */ // c", "A", "@model /* k */ A");
    one("@model A '\"' // \"x", "A '\"'", "@model A '\"'");
    one(
        "@using /* a */ X /* b */ = C;",
        "X",
        "@using /* a */ X /* b */ = C;",
    );
    one("@model A /* open", "A /* open", "@model A /* open");
    // Only a comment, or no name: no symbol, and the file keeps the others.
    for line in [
        "@inject A b '\"' \"x // y\"",
        "@inject Foo // x",
        "@model // x",
        "@model /* a */ /* b */",
        "@page // x",
        "@page /* x */",
    ] {
        assert_eq!(n(&format!("{line}\n<p id=\"z\"></p>\n")), ["z"], "{line}");
    }
    // Strings and comments of a line end with it.
    let src = "@using A /* b\n<p id='c'></p>*/\n@using D\n@{ /* } */ }<p id='e'></p>";
    assert_eq!(n(src), ["A /* b", "c", "D", "e"]);
    assert_eq!(comments(src), ["/* } */"]);
    // In an attribute, as in a block.
    let src = "<p @onclick=\"F('`', /* ` */ ' \" id='a'>x</p>";
    assert_eq!(comments(src), ["/* ` */"]);
    assert_eq!(literals(src), ["'`'", "'a'"]);
}

/// A backquote or a quote that does not close in the C# of a directive or
/// its attribute.
#[test]
fn odd_quotes_in_directives() {
    for blank in [" ", "\t", "\u{a0}", " \n "] {
        let src = format!("<p @onclick=\"a`{blank}\">x</p>");
        assert_eq!(
            texts(&src)[4..],
            ["=", "\"", "a", "`", "\"", ">", "x", "<", "/", "p", ">"][..],
            "{src}"
        );
        run(&format!("<p @onclick='a \"b{blank}'>x</p>"));
        run(&format!("<p @onclick='a \"b{blank}c`{blank}'>x</p>"));
    }
    assert_eq!(
        n("@model A`1\n@using B` \n@inject C` d"),
        ["A`1", "B`", "d"]
    );
    assert_eq!(texts("@model A` b c"), ["@", "model", "A", "`", "b", "c"]);
    assert!(texts("@page \"/a`b\"").contains(&"\"/a`b\"".to_string()));
}

/// Components named as HTML elements but for the case.
#[test]
fn components_are_not_html_elements() {
    let s = syms("<Template Context=\"c\"><p id='a'></p></Template><Title><p id='b'></p></Title><Style>it <p id='c'></p></Style><Form id='d'><Input><p id='e'></p></Input></Form><Script/>");
    assert_eq!(names(&s), ["a", "b", "c", "d", "e"]);
    assert!(s.iter().all(|x| x.2 == "element"));
    assert!(find(&s, "d").3.ends_with("</Form>"));
    assert!(texts("<Title>x</Title>").contains(&"Title".to_string()));
    assert_eq!(
        n("@if (x) { <Style>@if (y) { <Link><p id='a'></p></Link> }</Style> }<p id='b'></p>"),
        ["a", "b"]
    );
    // Capitals only, or no capital first: HTML, with an end tag in any case.
    let s = syms("<SCRIPT id=\"s\">var a = \"<p id='no'></p>\";</SCRIPT><FORM action=\"x\"><P id='a'></p></form><script>'<p id=\"no\">'</SCRIPT><tEmplate></tEmplate><INPUT><B id='b'></b>");
    assert_eq!(names(&s), ["s", "FORM", "a", "script", "tEmplate", "b"]);
    assert_eq!(s[0].2, "script");
    assert!(find(&s, "FORM").3.ends_with("</form>"));
    assert_eq!(
        n("@{ <SCRIPT>if (a) { '<p id=\"no\">' }</script><BR><DIV id='a'></div> }<p id='b'></p>"),
        ["SCRIPT", "a", "b"]
    );
    // A component does not end the element of its name, nor the reverse.
    let s = syms("<form id='f'><Form id='g'></form></Form>");
    assert_eq!(find(&s, "f").3, "<form id='f'><Form id='g'></form>");
    // The elements themselves.
    let s = syms("<title><p id='a'></p></title><style>x</style><template><b id='c'></b></template><input><form></form>");
    assert_eq!(names(&s), ["style", "template", "c", "form"]);
}

#[test]
fn statements_and_strings_in_code() {
    // `catch ... when`.
    let s = n("@try { <p id='a'>it's</p> } catch (E e) when (e.F(\"}\")) { <p id='b'>it's</p> } finally { <p id='c'></p> } it's <p id='d'></p>");
    assert_eq!(s, ["a", "b", "c", "d"]);
    let src = "@try { } catch (E e) when (e.X) { <p id='a'></p> } finally { }";
    for word in ["try", "catch", "finally"] {
        assert!(
            of_class(src, TokenClass::Keyword).contains(&word.to_string()),
            "{word}"
        );
    }
    assert_eq!(n(src), ["a"]);
    // The `;` after `while (x)` is code.
    let src = "@do { <p id='a'>it's</p> } while (x);<p id='b'>it's</p>";
    assert_eq!(n(src), ["a", "b"]);
    assert!(
        code(src).iter().any(|c| c.ends_with(';')),
        "{:?}",
        code(src)
    );
    // `{{` opens no hole.
    let src = "@{ var a = $\"{{\"; var b = $\"{{{c}}}\"; <p id='a'></p> }<p id='b'></p>";
    assert_eq!(n(src), ["a", "b"]);
    assert_eq!(texts(src).iter().filter(|t| t.starts_with('$')).count(), 2);
    let string = "$\"{{ {(a ? \"}\" : \"{\")}\"";
    for src in [format!("@{{ var a = {string}; }}"), format!("@F({string})")] {
        assert_eq!(literals(&src), [string]);
    }
    // An HTML comment as a statement.
    let src = "@{ <!-- it's } <p id='x'> --> F(\"}\"); <p id='a'></p> }<p id='b'></p>";
    assert_eq!(n(src), ["a", "b"]);
    assert_eq!(comments(src), ["<!-- it's } <p id='x'> -->"]);
    assert!(texts(src).contains(&"\"}\"".to_string()));
}

#[test]
fn sections() {
    let s = syms("<p id='a'>@section A{ {x} <b id='b'>} }@section B\n{\n<c id='c'> @if (x) { <i id='d'>}</i> } </c>\n}</p>");
    assert_eq!(names(&s), ["a", "A", "b", "B", "c", "d"]);
    assert_eq!(find(&s, "A").3, "@section A{ {x} <b id='b'>}");
    assert!(find(&s, "a").3.ends_with("</p>"));
    // Elements do not cross the edge of one.
    let s = syms("<p id='a'>@section A { </p><b id='b'> }</b></p>");
    assert_eq!(names(&s), ["a", "A", "b"]);
    assert!(find(&s, "a").3.ends_with("</b></p>"));
    assert_eq!(find(&s, "b").3, "<b id='b'>");
    // In code, too.
    let s =
        syms("@if (x)\n{\n    @section A\n    {\n<p id='a'>it's } </p>\n@F(1) }\n}<i id='z'></i>");
    assert_eq!(names(&s), ["A", "a", "z"]);
    let s = syms("@if (x) { @section A { <p id='a'>it's</p>@F(1) } y(\"}\"); }<i id='z'></i>");
    assert_eq!(names(&s), ["A", "a", "z"]);
    assert!(find(&s, "A").3.ends_with("@F(1) }"));
    assert_eq!(n("@if (x) { @section A { }<i id='z'></i>"), ["A", "z"]);
    // One that is not closed; no section.
    let s = syms("@section A { <b id='b'></b>");
    assert_eq!(names(&s), ["A", "b"]);
    assert_eq!(find(&s, "A").3, "@section A {");
    assert_eq!(
        n("@section A @section { } @sections B { }"),
        Vec::<String>::new()
    );
}

#[test]
fn members_of_code_blocks() {
    let s = syms("@code{ int a; }<p id='p'>@functions\n{ void B() { if (x) { <i id='i'>@foreach (var y in z) { <b id='b'></b> }</i> } } }</p>@code { }@code { int c }");
    assert_eq!(names(&s), ["a", "p", "B", "i", "b"]);
    assert!(find(&s, "p").3.ends_with("</p>"));
    // `@code` alone is an expression, and an unclosed block text.
    assert_eq!(code("@code.X @functions"), ["code.X", "functions"]);
    let s = n("<p id='a'></p>@code { int a; void F() { <p id='b'></p> }<p id='c'></p>");
    assert_eq!(s, ["a", "b", "c"]);
    // A `{` in each branch of an `#if` is closed once, so the block ends.
    let s = syms("@functions { void A() { }\n#if DEBUG\nvoid B(int a) {\n#elif X\nvoid B(byte b) {\n #else\nvoid B() {\n#endif\n} void C() { } }<p id='p'>it's</p>");
    assert_eq!(names(&s).last(), Some(&"p"));
    // As in a C# file, what follows is read as the body of `B`.
    assert_eq!(names(&s), ["A", "B", "p"]);
    let s = n("@code {\n#if A\n#if B\nvoid F() {\n#else\nvoid F(int x) {\n#endif\n}\n#endif\nint z;\n}<p id='p'>it's</p>");
    assert_eq!(s, ["F", "p"]);
    // Bad code loses no markup, bad markup no members.
    assert_eq!(n("@code { void F( { } int g; }<p id='a'></p>"), ["g", "a"]);
    assert_eq!(n("</b></p>@code { int g; }<p id='a'>"), ["g", "a"]);
    assert_eq!(n("@{ if (x) { }<p id='a'></p>@code { int g; }"), ["a", "g"]);
}

#[test]
fn keywords() {
    assert_eq!(
        of_class(
            "<a class='if' for=\"@if\">if @if @class.new @{ @if x; int @int; }",
            TokenClass::Keyword
        ),
        ["if", "if", "class", "new", "if", "int"]
    );
}

#[test]
fn unicode_and_line_ends() {
    let src = "\u{feff}<p\u{a0}id='\u{e9}'>\r\n@if (\u{540d}) {\r\n<b id='b'>\u{1f680}</b>\u{3000}}\r\n</p>\u{2028}@code {\r\nint \u{e9}t;\u{85}}";
    assert_eq!(n(src), ["\u{e9}", "b", "\u{e9}t"]);
    // The mark that stands for code, in the source.
    run("<p id='\u{1}a'>\u{1}@b\u{1}</p>");
}

#[test]
fn deep_nesting_is_bounded() {
    let nest = |d: usize| {
        let (a, b) = ("@if (x) { <p id='p'> ".repeat(d), "</p> }".repeat(d));
        RazorExtractor.extract(&format!("{a}{b}")).symbols.len()
    };
    assert_eq!(nest(10), 10);
    // Past the bound the rest is still markup.
    assert_eq!(nest(40), 40);
    // On this 2 MiB thread. The symbols have a limit of their own.
    assert_eq!(nest(20_000), graph_lang_html::MAX_DEPTH);
    for deep in [
        "@a(",
        "@{",
        "@(@<p>",
        "@{<p>",
        "@{ x = $\"{",
        "@{ @(",
        "@section A {",
    ] {
        RazorExtractor.extract(&deep.repeat(50_000));
    }
}

/// Extracts `src` on its own thread and returns how long it took, failing
/// after 20 s: a quadratic regression (minutes on 1 MB in a debug build)
/// then fails in seconds instead of hanging the run.
fn bounded(src: String) -> std::time::Duration {
    let label: String = src.chars().take(24).collect();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let t = std::time::Instant::now();
        RazorExtractor.extract(&src);
        let _ = tx.send(t.elapsed());
    });
    rx.recv_timeout(std::time::Duration::from_secs(20))
        .unwrap_or_else(|_| panic!("extraction took over 20 s: {label:?}"))
}

/// `(before, repeated, after)`: long runs of one shape.
const RUNS: &[(&str, &str, &str)] = &[
    ("", "@", ""),
    ("", "a@", ""),
    ("", "@a ", ""),
    ("@{ <a><a><a>", "</br>", " }"),
    ("@{ <p>", "<a></zz>", " }"),
    ("@code {\n", "#if a\n{", "}"),
    ("@code {\n", "#if a\n{\n#else\n{\n#endif\n", "}"),
    ("@code {\n", "#else\n", "}"),
    ("", "@model a /* b\n", "*/"),
    ("@model A ", "/* a */ ", ""),
    ("@model A ", "/*", ""),
    ("@model A ", "\\\"", ""),
    ("@model A ", "'\"'`", ""),
    ("@model A ", "$\"{", ""),
    ("<p @a=\"", "'`/*", "\">"),
    ("", "<p @a='\"\\'>", ""),
    ("", "<TITLE></title>", ""),
    ("", "@a.", ""),
    ("@a", ".b", ""),
    ("", "@a(", ""),
    ("@a", "(1)", ""),
    ("@a", "?", ""),
    ("@a", "?.", ""),
    ("@a", "!", ""),
    ("", "@a[", ""),
    ("", "@(", ""),
    ("", "@(1)", ""),
    ("@(", "(", ""),
    ("@(", "(", ")"),
    ("@(", "[)", ""),
    ("", "@{", ""),
    ("", "@{}", ""),
    ("", "@{\n", ""),
    ("@{", "{", ""),
    ("@{", "{", "}"),
    ("@{", "}", ""),
    ("@{", "\"", ""),
    ("@{", "\"a\n", ""),
    ("@{", "\"\"\"a", ""),
    ("@{", "\"\"\"\"a\"\"\"", ""),
    ("@{", "@\"", ""),
    ("@{", "@\"\"", ""),
    ("@{", "$\"{", ""),
    ("@{", "$\"{a", ""),
    ("@{", "$\"{a}\"", ""),
    ("@{", "$\"{\"", ""),
    ("@{", "$@\"{", ""),
    ("@{$\"", "{", ""),
    ("@{$\"", "{a", "\""),
    ("@{$\"", "{(", "\""),
    ("@{", "$", ""),
    ("@{", "$@", ""),
    ("@{", "'", ""),
    ("@{", "'a ", ""),
    ("@{", "`", ""),
    ("@{", "//\n", ""),
    ("@{", "/*", ""),
    ("@{", "/**/", ""),
    ("@{", ";", ""),
    ("@{", "a ", ""),
    ("@{", "<", ""),
    ("@{", "<p>", ""),
    ("@{", "<p>", "</p>"),
    ("@{", "<p>\n", ""),
    ("@{", "<p></p>", ""),
    ("@{", "<p></p>", "}"),
    ("@{", "</p>", ""),
    ("@{", "</p>\n", "}"),
    ("@{", "<p></b>\n", "}"),
    ("@{<p>", "<b>", "</p>}"),
    ("@{<p>", "<b></i>", "</p>}"),
    ("@{", "<p>@{", ""),
    ("@{", "<p>@{", "}</p>"),
    ("@{", "<!--", ""),
    ("@{", "<!-- -->", ""),
    ("@{", "@:a\n", ""),
    ("@{", "@:", ""),
    ("@{", "@<p>", ""),
    ("@{", "@(", ""),
    ("@{", "@a ", ""),
    ("@{", "@if ", ""),
    ("@{", "@*", ""),
    ("", "@*", ""),
    ("", "@* *@", ""),
    ("", "@if", ""),
    ("", "@if ", ""),
    ("", "@if (", ""),
    ("", "@if (a) ", ""),
    ("", "@if (a) {", ""),
    ("", "@if (a) { }", ""),
    ("@if (a) { }", " else if (a) { }", ""),
    ("@if (a) { }", " else if (a) { }", " else {"),
    ("", "@if (a) { } else", ""),
    ("", "@try { } catch", ""),
    ("", "@do { } while", ""),
    ("", "@do { } while (a);", ""),
    ("", "@await ", ""),
    ("", "@await foreach (", ""),
    ("", "@model A\n", ""),
    ("", "@model ", ""),
    ("", "\n@model", ""),
    ("", "@using A\n", ""),
    ("", "@inject A B\n", ""),
    ("", "@page \"/a\"\n", ""),
    ("@page ", "\"", ""),
    ("@inject ", "A ", ""),
    ("", "@section A {", ""),
    ("", "@section A { }", ""),
    ("", "@section ", ""),
    ("@section A {", "{", ""),
    ("@section A {", "<b>", "}"),
    ("@section A {", "</b>", "}"),
    ("@section A {", "@section B { }", "}"),
    ("", "@code {", ""),
    ("", "@code { }", ""),
    ("", "@code { int a; }", ""),
    ("", "@code ", ""),
    ("@code {", "int a;", "}"),
    ("@code {", "a<", "}"),
    ("@code {", "a(", ")}"),
    ("@code {", "a ", "}"),
    ("@code {", "a = ", "}"),
    ("@code {", "{ }", "}"),
    ("@code {", "class A { ", "}"),
    ("@code {", "void F() { <p></p> }", "}"),
    ("@code {", "void F() { <p> }", "}"),
    ("@code { enum E { A = ", "a<", "}}"),
    ("@code { enum E { A = ", "a.", "<}}"),
    ("@code { enum E { A = ", "a<b, ", "}}"),
    ("@code { enum E { ", "A = a<b>, ", "}}"),
    ("@code { enum E { ", "A,", "}}"),
    ("@code { enum E { ", "[", "}}"),
    ("@code {", "x = @<p></p>;", "}"),
    ("@code { x = ", "@<p>", "}"),
    ("", "<", ""),
    ("", "<a", ""),
    ("", "<a ", ""),
    ("", "<a>", ""),
    ("", "<a id='b'>", ""),
    ("", "</a>", ""),
    ("", "<a></b>", ""),
    ("", "<a>", "</b></b></b></b>"),
    ("", "<a b=\"", ""),
    ("", "<a b='@", ""),
    ("", "<a b='@(", ""),
    ("", "<a @b", ""),
    ("", "<a @b=", ""),
    ("", "<a @b=\"", ""),
    ("", "<a @b='", ""),
    ("", "<a @b='c'>", ""),
    ("<a ", "@b='c' ", ">"),
    ("<a ", "@b", ">"),
    ("<a ", "@b:c ", ">"),
    ("<a b='", "@c ", "'>"),
    ("<a b='", "c@d ", "'>"),
    ("", "<script>", ""),
    ("", "<script></script>", ""),
    ("", "<title>", ""),
    ("<script>", "a<b ", ""),
    ("<script>", "</b>", ""),
    ("<script>", "@a ", "</script>"),
    ("", "<!--", ""),
    ("", "<!---->", ""),
    ("", "\n", ""),
    ("", " ", "@a"),
    ("@a", " ", ""),
    ("", "@a \n", ""),
    ("", "\u{a0}", ""),
    ("", "\u{1}", ""),
    ("", "\"", ""),
    ("", "'", ""),
    ("", "{", ""),
];

/// Half of one unit, then half of another, in `before` and `after`.
const PAIRS: &[(&str, &str, &str, &str)] = &[
    ("", "<a>", "</b>", ""),
    ("", "<a>", "<script>", ""),
    ("", "<p id='a'>", "</p>", ""),
    ("@{ ", "<a>", "</br>", " }"),
    ("@{ ", "<a>", "</zz>", " }"),
    ("@{ ", "<a>", "</a>", " }"),
    ("@{ ", "<a>", "</br></a>", " }"),
    ("@code {\n", "{\n", "#if a\n#else\n#endif\n", " }"),
    ("@code {\n", "#if a\n{\n", "#else\n", " }"),
];

fn pair_of(bytes: usize, (before, a, b, after): (&str, &str, &str, &str)) -> String {
    let half = |s: &str| s.repeat(bytes / 2 / s.len() + 1);
    format!("{before}{}{}{after}", half(a), half(b))
}

#[test]
fn unmatched_tags_are_linear() {
    for &p in PAIRS {
        let took = bounded(pair_of(1_048_576, p));
        assert!(took < std::time::Duration::from_secs(10), "{p:?}: {took:?}");
    }
}

fn run_of(bytes: usize, (before, unit, after): (&str, &str, &str)) -> String {
    format!("{before}{}{after}", unit.repeat(bytes / unit.len() + 1))
}

/// Pathological shapes stay linear: 1 MB each, well under 10 s in a debug
/// build on a busy machine (a quadratic scan takes minutes). Four at a time.
#[test]
fn pathological_inputs_are_linear() {
    let next = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|s| {
        for _ in 0..4 {
            s.spawn(|| loop {
                let at = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let Some(&r) = RUNS.get(at) else { break };
                let took = bounded(run_of(1_048_576, r));
                assert!(took < std::time::Duration::from_secs(10), "{r:?}: {took:?}");
            });
        }
    });
}

/// Prints the time each run takes at 1, 2, 4 and 8 MB (run with
/// `--release -- --ignored --nocapture runs_timing`): each doubling should
/// take about twice as long.
#[test]
#[ignore]
fn runs_timing() {
    type Shape = (String, Box<dyn Fn(usize) -> String>);
    let runs = RUNS
        .iter()
        .map(|&r| -> Shape { (format!("{r:?}"), Box::new(move |n| run_of(n, r))) });
    let pairs = PAIRS
        .iter()
        .map(|&p| -> Shape { (format!("{p:?}"), Box::new(move |n| pair_of(n, p))) });
    for (r, shape) in runs.chain(pairs) {
        let t: Vec<f64> = [1usize, 2, 4, 8]
            .iter()
            .map(|mb| {
                let src = shape(mb * 1_048_576);
                (0..3)
                    .map(|_| bounded(src.clone()).as_secs_f64() * 1000.0)
                    .fold(f64::MAX, f64::min)
            })
            .collect();
        println!(
            "{:>8.1} {:>8.1} {:>8.1} {:>8.1} ms  x{:.2} x{:.2} x{:.2}  {r}",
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

/// The fixture cut at every character: a file can end in any state.
#[test]
fn every_prefix_of_the_fixture() {
    for at in (0..=CART.len()).filter(|&at| CART.is_char_boundary(at)) {
        let src = &CART[..at];
        check(src, &RazorExtractor.extract(src));
    }
}

#[test]
fn metadata() {
    assert_eq!(RazorExtractor.language(), "razor");
    assert_eq!(RazorExtractor.extensions(), ["cshtml", "razor"]);
    assert!(RazorExtractor
        .version()
        .starts_with("razor-scan-1+deep1+tok"));
}

/// Proptest cases: `PROPTEST_CASES` if set, else 512.
fn cases() -> u32 {
    std::env::var("PROPTEST_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(512)
}

/// `at` moved back to a character boundary of the fixture.
fn boundary(at: usize) -> usize {
    let mut at = at.min(CART.len());
    while !CART.is_char_boundary(at) {
        at -= 1;
    }
    at
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(cases()))]

    /// Any input: exact spans, nested symbols, no panic.
    #[test]
    fn spans_match_source(src in "[a-zA-Z0-9{}()\\[\\]<>;=\"'`$#/*@@@!~|&%?^.,:\\\\\\-+_ \t\n\r\u{e9}\u{540d}\u{a9}\u{1f680}\u{feff}\u{a0}\u{3000}\u{2028}\u{85}\u{1}]{0,200}") {
        check(&src, &RazorExtractor.extract(&src));
    }

    /// Markup and code soup.
    #[test]
    fn razor_soup(parts in proptest::collection::vec(
        "(@|@@|@a|@a\\.b\\(c\\)|@\\(|@\\{|@if \\(x\\) \\{|@if|@foreach \\(var a in b\\) \\{|else|else \\{|@do \\{|while \\(x\\);|@try \\{|catch|finally \\{|@switch \\(x\\) \\{|case 1:|@using \\(x\\) \\{|@section A \\{|@section|@code \\{|@functions \\{|@page \"/a\"\n|@model A<B>\n|@using A\\.B\n|@inject A b\n|@inherits C\n|@\\*|\\*@|@:|@<p id='f'>|<p id='a'>|<p id=\"b @c\">|</p>|<b>|</b>|<br id='d'>|<i id='e'/>|<text>|</text>|<script>|</script>|<form>|</form>|<|>|<a|<a @b=\"c\"|@d:e|=|<!--|-->|\\{|\\}|\\}|\\}|\\(|\\)|\\[|\\]|;|int g;|void H\\(\\) \\{|class I \\{|enum J \\{ K, L|int M \\{ get; set; \\}|\"|'|\"s\"|\\$\"|@\"|\"\"\"|\\$\"\\{n\\}\"|//|/\\*|\\*/|#if X|a@b|\u{e9}|\u{a0}|\u{feff}|\u{2028}|\u{1}|\r|\n|\n|\n| | | )",
        0..60,
    )) {
        let src: String = parts.concat();
        check(&src, &RazorExtractor.extract(&src));
    }

    /// Directive lines with strings, characters, comments and backquotes, and
    /// the same in the attributes of an element.
    #[test]
    fn directive_soup(lines in proptest::collection::vec((
        "(@page|@model|@using|@inject|@attribute|@inherits|@typeparam|@addTagHelper|<p @onclick=\"|<p @onclick='|<p @bind=\"a|<p id='a'>|@code \\{|@if \\(x\\) \\{)",
        proptest::collection::vec(
            "( | | |A|b|List<|>|,|;|=|\\[|\\]|\\(|\\)|\\{|\\}|\\.|\"|\"|\"|'|'\"'|'\\\\''|\\\\\"|\\\\|//|//|/\\* k \\*/|/\\*|\\*/|`|`|\\$\"|\\$\"\\{|@\"|\"\"\"|@\\*|\\*@|@|\"/a\\\\\"//b\"|\"x // y\"|\"a`b\"|\u{a0}|\u{e9}|\u{feff})",
            0..9,
        ),
        "(\n|\n|\r\n|\">\n|'></p>\n|\\}\n|)",
    ), 0..5)) {
        let src: String = lines
            .iter()
            .map(|(word, parts, end)| format!("{word} {}{end}", parts.concat()))
            .collect();
        check(&src, &RazorExtractor.extract(&src));
    }

    /// The fixture with random noise inserted keeps exact spans.
    #[test]
    fn fixture_mutations(at in 0usize..4000, noise in "[{}()\\[\\]<>;=\"'`$#/*?|&.\\\\\t\n\r\u{feff}\u{a0}\u{e9}:_,@+-]{0,4}") {
        let at = boundary(at);
        let src = format!("{}{noise}{}", &CART[..at], &CART[at..]);
        check(&src, &RazorExtractor.extract(&src));
    }

    /// The fixture cut anywhere, or with a piece cut out.
    #[test]
    fn fixture_cuts(a in 0usize..4000, len in 0usize..400) {
        let (a, b) = (boundary(a), boundary(a + len));
        let src = format!("{}{}", &CART[..a], &CART[b.max(a)..]);
        check(&src, &RazorExtractor.extract(&src));
        check(&CART[..a], &RazorExtractor.extract(&CART[..a]));
    }
}

/// At most `graph_lang_html::MAX_DEPTH` symbols nest, and what follows a deeper nest is found, in
/// the right declaration (#463).
#[test]
fn symbols_nest_to_a_limit() {
    for (open, close) in [("<div id=\"a\">", "</div>")] {
        for n in [
            graph_lang_html::MAX_DEPTH - 2,
            graph_lang_html::MAX_DEPTH - 1,
            graph_lang_html::MAX_DEPTH,
            3 * graph_lang_html::MAX_DEPTH,
        ] {
            let src = format!(
                "<div id=\"outer\">{}{}<p id=\"w\"></p></div><p id=\"z\"></p>",
                open.repeat(n),
                close.repeat(n)
            );
            let s = syms(&src);
            let count = |name: &str| s.iter().filter(|x| x.0 == name).count();
            assert_eq!(
                count("a"),
                n.min(graph_lang_html::MAX_DEPTH - 1),
                "{open:?} {n}"
            );
            let text = |name: &str| &s.iter().find(|x| x.0 == name).expect(name).3;
            assert!(text("outer").contains(text("w").as_str()), "{open:?} {n}");
            assert!(!text("outer").contains(text("z").as_str()), "{open:?} {n}");
        }
    }
}
