use super::*;
use graph_core::{Span, SymbolKind, TokenClass};
use proptest::prelude::*;

/// (name, kind, lang_kind, source text of the span)
type S = (String, SymbolKind, String, String);

const SHAPES: &str = include_str!("../tests/fixtures/Shapes.vb");

fn run(src: &str) -> Extraction {
    let out = VbExtractor.extract(src);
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
    let lexed = lex::tokenize(src);
    let (plain, error) = (lexed.tokens, lexed.error);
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
        assert!(!s.name.is_empty(), "{s:?} in {src:?}");
        assert_eq!(s.name.trim(), s.name);
        let lk = s.lang_kind.as_deref().unwrap_or_default();
        assert!(LANG_KINDS.contains(&lk), "lang_kind {lk:?} not in the set");
        assert!(
            !crosses(sp.start) && !crosses(sp.end),
            "a token crosses {s:?} in {src:?}"
        );
        assert!(d <= MAX_DEPTH + 1, "{s:?} at depth {d}");
        assert!(s.owner.is_none());
    }
}

#[test]
fn fixture() {
    let s = syms(SHAPES);
    use SymbolKind::*;
    assert_eq!(
        triples(&s),
        [
            ("Acme.Shapes", Module, "namespace"),
            ("Color", Type, "enum"),
            ("Red", Constant, "enum_member"),
            ("Green", Constant, "enum_member"),
            ("Blue", Constant, "enum_member"),
            ("End", Constant, "enum_member"),
            ("Last", Constant, "enum_member"),
            ("Scale", Type, "delegate"),
            ("IShape", Type, "interface"),
            ("Area", Variable, "property"),
            ("Describe", Method, "function"),
            ("Reset", Method, "sub"),
            ("Changed", Variable, "event"),
            ("Shape", Type, "class"),
            ("Sides", Constant, "const"),
            ("Prefix", Constant, "const"),
            ("_names", Variable, "field"),
            ("a", Variable, "field"),
            ("b", Variable, "field"),
            ("c", Variable, "field"),
            ("Watcher", Variable, "field"),
            ("Changed", Variable, "event"),
            ("New", Method, "constructor"),
            ("Area", Variable, "property"),
            ("Title", Variable, "property"),
            ("Item", Variable, "property"),
            ("Moved", Variable, "event"),
            ("Describe", Method, "function"),
            ("Reset", Method, "sub"),
            ("Operator +", Method, "operator"),
            ("Operator CType", Method, "operator"),
            ("Point", Type, "structure"),
            ("X", Variable, "field"),
            ("Y", Variable, "field"),
            ("Native", Type, "module"),
            ("MessageBeep", Method, "function"),
            ("GetTick", Method, "declare"),
            ("LoadAsync", Method, "function"),
            ("Trace", Method, "sub"),
        ]
    );
    assert_eq!(find(&s, "Green").3, "Green = 1 +\n            1");
    assert_eq!(find(&s, "Blue").3, "<Obsolete(\"x\")> Blue");
    assert_eq!(find(&s, "End").3, "[End] = &HFF");
    assert_eq!(find(&s, "Last").3, "Last");
    assert_eq!(find(&s, "Area").3, "ReadOnly Property Area As Double");
    let shape = &find(&s, "Shape").3;
    assert!(shape.starts_with("<Serializable()>\n    Public MustInherit Class Shape("));
    assert!(shape.ends_with("End Structure\n    End Class"), "{shape}");
    assert_eq!(find(&s, "Sides").3, "Private Const Sides As Integer = 4");
    assert_eq!(find(&s, "Prefix").3, "Prefix$ = \"Class Nope\"");
    assert!(find(&s, "_names").3.ends_with("\"End Class\"\n        }"));
    assert_eq!(find(&s, "a").3, "Dim a");
    assert_eq!(find(&s, "b").3, "b As Integer");
    assert_eq!(find(&s, "c").3, "c() As Double = {1, 2}");
    assert!(find(&s, "New").3.ends_with("End Sub)\n        End Sub"));
    let areas: Vec<_> = s.iter().filter(|x| x.0 == "Area").collect();
    assert!(areas[1]
        .3
        .ends_with("_\n            Implements IShape.Area"));
    assert_eq!(
        find(&s, "Title").3,
        "Public Property Title As String = \"none\""
    );
    assert!(find(&s, "Item").3.starts_with("Default Public Property"));
    assert!(find(&s, "Item")
        .3
        .ends_with("End Set\n        End Property"));
    assert!(find(&s, "Moved")
        .3
        .ends_with("End RaiseEvent\n        End Event"));
    let describe: Vec<_> = s.iter().filter(|x| x.0 == "Describe").collect();
    assert!(describe[1]
        .3
        .ends_with("Return \"End Function\"\n        End Function"));
    assert!(find(&s, "Operator +")
        .3
        .ends_with("r.Area\n        End Operator"));
    assert!(find(&s, "MessageBeep")
        .3
        .starts_with("<DllImport(\"user32.dll\")>"));
    assert_eq!(
        find(&s, "GetTick").3,
        "Declare Auto Function GetTick Lib \"kernel32\" () As Integer"
    );
    assert!(find(&s, "Trace").3.contains("message As Object"));
    assert!(find(&s, "Trace").3.ends_with("End Sub"));
}

