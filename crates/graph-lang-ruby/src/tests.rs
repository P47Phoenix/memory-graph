use super::*;
use graph_core::{Span, SymbolKind, TokenClass};
use proptest::prelude::*;

/// (name, kind, lang_kind, source text of the span)
type S = (String, SymbolKind, String, String);

const SHAPES: &str = include_str!("../tests/fixtures/shapes.rb");

fn run(src: &str) -> Extraction {
    let out = RubyExtractor.extract(src);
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

fn owner_of(src: &str, name: &str) -> Option<String> {
    let out = run(src);
    out.symbols
        .iter()
        .find(|s| s.name == name)
        .unwrap_or_else(|| panic!("{name}"))
        .owner
        .clone()
}

fn errors(src: &str) -> bool {
    run(src).has_errors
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
    let (plain, error, _) = lex::tokenize(src);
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
        if let Some(o) = &s.owner {
            assert!(!o.is_empty() && o.trim() == o);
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
            ("Shapes", Type, "module"),
            ("VERSION", Constant, "constant"),
            ("UNITS", Constant, "constant"),
            ("Shape", Type, "class"),
            ("name", Variable, "attr_reader"),
            ("sides", Variable, "attr_reader"),
            ("color", Variable, "attr_accessor"),
            ("initialize", Method, "def"),
            ("area", Method, "def"),
            ("to_s", Method, "def"),
            ("==", Method, "def"),
            ("valid?", Method, "def"),
            ("eql?", Method, "alias"),
            ("label", Method, "alias_method"),
            ("self", Other, "singleton class"),
            ("build", Method, "def"),
            ("registry", Method, "singleton def"),
            ("Circle", Type, "class"),
            ("initialize", Method, "def"),
            ("area", Method, "def"),
            ("describe", Method, "def"),
            ("Point", Type, "Struct.new"),
            ("distance", Method, "def"),
            ("unit", Method, "singleton def"),
            ("helper", Function, "def"),
        ]
    );
    let shape = find(&s, "Shape");
    assert!(shape.3.starts_with("class Shape\n") && shape.3.ends_with("\n  end"));
    assert!(shape.3.contains("def self.registry"));
    assert_eq!(find(&s, "area").3, "def area = 0");
    assert!(find(&s, "describe").3.ends_with("TEXT\n    end"));
    assert!(find(&s, "Shapes").3.ends_with("new(1)\n  end\nend"));
    assert_eq!(owner_of(SHAPES, "unit").as_deref(), Some("Circle"));
    assert_eq!(owner_of(SHAPES, "registry"), None);
}

/// Names of the symbols of `src`, in order.
fn n(src: &str) -> Vec<String> {
    syms(src).into_iter().map(|x| x.0).collect()
}

/// The symbol named `name` spans exactly `text` in `src`.
fn span_is(src: &str, name: &str, text: &str) {
    let s = syms(src);
    assert_eq!(find(&s, name).3, text, "{src}");
}

#[test]
fn kinds_and_names() {
    use SymbolKind::*;
    let s = syms("class Foo::Bar < Base; end\nmodule ::Top; end\n");
    assert_eq!(
        triples(&s),
        [("Foo::Bar", Type, "class"), ("Top", Type, "module")]
    );
    let s = syms("class A\n  def x=(v); end\n  def []=(k, v); end\n  def <=>(o) = 0\n  def +@; end\n  def `(cmd); end\n  def %(x); end\n  def /(x); end\n  def <<(x); end\n  def call!; end\nend\n");
    assert_eq!(
        names(&s),
        ["A", "x=", "[]=", "<=>", "+@", "`", "%", "/", "<<", "call!"]
    );
    // Top-level methods are functions; `def self.x` at file level too is a
    // singleton method.
    let s = syms("def top; end\ndef self.boot; end\n");
    assert_eq!(
        triples(&s),
        [("top", Function, "def"), ("boot", Method, "singleton def")]
    );
    let s =
        syms("Pt = Data.define(:x)\nK = Class.new(StandardError)\nM = Module.new { def m; end }\n");
    assert_eq!(
        triples(&s),
        [
            ("Pt", Type, "Data.define"),
            ("K", Type, "Class.new"),
            ("M", Type, "Module.new"),
            ("m", Method, "def"),
        ]
    );
    let s =
        syms("class A\n  attr_writer :w\n  attr_reader 'r', \"q\"\n  attr_accessor(:a, :b)\nend\n");
    assert_eq!(names(&s), ["A", "w", "r", "q", "a", "b"]);
    assert_eq!(find(&s, "w").3, ":w");
}

#[test]
fn modifiers_are_not_blocks() {
    let src = "class A\n  def a\n    x = 1 if y\n    return unless z\n    puts(q) while busy?\n    begin\n      w\n    end until done\n    v = w rescue nil\n    k = [1] if j\n    m = :s unless n\n    save! if ok\n    t = \"s\" if u\n  end\n  def b; end\nend\n";
    let s = syms(src);
    assert_eq!(names(&s), ["A", "a", "b"]);
    assert!(find(&s, "a").3.ends_with("t = \"s\" if u\n  end"));
}

