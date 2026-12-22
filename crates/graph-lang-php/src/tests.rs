use super::*;
use graph_core::{Span, SymbolKind, TokenClass};
use proptest::prelude::*;

/// (name, kind, lang_kind, source text of the span)
type S = (String, SymbolKind, String, String);

const SHAPES: &str = include_str!("../tests/fixtures/shapes.php");

fn run(src: &str) -> Extraction {
    let out = PhpExtractor.extract(src);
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

/// Symbols of `body` placed after `<?php `.
fn php(body: &str) -> Vec<S> {
    syms(&format!("<?php {body}"))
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

/// Names of the symbols of `body` after `<?php `, in order.
fn n(body: &str) -> Vec<String> {
    php(body).into_iter().map(|x| x.0).collect()
}

fn errors(src: &str) -> bool {
    run(src).has_errors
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
    assert_eq!(lexed.error, ex.has_errors);
    assert_eq!(lexed.tokens.len(), ex.tokens.len(), "{src:?}");
    for (a, b) in lexed.tokens.iter().zip(&ex.tokens) {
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
            "{:?} is in no token of {src:?}",
            &src[prev_end..a]
        );
        prev_end = b;
        assert_eq!(src.get(a..b), Some(t.text.as_str()), "{src:?}");
        assert_eq!(lc[a], (t.span.start_line, t.span.start_col));
        assert_eq!(lc[b], (t.span.end_line, t.span.end_col));
    }
    assert!(src[prev_end..]
        .chars()
        .all(|c| c.is_whitespace() || c == '\u{feff}'));
    // The variables and the text ranges are in order and on token starts.
    for ranges in [&lexed.vars, &lexed.outside] {
        let mut last = 0;
        for &(a, b) in ranges {
            assert!(last <= a && a < b && b <= src.len(), "{ranges:?}");
            last = b;
        }
    }
    for &(a, _) in &lexed.vars {
        assert!(ex
            .tokens
            .iter()
            .any(|t| t.span.start as usize == a && t.text == "$"));
    }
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
        // No symbol starts or ends in the text outside the tags.
        for &(o, e) in &lexed.outside {
            assert!(!(o <= a && a < e), "{s:?} starts outside the tags");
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
            ("App\\Shapes", Module, "namespace"),
            ("VERSION", Constant, "const"),
            ("DEBUG", Constant, "const"),
            ("SHAPES_LOADED", Constant, "define"),
            ("HasArea", Type, "interface"),
            ("UNITS", Constant, "const"),
            ("area", Method, "method"),
            ("Describes", Type, "trait"),
            ("label", Variable, "property"),
            ("describe", Method, "method"),
            ("name", Method, "method"),
            ("Tag", Type, "class"),
            ("__construct", Method, "constructor"),
            ("value", Variable, "property"),
            ("Color", Type, "enum"),
            ("Red", Constant, "case"),
            ("Green", Constant, "case"),
            ("DEFAULT", Constant, "const"),
            ("fromHex", Method, "method"),
            ("Shape", Type, "class"),
            ("SIDES", Constant, "const"),
            ("count", Variable, "property"),
            ("made", Variable, "property"),
            ("legacy", Variable, "property"),
            ("__construct", Method, "constructor"),
            ("title", Variable, "property"),
            ("color", Variable, "property"),
            ("area", Method, "method"),
            ("name", Method, "method"),
            ("count", Method, "method"),
            ("Circle", Type, "class"),
            ("__construct", Method, "constructor"),
            ("radius", Variable, "property"),
            ("area", Method, "method"),
            ("list", Method, "method"),
            ("make", Function, "function"),
            ("shape_helper", Function, "function"),
            ("area", Method, "method"),
        ]
    );
    // The namespace runs to the closing tag; nothing after it is PHP.
    assert!(find(&s, "App\\Shapes")
        .3
        .starts_with("namespace App\\Shapes;"));
    assert!(find(&s, "App\\Shapes").3.ends_with("};\n?>"));
    assert_eq!(find(&s, "VERSION").3, "const VERSION = '1.0'");
    assert_eq!(find(&s, "DEBUG").3, "DEBUG = false");
    assert_eq!(find(&s, "SHAPES_LOADED").3, "define('SHAPES_LOADED', true)");
    assert_eq!(find(&s, "UNITS").3, "const UNITS = 'cm'");
    assert_eq!(find(&s, "label").3, "protected ?string $label = null");
    assert!(find(&s, "describe")
        .3
        .ends_with("area {$this->area()} }\";\n    }"));
    assert!(find(&s, "Tag")
        .3
        .starts_with("#[Attribute]\nfinal class Tag"));
    assert_eq!(find(&s, "value").3, "public readonly string $value = '{'");
    assert_eq!(find(&s, "Red").3, "case Red = 'red'");
    assert!(find(&s, "Color").3.starts_with("enum Color: string"));
    assert!(find(&s, "Shape").3.starts_with("abstract class Shape"));
    assert_eq!(find(&s, "SIDES").3, "public const SIDES = 0");
    assert_eq!(find(&s, "made").3, "$made = 0");
    assert_eq!(find(&s, "legacy").3, "var $legacy");
    assert_eq!(find(&s, "title").3, "protected string $title");
    assert_eq!(
        find(&s, "color").3,
        "#[Tag('}')] private Color $color = Color::Red"
    );
    assert!(find(&s, "make").3.ends_with("return $factory();\n}"));
    assert!(find(&s, "shape_helper").3.ends_with("'it\\'s';\n    }"));
    assert_eq!(
        find(&s, "list").3,
        "public function &list(): array { static $l = []; return $l; }"
    );
}

#[test]
fn only_code_inside_the_tags_is_php() {
    // Text outside the tags declares nothing, whatever it looks like.
    assert!(syms("function a() {}\nclass B {}\n").is_empty());
    assert!(syms("<html><?xml version=\"1.0\"?><?hh function a() {}\n").is_empty());
    let src = "<p>class X {</p>\n<?php function a() { ?>\n<b>}</b> it's \"\n<?php } function b() {} ?>\nfunction c() {}\n<?= $v ?><? function d() {} ?>";
    let s = syms(src);
    assert_eq!(names(&s), ["a", "b", "d"]);
    // A body may span text; a brace in the text closes nothing.
    assert_eq!(
        find(&s, "a").3,
        "function a() { ?>\n<b>}</b> it's \"\n<?php }"
    );
    // The tags are one token each.
    let out = run(src);
    let puncts: Vec<&str> = out
        .tokens
        .iter()
        .filter(|t| t.class == TokenClass::Punctuation && t.text.contains('?'))
        .map(|t| t.text.as_str())
        .collect();
    assert_eq!(
        puncts,
        ["<?php", "?>", "<?php", "?>", "<?=", "?>", "<?", "?>"]
    );
    // `<?PHP` in any case; `<?phpx` is text.
    assert_eq!(names(&syms("<?PHP function a() {}")), ["a"]);
    assert!(syms("<?phpx function a() {}").is_empty());
    assert_eq!(names(&syms("<?php\nfunction a() {}")), ["a"]);
    // Words of the text are no keywords; words of the code are.
    let out = run("class if <?php class A {} if (1) {}");
    let kw: Vec<&str> = out
        .tokens
        .iter()
        .filter(|t| t.class == TokenClass::Keyword)
        .map(|t| t.text.as_str())
        .collect();
    assert_eq!(kw, ["class", "if"]);
}