/// `src` as the body of a class: the symbols but the class.
fn members(src: &str) -> Vec<S> {
    let mut s = syms(&format!("Class C\n{src}\nEnd Class\n"));
    assert_eq!(s.remove(0).0, "C", "{src}");
    s
}

fn m(src: &str) -> Vec<String> {
    members(src).into_iter().map(|x| x.0).collect()
}

#[test]
fn keywords_in_any_case_and_escaped_names() {
    use SymbolKind::*;
    let s = syms("PUBLIC class [Class]\n  public SUB [Sub]()\n  END sub\n  dim [Dim] as integer\nend CLASS\n");
    assert_eq!(
        triples(&s),
        [
            ("Class", Type, "class"),
            ("Sub", Method, "sub"),
            ("Dim", Variable, "field"),
        ]
    );
    // The escaped name is no keyword, and its word a token of its own.
    let out = run("Class [Class]\nEnd Class\n");
    let t: Vec<_> = out
        .tokens
        .iter()
        .map(|t| (t.text.as_str(), t.class))
        .collect();
    assert_eq!(t[0], ("Class", TokenClass::Keyword));
    assert_eq!(t[1], ("[", TokenClass::Punctuation));
    assert_eq!(t[2], ("Class", TokenClass::Identifier));
    // An escaped keyword starts no declaration or `End`.
    assert_eq!(
        m("Sub A()\n [End] = 1 : [Sub] = 2\nEnd Sub\nSub B()\nEnd Sub"),
        ["A", "B"]
    );
}

#[test]
fn keywords_are_marked() {
    let kw = of_class(
        "Class C\n Sub M()\n  x.Select(1) : y!Date = d : MyBase.New()\n  Dim s = <a Class=\"b\">Sub</a>\n End Sub\nEnd Class",
        TokenClass::Keyword,
    );
    assert_eq!(
        kw,
        ["Class", "Sub", "MyBase", "Dim", "End", "Sub", "End", "Class"]
    );
}

#[test]
fn strings_and_comments() {
    assert_eq!(
        literals("x = \"a\"\"b\" & \"c\"c & \"d\"C & \"e\"cc\n"),
        ["\"a\"\"b\"", "\"c\"c", "\"d\"C", "\"e\""]
    );
    // Backslashes escape nothing; `//` and `/*` are no comments.
    assert_eq!(literals("p = \"C:\\\" & q"), ["\"C:\\\""]);
    assert_eq!(texts("a \\ b // c /* d")[..5], ["a", "\\", "b", "/", "/"]);
    // Strings go over lines; typographic quotes are quotes.
    assert_eq!(literals("x = \"a\nb' c\" + 1"), ["\"a\nb' c\"", "1"]);
    assert_eq!(literals("x = \u{201c}a\u{201d}"), ["\u{201c}a\u{201d}"]);
    assert_eq!(
        comments("x = 1 ' a \"b\nREM c \"d\nrem\ny = 2 : Rem e  \nx.Rem = remove\n''' <doc>\n\u{2018}f\n[Rem] = 1"),
        ["' a \"b", "REM c \"d", "rem", "Rem e", "''' <doc>", "\u{2018}f"]
    );
    assert_eq!(comments("x = \"'\" ' y"), ["' y"]);
}

#[test]
fn interpolated_strings() {
    for s in [
        "$\"a {b} c\"",
        "$\"{f(\"x\")}\"",
        "$\"{f(\"}\")} {{ }} \"\" {x:yyyy-MM-dd'T'}\"",
        "$\"{x,-10:0.0}{If(a, \"b\", $\"{c(\"d\")}\")}\"",
        "$\"{New With {.A = \"}\"}.A}\"",
        "$\"{d:HH:mm}\"",
        "$\"{x\n}\"",
        "$\"{{\"",
    ] {
        assert_eq!(literals(&format!("Dim s = {s}\nDim t")), [s], "{s}");
    }
    // A hole that does not close is text, as is every `{` after it.
    assert_eq!(
        literals("x = $\"a { b\" & $\"{c}\""),
        ["$\"a { b\"", "$\"{c}\""]
    );
    assert!(!errors("x = $\"a { b\" & 1"));
    // One nested past the bound is text too.
    let deep = lex::MAX_NESTING;
    let deep = format!("x = {}1{}", "$\"{".repeat(deep), "}\"".repeat(deep));
    assert_eq!(literals(&deep).len(), 1);
}

#[test]
fn an_unterminated_string_is_an_error() {
    assert!(errors("Class C\n Dim x = \"abc\nEnd Class\n"));
    assert!(errors("x = $\"abc\n"));
    assert!(errors("x = \u{201c}"));
    assert!(!errors("x = 1 ' \"\n"));
}

#[test]
fn dates_numbers_and_type_characters() {
    assert_eq!(
        literals("a = #1/31/2026# : b = #2026-01-31 5:00:00 PM# + &HFF_00L & &O17 & &B1010US"),
        [
            "#1/31/2026#",
            "#2026-01-31 5:00:00 PM#",
            "&HFF_00L",
            "&O17",
            "&B1010US"
        ]
    );
    // Not dates, not numbers.
    assert_eq!(literals("Print #1, x#, #2"), ["1", "2"]);
    assert_eq!(literals("a = x# - 1#"), ["1"]);
    assert!(literals("a = b &Hello & &Browse & &B12").is_empty());
    // A date at the start of a line is no directive.
    assert_eq!(literals("f(\n#1/1/2026#)"), ["#1/1/2026#"]);
}