#[test]
fn statement_ifs_are_blocks() {
    let src = "def a\n  if x\n    1\n  elsif y\n    2\n  else\n    3\n  end\n  v = if c then 1 else 2 end\n  w = (unless d then 4 end)\n  z = case e\n      when 1 then :a\n      end\n  while f do g end\n  until h\n    i\n  end\n  for k in l do m end\n  [1].each do |n| n end\n  x = y or if z then 1 end\nend\ndef b; end\n";
    let s = syms(src);
    assert_eq!(names(&s), ["a", "b"]);
    assert_eq!(find(&s, "b").3, "def b; end");
}

#[test]
fn end_in_literals_and_names() {
    let src = "class A\n  def a\n    x.end\n    y&.end\n    self.class\n    h = { end: 1, if: 2, class: 3, do: 4 }\n    s = :end\n    t = :class\n    u = \"end\"\n    v = 'end'\n    w = %w[end do]\n    r = /end/\n    c = ?e\n    obj.begin\n    obj\n      .then { 1 }\n    Foo::class\n  end\n  def end; end\n  def begin; end\n  def self.class; end\nend\ndef after; end\n";
    let s = syms(src);
    assert_eq!(names(&s), ["A", "a", "end", "begin", "class", "after"]);
    assert_eq!(find(&s, "after").3, "def after; end");
}

#[test]
fn heredocs() {
    // Several on one line, squiggly, dash, quoted, with `end` inside.
    let src = "def a\n  foo(<<~ONE, <<-'TWO', <<\"THREE\")\n    end\n  ONE\n    def x; end\n    TWO\nend if\nTHREE\n  bar\nend\ndef b; end\n";
    let s = syms(src);
    assert_eq!(names(&s), ["a", "b"]);
    let out = run(src);
    let lits: Vec<&str> = out
        .tokens
        .iter()
        .filter(|t| t.class == TokenClass::Literal)
        .map(|t| t.text.as_str())
        .collect();
    assert_eq!(
        lits,
        [
            "<<~ONE",
            "<<-'TWO'",
            "<<\"THREE\"",
            "end\n  ONE",
            "def x; end\n    TWO",
            "end if\nTHREE"
        ]
    );
    // A method call after the opener, CRLF line ends.
    let src = "x = <<~EOS.strip\r\n  end\r\n  EOS\r\ndef b; end\r\n";
    assert_eq!(n(src), ["b"]);
    // `x << y` and `class << self` are no heredocs; a bare `<<word` with no
    // terminator line stays an operator.
    assert_eq!(
        n("a << b\nclass << self\n  def z; end\nend\n"),
        ["self", "z"]
    );
    assert_eq!(n("list <<item\ndef q; end\n"), ["q"]);
    assert!(errors("x = <<~EOS\n  never closed\n"));
    assert!(errors("x = <<-'EOS'\n"));
    assert!(!errors("arr <<\"x\"\ndef q; end\n"));
}

#[test]
fn regex_in_interpolation() {
    // A regex holding a quote inside `#{}` is part of the string.
    for src in [
        "def a\n  \"#{name.gsub(/\"/, '')}\"\nend\ndef b; end\n",
        "def a\n  \"#{a.sub(/'/, '')} x\"\nend\ndef b; end\n",
        "def a\n  \"#{x =~ /}/ ? 1 : 2}\"\nend\ndef b; end\n",
    ] {
        assert!(!errors(src), "{src}");
        assert_eq!(n(src), ["a", "b"], "{src}");
    }
    // Division inside `#{}` stays division.
    let src = "def a\n  \"#{x / 2} and #{y / 3}\"\nend\ndef b; end\n";
    assert!(!errors(src));
    assert_eq!(n(src), ["a", "b"]);
}

#[test]
fn p_is_a_name() {
    // `p` as a local: `p / 2 + q / 3` divides.
    let src = "def a\n  p = 4\n  x = p / 2 + q / 3\nend\ndef b; end\n";
    assert!(run(src).tokens.iter().all(|t| t.text != "/ 2 + q /"));
    assert_eq!(n(src), ["a", "b"]);
    // `p /x/` still passes a regex.
    let src = "def a\n  p /end/\nend\ndef b; end\n";
    assert!(run(src).tokens.iter().any(|t| t.text == "/end/"));
}