#[test]
fn namespaces() {
    use SymbolKind::*;
    let s = php("namespace A;\nfunction a() {}\nnamespace B\\C;\nclass D {}\n");
    assert_eq!(
        triples(&s),
        [
            ("A", Module, "namespace"),
            ("a", Function, "function"),
            ("B\\C", Module, "namespace"),
            ("D", Type, "class"),
        ]
    );
    assert_eq!(find(&s, "A").3, "namespace A;\nfunction a() {}");
    assert_eq!(find(&s, "B\\C").3, "namespace B\\C;\nclass D {}");
    let s = php("namespace A { function a() {} }\nnamespace { function b() {} }\n");
    assert_eq!(names(&s), ["A", "a", "b"]);
    assert_eq!(find(&s, "A").3, "namespace A { function a() {} }");
    // The namespace operator declares nothing and ends no namespace.
    let s = php("namespace A;\n$x = namespace\\f();\nfunction g() {}\n");
    assert_eq!(names(&s), ["A", "g"]);
    assert!(find(&s, "A").3.ends_with("function g() {}"));
    // Only at file level.
    assert_eq!(n("if (1) { namespace X; }"), Vec::<String>::new());
}

#[test]
fn types_and_members() {
    use SymbolKind::*;
    let s = php("final class A extends B implements C, D { }\nabstract class E {}\nreadonly class F {}\ninterface G extends H, I {}\ntrait J {}\nenum K {}\nenum L: int implements M { case N = 1; }\nCLASS O {}\n");
    assert_eq!(
        triples(&s),
        [
            ("A", Type, "class"),
            ("E", Type, "class"),
            ("F", Type, "class"),
            ("G", Type, "interface"),
            ("J", Type, "trait"),
            ("K", Type, "enum"),
            ("L", Type, "enum"),
            ("N", Constant, "case"),
            ("O", Type, "class"),
        ]
    );
    assert_eq!(
        find(&s, "A").3,
        "final class A extends B implements C, D { }"
    );
    assert_eq!(find(&s, "E").3, "abstract class E {}");
    assert_eq!(find(&s, "N").3, "case N = 1");
    // `case` outside an enum, and `enum` as a plain word, declare nothing.
    assert_eq!(n("class A { case B; }"), ["A"]);
    assert_eq!(n("enum(1); $enum = 2; const enum = 3;"), ["enum"]);
}

#[test]
fn functions_and_methods() {
    use SymbolKind::*;
    let s = php("function f(int $a = 1, ...$r): ?Foo { return fn($x) => $x; }\nfunction &g() {}\nclass C {\n  public static function s(): static {}\n  abstract protected function a(): A|B;\n  function __construct() {}\n  function __CONSTRUCT2() {}\n  final public function list() {}\n}\ninterface I { function m(array $a = []): (A&B)|null; }\n");
    assert_eq!(
        triples(&s),
        [
            ("f", Function, "function"),
            ("g", Function, "function"),
            ("C", Type, "class"),
            ("s", Method, "method"),
            ("a", Method, "method"),
            ("__construct", Method, "constructor"),
            ("__CONSTRUCT2", Method, "method"),
            ("list", Method, "method"),
            ("I", Type, "interface"),
            ("m", Method, "method"),
        ]
    );
    assert_eq!(
        find(&s, "f").3,
        "function f(int $a = 1, ...$r): ?Foo { return fn($x) => $x; }"
    );
    assert_eq!(find(&s, "s").3, "public static function s(): static {}");
    assert_eq!(find(&s, "a").3, "abstract protected function a(): A|B");
    assert_eq!(find(&s, "m").3, "function m(array $a = []): (A&B)|null");
    // `__construct` in any case, with its promoted parameters.
    let s = php("class A { function __Construct(private $x) {} }");
    assert_eq!(
        triples(&s),
        [
            ("A", Type, "class"),
            ("__Construct", Method, "constructor"),
            ("x", Variable, "property"),
        ]
    );
    // Closures and arrow functions are not symbols, nor is anything in a
    // closure's body or in an argument list; what a named function's body
    // declares is.
    assert_eq!(
        n("$f = function () use ($a) { function inner() {} };\n$e = function () { function inner3() {} };\n$g = static fn() => 1;\nfunction h() { function inner2() {} class K {} }\nrun(function () { class Z {} });\nfunction i() {}"),
        ["h", "inner2", "K", "i"]
    );
    // A conditional declaration is found.
    assert_eq!(
        n("if (!function_exists('a')) { function a() {} } else { function b() {} }\nif (1):\n function c() {}\nendif;"),
        ["a", "b", "c"]
    );
}

#[test]
fn properties_and_constants() {
    use SymbolKind::*;
    let s = php("class C {\n  public $a;\n  protected static ?int $b = 1, $c = [1, 2];\n  var $d = 'x';\n  private readonly A|B $e;\n  static $f;\n  public private(set) string $g = '';\n  public string $h { get => $this->h; set { $this->h = $value; } }\n  public function __construct(public int $i, protected readonly ?Foo\\Bar $j = null, $k = 1, #[A] private array &$l = []) {}\n  const X = 1;\n  final protected const string Y = 'y', Z = 'z';\n  public function m($notProp) { $local = 1; }\n}\nconst T = [1, 2], U = T;\n$global = 1;\n");
    assert_eq!(
        triples(&s),
        [
            ("C", Type, "class"),
            ("a", Variable, "property"),
            ("b", Variable, "property"),
            ("c", Variable, "property"),
            ("d", Variable, "property"),
            ("e", Variable, "property"),
            ("f", Variable, "property"),
            ("g", Variable, "property"),
            ("h", Variable, "property"),
            ("__construct", Method, "constructor"),
            ("i", Variable, "property"),
            ("j", Variable, "property"),
            ("l", Variable, "property"),
            ("X", Constant, "const"),
            ("Y", Constant, "const"),
            ("Z", Constant, "const"),
            ("m", Method, "method"),
            ("T", Constant, "const"),
            ("U", Constant, "const"),
        ]
    );
    assert_eq!(find(&s, "a").3, "public $a");
    assert_eq!(find(&s, "b").3, "protected static ?int $b = 1");
    assert_eq!(find(&s, "c").3, "$c = [1, 2]");
    assert_eq!(find(&s, "e").3, "private readonly A|B $e");
    assert_eq!(find(&s, "g").3, "public private(set) string $g = ''");
    assert_eq!(
        find(&s, "h").3,
        "public string $h { get => $this->h; set { $this->h = $value; } }"
    );
    assert_eq!(find(&s, "i").3, "public int $i");
    assert_eq!(find(&s, "j").3, "protected readonly ?Foo\\Bar $j = null");
    assert_eq!(find(&s, "l").3, "#[A] private array &$l = []");
    assert_eq!(find(&s, "Y").3, "final protected const string Y = 'y'");
    assert_eq!(find(&s, "Z").3, "Z = 'z'");
    assert_eq!(find(&s, "T").3, "const T = [1, 2]");
    // `define` with a plain string name, at any statement.
    let s = php("define('A', 1);\ndefined('B') or define(\"B\\\\C\", 2);\ndefine($x, 3); define('a b', 4); $o->define('D', 5); X::define('E', 6);\n");
    assert_eq!(
        triples(&s),
        [("A", Constant, "define"), ("B\\\\C", Constant, "define")]
    );
    assert_eq!(find(&s, "A").3, "define('A', 1)");
}