#[test]
fn line_continuations() {
    // `_` is punctuation, and the line after it starts no statement.
    let src = "Class C _ ' note\n\n Inherits B\n Public _\n  Sub A( _\n   x As Integer) _\n   Handles Me.Load\n End Sub\n Dim _x = 1, _ _\n _y = 2\nEnd Class\n";
    let s = syms(src);
    assert_eq!(names(&s), ["C", "A", "_x", "_"]);
    assert!(of_class(src, TokenClass::Punctuation).contains(&"_".to_string()));
    // Implicit continuations.
    let s = members("<A(1)>\n<B>\nPublic Function F(\n a As Integer,\n b As Integer\n) As Integer\nEnd Function\nDim x = 1 +\n 2, y = z.\n  W\nDim q = From i In r, j In t\n  Where i > 1\n  Select i, j\nDim w = 1");
    assert_eq!(names(&s), ["F", "x", "y", "q", "w"]);
    assert!(find(&s, "F").3.starts_with("<A(1)>\n<B>\nPublic"));
    assert_eq!(find(&s, "x").3, "Dim x = 1 +\n 2");
    assert_eq!(find(&s, "y").3, "y = z.\n  W");
    assert!(find(&s, "q").3.ends_with("Select i, j"));
}

#[test]
fn statements_on_one_line() {
    let s = syms("Class A : Public x As Integer : Sub B(Optional y As Integer = 1) : C(z:=1) : End Sub : End Class : Class D : End Class");
    assert_eq!(names(&s), ["A", "x", "B", "D"]);
    assert_eq!(find(&s, "x").3, "Public x As Integer");
    assert!(find(&s, "B").3.ends_with("End Sub"));
    assert_eq!(find(&s, "D").3, "Class D : End Class");
}

#[test]
fn lambdas() {
    // One-line and multi-line lambdas, nested, in bodies and initializers.
    let s = members(
        "Sub A()\n f(Sub(x) g(x))\n f(Sub(x)\n   h(Sub() i(), Function(y)\n     Return Sub()\n       j()\n     End Sub\n   End Function)\n End Sub)\n f(Function(x) _\n  x + 1)\n f(Async Function(x) As Task(Of Integer)\n  Return 1\n End Function)\n Exit Sub\nEnd Sub\nPrivate k As Action = Sub()\n   Dim z = 1\n End Sub, l As Integer\nFunction B()\nEnd Function",
    );
    assert_eq!(names(&s), ["A", "k", "l", "B"]);
    assert!(find(&s, "A").3.ends_with("Exit Sub\nEnd Sub"));
    assert!(find(&s, "k").3.ends_with("Dim z = 1\n End Sub"));
}

#[test]
fn a_missing_end_does_not_swallow_the_next_member() {
    let s = syms("Class C\n Sub A()\n  x()\n Public Sub B()\n End Sub\n Sub D(\n Private e As Integer\n Property P As Integer\n  Get\n Sub F()\n End Sub\nEnd Class\nClass G\nEnd Class");
    assert_eq!(names(&s), ["C", "A", "B", "D", "e", "P", "F", "G"]);
    assert_eq!(find(&s, "A").3, "Sub A()");
    assert_eq!(find(&s, "P").3, "Property P As Integer");
    assert!(find(&s, "C").3.ends_with("End Class"));
    // Types whose `End` is missing end with what holds them.
    let s = syms("Namespace N\n Class A\n  Sub B()\n  End Sub\n Enum E\n  X\n Class F\n End Class\nEnd Namespace\nClass Z\nEnd Class\n");
    assert_eq!(names(&s), ["N", "A", "B", "E", "X", "F", "Z"]);
    assert_eq!(find(&s, "E").3, "Enum E\n  X");
    assert!(find(&s, "A").3.ends_with("End Class"));
    // A truncated file.
    let s = syms("Class A\n Sub B()\n  If x Then");
    assert_eq!(names(&s), ["A", "B"]);
    assert_eq!(find(&s, "A").3, "Class A\n Sub B()\n  If x Then");
    // Stray `End`s close nothing.
    assert_eq!(
        n("End Class\nEnd Sub\nEnd\nClass A\nEnd Module\nEnd Class"),
        ["A"]
    );
}