#[test]
fn interpolation_is_code() {
    // Regexes, percent and char literals and comments inside `#{}` may
    // hold quotes and braces; the string stays one literal.
    for body in [
        r##""'#{s.gsub(/['\\]/) { |c| "\\#{c}" }}'""##,
        r##""#{s[/'/]} x""##,
        r##""#{s[/"/]} x""##,
        "\"#{s.gsub(/`/, \"\")} x\"",
        r##""#{s.gsub(%r{'}, "")} x""##,
        r##""#{s == ?' ? 1 : 2} x""##,
        r##""#{name.gsub(/"/, '')}""##,
        r##""#{a.sub(/'/, '')} x""##,
        "\"#{x =~ /}/ ? 1 : 2}\"",
        r##""#{ {a: 1}.map { "x" } }""##,
        r##""#{/"/}""##,
        "\"#{a # a comment with \" and }\n      .b} x\"",
    ] {
        let src = format!("class A\n  def a\n    {body}\n  end\n  def b; end\nend\n");
        assert!(!errors(&src), "{src}");
        assert_eq!(n(&src), ["A", "a", "b"], "{src}");
        assert!(run(&src).tokens.iter().any(|t| t.text == body), "{src}");
    }
    let src = "class Base\n  def condition(name = \"#{caller.first[/`.*'/]} condition\", &block)\n    1\n  end\n  def b; end\nend\n";
    assert_eq!(n(src), ["Base", "condition", "b"]);
    // A heredoc inside an interpolation takes the next lines as its body,
    // as in Ruby, even when they hold a quote or a brace.
    let src = "def a\n  x = \"#{ <<A\n\" } {\nA\n}\"\nend\ndef b; end\n";
    assert!(!errors(src), "{src}");
    assert_eq!(n(src), ["a", "b"]);
    assert!(run(src)
        .tokens
        .iter()
        .any(|t| t.text == "\"#{ <<A\n\" } {\nA\n}\""));
    // A heredoc opened in an interpolation that closes on its line takes
    // the next lines as its body.
    for src in [
        "class A\n  def a\n    x = \"#{<<~EOS}\"\n      it's \"body\n    EOS\n  end\n  def b; end\nend\n",
        "x = \"pre #{<<~EOS.strip} post\"\n      it's body\n    EOS\ndef zz; end\n",
        "foo(\"#{<<~EOS}\", 1)\n it's body\n EOS\ndef zz; end\n",
        // The pending heredoc opened before an interpolation is kept.
        "class A\n  def m(x)\n    foo(<<~EOS, \"#{x}\")\n      its ' body\n    EOS\n  end\n  def zz; end\nend\n",
    ] {
        assert!(!errors(src), "{src}");
        let names = n(src);
        assert!(names.last().is_some_and(|l| l == "b" || l == "zz"), "{src}: {names:?}");
    }
    assert_eq!(
        n("class A\n  def m(x)\n    foo(<<~EOS, \"#{x}\")\n      its ' body\n    EOS\n  end\n  def zz; end\nend\n"),
        ["A", "m", "zz"]
    );
    // A failed interpolation turns off interpolations only to the end of
    // its scan (here the regex's line).
    let src = "class A\n  RE = /#{[\n    \"a\", \"b\"\n  ].join(\"|\")}/\n  S7 = \"#{x.gsub('\"', '')}\"\n  def a; end\nend\n";
    assert!(!errors(src), "{src}");
    assert_eq!(n(src), ["A", "RE", "S7", "a"]);
    // A failed interpolation leaves no trace on the code after its
    // string: `/c/` is still a regex.
    let out = run("x = \"#{ /[ \"; z = (/c/)\n");
    assert!(out.tokens.iter().any(|t| t.text == "/c/"));
    // An interpolation that does not close is text: no error.
    let src = "def a\n  x = \"#{ y \"\nend\ndef b; end\n";
    assert!(!errors(src));
    assert_eq!(n(src), ["a", "b"]);
}

#[test]
fn extended_regex() {
    let src = "class Fmt\n  FLAG = /[ #0+-]/.freeze\n  SEQUENCE = /\n      % (?<flags>#{FLAG}*)\n      (?:\n        (?: #{FLAG}? x\n          | y\n        ) z\n      )\n  /x.freeze\n\n  def first; 1; end\n\n  def second\n    2\n  end\nend\n";
    let s = syms(src);
    assert_eq!(names(&s), ["Fmt", "FLAG", "SEQUENCE", "first", "second"]);
    let seq = &find(&s, "SEQUENCE").3;
    assert!(
        seq.starts_with("SEQUENCE = /\n") && seq.ends_with("/x.freeze"),
        "{seq}"
    );
    assert!(run(src)
        .tokens
        .iter()
        .any(|t| t.text.starts_with("/\n") && t.text.ends_with("/x")));
    // Without the `x` flag, or when the body does not close there, it is no
    // regex.
    let far = format!("x = (/\n{}/x)\n", "a\n".repeat(5_000));
    for src in [
        "x = [/\n  a\n/]\n",
        "x = (/[\n  a\n/x)\n",
        "x = (/\n  a;\n/x)\n",
        far.as_str(),
    ] {
        let out = run(src);
        assert!(!out.has_errors, "{src}");
        assert!(out.tokens.iter().all(|t| !t.text.contains('\n')), "{src}");
    }
}