#[test]
fn anonymous_classes() {
    // Its members are symbols at statement level; the class is not.
    let s = php("return new class extends Migration {\n  public $t = 1;\n  public function up(): void {}\n};\n");
    assert_eq!(names(&s), ["t", "up"]);
    let s = php(
        "$a = new #[A] readonly class(1, 2) implements B { function f() {} };\nfunction g() {}",
    );
    assert_eq!(names(&s), ["f", "g"]);
    // Not as an argument; in a function's body it is.
    assert_eq!(
        n("f(new class { function a() {} });\nfunction b() { return new class { function c() {} }; }"),
        ["b", "c"]
    );
    assert_eq!(n("$x = new Foo(); $y = new static; class A {}"), ["A"]);
    assert_eq!(
        n("$x = [new class { function z() {} }, function () { class Y {} }]; class A {}"),
        ["A"]
    );
}

#[test]
fn strings_and_interpolations() {
    let src = "<?php\nfunction a() {\n  $s = \"}\";\n  $t = '}';\n  $u = \"{$a[\"}\"]} ${b['}']} {$o->f(\"}\", '}')}\";\n  $v = `ls {$d[\"}\"]}`;\n  $w = '\\'}';\n  $x = \"\\\"}\";\n  $y = \"a\\\\\";\n}\nfunction b() {}\n";
    let s = syms(src);
    assert_eq!(names(&s), ["a", "b"]);
    assert_eq!(find(&s, "b").3, "function b() {}");
    assert_eq!(
        literals(src),
        [
            "\"}\"",
            "'}'",
            "\"{$a[\"}\"]} ${b['}']} {$o->f(\"}\", '}')}\"",
            "`ls {$d[\"}\"]}`",
            "'\\'}'",
            "\"\\\"}\"",
            "\"a\\\\\""
        ]
    );
    // A comment in an interpolation, a nested string in a nested one.
    assert_eq!(
        literals("<?php $a = \"{$x[/* \" */ 1]} {$f(\"a {$g(\"b\")} c\")}\";"),
        ["\"{$x[/* \" */ 1]} {$f(\"a {$g(\"b\")} c\")}\""]
    );
    // `{ $x }` and `\\{$x}` are not interpolations: the quote closes.
    assert_eq!(
        literals("<?php $a = \"{ $x \" . \"\\{$y\" . '';"),
        ["\"{ $x \"", "\"\\{$y\"", "''"]
    );
    // Braces nest in an interpolation.
    assert_eq!(
        literals("<?php $a = \"{$o->{$p}} {$f(function () { return 1; })}\" . 'x';"),
        ["\"{$o->{$p}} {$f(function () { return 1; })}\"", "'x'"]
    );
    // A quote in a `${...}`; a nested brace must not eat the next string's.
    assert_eq!(
        literals("<?php $a = \"${a[\"}\"]}\" . $b;"),
        ["\"${a[\"}\"]}\""]
    );
    assert_eq!(
        literals("<?php $a = \"{$o->{$p}}\" . \"{$a[\"k\"]}\";"),
        ["\"{$o->{$p}}\"", "\"{$a[\"k\"]}\""]
    );
    // Multi-line strings.
    assert_eq!(
        n("$sql = \"SELECT {\n  }\n\";\n$t = 'a\n}';\nfunction f() {}"),
        ["f"]
    );
}

#[test]
fn unclosed_interpolation_backs_off() {
    // The `{$` is text: the string closes at its quote, and so do the
    // later ones (interpolations are off).
    let src = "<?php $a = \"{$x\"; function f() {} $b = \"{$y[\"k\"]}\";";
    let out = run(src);
    assert!(!out.has_errors);
    assert_eq!(out.symbols.len(), 1);
    assert_eq!(literals(src), ["\"{$x\"", "\"{$y[\"", "\"]}\""]);
    // Nested too deep: the same.
    let deep = format!(
        "<?php $a = {}1{};\nfunction f() {{}}",
        "\"{$a[".repeat(lex::MAX_TEMPLATE_DEPTH + 1),
        "]}\"".repeat(lex::MAX_TEMPLATE_DEPTH + 1)
    );
    assert!(!run(&deep).has_errors);
    assert!(literals(&deep).len() > 1);
    let ok = format!(
        "<?php $a = {}1{};\nfunction f() {{}}",
        "\"{$a[".repeat(lex::MAX_TEMPLATE_DEPTH),
        "]}\"".repeat(lex::MAX_TEMPLATE_DEPTH)
    );
    assert_eq!(literals(&ok).len(), 1);
    assert_eq!(syms(&ok).len(), 1);
}

#[test]
fn heredocs() {
    let src = "<?php\nfunction a() {\n  $x = <<<EOT\n  } \" ' {$a[\"k\"]}\n  EOT_NOT\n  EOT;\n  $y = <<<'RAW'\n}\nRAW;\n  $z = <<<\"Q\"\n }\n   Q, 1;\n  return [<<<A\n  }\n  A, <<<B\n  {\n  B];\n}\nfunction b() {}\n";
    let s = syms(src);
    assert_eq!(names(&s), ["a", "b"]);
    assert_eq!(find(&s, "b").3, "function b() {}");
    let lits = literals(src);
    assert_eq!(lits[0], "<<<EOT\n  } \" ' {$a[\"k\"]}\n  EOT_NOT\n  EOT");
    assert_eq!(lits[1], "<<<'RAW'\n}\nRAW");
    assert_eq!(lits[2], "<<<\"Q\"\n }\n   Q");
    assert_eq!(&lits[4..], ["<<<A\n  }\n  A", "<<<B\n  {\n  B"]);
    // CRLF and lone CR line ends.
    assert_eq!(
        literals("<?php $x = <<<A\r\n }\r\nA;\r\n$y = <<<B\r }\rB;"),
        ["<<<A\r\n }\r\nA", "<<<B\r }\rB"]
    );
    // Not a heredoc: no label, no line break.
    for src in [
        "<?php $a <<< 1;",
        "<?php $a = <<<A;",
        "<?php $a = <<<A B\nA;\n",
    ] {
        assert!(literals(src).iter().all(|l| !l.starts_with("<<<")), "{src}");
        assert!(!errors(src), "{src}");
    }
    // Without its closing label it is an error.
    assert!(errors("<?php $x = <<<EOT\n text\n"));
    assert!(errors("<?php $x = <<<EOT\n EOTX\n"));
}

#[test]
fn comments_and_attributes() {
    let src = "<?php\n// a } ' \"\n# b } '\n/* c } ' */\n/** d */\n#[Attr('x')]\nfunction f() {} // tail ?> <b>'</b> <?php function g() {} # end ?>text";
    let s = syms(src);
    assert_eq!(names(&s), ["f", "g"]);
    assert_eq!(
        comments(src),
        [
            "// a } ' \"",
            "# b } '",
            "/* c } ' */",
            "/** d */",
            "// tail",
            "# end"
        ]
    );
    assert_eq!(find(&s, "f").3, "#[Attr('x')]\nfunction f() {}");
    // A lone CR ends a line comment.
    assert_eq!(comments("<?php // a\rfunction f() {}"), ["// a"]);
    assert_eq!(n("// a\rfunction f() {}"), ["f"]);
    // An unclosed block comment is an error.
    assert!(errors("<?php /* open"));
    assert!(!errors("/* open"));
}

#[test]
fn halt_compiler() {
    let src = "<?php\nfunction a() {}\n__halt_compiler();\nfunction b() { ' \" <?php /*\n";
    let s = syms(src);
    assert_eq!(names(&s), ["a"]);
    assert_eq!(comments(src), ["function b() { ' \" <?php /*"]);
    let src = "<?php function a() {} __HALT_COMPILER ( ) ?> data ' <?php function b() {}";
    assert_eq!(names(&syms(src)), ["a"]);
    assert_eq!(comments(src), ["data ' <?php function b() {}"]);
    // Not the statement: code goes on.
    assert_eq!(n("$x->__halt_compiler(1); function b() {}"), ["b"]);
    assert_eq!(n("__halt_compiler() + 1; function b() {}"), ["b"]);
}