#[test]
fn conditional_compilation() {
    // Each branch is whole: all are scanned.
    let s = syms("Class C\n#If A Then\n Sub X()\n End Sub\n#ElseIf B Then\n Sub Y()\n End Sub\n#Else\n Sub Z()\n End Sub\n#End If\n Sub W()\n End Sub\nEnd Class");
    assert_eq!(names(&s), ["C", "X", "Y", "Z", "W"]);
    // The first branch leaves its class open: the others are passed.
    let s = syms("#If A Then\nPublic Class C\n Inherits P\n#Else\nPublic Class C2\n Inherits Q\n#End If\n Sub W()\n End Sub\nEnd Class\nClass D\nEnd Class");
    assert_eq!(names(&s), ["C", "W", "D"]);
    // Two headers of one body, directives inside a body and a header.
    let s = members("#If A Then\nSub X(a As Integer)\n#Else\nSub X(a As Long)\n#End If\n#If B Then\n f(Sub()\n#Else\n g(Sub()\n#End If\n  h()\n End Sub)\nEnd Sub\nSub Y()\n#If C Then\n  y()\n#End If\nEnd Sub\nSub Z()\nEnd Sub");
    assert_eq!(names(&s), ["X", "Y", "Z"]);
    assert!(find(&s, "X").3.contains("Integer") && find(&s, "X").3.ends_with("End Sub"));
    // A branch never compiled is not code.
    let s = syms("#If False Then\nClass No\n it's \"prose\n#If X Then\n#End If\nEnd Class\n#Else\nClass Yes\nEnd Class\n#End If\n#if 0 then ' off\nClass No2\n#End If\n#If False Or X Then\nClass Yes2\nEnd Class\n#End If\n#Region \"Sub R()\"\n#End Region");
    assert_eq!(names(&s), ["Yes", "Yes2"]);
    // Without its end, it is.
    assert_eq!(n("#If False Then\nClass A\nEnd Class"), ["A"]);
    // Stray `#Else` and `#End If`.
    assert_eq!(n("#Else\nClass A\n#End If\nEnd Class\n#If X Then\nClass B\nEnd Class\n#Else\nClass D\nEnd Class"), ["A", "B", "D"]);
}

#[test]
fn xml_literals() {
    let one = |lit: &str| {
        let s = members(&format!("Dim x = {lit}\nSub After()\nEnd Sub"));
        assert_eq!(names(&s), ["x", "After"], "{lit}");
        assert_eq!(find(&s, "x").3, format!("Dim x = {lit}"), "{lit}");
    };
    one("<a/>");
    one("<a>Class\nSub B()\n it's \"</a>");
    one("<a b='1' c=\"'\"><b/><c>x</c></a>");
    one("<?xml version=\"1.0\"?>\n<!-- it's -->\n<a>\n</a>");
    one("<!-- it's -->");
    one("<![CDATA[ it's </a> ]]>");
    one("<a><!-- </a> --><![CDATA[ </a> ]]></a>");
    one("<a><%= From i In y Select <b c=<%= i %>><%= i.T(\"%>\") %></b> %></a>");
    one("<ns:a.b><c></></ns:a.b>");
    one("<\u{e9}l>x</\u{e9}l>");
    // Where an operand is expected: after a word, a lambda's header.
    let s = members("Function F()\n Return <a>\nEnd Function\n</a>\nEnd Function\nDim g = Function(x) <li>\nSub No()\n</li>\nDim h = 1");
    assert_eq!(names(&s), ["F", "g", "h"]);
    // The code in an embedded expression is code, the text is not.
    let src = "x = <a>Dim <%= Foo.Bar(\"z\") %> it's</a> ' c";
    assert!(idents(src).contains(&"Bar".to_string()));
    assert_eq!(comments(src), ["' c"]);
    // Comparisons, attributes and unclosed elements are not XML.
    for src in [
        "x = a <b ' it's",
        "x = (a)<b ' </b>",
        "x = a < b ' </b>",
        "x = <a> ' it's",
        "x = <a><b></a> ' it's",
        "x = <a b> 'it's",
        "x = <a b=\"<\"/> ' it's",
        "x.Return <a/> ' it's",
    ] {
        assert_eq!(comments(src).len(), 1, "{src}");
    }
    let s = members("Function F(<Out> ByRef a As Integer, <[In], Out()> b As X) As <M(1)> Boolean\nEnd Function\n<A>\nDim x = 1\n<B> Dim y = 2");
    assert_eq!(names(&s), ["F", "x", "y"]);
    assert_eq!(find(&s, "x").3, "<A>\nDim x = 1");
}

#[test]
fn more_xml_and_attributes() {
    // An attribute of the file is no part of the class after it.
    let s = syms("<Assembly: A(\"x\")>\nClass C\nEnd Class\n<Module: B>\n<D>\nClass E\nEnd Class");
    assert_eq!(names(&s), ["C", "E"]);
    assert_eq!(find(&s, "C").3, "Class C\nEnd Class");
    assert_eq!(find(&s, "E").3, "<D>\nClass E\nEnd Class");
    // An end tag that does not match: no XML, so the quote is a comment.
    for src in ["x = <a>it</b> ' c</a", "x = <a><b></a></b> ' c"] {
        assert_eq!(comments(src), [&src[src.find('\'').unwrap()..]], "{src}");
    }
    // After a call, a comparison.
    assert_eq!(comments("If f(x)<y ' it's </y>"), ["' it's </y>"]);
    assert_eq!(comments("If f(x)<y>it's</y> ' c"), ["'s</y> ' c"]);
    assert_eq!(comments("z = <y>it's</y> ' c"), ["' c"]);
}