#[test]
fn sigiled_names_are_identifiers() {
    let src = "x = :wstatus\n@wcount += $wglobal\n@@wclass\ny = :end?\nz = :\"a b\"\nw = $1 + $' + $-w + $~\n";
    let out = run(src);
    let ids: Vec<&str> = out
        .tokens
        .iter()
        .filter(|t| t.class == TokenClass::Identifier)
        .map(|t| t.text.as_str())
        .collect();
    for name in ["wstatus", "wcount", "wglobal", "wclass", "end"] {
        assert!(ids.contains(&name), "{name} in {ids:?}");
    }
    for whole in [":\"a b\"", "$1", "$'", "$-w", "$~"] {
        assert!(out.tokens.iter().any(|t| t.text == whole), "{whole}");
    }
    assert!(!out.tokens.iter().any(|t| t.class == TokenClass::Keyword));
    // The sigils are classed as the fallback tokenizer classes them.
    for (sigil, class) in [
        ("@", TokenClass::Operator),
        ("$", TokenClass::Punctuation),
        (":", TokenClass::Punctuation),
    ] {
        assert!(
            out.tokens
                .iter()
                .any(|t| t.text == sigil && t.class == class),
            "{sigil}"
        );
    }
    // The scanner still reads sigiled names whole: `:end`, `@end` are no
    // block words.
    let src = "class A\n  attr_reader :end, :class\n  alias_method :if?, :do\n  def a; @end = :def; end\nend\ndef b; end\n";
    let s = syms(src);
    assert_eq!(names(&s), ["A", "end", "class", "if?", "a", "b"]);
    assert_eq!(find(&s, "end").3, ":end");
    // A sigil before a non-name character is no name.
    let src = "class <<$\u{a0}self\nend\n";
    assert!(run(src).symbols.iter().all(|s| s.name.trim() == s.name));
}

#[test]
fn constants_and_endless_spans() {
    let src = "class ::TopLevel\n  X ||= 5\n  C = lambda do |x|\n    x\n  end\n  def d = begin\n    1\n  end\n  def e; end\nend\n";
    let s = syms(src);
    assert_eq!(names(&s), ["TopLevel", "X", "C", "d", "e"]);
    assert_eq!(find(&s, "C").3, "C = lambda do |x|\n    x\n  end");
    assert_eq!(find(&s, "d").3, "def d = begin\n    1\n  end");
    assert_eq!(find(&s, "X").1, SymbolKind::Constant);
    // A `|` closing block parameters ends its line's statement.
    let s = syms("class A\n  W = foo do |x|\n    X2 = x\n    def n; end\n  end\nend\n");
    assert_eq!(names(&s), ["A", "W", "X2", "n"]);
    // A block opened after a closer that ends the statement: the
    // declarations after the block do not overlap the constant.
    let src = "A = 1class A =begin]%w[\rdef x = 1\tend if x";
    check(src, &RubyExtractor.extract(src));
    // Declarations inside such a block are still found.
    let src = "T = proc do\n  def setup\n    1\n  end\nend\nclass A\n  B = lambda do\n    def m; end\n  end\nend\n";
    let s = syms(src);
    assert_eq!(
        triples(&s),
        [
            ("T", SymbolKind::Constant, "constant"),
            ("setup", SymbolKind::Function, "def"),
            ("A", SymbolKind::Type, "class"),
            ("B", SymbolKind::Constant, "constant"),
            ("m", SymbolKind::Method, "def"),
        ]
    );
}

#[test]
fn review_shapes() {
    let s = syms("class V\n  def /(o); self / o; end\n  def b; end\nend\n");
    assert_eq!(names(&s), ["V", "/", "b"]);
    assert_eq!(find(&s, "/").3, "def /(o); self / o; end");
    let src = "class B\ndef a\nx = empty? if y\nsave! unless z\nend\ndef b; end\nend\ndef c; end\n";
    let s = syms(src);
    assert_eq!(names(&s), ["B", "a", "b", "c"]);
    assert_eq!(
        find(&s, "a").3,
        "def a\nx = empty? if y\nsave! unless z\nend"
    );
    assert_eq!(find(&s, "c").1, SymbolKind::Function);
    let src = "class M\n  def m(s) = \"#{s =~ /\\}/ ? \"a\" : 2} z\"\n  def b; end\nend\n";
    assert_eq!(n(src), ["M", "m", "b"]);
    let src = "class R\n  def a(s)\n    return / it's/ if s\n  end\n  def b; end\nend\n";
    let s = syms(src);
    assert_eq!(names(&s), ["R", "a", "b"]);
    assert_eq!(find(&s, "b").3, "def b; end");
}