#[test]
fn unterminated_forms_are_errors_inside_the_tags_only() {
    assert!(errors("<?php $a = 'open"));
    assert!(errors("<?php $a = \"open"));
    assert!(errors("<?php $a = `open"));
    assert!(errors("<?php function f() {} $a = \"{$x['k']}"));
    for src in ["it's", "say \"hi", "a ` b", "<?php ?> it's <?php ?> \""] {
        assert!(!errors(src), "{src}");
    }
    // Unbalanced braces are no error.
    assert!(!errors("<?php function f() { class A { }"));
    assert_eq!(n("} ) ] function f() {} class A {"), ["f"]);
}

#[test]
fn variables_are_sigil_and_name() {
    let out =
        run("<?php $wname = $$wdyn + ${'x'} + $this->wprop + self::$wstatic + $class + $function;");
    let ids: Vec<&str> = out
        .tokens
        .iter()
        .filter(|t| t.class == TokenClass::Identifier)
        .map(|t| t.text.as_str())
        .collect();
    assert_eq!(
        ids,
        ["wname", "wdyn", "this", "wprop", "self", "wstatic", "class", "function"]
    );
    assert_eq!(
        out.tokens.iter().filter(|t| t.text == "$").count(),
        8,
        "each `$` is its own token"
    );
    assert!(out
        .tokens
        .iter()
        .filter(|t| t.text == "$")
        .all(|t| t.class == TokenClass::Punctuation));
    // `$class`, `->class`, `::class` are no keywords and declare nothing.
    let src = "<?php $class = A::class; $o->function(); $o?->new; $x = $namespace; function f() {}";
    let out = run(src);
    assert!(out
        .tokens
        .iter()
        .all(|t| t.class != TokenClass::Keyword || t.text == "function"));
    assert_eq!(out.symbols.len(), 1);
    // A Unicode name is one identifier.
    let out = run("<?php $größe = 1; function ünï() {}");
    assert!(out.tokens.iter().any(|t| t.text == "größe"));
    assert_eq!(out.symbols[0].name, "ünï");
}

#[test]
fn keywords_are_marked_in_any_case() {
    let out = run("<?php IF ($a) { Return New Foo; } echo $if->else;");
    let kw: Vec<&str> = out
        .tokens
        .iter()
        .filter(|t| t.class == TokenClass::Keyword)
        .map(|t| t.text.as_str())
        .collect();
    assert_eq!(kw, ["IF", "Return", "New", "echo"]);
}

#[test]
fn tricky_but_valid() {
    let cases: &[(&str, &[&str])] = &[
        ("function a() {}", &["a"]),
        ("function a(){}function b(){}", &["a", "b"]),
        ("function a()\n{\n}\n", &["a"]),
        ("function a() { { { } } } function b() { }", &["a", "b"]),
        ("class A { function a() { if (1) { } } function b() {} }", &["A", "a", "b"]),
        ("function a() { $x = \"}\"; } function b() {}", &["a", "b"]),
        ("function a() { $x = '{'; } function b() {}", &["a", "b"]),
        ("function a() { $x = \"{$y['{']}\"; } function b() {}", &["a", "b"]),
        ("function a() { $x = \"$y[0] $z->w {\"; } function b() {}", &["a", "b"]),
        ("function a() { return $x / 2 / 3; } function b() {}", &["a", "b"]),
        ("function a() { return preg_match('/}/', $s); } function b() {}", &["a", "b"]),
        ("function a() { /* } */ } function b() {}", &["a", "b"]),
        ("function a() { // }\n} function b() {}", &["a", "b"]),
        ("function a() { # }\n} function b() {}", &["a", "b"]),
        ("function a() { $x = <<<E\n}\nE;\n} function b() {}", &["a", "b"]),
        ("function a() { ?> } <?php } function b() {}", &["a", "b"]),
        ("function a() { ?> <?= '}' ?> <?php } function b() {}", &["a", "b"]),
        ("function a() { $x = $y ?> <?php ; } function b() {}", &["a", "b"]),
        ("function a() { $f = function () { }; } function b() {}", &["a", "b"]),
        ("function a() { $f = fn() => new class { function z() {} }; } function b() {}", &["a", "z", "b"]),
        ("function a() { return match(true) { default => '}' }; } function b() {}", &["a", "b"]),
        ("function a() { $x = (int) $y; $z = (array) $w; } function b() {}", &["a", "b"]),
        ("function a() { $$x = 1; ${'a' . $b} = 2; $o->{$p} = 3; } function b() {}", &["a", "b"]),
        ("function a() { $x = A::class; $y = $o::class; } function b() {}", &["a", "b"]),
        ("function a() { static $x; static::f(); new static(); } function b() {}", &["a", "b"]),
        ("function a() { foreach ($a as $k => $v): endforeach; } function b() {}", &["a", "b"]),
        ("function a() { switch ($x) { case 1: break; default: } } function b() {}", &["a", "b"]),
        ("function a() { goto end; end: } function b() {}", &["a", "b"]),
        ("function a() { $x = $a <=> $b; $y = $a ?? $b; $z = $a ?: $b; } function b() {}", &["a", "b"]),
        ("function a() { $x = $o?->p?->q(); } function b() {}", &["a", "b"]),
        ("function a() { $x = [...$a, 'k' => fn($v) => $v]; } function b() {}", &["a", "b"]),
        ("function a() { echo <<<'X'\n<?php }\nX;\n} function b() {}", &["a", "b"]),
        ("function a() { $s = '?>'; $t = \"?>\"; } function b() {}", &["a", "b"]),
        ("function a() { $s = 1; /* ?> */ } function b() {}", &["a", "b"]),
        ("function a() { $x = `ls }`; } function b() {}", &["a", "b"]),
        ("function a(#[SensitiveParameter] $p, callable $c = null) {} function b() {}", &["a", "b"]),
        ("function a(): static|null {} function b(): never {}", &["a", "b"]),
        ("function a(array $o = ['{' => 1], $s = '}') {} function b() {}", &["a", "b"]),
        ("abstract class A { abstract function a(); abstract function b(); }", &["A", "a", "b"]),
        ("interface I { const A = 1; function a(); public function b(): void; }", &["I", "A", "a", "b"]),
        ("class A { use T; use U, V { U::f insteadof V; V::f as g; } function a() {} }", &["A", "a"]),
        ("class A { use T { f as protected; } public $p; }", &["A", "p"]),
        ("use A\\B; use A\\{C, D}; use function A\\f; use const A\\G; function a() {}", &["a"]),
        ("class A { const B = self::C . 'x', D = [1, [2]]; }", &["A", "B", "D"]),
        ("class A { public $a = [1, 'b' => ['}', \"{\"]]; function f() {} }", &["A", "a", "f"]),
        ("class A { public ?A $a = null; public int|string $b; public \\X\\Y $c; }", &["A", "a", "b", "c"]),
        ("class A { private static $i; public static function i() { return self::$i ??= new static; } }", &["A", "i", "i"]),
        ("enum E: string { case A = 'a'; case B = 'b'; const C = self::A; public function l(): string { return 'x'; } }", &["E", "A", "B", "C", "l"]),
        ("enum E { case A; case B; public static function f(): self { return self::A; } }", &["E", "A", "B", "f"]),
        ("final class A { public function __construct(private readonly B $b, private C $c) {} }", &["A", "__construct", "b", "c"]),
        ("class A { function f() { return new class($this) extends B { public $q; }; } function g() {} }", &["A", "f", "q", "g"]),
        ("class A extends B implements \\C\\D, E { }", &["A"]),
        ("class A { public function class() {} public function function() {} public function new() {} }", &["A", "class", "function", "new"]),
        ("class A { const CLASS_NAME = 1; const NEW = 2; function f() { return static::NEW; } }", &["A", "CLASS_NAME", "NEW", "f"]),
        ("#[A, B(1)]\n#[C]\nclass D { #[E] public $f; #[G] function h() {} #[I] const J = 1; }", &["D", "f", "h", "J"]),
        ("declare(strict_types=1);\nnamespace A\\B;\nfinal class C {}", &["A\\B", "C"]),
        ("declare(ticks=1) { function a() {} }", &["a"]),
        ("try { function a() {} } catch (E $e) { } finally { function b() {} }", &["a", "b"]),
        ("function ünï() {} class Größe { public $straße; }", &["ünï", "Größe", "straße"]),
        ("class A { public function a(): array { return ['class' => A::class, 'function' => 1]; } }", &["A", "a"]),
        ("$a = ['function' => function () {}, 'class' => 1]; function b() {}", &["b"]),
        ("echo \"class A { }\"; echo 'function f() {}'; function b() {}", &["b"]),
        ("if ($x) { class A {} } elseif ($y) { class B {} } else { interface C {} }", &["A", "B", "C"]),
        ("function a() { return $this->class->function; } function b() {}", &["a", "b"]),
        ("class A { public function f() { ?> <div class=\"x\"> <?php } public $p; }", &["A", "f", "p"]),
        ("function a(\n  $x,\n  $y\n) : int\n{\n  return 1;\n}\nfunction b() {}", &["a", "b"]),
        ("class A {\r\n  public $p;\r\n  function f() {}\r\n}\r\n", &["A", "p", "f"]),
    ];
    assert!(cases.len() >= 40);
    for (src, want) in cases {
        assert_eq!(n(src), want.to_vec(), "{src}");
    }
}