#[test]
fn quotes_and_comments_in_odd_places() {
    // A comment after a continuation.
    let s = members("Dim a = 1 + _ ' it's Dim q\n 2\nDim b = 3");
    assert_eq!(names(&s), ["a", "b"]);
    assert_eq!(find(&s, "a").3, "Dim a = 1 + _ ' it's Dim q\n 2");
    // A quote that does not close, in a branch that is not compiled.
    let s = members("#If False Then\nit is \"open\n#End If\nDim a = \"b\"\nSub F()\nEnd Sub");
    assert_eq!(names(&s), ["a", "F"]);
}

#[test]
fn a_typed_lambda_in_a_function() {
    let s = members("Function A() As Integer\n Dim f = Function(x As Integer) As Integer\n   Return x\n  End Function\n Dim g = Async Function(x) As Task(Of Integer)\n   Return x\n  End Function\n Return 1\nEnd Function\nDim z = 1");
    assert_eq!(names(&s), ["A", "z"]);
    assert!(find(&s, "A").3.ends_with("Return 1\nEnd Function"));
}

#[test]
fn fields_over_several_lines() {
    let s = members("Dim a = x.<y>.<z>\nDim b As New List(Of Integer) From\n {1,\n 2}\nDim c = New D With\n {.E = 1}\nDim d = <x/>\n<A>\nDim e = 1\nConst Public F = 2\nConst G = 1, H = 2");
    assert_eq!(names(&s), ["a", "b", "c", "d", "e", "F", "G", "H"]);
    assert_eq!(find(&s, "a").3, "Dim a = x.<y>.<z>");
    assert!(find(&s, "b").3.ends_with("2}"));
    assert!(find(&s, "c").3.ends_with("1}"));
    assert_eq!(find(&s, "d").3, "Dim d = <x/>");
    assert_eq!(find(&s, "e").3, "<A>\nDim e = 1");
    assert_eq!(find(&s, "F").3, "Const Public F = 2");
    // An XML axis at the end of a line ends the field.
    for (next, name) in [
        ("Dim c As Integer = 0", "c"),
        ("Static c As Integer", "c"),
        ("#Region \"r\"\nDim c As Integer\n#End Region", "c"),
        ("#If X Then\nDim c As Integer\n#End If", "c"),
        ("Sub c()\nEnd Sub", "c"),
    ] {
        let s = syms(&format!(
            "Module M\nDim users = doc.<root>.<user>\n{next}\nDim total As Integer = 0\nEnd Module"
        ));
        assert_eq!(names(&s), ["M", "users", name, "total"], "{next}");
        assert_eq!(find(&s, "users").3, "Dim users = doc.<root>.<user>");
    }
    // An enum member after an attribute starts anew.
    assert_eq!(n("Enum A\n<B>\nC\n<D> E\nEnd Enum"), ["A", "C", "E"]);
}

#[test]
fn members_without_a_body() {
    use SymbolKind::*;
    let s = members("MustOverride Function A(x As Integer) As Integer\nProtected MustOverride Property B As Integer\nPublic Event C(sender As Object)\nPublic Shared Event D As EventHandler\nPrivate Delegate Sub E(x As Integer)\nPrivate Declare Unicode Function F Lib \"x\" Alias \"y\" (a As Integer) As Integer\nReadOnly Property G As Integer = 5\nSub H()\nEnd Sub");
    assert_eq!(
        triples(&s),
        [
            ("A", Method, "function"),
            ("B", Variable, "property"),
            ("C", Variable, "event"),
            ("D", Variable, "event"),
            ("E", Type, "delegate"),
            ("F", Method, "declare"),
            ("G", Variable, "property"),
            ("H", Method, "sub"),
        ]
    );
    assert_eq!(find(&s, "F").3.lines().count(), 1);
    // Outside a type (a fragment).
    let s = syms("Sub Main()\nEnd Sub\nFunction F() As Integer\nEnd Function\nDim x = 1");
    assert_eq!(
        triples(&s),
        [("Main", Function, "sub"), ("F", Function, "function")]
    );
}

#[test]
fn properties() {
    let s = members("Property A As Integer Implements I.A\n<X> Property B() As New List(Of Integer) From {1, 2}\nReadOnly Property C As Integer\n  Get\n    Return 1\n  End Get\nEnd Property\nProperty D As Integer\n\n <Y>\n Protected Get\n End Get\n Set\n End Set\nEnd Property\nProperty E : Get : End Get : End Property\nProperty F\n Set(value)\n End Set\nEnd Property\nReadOnly Iterator Property G As IEnumerable\n Get\n End Get\nEnd Property");
    assert_eq!(names(&s), ["A", "B", "C", "D", "E", "F", "G"]);
    assert_eq!(find(&s, "A").3, "Property A As Integer Implements I.A");
    for x in ["C", "D", "E", "F", "G"] {
        assert!(find(&s, x).3.ends_with("End Property"), "{x}");
    }
}

#[test]
fn contextual_words_as_names() {
    let s = members("Public Async As Boolean\nPublic Custom As Integer, From As Integer\nPrivate Iterator As X\nPublic Async Function Go() As Task\nEnd Function");
    assert_eq!(names(&s), ["Async", "Custom", "From", "Iterator", "Go"]);
    assert_eq!(
        n("Enum E\n Async\n Custom = 1\n From\n Order\n Auto\nEnd Enum"),
        ["E", "Async", "Custom", "From", "Order", "Auto"]
    );
}