#[test]
fn interpolation_nests() {
    let src = "def a\n  \"#{x.map { |y| \"#{y} end }\" }.join} \\\" end\"\n  %Q(#{\")\"} end)\n  `ls #{\"`\"}`\n  :\"sym #{'}'}\"\nend\ndef b; end\n";
    assert_eq!(n(src), ["a", "b"]);
    assert!(errors("x = \"#{ \"open }\""));
    assert!(!errors("x = \"#{ y \""));
}

/// Blocks matched on one line, where indentation cannot help: modifiers,
/// endless defs and `while ... do` must not open a block.
#[test]
fn one_line_blocks() {
    let src = "class A; def x; y if z; w unless v; end; def u = 1; def t; while q do r; end; end; end; def b; end\n";
    let s = syms(src);
    assert_eq!(names(&s), ["A", "x", "u", "t", "b"]);
    assert_eq!(
        find(&s, "A").3,
        "class A; def x; y if z; w unless v; end; def u = 1; def t; while q do r; end; end; end"
    );
    assert_eq!(find(&s, "t").3, "def t; while q do r; end; end");
    // A regex that does not close does not stop later regexes.
    let src = "x = foo(/ end\ndef r; s =~ / end /; end; def q; end\n";
    assert_eq!(find(&syms(src), "r").3, "def r; s =~ / end /; end");
}

/// When the keyword count goes wrong (an unclosed `%w[` backs off to code,
/// exposing an `end`), the `end` at the declaration's column wins; and
/// a stack match on the declaration's line or column wins over a dedent.
#[test]
fn indentation_settles_ends() {
    let src = "class A\n  X = %w[a end\n  def b\n    1\n  end\nend\nclass C; end\n";
    let s = syms(src);
    // (`def b` is lost inside the constant's unclosed `[`.)
    assert_eq!(names(&s), ["A", "X", "C"]);
    assert!(
        find(&s, "A").3.ends_with("  end\nend"),
        "{:?}",
        find(&s, "A").3
    );
}

#[test]
fn percent_literals() {
    let src = "def a\n  %w[a end (b)]\n  %i(x y)\n  %q{n {e} st}\n  %Q<a <b> c>\n  %r{a/b}i\n  %x(ls)\n  %s(sym)\n  %(bare #{1})\n  %|pipe end|\n  y = 10 % 3\n  z = x %w\nend\ndef b; end\n";
    assert_eq!(n(src), ["a", "b"]);
    // An unclosed percent literal backs off to code.
    assert!(!errors("x = %w[a b\ndef q; end\n"));
    assert_eq!(n("x = %w[a b\ndef q; end\n"), ["q"]);
    // ... without turning the later ones off.
    let src = "x = %w[a b\ndef q\n  %w[end]\nend\ndef r; end\n";
    assert_eq!(n(src), ["q", "r"]);
    assert!(run(src).tokens.iter().any(|t| t.text == "%w[end]"));
}

#[test]
fn regex_or_division() {
    let src = "def a\n  x = y / 2 / z\n  w = list.split(/,\\/ end/)\n  v = s =~ /a[\\]/]b/\n  u = split /x end/\n  t = (a) / b\n  r = 4/2\nend\ndef b; end\n";
    assert_eq!(n(src), ["a", "b"]);
    // A regex never runs past its line.
    assert_eq!(n("x = foo(/ end\ndef q; end\n"), ["q"]);
}

#[test]
fn chars_symbols_and_globals() {
    let src = "def a\n  c = ?\"\n  d = ?'\n  e = ?#\n  f = ?\\n\n  g = $' + $\" + $` + $1 + $-w\n  h = x ? y : z\n  i = [:+, :[]=, :<=>, :a?, :b!, :c=, :@iv, :$gv]\n  j = { a: 1, \"b\": 2 }\n  k = x ?y :z\nend\ndef b; end\n";
    assert_eq!(n(src), ["a", "b"]);
    let out = run("c = ?\" + $'");
    assert!(out.tokens.iter().any(|t| t.text == "?\""));
    assert!(out.tokens.iter().any(|t| t.text == "$'"));
}

#[test]
fn comments_begin_end_and_data() {
    let src = "=begin\nclass Nope; end\n=end\nclass A # end\n  def a; end # class B\nend\n__END__\nclass Data; end\n";
    assert_eq!(n(src), ["A", "a"]);
    assert!(errors("=begin\nnever ended\n"));
    // `=begin` only at a line start; `=end` must be its own word.
    assert_eq!(n("x =begin\ndef q; end\n"), ["q"]);
    assert!(errors("=begin\n=ending\n"));
}