#[test]
fn look_alike_files() {
    // Pure HTML, a Hack file, an XML file, a template with short echo tags.
    let html = "<!DOCTYPE html>\n<html><body class=\"x\">\n<script>function f() { return '}'; } class A {}</script>\n<p>it's</p></body></html>\n";
    assert!(syms(html).is_empty());
    let hack = "<?hh // strict\nnamespace Foo;\nfunction f(): void {}\nclass A { public function g(): void {} }\n";
    assert!(syms(hack).is_empty());
    let xml = "<?xml version=\"1.0\"?>\n<root><function name=\"x\"/></root>\n";
    assert!(syms(xml).is_empty());
    let tpl = "<ul>\n<?php foreach ($items as $item): ?>\n  <li class=\"<?= $item->class ?>\"><?= $item->name ?> isn't</li>\n<?php endforeach; ?>\n</ul>\n";
    assert!(syms(tpl).is_empty());
    assert!(run(tpl).tokens.iter().any(|t| t.text == "item"));
}

#[test]
fn whitespace_forms() {
    // BOM, CRLF, lone CR, NBSP and Unicode spaces around declarations.
    for ws in [
        "\r\n", "\r", "\u{a0}", "\u{2028}", "\u{3000}", "\u{85}", "\t",
    ] {
        let src =
            format!("\u{feff}<?php\n{ws}function a() {{}}{ws}class B {{{ws}public $c;{ws}}}{ws}");
        let s = syms(&src);
        assert_eq!(names(&s), ["a", "B", "c"], "{ws:?}");
        assert_eq!(find(&s, "a").3, "function a() {}");
    }
    let s =
        syms("\u{feff}<?php\r\nclass A\r\n{\r\n    public function f()\r\n    {\r\n    }\r\n}\r\n");
    assert_eq!(names(&s), ["A", "f"]);
    assert!(find(&s, "A").3.ends_with("    }\r\n}"));
}

#[test]
fn deep_nesting_is_bounded() {
    let deep = format!(
        "<?php {}{}",
        "{ function f() { } ".repeat(300_000),
        "} ".repeat(300_000)
    );
    let h = std::thread::Builder::new()
        .stack_size(64 * 1024 * 1024)
        .spawn(move || PhpExtractor.extract(&deep).symbols.len())
        .unwrap();
    assert_eq!(h.join().unwrap(), MAX_DEPTH - 1);
}

/// Extracts `src` on its own thread and returns how long it took, failing
/// after 20 s: a quadratic regression (minutes on 1 MB in a debug build)
/// then fails in seconds instead of hanging the run.
fn bounded(src: String) -> std::time::Duration {
    let label: String = src.chars().take(32).collect();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let t = std::time::Instant::now();
        PhpExtractor.extract(&src);
        let _ = tx.send(t.elapsed());
    });
    rx.recv_timeout(std::time::Duration::from_secs(20))
        .unwrap_or_else(|_| panic!("extraction took over 20 s: {label:?}"))
}

/// The pathological shapes, each repeated to at least `bytes`, after
/// `<?php ` and without it.
fn pathological(bytes: usize) -> Vec<String> {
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
        "$",
        "$$",
        "${",
        "{$",
        "\"{$",
        "\"${",
        "\"{$a[",
        "\"{$a[\"",
        "'\"{$",
        "/",
        "//",
        "/*",
        "*/",
        "#",
        "#[",
        "#[A]",
        "<",
        "<<<",
        "<<<A",
        "<<<A\n",
        "<<<'A'\n",
        "<<<\"A\n",
        "A\n",
        "<?",
        "<?php ",
        "<?php",
        "<?=",
        "?>",
        "<?php ?>",
        "?> <?php ",
        "<? ",
        "// ?>",
        "function ",
        "function f ",
        "function f(",
        "function f() ",
        "function f() {",
        "function (",
        "function &",
        "fn ",
        "class ",
        "class A ",
        "class A {",
        "class A extends ",
        "new class ",
        "new class {",
        "new ",
        "interface I {",
        "trait T {",
        "enum ",
        "enum E ",
        "enum E {",
        "enum E { case ",
        "case A;",
        "namespace ",
        "namespace A;",
        "namespace A {",
        "namespace\\",
        "const ",
        "const A ",
        "const A = ",
        "const A = 1,",
        "use ",
        "use A {",
        "use A\\{",
        "define(",
        "define('A',",
        "define('A', 1);",
        "public ",
        "public $",
        "public $a",
        "public $a,",
        "public $a {",
        "public A ",
        "public A|",
        "private(set) ",
        "static ",
        "final ",
        "abstract ",
        "readonly ",
        "var ",
        "final class ",
        "public function ",
        "public function __construct(",
        "public function __construct(public $a,",
        "__halt_compiler",
        "__halt_compiler ",
        "__halt_compiler(",
        "__halt_compiler()",
        "->",
        "::",
        "->class ",
        "::class ",
        "\u{a0}",
        "\r",
        "é",
        "\u{feff}",
        "\u{2028}",
        "\u{3000}",
        "\u{85}",
        "\r\n",
        "x ",
        "1 ",
        ";",
    ];
    let mut out = Vec::new();
    for shape in shapes {
        let body = shape.repeat(bytes / shape.len() + 1);
        out.push(format!("<?php {body}"));
        out.push(format!("<?php class A {{ {body}"));
        out.push(body);
    }
    let n = bytes / 16;
    out.push(format!(
        "<?php {}",
        "class A { public function f($a) { return \"{$a['k']}\"; } } ".repeat(bytes / 60)
    ));
    out.push(format!(
        "<?php $x = <<<A\n{}A;\n",
        "  line }\n".repeat(bytes / 9)
    ));
    out.push(format!("<?php $x = <<<A\n{}", "A_\n".repeat(bytes / 3)));
    out.push((0..n).map(|i| format!("<?php $x = <<<A{i}\n")).collect());
    out.push(format!(
        "<?php $x = \"{}",
        "{$a[\"x\"]} ".repeat(bytes / 11)
    ));
    out.push(format!("<?php {}", "\"{$a[".repeat(n)));
    out.push(format!("<?php {}{}", "{$a[\"".repeat(n), "\"]}".repeat(n)));
    out.push(format!(
        "<?php {} {}",
        "(".repeat(bytes / 2),
        ")".repeat(bytes / 2)
    ));
    out.push(format!(
        "<?php {} {}",
        "{".repeat(bytes / 2),
        "}".repeat(bytes / 2)
    ));
    out.push(format!("<?php class A {{ {} }}", "public ".repeat(n)));
    out.push(format!("<?php class A {{ {} }}", "public A|B ".repeat(n)));
    out.push(format!(
        "<?php class A {{ public $a = {} ; }}",
        "[ ".repeat(n)
    ));
    out.push(format!(
        "<?php class A {{ const B = 1{} ; }}",
        ", C ".repeat(n)
    ));
    out.push(format!("<?php function f({}) {{}}", "$a, ".repeat(n)));
    out.push(format!(
        "<?php class A {{ function __construct({}) {{}} }}",
        "public $a, ".repeat(n)
    ));
    out.push(format!(
        "<?php namespace A;{}",
        " namespace\\f();".repeat(n)
    ));
    out.push(format!("<?php {}", "namespace A; ".repeat(n)));
    out.push(format!("<?php class A extends {} {{}}", "B, ".repeat(n)));
    out.push(format!("<?php {}", "class A extends B ".repeat(n)));
    out.push(format!("<?php {}", "function f(): A ".repeat(n)));
    out.push(format!("<?php __halt_compiler{}", " ".repeat(bytes)));
    out.push(format!("<?php {};", "use A, ".repeat(n)));
    out.push("<?php ?>\n<p>text</p>\n".repeat(bytes / 20));
    out.push("<a href=\"<?= $x ?>\">".repeat(bytes / 20));
    out
}