#[test]
fn enum_members_and_nested_types() {
    let s = syms("Structure S\n Enum E\n  A = B Or\n  C\n  D = (1 +\n  2)\n End Enum\n Interface I\n  Class K\n   Sub M()\n   End Sub\n  End Class\n  Sub N()\n End Interface\n Dim z As Integer\nEnd Structure");
    assert_eq!(names(&s), ["S", "E", "A", "D", "I", "K", "M", "N", "z"]);
    assert_eq!(find(&s, "A").3, "A = B Or\n  C");
    assert!(find(&s, "M").3.ends_with("End Sub"));
}

#[test]
fn unicode_whitespace_and_line_ends() {
    let src = "\u{feff}Class\u{a0}\u{c9}t\u{e9}\u{2028} Sub\u{3000}A()\u{85} End Sub\u{2029}End Class\r\nClass B\rEnd Class";
    let s = syms(src);
    assert_eq!(names(&s), ["\u{c9}t\u{e9}", "A", "B"]);
    assert_eq!(find(&s, "B").3, "Class B\rEnd Class");
    let src = "\u{feff}Class C\r\n  Dim x As Integer ' \u{e9}\r\n  Sub M() _\r\n   Handles A\r\n  End Sub\r\nEnd Class\r\n";
    let s = syms(src);
    assert_eq!(names(&s), ["C", "x", "M"]);
    assert_eq!(find(&s, "x").3, "Dim x As Integer");
}

#[test]
fn deep_nesting_is_bounded() {
    let nest = |d: usize| {
        format!(
            "{}Sub S()\nEnd Sub\n{}",
            "Class C\n".repeat(d),
            "End Class\n".repeat(d)
        )
    };
    assert_eq!(n(&nest(MAX_DEPTH)).len(), MAX_DEPTH + 1);
    assert_eq!(n(&nest(MAX_DEPTH + 5)).len(), MAX_DEPTH);
    // On this 2 MiB thread.
    assert_eq!(VbExtractor.extract(&nest(50_000)).symbols.len(), MAX_DEPTH);
    let deep = "x = <a><%= ".repeat(50_000);
    VbExtractor.extract(&deep);
    let deep = "$\"{".repeat(50_000);
    VbExtractor.extract(&deep);
}

/// Extracts `src` on its own thread and returns how long it took, failing
/// after 20 s: a quadratic regression (minutes on 1 MB in a debug build)
/// then fails in seconds instead of hanging the run.
fn bounded(src: String) -> std::time::Duration {
    let label: String = src.chars().take(24).collect();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let t = std::time::Instant::now();
        VbExtractor.extract(&src);
        let _ = tx.send(t.elapsed());
    });
    rx.recv_timeout(std::time::Duration::from_secs(20))
        .unwrap_or_else(|_| panic!("extraction took over 20 s: {label:?}"))
}