#[test]
fn endless_and_setters() {
    use SymbolKind::*;
    span_is("def x = 1\n", "x", "def x = 1");
    span_is("def y(a) = a + 1\n", "y", "def y(a) = a + 1");
    span_is("def z(a) =\n  a\n", "z", "def z(a) =\n  a");
    span_is("def self.w = 2\n", "w", "def self.w = 2");
    span_is("def ==(o) = o.nil?\n", "==", "def ==(o) = o.nil?");
    let s = syms("class A\n  def v=(x)\n    @v = x\n  end\n  def u = 3\n  def t\n  end\nend\n");
    assert_eq!(
        triples(&s),
        [
            ("A", Type, "class"),
            ("v=", Method, "def"),
            ("u", Method, "def"),
            ("t", Method, "def"),
        ]
    );
}

#[test]
fn one_liners_and_continuations() {
    assert_eq!(
        n("class A; end\nclass B < A; def x; end; end\n"),
        ["A", "B", "x"]
    );
    assert_eq!(n("module M; def self.f; end; end\n"), ["M", "f"]);
    // A header continued on the next line.
    let src = "class Foo <\n  Bar\n  def a; end\nend\ndef b; end\n";
    assert_eq!(n(src), ["Foo", "a", "b"]);
    let src = "def long(a,\n         b)\n  a\nend\ndef c; end\n";
    span_is(src, "long", "def long(a,\n         b)\n  a\nend");
}

#[test]
fn blocks_in_class_bodies_are_scanned() {
    let src = "module Concern\n  included do\n    def inc; end\n  end\n  class_methods do\n    def cm; end\n  end\n  if RUBY_VERSION > \"3\"\n    def modern; end\n  end\nend\n";
    let s = syms(src);
    assert_eq!(names(&s), ["Concern", "inc", "cm", "modern"]);
    assert_eq!(s[1].1, SymbolKind::Method);
}

#[test]
fn indentation_resynchronizes() {
    // A construct the matcher misreads (a modifier `if` after a keyword it
    // does not know): the indentation still closes `a` at its own `end`.
    let src =
        "class A\n  def a\n    foo = bar\n    baz if\n      qux\n  end\n\n  def b; end\nend\n";
    let s = syms(src);
    assert_eq!(names(&s), ["A", "a", "b"]);
    assert!(find(&s, "a").3.ends_with("qux\n  end"));
}

#[test]
fn missing_end() {
    let s = syms("class A\n  def a\n    x\n\n  def b\n  end\nend\n");
    // `a` lacks its `end`; `A` still holds `a` and `b`.
    assert_eq!(names(&s), ["A", "a", "b"]);
}

#[test]
fn constants() {
    use SymbolKind::*;
    let s = syms("A = 1\nB = [\n  1,\n  2\n]\nC ||= 3\nd = 4\nE == 5\nF = G = 6\nH::I = 7\n");
    assert_eq!(
        triples(&s),
        [
            ("A", Constant, "constant"),
            ("B", Constant, "constant"),
            ("C", Constant, "constant"),
            ("F", Constant, "constant")
        ]
    );
    assert_eq!(find(&s, "B").3, "B = [\n  1,\n  2\n]");
}