/// Pathological shapes stay linear: >= 1 MB each, well under 5 s.
#[test]
fn pathological_inputs_are_linear() {
    for src in pathological(1 << 20) {
        let label: String = src.chars().take(40).collect();
        let took = bounded(src);
        assert!(
            took < std::time::Duration::from_secs(5),
            "{label:?}: {took:?}"
        );
    }
    let members: String = (0..100_000)
        .map(|i| format!("function f{i}() {{ }}\n"))
        .collect();
    let s = PhpExtractor
        .extract(&format!("<?php class A {{\n{members}}}"))
        .symbols;
    assert_eq!(s.len(), 100_001);
}

/// `cargo test --release -p graph-lang-php timing -- --ignored --nocapture`
/// prints the time for every pathological shape at 1, 2 and 4 MB and fails
/// if a 4 MB input takes more than 3 times its 2 MB one (and over 50 ms).
#[test]
#[ignore]
fn timing_ratios() {
    let sizes = [1 << 20, 2 << 20, 4 << 20];
    let sets: Vec<Vec<String>> = sizes.iter().map(|&b| pathological(b)).collect();
    let mut worst = (0.0f64, String::new());
    for i in 0..sets[0].len() {
        let label: String = sets[0][i].chars().take(40).collect();
        let t: Vec<f64> = sets
            .iter()
            .map(|set| {
                (0..3)
                    .map(|_| bounded(set[i].clone()).as_secs_f64() * 1000.0)
                    .fold(f64::MAX, f64::min)
            })
            .collect();
        let ratio = t[2] / t[1].max(0.001);
        println!(
            "{label:42?} {:8.1} {:8.1} {:8.1} ms  x{ratio:.2}",
            t[0], t[1], t[2]
        );
        if t[2] > 50.0 && ratio > worst.0 {
            worst = (ratio, label);
        }
    }
    println!("worst 4 MB / 2 MB ratio over 50 ms: {worst:?}");
    assert!(worst.0 < 3.0, "{worst:?}");
}

/// `\define` is the global `define`; a qualified one is another function.
#[test]
fn define_with_a_leading_backslash() {
    assert_eq!(
        n("\\define(\"A\", 1);\ndefine(\"B\", 2);\nif (!\\defined(\"C\")) { \\define(\"C\", 3); }\n"),
        ["A", "B", "C"]
    );
    assert_eq!(n("\\DEFINE(\"UPPER\", 2);"), ["UPPER"]);
    // Directly after a token that is no name.
    assert_eq!(n("$y =\\define('Q', 1);f();\\define('R', 2);"), ["Q", "R"]);
    // Other keywords after a leading `\` are still name segments.
    assert_eq!(
        n("class A { public \\Interface $i; private \\Function $f; }"),
        ["A", "i", "f"]
    );
    assert_eq!(n("$y = \\define (\"SPACED\", 1);"), ["SPACED"]);
    assert_eq!(
        n("namespace N;\nif (!\\function_exists('f')) { \\define('IN', 1); }"),
        ["N", "IN"]
    );
    let s = php("\\define('A', 1);");
    assert_eq!(s[0].3, "define('A', 1)");
    for src in [
        "Foo\\define('A', 1);",
        "namespace\\define('A', 1);",
        "\\Foo\\define('A', 1);",
        "\\define\\x('A', 1);",
    ] {
        assert_eq!(n(src), [""; 0], "{src}");
    }
}

/// Inside a function's body `namespace` declares nothing, and a modifier
/// starts no property.
#[test]
fn function_bodies_are_not_files_or_types() {
    assert_eq!(
        n("function f() { namespace Inner; function g() {} }"),
        ["f", "g"]
    );
    assert_eq!(
        n("function f() { static enum $cache = []; public enum $p; }"),
        ["f"]
    );
}

/// Shapes of the review fixes of #447, at >= 1 MB in the bounded test below
/// and at 1, 2, 4 and 8 MB in `review_shapes_timing`.
const REVIEW_SHAPES: &[&str] = &[
    "a\u{a7}",
    "\u{a7}",
    "\u{540d}\u{a7}",
    "\u{1f600}\u{a9}",
    "\u{2013}\u{2014}",
    "a\u{a7} ",
    "\u{a7}\\",
    "\\A",
    "A\\",
    "\\Interface\\",
    "public Enum ",
    "class A { public Enum ",
    "function f() { ",
    "function f() { } ",
    "function f() { new class { ",
    "final define('A', 1); ",
    "define\u{a7}",
];