/// `(before, repeated, after)`: long runs of one shape.
const RUNS: &[(&str, &str, &str)] = &[
    ("", "\"", ""),
    ("", "\"\"", ""),
    ("", "x = \"a", ""),
    ("", "$\"{", ""),
    ("", "$\"{\"", ""),
    ("", "$\"{a} ", ""),
    ("x = $\"", "{ ", "\""),
    ("x = $\"", "{a}", "\""),
    ("x = $\"", "{a:", "\""),
    ("", "$\"{a: ", ""),
    ("", "'", ""),
    ("", "' x\n", ""),
    ("", "REM\n", ""),
    ("", "#", ""),
    ("", "#1/1/2026", ""),
    ("", "#If False Then\n", ""),
    ("", "#If False Then\n", "#End If"),
    ("", "#If False\n#Else\n", ""),
    ("", "#If X Then\n", ""),
    ("", "#If X Then\nClass C\n#Else\n", ""),
    ("", "#If X Then\nClass C\n#Else\nClass D\n#End If\n", ""),
    (
        "Class C\n",
        "#If X Then\nSub A()\n#Else\nSub B()\n#End If\n",
        "",
    ),
    ("Class C\nSub A()\n", "#If X Then\n#Else\n#End If\n", ""),
    ("#If X Then\n", "Sub A()\n#Else\n", ""),
    ("", "#Else\n", ""),
    ("", "#End If\n", ""),
    ("", "&H", ""),
    ("", "&HF", ""),
    ("", "_\n", ""),
    ("", "_", ""),
    ("", "`", ""),
    ("", "\n", ""),
    ("", "\u{2028}", ""),
    ("", "\u{85}", ""),
    ("", "\u{a0}", ""),
    ("", "=<a>", ""),
    ("", "=<a>", "</a>"),
    ("", "=<a", ""),
    ("", "=<a b=", ""),
    ("", "=<a b='", ""),
    ("", "=<a b='", "'/>"),
    ("", "=<a/>", ""),
    ("", "=<a></a>", ""),
    ("", "=<a></b>", ""),
    ("", "=<a><b></a>", ""),
    ("x = ", "<a>", "</a>"),
    ("x = ", "<a><b></b>", "</a>"),
    ("", "=<!--", ""),
    ("", "=<!--", "-->"),
    ("", "=<a><!--", "-->"),
    ("", "=<![CDATA[", ""),
    ("", "=<?xml", ""),
    ("", "=<?xml?>", ""),
    ("", "=<a><%=", ""),
    ("", "=<a><%=", "%></a>"),
    ("", "=<a><%= \"", ""),
    ("", "=<a><%= 1 %>", ""),
    ("", "=<a><%= $\"{", ""),
    ("", "(<Out> ByRef a, ", ""),
    ("", "(<Out> ByRef a, ", "</Out>"),
    ("", "</a>", ""),
    ("", "<", ""),
    ("", "<A>", ""),
    ("", "<A>\n", ""),
    ("", "<A(", ""),
    ("", "<A,\n", ""),
    ("", ":<A", ""),
    ("", "(", ""),
    ("", ")", ""),
    ("", "(", ")"),
    ("", "{(", ""),
    ("Dim x = ", "(", ""),
    ("", "Class ", ""),
    ("", "Class C\n", ""),
    ("", "Class C:", ""),
    ("", "Class C\nEnd Class\n", ""),
    ("", "End Class\n", ""),
    ("", "End ", ""),
    ("", "End\n", ""),
    ("", "End Sub\n", ""),
    ("", "Namespace A.", ""),
    ("Namespace A", ".A", ""),
    ("", "Namespace A\n", ""),
    ("", "Enum E\nA\n", ""),
    ("Enum E\n", "A\n", ""),
    ("Enum E\n", "A =\n", ""),
    ("Enum E\nA = ", "1 +\n", ""),
    ("", "Interface I\nSub A()\n", ""),
    ("", "Public ", ""),
    ("", "Public\n", ""),
    ("", "Public Sub ", ""),
    ("Class C\n", "Sub A()\n", ""),
    ("Class C\n", "Sub A(", ""),
    ("Class C\n", "Sub A()\nEnd Sub\n", ""),
    ("Class C\n", "Sub A()\nEnd Function\n", ""),
    ("Class C\n", "Property P\n", ""),
    ("Class C\n", "Property P\nGet\n", ""),
    ("Class C\n", "Property P\n<A>\n", ""),
    ("Class C\nProperty P\n", "<A>\n", ""),
    ("Class C\nProperty P\n", "Private ", ""),
    ("Class C\n", "Custom Event E\n", ""),
    ("Class C\n", "Operator +\n", ""),
    ("Class C\n", "Declare Sub S Lib\n", ""),
    ("Class C\n", "Delegate Sub S(", ""),
    ("Class C\nSub A()\n", "Sub()\n", ""),
    ("Class C\nSub A()\n", "Sub()\n", "End Sub"),
    ("Class C\nSub A()\n", "Function()\n", "End Sub"),
    ("Class C\nSub A()\n", "f(Sub()\nFunction()\n", ""),
    ("Class C\nSub A()\n", "f(Sub()\nEnd Sub)\n", ""),
    ("Class C\nSub A()\n", "Sub() As ", ""),
    ("Class C\nDim ", "a, ", ""),
    ("Class C\nDim ", "a = (1), ", ""),
    ("Class C\nDim a = ", "From x In y, ", ""),
    ("Class C\nDim ", "a = From x In y, ", ""),
    ("Class C\nDim a = ", "1 +\n", ""),
    ("Class C\nDim a = From x In y\n", "Where z\n", ""),
    ("Class C\nDim a = ", ".b\n", ""),
    ("Class C\n", "Dim a = Sub()\n", ""),
    ("Class C\n", "Dim a = Sub()\nEnd Sub\n", ""),
    ("Class C\n", "Dim ", ""),
    ("Class C\n", "Dim x\n", ""),
    ("", ":", ""),
    ("", ":=", ""),
    ("", "[", ""),
    ("", "[a]", ""),
    ("", "Async ", ""),
    ("Class C\n", "Async Iterator ", ""),
];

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
    for &r in RUNS {
        let t: Vec<f64> = [1usize, 2, 4, 8]
            .iter()
            .map(|mb| {
                let src = run_of(mb * 1_048_576, r);
                (0..3)
                    .map(|_| bounded(src.clone()).as_secs_f64() * 1000.0)
                    .fold(f64::MAX, f64::min)
            })
            .collect();
        println!(
            "{:>8.1} {:>8.1} {:>8.1} {:>8.1} ms  x{:.2} x{:.2} x{:.2}  {r:?}",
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
fn a_directive_cut_at_the_end_of_the_file() {
    for end in [
        "",
        "#",
        "# ",
        "#End",
        "#End ",
        "#End I",
        "#Else",
        "#If",
        "#If False",
    ] {
        let src = format!("Class C\nEnd Class\n#If False Then\nClass D\n{end}");
        assert_eq!(names(&syms(&src))[0], "C", "{end}");
        check(end, &run(end));
    }
}

#[test]
fn regions_queries_and_xml_operands() {
    // `#End Region` does not close an `#If`.
    let s = syms("#If A Then\n#Region \"r\"\nClass C\n#End Region\n#Else\nClass D\n#End If\nSub M()\nEnd Sub\nEnd Class");
    assert_eq!(names(&s), ["C", "M"]);
    // Only a query keeps the commas after it.
    let s = syms("Class C\nDim a = New Foo, b = 1\nDim d = q\n    .W(1), e = 2\nEnd Class");
    assert_eq!(names(&s), ["C", "a", "b", "d", "e"]);
    // XML literals: after a keyword that takes an operand, not after a
    // member of that name; names with multi-byte letters.
    for code in [
        "Return <a>\nEnd Function\nEnd Class\nit's</a>",
        "Return <\u{c0}\u{c0}>\nEnd Function\nEnd Class\n</\u{c0}\u{c0}>",
    ] {
        let src =
            format!("Class C\nFunction F()\n{code}\nEnd Function\nSub G()\nEnd Sub\nEnd Class");
        let s = syms(&src);
        assert_eq!(names(&s), ["C", "F", "G"]);
        assert_eq!(find(&s, "C").3, src);
    }
    let s = syms("Class C\nDim a = b.Return <c>.d</c>\nEnd Class");
    assert_eq!(names(&s), ["C", "a"]);
    // Code in a literal is code.
    let src = "Dim a = <x><%= If(b, \"c d\\\", e) %></x>";
    assert_eq!(of_class(src, TokenClass::Keyword), ["Dim", "If"]);
    assert!(literals(src).contains(&"\"c d\\\"".to_string()));
    // Words in the text of each literal are no keywords.
    let k = of_class(
        "Dim a = <x>Class</x>\nDim b = <x>Class</x>\nDim c = <x>Class</x>",
        TokenClass::Keyword,
    );
    assert_eq!(k, ["Dim", "Dim", "Dim"]);
}

/// The fixture cut at every character: a file can end in any state.
#[test]
fn every_prefix_of_the_fixture() {
    for at in (0..=SHAPES.len()).filter(|&at| SHAPES.is_char_boundary(at)) {
        let src = &SHAPES[..at];
        check(src, &VbExtractor.extract(src));
    }
}

#[test]
fn metadata() {
    assert_eq!(VbExtractor.language(), "vb");
    assert_eq!(VbExtractor.extensions(), ["vb"]);
    assert!(VbExtractor.version().starts_with("vb-scan-1+tok"));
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
    let mut at = at.min(SHAPES.len());
    while !SHAPES.is_char_boundary(at) {
        at -= 1;
    }
    at
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(cases()))]

    /// Any input: exact spans, nested symbols, no panic.
    #[test]
    fn spans_match_source(src in "[a-zA-Z0-9{}()\\[\\]<>;=\"'`$#/*@!~|&%?^.,:\\\\\\-_ \t\n\r\u{e9}\u{540d}\u{a9}\u{1f680}\u{feff}\u{a0}\u{3000}\u{2028}\u{85}\u{201c}\u{201d}\u{2018}\u{2019}]{0,200}") {
        check(&src, &VbExtractor.extract(&src));
    }

    /// Declaration soup.
    #[test]
    fn declaration_soup(parts in proptest::collection::vec(
        "(Class A|Class \\[B\\]|Module M|Structure S|Interface I|Enum E|Namespace N\\.O|End Class|End Module|End Structure|End Interface|End Enum|End Namespace|Sub F|Sub F\\(a, b\\)|Sub New\\(\\)|Function G\\(\\) As X|End Sub|End Function|Property P|Property P As X = 1|Get|Set\\(v\\)|End Get|End Set|End Property|Event V|Custom Event V|End Event|Operator \\+\\(|Operator CType|End Operator|Delegate Sub D\\(\\)|Declare Sub L Lib \"x\"|Public |Private |MustOverride |ReadOnly |Dim |Const |Async |<A>|<A\\(1\\)> |x|, |y = 1|= |\\(|\\)|\\{|\\}|Sub\\(\\)|Function\\(x\\)|Sub\\(\\) z|From i In j|Select k|\"s\"|\"|\\$\"\\{a\\}\"|\\$\"\\{|\\}\"|' c|REM|#If A Then|#If False Then|#Else|#ElseIf B|#End If|#1/1/2026#|&HFF|= <a>|</a>|= <b/>|<%= |%>|<!--|-->|_|:|:=|\\.|\u{e9}|\u{a0}|\u{feff}|\u{2028}|\u{85}|\r|\n|\n|\n|\n| | | )",
        0..60,
    )) {
        let src: String = parts.concat();
        check(&src, &VbExtractor.extract(&src));
    }

    /// The fixture with random noise inserted keeps exact spans.
    #[test]
    fn fixture_mutations(at in 0usize..6000, noise in "[{}()\\[\\]<>;=\"'`$#/*?|&.\\\\\t\n\r\u{feff}\u{a0}\u{e9}:_,-]{0,4}") {
        let at = boundary(at);
        let src = format!("{}{noise}{}", &SHAPES[..at], &SHAPES[at..]);
        check(&src, &VbExtractor.extract(&src));
    }

    /// The fixture cut anywhere, or with a piece cut out.
    #[test]
    fn fixture_cuts(a in 0usize..6000, len in 0usize..400) {
        let (a, b) = (boundary(a), boundary(a + len));
        let src = format!("{}{}", &SHAPES[..a], &SHAPES[b.max(a)..]);
        check(&src, &VbExtractor.extract(&src));
        check(&SHAPES[..a], &VbExtractor.extract(&SHAPES[..a]));
    }
}