#[test]
fn tricky_but_valid() {
    let cases: &[(&str, &[&str])] = &[
        ("def a; end", &["a"]),
        ("class << ?\u{a0}\n  def x; end\nend\n", &["x"]),
        ("class << @obj\n  def x; end\nend\n", &["@obj", "x"]),
        (
            "def a\n  s.scan(/x/) { l << \"#{$`}::#{$'}#{$\"}\" }\nend\ndef b; end",
            &["a", "b"],
        ),
        ("def a() end", &["a"]),
        ("def a(x, y = 1, *r, k:, o: 2, **kw, &b); end", &["a"]),
        ("def a x, y\n  x\nend", &["a"]),
        ("private def a\n  1\nend\ndef b; end", &["a", "b"]),
        ("protected def a = 1\ndef b; end", &["a", "b"]),
        ("class A\n  private\n  def a; end\nend", &["A", "a"]),
        (
            "x = begin\n  1\nrescue\n  2\nensure\n  3\nend\ndef b; end",
            &["b"],
        ),
        (
            "def a\n  yield\nrescue Foo => e\n  e\nelse\n  1\nensure\n  2\nend\ndef b; end",
            &["a", "b"],
        ),
        ("loop do\n  break\nend\ndef b; end", &["b"]),
        ("5.times { |i| i if i }\ndef b; end", &["b"]),
        ("l = ->(x) do x end\ndef b; end", &["b"]),
        ("l = lambda { |x| x }\ndef b; end", &["b"]),
        (
            "a.each_with_object({}) do |x, h| h[x] = 1 end\ndef b; end",
            &["b"],
        ),
        (
            "case x\nin {a: Integer}\n  1\nin [1, *]\n  2\nend\ndef b; end",
            &["b"],
        ),
        ("puts [1, 2].map do |x| x end\ndef b; end", &["b"]),
        ("x = y if z unless w\ndef b; end", &["b"]),
        ("foo(if x then 1 else 2 end)\ndef b; end", &["b"]),
        ("a = b ? c : d if e\ndef b; end", &["b"]),
        ("v = obj.end if obj\ndef b; end", &["b"]),
        ("h = { if: 1, unless: 2, while: 3 }\ndef b; end", &["b"]),
        ("send(:define_method, :x) { 1 }\ndef b; end", &["b"]),
        ("raise Err, \"x\" if y\ndef b; end", &["b"]),
        ("x = [1, 2,\n  3] if y\ndef b; end", &["b"]),
        ("q = defined?(x) ? 1 : 2\ndef b; end", &["b"]),
        ("w = x.empty? ? 1 : 2\ndef b; end", &["b"]),
        ("s = \"a\" \\\n  \"b\"\ndef b; end", &["b"]),
        ("x = y \\\n  if z\ndef b; end", &["b"]),
        ("BEGIN { 1 }\nEND { 2 }\ndef b; end", &["b"]),
        ("t = Time.now.then { |n| n }\ndef b; end", &["b"]),
        ("class A < Struct.new(:a, :b); end", &["A"]),
        (
            "class A\n  class << self\n    attr_reader :reg\n  end\nend",
            &["A", "self", "reg"],
        ),
        ("module A::B::C\nend", &["A::B::C"]),
        ("class Ünïcode\n  def ö; end\nend", &["Ünïcode", "ö"]),
        ("def a; 'it''s'; end\ndef b; end", &["a", "b"]),
        (
            "def a\n  x = %w(\n    one two\n  )\nend\ndef b; end",
            &["a", "b"],
        ),
        ("def a\n  /re #{x} end/x\nend\ndef b; end", &["a", "b"]),
        ("def a\n  x = y /2\nend\ndef b; end", &["a", "b"]),
        ("def a\n  x = 1 ? 2 : 3\nend\ndef b; end", &["a", "b"]),
        ("def a(...) = b(...)\ndef c; end", &["a", "c"]),
        ("def a(*) = b(*)\ndef c; end", &["a", "c"]),
        ("while x\n  y\nend\ndef b; end", &["b"]),
        ("until (x = gets) do y end\ndef b; end", &["b"]),
        ("for i in 1..3\n  i\nend\ndef b; end", &["b"]),
        ("x = 1 while y\ndef b; end", &["b"]),
        ("undef foo\ndef b; end", &["b"]),
        ("def a = puts \"end\"\ndef b; end", &["a", "b"]),
        ("obj.class.name\ndef b; end", &["b"]),
        ("klass.module_eval do\n  def inner; end\nend", &["inner"]),
        ("$stderr.puts 'x' if $DEBUG\ndef b; end", &["b"]),
        ("@a ||= begin\n  1\nend\ndef b; end", &["b"]),
        ("@end = 1\n@class = 2\ndef b; end", &["b"]),
        ("a = b do\n  c\nend.map { 1 }\ndef d; end", &["d"]),
    ];
    for (src, want) in cases {
        assert_eq!(n(src), want.to_vec(), "{src}");
    }
}

#[test]
fn keywords_are_marked() {
    let out = run("def end_it\n  x.end if self\n  h = { if: 1 }\nend");
    let kw: Vec<&str> = out
        .tokens
        .iter()
        .filter(|t| t.class == TokenClass::Keyword)
        .map(|t| t.text.as_str())
        .collect();
    assert_eq!(kw, ["def", "if", "self", "end"]);
}

#[test]
fn deep_nesting_is_bounded() {
    let deep = format!("{}{}", "class A\n".repeat(300_000), "end\n".repeat(300_000));
    let h = std::thread::Builder::new()
        .stack_size(64 * 1024 * 1024)
        .spawn(move || RubyExtractor.extract(&deep).symbols.len())
        .unwrap();
    assert_eq!(h.join().unwrap(), MAX_DEPTH);
}