/// The review shapes stay linear: >= 1 MB each, well under 5 s.
#[test]
fn review_shapes_are_linear() {
    for shape in REVIEW_SHAPES {
        let src = format!("<?php {}", shape.repeat(1_048_576 / shape.len() + 1));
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
                let src = format!("<?php {}", shape.repeat(mb * 1_048_576 / shape.len() + 1));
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
    ("class A { public ", "a\u{a7}", " $x; }"),
    ("class A { public function ", "\u{a7}", "() { } }"),
    ("namespace ", "\u{a7}\\", "A;"),
    ("function ", "\u{540d}\u{a7}", "() { }"),
    ("class ", "\u{1f600}\u{a9}", " { }"),
    ("const ", "\u{2013}\u{2014}", " = 1;"),
    ("class A { const ", "a\u{a7}", " = 1; }"),
    ("enum E { case ", "\u{a7}", "; }"),
    ("use ", "a\u{a7}\\", ";"),
    ("class A extends ", "\u{a7}", " { }"),
    ("function f(): ", "a\u{a7}", " { }"),
    ("class A { public ?", "\u{a7}\\", " $x; }"),
];

fn review_run(bytes: usize, (before, unit, after): (&str, &str, &str)) -> String {
    format!(
        "<?php {before}{}{after}",
        unit.repeat(bytes / unit.len() + 1)
    )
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
    assert_eq!(PhpExtractor.language(), "php");
    assert_eq!(PhpExtractor.extensions(), ["php", "phtml"]);
    assert!(PhpExtractor.version().starts_with("php-scan-1+tok"));
}

/// Proptest cases: `PROPTEST_CASES` if set, else 512.
fn cases() -> u32 {
    std::env::var("PROPTEST_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(512)
}

/// Review of #447: a word next to a `\` is a segment of a name, never a
/// keyword, so a keyword-named namespace segment does not end a header.
#[test]
fn keyword_named_namespace_segments() {
    assert_eq!(
        n("class Foo implements \\App\\Interface\\Bar { public function a() {} }"),
        ["Foo", "a"]
    );
    assert_eq!(
        php("class Foo implements \\App\\Interface\\Bar { public function a() {} }")[1].2,
        "method"
    );
    assert_eq!(
        n("class X extends \\App\\Trait\\Y { function m() {} }"),
        ["X", "m"]
    );
    assert_eq!(
        n("class X extends namespace\\Base { function m() {} }"),
        ["X", "m"]
    );
    assert_eq!(
        n("class C { public function r(): \\App\\Trait\\Z {} function s(): \\Function\\Class\\Const {} }"),
        ["C", "r", "s"]
    );
    assert_eq!(
        n("function h(): \\App\\Const\\Z {}\nfunction f(): namespace\\T {}"),
        ["h", "f"]
    );
    assert_eq!(
        n("class P { public \\App\\Enum\\Status $s; private ?\\Use\\New\\Thing $t = null; const \\App\\Class\\K A = 1; }"),
        ["P", "s", "t", "A"]
    );
    assert_eq!(
        n("interface I extends \\A\\Interface\\J, \\B\\Namespace\\K { function m(): \\Abstract\\Final; }"),
        ["I", "m"]
    );
    // A namespace statement still declares; a relative name does not.
    assert_eq!(
        n("namespace App\\Enum;\nnamespace\\run();\n$x = new namespace\\Thing();\nclass A {}"),
        ["App\\Enum", "A"]
    );
    // Segments are identifiers, the relative `namespace` stays a keyword.
    let e = PhpExtractor.extract("<?php class A extends \\X\\Interface\\Y {}\nnamespace\\f();");
    let class_of = |text: &str| {
        e.tokens
            .iter()
            .filter(|t| t.text == text)
            .map(|t| t.class)
            .collect::<Vec<_>>()
    };
    assert_eq!(class_of("Interface"), [TokenClass::Identifier]);
    assert_eq!(class_of("namespace"), [TokenClass::Keyword]);
    assert_eq!(class_of("class"), [TokenClass::Keyword]);
}

/// Review of #447: `enum` and `define` are not reserved, so a type may have
/// either name; the other contextual words name types too.
#[test]
fn contextual_words_as_types() {
    assert_eq!(
        n("class H { public Enum $status; private ?Enum $x = null; function __construct(private Enum $e, public int $n, Enum $plain) {} }"),
        ["H", "status", "x", "__construct", "e", "n"]
    );
    assert_eq!(
        n("class H { public Define $d; protected Enum|Define|null $u; public readonly mixed $m; public self $me; public ?parent $up; public static Enum $shared; var Enum $v; }"),
        ["H", "d", "u", "m", "me", "up", "shared", "v"]
    );
    assert_eq!(
        n("class H { public function a(): static {} public function b(): never {} function c(): Enum {} function d(): ?self {} function e(Enum $x): parent {} static function match() {} function readonly() {} }"),
        ["H", "a", "b", "c", "d", "e", "match", "readonly"]
    );
    // An enum declared in a class body position is still not a property,
    // and an enum declaration is still one.
    assert_eq!(
        n("enum Suit: string { case A = 'a'; public Enum $no; }"),
        ["Suit", "A", "no"]
    );
    assert_eq!(n("final class K { public enum $e; }"), ["K", "e"]);
    for src in [
        "class H { public Enum $status; }",
        "class H { function __construct(private Enum $e) {} }",
        "class H { public Define $d; }",
    ] {
        let s = php(src);
        assert_eq!(s.last().map(|x| x.2.as_str()), Some("property"), "{src}");
    }
}

/// Review of #447: the statements of a named function's body are scanned,
/// so the members of `return new class { ... };` in a method are symbols
/// (the class is not); a closure's body and an argument list are not.
#[test]
fn anonymous_class_in_a_method_body() {
    use SymbolKind::*;
    let src = "<?php\nclass AsThing implements Castable {\n    public static function castUsing(array $arguments) {\n        return new class implements CastsAttributes {\n            public function get($model, $key, $value, $attributes) { return 1; }\n            public function set($model, $key, $value, $attributes) { return [$key => $value]; }\n            private int $n = 0;\n        };\n    }\n    public function after() {}\n}\n";
    assert_eq!(
        triples(&syms(src)),
        [
            ("AsThing", Type, "class"),
            ("castUsing", Method, "method"),
            ("get", Method, "method"),
            ("set", Method, "method"),
            ("n", Variable, "property"),
            ("after", Method, "method"),
        ]
    );
    // The members nest in the method that creates the class.
    let e = PhpExtractor.extract(src);
    let span = |name: &str| {
        e.symbols
            .iter()
            .find(|s| s.name == name)
            .map(|s| s.span)
            .unwrap()
    };
    assert!(span("castUsing").start < span("get").start && span("set").end < span("castUsing").end);
    assert!(span("after").start > span("castUsing").end);
    // In a function, a branch, an assignment; local variables are nothing.
    assert_eq!(
        n("function make() { $x = 1; static $cache; if ($x) { $o = new class { function a() {} }; } return new class($x) extends B { const C = 1; function b() {} }; }"),
        ["make", "a", "C", "b"]
    );
    // Not in an argument list, not in a closure.
    assert_eq!(
        n("class A { function m() { return run(new class { function no() {} }); } function k() { $f = function () { return new class { function no2() {} }; }; } }"),
        ["A", "m", "k"]
    );
    // Calls and member names in a body declare nothing.
    assert_eq!(
        n("class A { function m() { $this->define('x', 1); Foo::class; $a->function; static::create(); switch ($x) { case 1: break; } foreach ($a as $use) {} return self::const; } }"),
        ["A", "m"]
    );
}

/// QA of #447 (P-1): every byte from 0x80 up is a name character in PHP.
/// The shared tokenizer splits such a name (`TwigTestTokenParser_§` is an
/// identifier and a `§`); the symbol is named by the whole range.
#[test]
fn names_outside_ascii() {
    assert_eq!(
        n("class © { function m() {} const K = 1; }"),
        ["©", "m", "K"]
    );
    assert_eq!(
        n("function →arrow() {}\nfunction 🚀launch() {}\nfunction caf€() {}"),
        ["→arrow", "🚀launch", "caf€"]
    );
    assert_eq!(
        n("class TwigTestTokenParser_§ extends Base§ implements I§\\J { public function getTag§() {} }\nfunction after() {}"),
        ["TwigTestTokenParser_§", "getTag§", "after"]
    );
    assert_eq!(
        n("namespace App\\Mod§le;\ninterface ©I { const §A = 1, B§ = 2; }\nenum É§ { case ©; case Ok§ = 1; }\ntrait §§ {}"),
        ["App\\Mod§le", "©I", "§A", "B§", "É§", "©", "Ok§", "§§"]
    );
    // A keyword glued to such a character is a name, not the keyword.
    assert_eq!(
        n("class A { public function class§() {} public Enum§ $e; }"),
        ["A", "class§", "e"]
    );
    assert_eq!(
        n("$x = function§ + class© . interface§; function f() {}"),
        ["f"]
    );
    // The name is a range of whole tokens; the tokens are as they were.
    let src = "<?php class TwigTestTokenParser_§ {}";
    let e = PhpExtractor.extract(src);
    check(src, &e);
    let texts: Vec<&str> = e.tokens.iter().map(|t| t.text.as_str()).collect();
    assert_eq!(
        texts,
        ["<?php", "class", "TwigTestTokenParser_", "§", "{", "}"]
    );
    assert_eq!(e.tokens[1].class, TokenClass::Keyword);
    // Operators and brackets are not name characters.
    assert_eq!(n("class A{} class B{function m(){}}"), ["A", "B", "m"]);
}

/// QA of #447 (N3): `define` after a modifier declares nothing.
#[test]
fn define_after_a_modifier() {
    assert_eq!(
        n("final define(\"W\", 4);\nabstract define(\"JUNK\", 1);\n#[A] define('ATTR', 1);\ndefine('OK', 1);\nfinal namespace N;\nfunction f() {}"),
        ["OK", "f"]
    );
}

/// QA of #447 (N5): surviving mutants.
#[test]
fn qa_mutants() {
    // A bodiless method ends at a closing tag.
    let s = php("interface I { function a() ?> <?php function b(); }");
    assert_eq!(names(&s), ["I", "a", "b"]);
    assert_eq!(s[1].3, "function a()");
    // A heredoc's closing label indented by a tab.
    let src = "<?php $x = <<<EOT\n\ttext\n\tEOT;\nfunction after() {}";
    let e = PhpExtractor.extract(src);
    check(src, &e);
    assert!(!e.has_errors);
    assert_eq!(
        e.symbols
            .iter()
            .map(|s| s.name.as_str())
            .collect::<Vec<_>>(),
        ["after"]
    );
    // Blocks nest deeper than three.
    assert_eq!(
        n("if (1) { if (2) { if (3) { if (4) { function deep() {} } } } }"),
        ["deep"]
    );
}

/// Mutants of the review fixes that survived the first run.
#[test]
fn review_fix_mutants() {
    // A `\` makes a name segment only of a word that touches it.
    assert_eq!(n("$x = $a \\ class A {}"), ["A"]);
    // `enum` is a property's type only after a modifier.
    assert_eq!(n("class A { enum $x; public enum $y; }"), ["A", "y"]);
    // A keyword glued to a character outside ASCII is no keyword...
    assert_eq!(n("class§ Foo {}\nfunction© g() {}\nclass B {}"), ["B"]);
    let e = run("<?php function class§() {}");
    let class = e.tokens.iter().find(|t| t.text == "class").map(|t| t.class);
    assert_eq!(class, Some(TokenClass::Identifier));
    // Nor is one at the end or in the middle of a longer name.
    for src in [
        "<?php function a§class() {}",
        "<?php function a§class§b() {}",
    ] {
        let e = run(src);
        let class = e.tokens.iter().find(|t| t.text == "class").map(|t| t.class);
        assert_eq!(class, Some(TokenClass::Identifier), "{src}");
        assert_eq!(e.symbols.len(), 1, "{src}");
    }
    // ...and a name of several tokens is one segment of a qualified name
    // and the end of a span.
    assert_eq!(n("namespace Mod§\\Sub;\nclass A {}"), ["Mod§\\Sub", "A"]);
    assert_eq!(php("const A = B§;")[0].3, "const A = B§");
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(cases()))]

    /// Any input: exact spans, nested symbols, no panic.
    #[test]
    fn spans_match_source(src in "(<\\?php |<\\?= |<\\? |\\?>)?[a-zA-Z0-9{}()\\[\\]<>;=\"'`$#/*@!~|&%?^.,:\\\\\\- \t\n\rré名§©🚀\u{feff}\u{a0}\u{3000}\u{2028}\u{85}]{0,200}") {
        check(&src, &PhpExtractor.extract(&src));
    }

    /// Declaration soup.
    #[test]
    fn declaration_soup(parts in proptest::collection::vec(
        "(<\\?php |<\\?php |<\\?= |<\\? |\\?>|namespace A;|§|©|A§ |\\\\|Enum |namespace B\\\\C \\{|namespace \\{|namespace\\\\|class A |class |new class |interface I |trait T |enum E |enum E: int |case A;|case B = 1;|extends X |implements Y, Z |function f|function |function &g|fn |\\(\\)|\\(\\$a, \\$b\\)|\\(public \\$p, private readonly int \\$q = 1\\)|__construct|: int |: \\?A\\|B |\\{|\\}|public |private |protected |static |final |abstract |readonly |var |private\\(set\\) |const X = 1|const int Y = 2, Z = 3|define\\('D', 1\\)|use T;|use T \\{|use A\\\\\\{|\\$x|\\$\\$y|\\$\\{|\\{\\$|\"|'|`|\"a\\{\\$b\\['c'\\]\\}d\"|'s'|<<<E\n|<<<'E'\n|<<<\"E\"\n|E\n|  E;|//c|#c|#\\[A\\]|#\\[|/\\*|\\*/|->class|::class|->|::|=|,|;|\\(|\\)|\\[|\\]|__halt_compiler\\(\\);|<p>|</p>|\u{a0}|\u{3000}|\u{feff}|\u{2028}|\u{85}|é|\r|\n|\t| | )",
        0..40,
    )) {
        let src: String = parts.concat();
        check(&src, &PhpExtractor.extract(&src));
    }

    /// Long runs of name tokens (hundreds of adjacent identifier and
    /// non-ASCII tokens), with declarations around them.
    #[test]
    fn name_runs(parts in proptest::collection::vec(
        "(a|B|§|名|😀|©|–|—|€|_|9|[\\\\]|§§§§§§§§|a§a§a§a§| |\n|class |function |const |enum |namespace |public |[$]|[(][)] [{][}]| [{]| [}]|;| = 1)",
        0..600,
    )) {
        let src = format!("<?php {}", parts.concat());
        check(&src, &PhpExtractor.extract(&src));
    }

    /// The fixture with random noise inserted keeps exact spans.
    #[test]
    fn fixture_mutations(at in 0usize..3000, noise in "[{}()\\[\\]<>;=\"'`$#/*?|&.\\\\\t\n\r\u{feff}\u{a0}é§:,-]{0,4}") {
        let mut src = SHAPES.to_string();
        let mut at = at.min(src.len());
        while !src.is_char_boundary(at) { at -= 1; }
        src.insert_str(at, &noise);
        check(&src, &PhpExtractor.extract(&src));
    }

    /// The fixture cut anywhere (a truncated file) keeps exact spans.
    #[test]
    fn fixture_truncations(at in 0usize..3000) {
        let mut at = at.min(SHAPES.len());
        while !SHAPES.is_char_boundary(at) { at -= 1; }
        let src = &SHAPES[..at];
        check(src, &PhpExtractor.extract(src));
    }
}