/// Extracts `src` on its own thread and returns how long it took, failing
/// after 20 s: a quadratic regression (minutes on 1 MB in a debug build)
/// then fails in seconds instead of hanging the run.
fn bounded(src: String) -> std::time::Duration {
    let label: String = src.chars().take(24).collect();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let t = std::time::Instant::now();
        RubyExtractor.extract(&src);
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
        "\\",
        "#{",
        "\"#{",
        "%q{",
        "%w[",
        "%(",
        "%",
        "x %(",
        "/",
        "x = /",
        "( /",
        "?",
        "?a",
        ":",
        ":a",
        "::",
        "<<",
        "<<~A",
        "x = <<~A ",
        "<<A\n",
        "=begin\n",
        "=end\n",
        "#",
        "@",
        "@@",
        "$",
        "$'",
        "def ",
        "def x",
        "def x = ",
        "def /",
        "class ",
        "class A\n",
        "module M\n",
        "end\n",
        "do ",
        "if ",
        "x if ",
        "while ",
        "while x do ",
        "begin ",
        "A = ",
        "attr_reader :a, ",
        "alias ",
        "Struct.new(",
        "P = Struct.new do\n",
        "class << self\n",
        "\u{a0}",
        "\r",
        "é",
        "\u{feff}",
        "\u{2028}",
        "\u{3000}",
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
    let line = "class A; def f(a) = a; def g; x if y; end; end ".repeat(30_000);
    let nested = format!(
        "x = {}{}",
        "\"#{ \"#{".repeat(100_000),
        "}\" }\"".repeat(100_000)
    );
    let heredocs: String = (0..100_000).map(|i| format!("x(<<~A{i})\n")).collect();
    let many_terms = format!("x = <<~A\n{}A\n", "  line\n".repeat(200_000));
    let regexes = format!("x = {}\n", "( /".repeat(400_000));
    let slashes = format!("split {}\n", "/a".repeat(800_000));
    // Slashes inside one interpolation: each line is scanned once.
    let tmpl_slashes = format!("x = \"#{{{}}}\"\n", "( /".repeat(400_000));
    let tmpl_regexes = format!("x = \"#{{{}}}\"\n", "(/a/".repeat(250_000));
    // Interpolations: unclosed ones, deep ones, and ones full of literals.
    let tmpl_open = "\"#{ (/ %( ".repeat(100_000);
    let tmpl_deep = "\"#{\"#{".repeat(16).repeat(20_000);
    let tmpl_code = format!(
        "x = \"#{{{}}}\"\n",
        "a ? b : ?' + %q{'} + /'/ ".repeat(40_000)
    );
    // Multi-line regexes: unclosed, closing on the next line, failing in
    // a class.
    let ext_open = "x = /\n".repeat(200_000);
    // Interpolations failing again and again, each in its own regex line.
    let tmpl_fail_lines = "x = /#{[\n".repeat(150_000);
    let ext_close = "x = /\n/x\n".repeat(150_000);
    let ext_class = "x = (/[\n/x)\n".repeat(120_000);
    for src in [
        line,
        nested,
        heredocs,
        many_terms,
        regexes,
        slashes,
        tmpl_slashes,
        tmpl_regexes,
        tmpl_open,
        tmpl_deep,
        tmpl_code,
        ext_open,
        tmpl_fail_lines,
        ext_close,
        ext_class,
    ] {
        assert!(bounded(src) < std::time::Duration::from_secs(5));
    }
    let members: String = (0..100_000).map(|i| format!("  def f{i}; end\n")).collect();
    let s = RubyExtractor
        .extract(&format!("class A\n{members}end\n"))
        .symbols;
    assert_eq!(s.len(), 100_001);
}

#[test]
fn metadata() {
    assert_eq!(RubyExtractor.language(), "ruby");
    assert_eq!(RubyExtractor.extensions(), ["rb", "rake", "gemspec", "ru"]);
    assert!(RubyExtractor.version().starts_with("ruby-scan-1+tok"));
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

    /// Any input: exact spans, nested symbols, no panic.
    #[test]
    fn spans_match_source(src in "[a-zA-Z0-9{}()\\[\\]<>;=\"'`$#/*@!~|&%?^.,:\\\\\\- \t\n\rré名\u{feff}\u{a0}\u{3000}\u{2028}\u{85}]{0,200}") {
        check(&src, &RubyExtractor.extract(&src));
    }

    /// Declaration soup.
    #[test]
    fn declaration_soup(parts in proptest::collection::vec(
        "(class A |module M |class << self|def f|def self\\.g|def x = 1|def y\\(a\\) = a|def z=\\(v\\)|def ==\\(o\\)|end|end if x|if x|unless y| if z|while w do |do \\|x\\||begin|case v|when 1|A = 1|P = Struct\\.new\\(:a\\) do|attr_reader :a, :b|alias b a|<<~E|<<-'E'|E|=begin|=end|__END__|\"#\\{|\\}\"|%w\\[|%q\\{|\\]|\\}|/re/|x / y|\\?a|:sym|:\"s\"|\\$'|@iv|#c|\\\\|;|\\(|\\)|\u{a0}|\u{3000}|\u{feff}|\u{2028}|\u{85}|é|\r|\n|\t| )",
        0..40,
    )) {
        let src: String = parts.concat();
        check(&src, &RubyExtractor.extract(&src));
    }

    /// The fixture with random noise inserted keeps exact spans.
    #[test]
    fn fixture_mutations(at in 0usize..2000, noise in "[{}()\\[\\]<>;=\"'`$#/*@!|&%?.\\\\\t\n\r\u{feff}\u{a0}é:-]{0,4}") {
        let mut src = SHAPES.to_string();
        let mut at = at.min(src.len());
        while !src.is_char_boundary(at) { at -= 1; }
        src.insert_str(at, &noise);
        check(&src, &RubyExtractor.extract(&src));
    }
}
