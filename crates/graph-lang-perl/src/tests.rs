use super::*;
use graph_core::{Span, SymbolKind, TokenClass};
use proptest::prelude::*;

/// (name, kind, lang_kind, source text of the span)
type S = (String, SymbolKind, String, String);

const SHAPES: &str = include_str!("../tests/fixtures/Shapes.pm");

fn run(src: &str) -> Extraction {
    let out = PerlExtractor.extract(src);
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
            ("Shapes::Shape", Type, "package"),
            ("$VERSION", Variable, "our"),
            ("@ISA", Variable, "our"),
            ("PI", Constant, "constant"),
            ("RED", Constant, "constant"),
            ("GREEN", Constant, "constant"),
            ("new", Method, "sub"),
            ("area", Method, "sub"),
            ("describe", Method, "sub"),
            ("matches", Method, "sub"),
            ("Shapes::Circle", Type, "package"),
            ("radius", Method, "sub"),
            ("area", Method, "sub"),
            ("report", Method, "sub"),
            ("extra", Method, "sub"),
            ("main", Type, "package"),
            ("helper", Method, "sub"),
        ]
    );
    assert!(find(&s, "Shapes::Shape").3.ends_with("? 1 : 0;\n}"));
    assert!(find(&s, "describe")
        .3
        .ends_with("return $text . \" }\";\n}"));
    assert!(find(&s, "report").3.ends_with("RAW\n    }"));
    assert_eq!(find(&s, "PI").3, "use constant PI => 4 * atan2(1, 1)");
    assert_eq!(find(&s, "RED").3, "RED   => 'red'");
    assert_eq!(find(&s, "$VERSION").3, "our $VERSION = '1.00'");
    assert!(find(&s, "main").3.ends_with("1;"));
    assert_eq!(owner_of(SHAPES, "extra").as_deref(), Some("Shapes::Shape"));
    assert_eq!(owner_of(SHAPES, "new"), None);
}

/// Names of the symbols of `src`, in order.
fn n(src: &str) -> Vec<String> {
    syms(src).into_iter().map(|x| x.0).collect()
}

fn literals(src: &str) -> Vec<String> {
    run(src)
        .tokens
        .iter()
        .filter(|t| t.class == TokenClass::Literal)
        .map(|t| t.text.clone())
        .collect()
}

#[test]
fn subs_outside_packages_are_functions() {
    use SymbolKind::*;
    let s = syms("sub top { 1 }\nsub A::B::c { 2 }\n");
    assert_eq!(
        triples(&s),
        [("top", Function, "sub"), ("c", Method, "sub")]
    );
    assert_eq!(owner_of("sub A::B::c { 2 }", "c").as_deref(), Some("A::B"));
    // Forward declarations and anonymous subs are not symbols.
    assert!(n("sub fwd;\nmy $f = sub { 1 };\n$o->sub(1);\n").is_empty());
}

#[test]
fn packages() {
    let src = "package A;\nsub a {}\npackage B 1.2;\nsub b {}\n{\n  package C;\n  sub c {}\n}\nsub d {}\npackage D v1.2.3 { sub e {} }\n";
    let s = syms(src);
    assert_eq!(names(&s), ["A", "a", "B", "b", "C", "c", "d", "D", "e"]);
    assert_eq!(find(&s, "A").3, "package A;\nsub a {}");
    assert_eq!(find(&s, "C").3, "package C;\n  sub c {}");
    // `B` runs past the bare block to `D`.
    assert!(find(&s, "B").3.ends_with("sub d {}"));
}

#[test]
fn quote_like_operators() {
    let lits = literals("q{a{b}c} qq(x(y)z) qw[a b] qx`ls` m!a!i qr<a<b>c>x s/a/b/g s{a} {b}e s(a)\n  [b] tr/a-z/A-Z/ y|a|b| s#a#b#");
    assert_eq!(
        lits,
        [
            "q{a{b}c}",
            "qq(x(y)z)",
            "qw[a b]",
            "qx`ls`",
            "m!a!i",
            "qr<a<b>c>x",
            "s/a/b/g",
            "s{a} {b}e",
            "s(a)\n  [b]",
            "tr/a-z/A-Z/",
            "y|a|b|",
            "s#a#b#"
        ]
    );
    // Not quote-like: hash keys, methods, sub names, file tests, sigils.
    let src = "my %h = (s => 1, y => 2, q => 3);\n$h{s} = $h{ y };\n$o->s(1);\nsub y { 1 }\nif (-s $f) { }\nmy $q = $s + @m;\n";
    assert!(
        literals(src)
            .iter()
            .all(|l| l.chars().all(|c| c.is_ascii_digit())),
        "{:?}",
        literals(src)
    );
    // `q #` with a space: `#` starts a comment, so it is no delimiter.
    let out = run("q #x\n;");
    assert!(out.tokens.iter().any(|t| t.class == TokenClass::Comment));
}

#[test]
fn braces_in_quotes_keep_blocks() {
    let src = "sub a {\n  my $s = \"}\";\n  my $t = '}';\n  my $r = qr/}/;\n  $x =~ s/}/{/g;\n  my @w = qw( } );\n  return q{ { } };\n}\nsub b {}\n";
    assert_eq!(n(src), ["a", "b"]);
}

#[test]
fn regex_or_division() {
    let src = "sub a {\n  my $x = $y / 2 / $z;\n  my @f = split /}/, $s;\n  return 1 if $s =~ /}/;\n  my $h = $t{a} / 3;\n  my $k = (1) / 2;\n  my $d = $u // 0;\n  grep { /}/ } @l;\n  my $m = time / 60;\n}\nsub b {}\n";
    assert_eq!(n(src), ["a", "b"]);
    // A regex without `x` never runs past its line, so an unclosed one cannot swallow
    // the file.
    assert_eq!(n("my $x = foo(/ }\nsub b {}\n"), ["b"]);
}

#[test]
fn special_variables() {
    let src = "sub a {\n  local $\" = ',';\n  local $/ = undef;\n  my $p = $$;\n  print $' . $` . $&;\n  my $n = $#ar + $#{$r} + $#$r;\n  if ($] >= 5.010) { }\n  $; = 1;\n  my $w = $^W;\n  my $e = ${^GLOBAL_PHASE};\n  my $m = $main::x . $::y;\n}\nsub b {}\n";
    assert_eq!(n(src), ["a", "b"]);
    let out = run("$\" $' $] $#x $$ $^W");
    let ids: Vec<&str> = out
        .tokens
        .iter()
        .filter(|t| t.class == TokenClass::Identifier)
        .map(|t| t.text.as_str())
        .collect();
    assert_eq!(ids, ["$\"", "$'", "$]", "x", "$$", "$^W"]);
    // `$[` (the array base) is a variable where a term ends.
    let s = syms("sub v { my $y = $[; return $y }\nsub w { 1 }\n");
    assert_eq!(names(&s), ["v", "w"]);
    assert_eq!(find(&s, "v").3, "sub v { my $y = $[; return $y }");
}

#[test]
fn named_variables_are_identifiers() {
    // A bare name finds its variables: the sigils are their own tokens.
    let out = run("my $wscalar = $warray[0] + @warray + $#warray + %whash + &wfunc() + $Foo::wq;\n$sub = 1; @if = ();\n");
    let ids: Vec<&str> = out
        .tokens
        .iter()
        .filter(|t| t.class == TokenClass::Identifier)
        .map(|t| t.text.as_str())
        .collect();
    for name in ["wscalar", "warray", "whash", "wfunc", "wq", "sub", "if"] {
        assert!(ids.contains(&name), "{name} in {ids:?}");
    }
    assert_eq!(ids.iter().filter(|&&t| t == "warray").count(), 3);
    for (sigil, class) in [
        ("$", TokenClass::Punctuation),
        ("#", TokenClass::Punctuation),
        ("@", TokenClass::Operator),
        ("%", TokenClass::Operator),
        ("&", TokenClass::Operator),
    ] {
        assert!(
            out.tokens
                .iter()
                .any(|t| t.text == sigil && t.class == class),
            "{sigil}"
        );
    }
    // `$sub` and `@if` are no keywords, and no sub.
    assert!(out
        .tokens
        .iter()
        .all(|t| t.class != TokenClass::Keyword || t.text == "my"));
    let src = "$sub = sub { 1 };\nour $VERSION = '1';\nour $Foo::VERSION = 2;\nsub b {}\n";
    let s = syms(src);
    assert_eq!(names(&s), ["$VERSION", "$Foo::VERSION", "b"]);
    assert_eq!(find(&s, "$VERSION").3, "our $VERSION = '1'");
}

#[test]
fn prototypes_and_signatures() {
    let src = "sub a($) { 1 }\nsub b ($$;@) { 2 }\nsub c(\\[$@%];$) { 3 }\nsub d ($x, $y = 1) { 4 }\nsub e :lvalue :method { 5 }\nsub f : prototype($) { 6 }\nmy $g = sub ($) { 7 };\nsub h {}\n";
    assert_eq!(n(src), ["a", "b", "c", "d", "e", "f", "h"]);
}

#[test]
fn heredocs() {
    let src = "sub a {\n  print <<\"A\", <<'B', <<~C, << \"D\", <<E;\n}\nA\n}\nB\n    }\n    C\n}\nD\n}\nE\n}\nsub b {}\n";
    // The bodies hold `}` lines; `a` still closes at its own `}`.
    let s = syms(src);
    assert_eq!(names(&s), ["a", "b"]);
    assert_eq!(find(&s, "b").3, "sub b {}");
    // `1 << 2` and `$x << 3` are shifts.
    assert!(literals("my $a = 1 << 2; my $b = $x << 3;")
        .iter()
        .all(|l| l.len() == 1));
    // A quoted heredoc without its terminator is an error; a bare one is a
    // shift.
    assert!(errors("print <<\"EOF\";\nno end\n"));
    assert!(!errors("my $x = <<EOF;\nno end\n"));
    // After a value (a filehandle), with its terminator: a heredoc whose
    // unbalanced braces and quotes do not leak.
    for open in [
        "print $fh <<\"EOT\";",
        "print $out <<EOT;",
        "print {$fh} <<'EOT';",
    ] {
        let src = format!("sub a {{\n  {open}\n{{ ' \"\nEOT\n}}\nsub b {{ 1 }}\n");
        let s = syms(&src);
        assert_eq!(names(&s), ["a", "b"], "{src}");
        assert_eq!(find(&s, "b").3, "sub b { 1 }", "{src}");
        assert!(!errors(&src));
    }
    // ... but without a terminator, or with a space, it is a shift.
    for src in [
        "$x = $y <<EOT;\n",
        "my $v = $n << $m;\n",
        "my $v = 1 << 3;\n",
        "$x = $y << \"EOT\";\nEOT\n",
    ] {
        assert!(!errors(src), "{src}");
        assert!(!literals(src).iter().any(|l| l.starts_with("<<")), "{src}");
    }
}

#[test]
fn pod_and_data() {
    let src = "=pod\n\nsub nope {\n\n=cut\nsub a {}\n=head1 X\n\nsub nope2 {}\n=cut\n\nsub b {}\n__DATA__\nsub c {}\n";
    assert_eq!(n(src), ["a", "b"]);
    // POD to the end without `=cut` is fine.
    assert!(!errors("sub a {}\n=head1 open\nsub b {\n"));
    assert_eq!(n("sub a {}\n=head1 open\nsub b {\n"), ["a"]);
    // `=` not at a line start, or not followed by a letter, is code.
    assert_eq!(n("my %h\n  = (a => 1);\nsub b {}\n"), ["b"]);
}

#[test]
fn unclosed_quotes_back_off() {
    // An apostrophe that never closes is one punctuation token; the file
    // keeps its symbols.
    let s = n("sub a { my $x = 1; } # fine\nmy $y = 'open;\nsub b {}\n");
    assert_eq!(s, ["a", "b"]);
    assert_eq!(n("sub a { \" }\nsub b {}\n"), ["a", "b"]);
    assert!(!errors("my $x = q{open\nsub b {}\n"));
    assert_eq!(n("my $x = q{open\nsub b {}\n"), ["b"]);
    // A quote-like that never closes does not turn the later ones off.
    let src = "my $x = q{open\nsub b { $s =~ s/'/::/g; }\nsub c { 'x' }\n";
    assert_eq!(n(src), ["b", "c"]);
    assert!(literals(src).contains(&"s/'/::/g".to_string()));
}

#[test]
fn escaped_quote_words_are_code() {
    // `\s` outside a regex (one this lexer did not see) is no `s///`.
    assert!(literals("print \\s+a+b+;").is_empty());
    assert_eq!(literals("print s+a+b+;"), ["s+a+b+"]);
}

#[test]
fn regex_after_a_block() {
    // A statement-initial regex after a block's `}` is a regex; after a
    // subscript's `}` a `/` divides.
    let src = "sub a {\n  while (<>) { if (/a/) { 1 }  /b'c/ and print; }\n}\nsub b { 'x' }\n";
    let s = syms(src);
    assert_eq!(names(&s), ["a", "b"]);
    assert_eq!(find(&s, "b").3, "sub b { 'x' }");
    assert!(literals(src).contains(&"/b'c/".to_string()));
    for div in [
        "my $r = $h{a} / 2 / 3;",
        "my $r = $x->{a} / 2 / 3;",
        "my $r = $a[0]{b} / 2 / 3;",
        "my $r = ${x} / 2 / 3;",
    ] {
        assert!(literals(div).iter().all(|l| l.len() == 1), "{div}");
    }
}

#[test]
fn extended_regex_stops_at_statements() {
    // A `/` after a line ending in `;` is no multi-line regex.
    let src =
        "sub a {\n    my @p = grep / 2;\n    my $w = 1;\n    return $w /x;\n}\nsub zz { 1 }\n";
    let out = run(src);
    assert!(
        out.tokens.iter().filter(|t| t.text == "/").count() == 2,
        "{src}"
    );
    assert_eq!(n(src), ["a", "zz"]);
}

#[test]
fn split_patterns() {
    // `split //` and `split / *' */` take a regex (the quote is in it).
    let out =
        run("sub a { my @c = split //, $_[0]; my @d = split / *' */, $_[0]; }\nsub b { 1 }\n");
    let lits: Vec<&str> = out
        .tokens
        .iter()
        .filter(|t| t.class == TokenClass::Literal)
        .map(|t| t.text.as_str())
        .collect();
    assert_eq!(lits, ["//", "0", "/ *' */", "0", "1"]);
    assert_eq!(out.symbols.len(), 2);
}

#[test]
fn package_separator_quote() {
    // `Foo'Bar` is `Foo::Bar` in old Perl; `isn't` in Test::More code.
    let out = run("Foo'Bar->new; isn't($a, $b, 'x');");
    let lits: Vec<&str> = out
        .tokens
        .iter()
        .filter(|t| t.class == TokenClass::Literal)
        .map(|t| t.text.as_str())
        .collect();
    assert_eq!(lits, ["'x'"]);
}

#[test]
fn formats() {
    let src = "format STDOUT =\n@<<<< \"} '\n$name\n.\nsub a {}\n";
    assert_eq!(n(src), ["a"]);
    // After a statement on the same line.
    let src = "foo(); format STDOUT =\n@<< { '\n.\nsub b {}\n";
    assert_eq!(n(src), ["b"]);
    // After a sub's closing brace, and unnamed.
    let src = "sub a { 1 }\nformat =\n@<<< { \" '\n.\nsub b {}\n";
    assert_eq!(n(src), ["a", "b"]);
    assert!(literals(src).contains(&"@<<< { \" '\n.".to_string()));
    // Not a format: not the first word of its line, or no `=` at the end.
    assert!(literals("$x->format =\n'a'\n").contains(&"'a'".to_string()));
    assert!(literals("my %h = (format => 1);\n")
        .iter()
        .all(|l| l == "1"));
}

#[test]
fn constants_and_ours() {
    use SymbolKind::*;
    let s = syms("use constant DEBUG => 0;\nuse constant 'E' => 1;\nuse constant { A => 1, 'B', 2, C => [1, 2], };\nour ($x, @y, %z);\nour $v;\nmy $no = 1;\n");
    assert_eq!(
        triples(&s),
        [
            ("DEBUG", Constant, "constant"),
            ("E", Constant, "constant"),
            ("A", Constant, "constant"),
            ("B", Constant, "constant"),
            ("C", Constant, "constant"),
            ("$x", Variable, "our"),
            ("@y", Variable, "our"),
            ("%z", Variable, "our"),
            ("$v", Variable, "our"),
        ]
    );
    assert_eq!(find(&s, "C").3, "C => [1, 2]");
}

#[test]
fn tricky_but_valid() {
    let cases: &[(&str, &[&str])] = &[
        ("sub a { }", &["a"]),
        ("sub a{}", &["a"]),
        ("sub a\n{\n}\n", &["a"]),
        ("sub a { { { } } } sub b { }", &["a", "b"]),
        ("BEGIN { sub inner { } }", &["inner"]),
        ("if (1) { sub cond { } }", &["cond"]),
        (
            "sub a { my %h = (x => { y => [ 1 ] }); } sub b {}",
            &["a", "b"],
        ),
        (
            "sub a { return { map { $_ => 1 } @_ }; } sub b {}",
            &["a", "b"],
        ),
        (
            "sub a { my @x = map { +{ a => $_ } } @_; } sub b {}",
            &["a", "b"],
        ),
        ("sub a { print STDERR \"x\\n\"; } sub b {}", &["a", "b"]),
        ("sub a { print {$fh} 'x'; } sub b {}", &["a", "b"]),
        ("sub a { $x->{'}'} } sub b {}", &["a", "b"]),
        ("sub a { @{$x}{qw(a b)} } sub b {}", &["a", "b"]),
        ("sub a { $h{q} = $h{y} } sub b {}", &["a", "b"]),
        (
            "sub a { open(my $fh, '<', $f) or die \"no: $!\"; } sub b {}",
            &["a", "b"],
        ),
        ("sub a { while (<$fh>) { chomp; } } sub b {}", &["a", "b"]),
        (
            "sub a { my ($x) = @_; $x =~ s/\\{/(/g; } sub b {}",
            &["a", "b"],
        ),
        (
            "sub a { local $_ = shift; /^\\s*}/ and return; } sub b {}",
            &["a", "b"],
        ),
        ("sub a { $x = $y ? '{' : '}'; } sub b {}", &["a", "b"]),
        ("sub a { $s =~ tr{a-z}{A-Z}; } sub b {}", &["a", "b"]),
        ("sub a { $s =~ y/a//d; } sub b {}", &["a", "b"]),
        ("sub a { my $re = qr{\\}}x; } sub b {}", &["a", "b"]),
        ("sub a { printf(\"%s}\", $x) } sub b {}", &["a", "b"]),
        ("sub a { $x = <<'E' . '}' }\nE\nsub b {}", &["a", "b"]),
        ("sub a { goto &b } sub b {}", &["a", "b"]),
        ("sub a { &$code(); &{$c}() } sub b {}", &["a", "b"]),
        ("sub a { *{\"main::x\"} = sub {}; } sub b {}", &["a", "b"]),
        ("sub a { my $n = @a % 2; } sub b {}", &["a", "b"]),
        ("sub a { %$h = (); } sub b {}", &["a", "b"]),
        (
            "sub a { return wantarray ? @r : $r[0]; } sub b {}",
            &["a", "b"],
        ),
        ("sub a { $x = -e $f ? 1 : 0 } sub b {}", &["a", "b"]),
        ("sub a { $x .= \"}\" x 3 } sub b {}", &["a", "b"]),
        (
            "package Foo::Bar; sub new { bless {}, shift } 1;",
            &["Foo::Bar", "new"],
        ),
        (
            "package Foo { sub x {} } package Bar { sub y {} }",
            &["Foo", "x", "Bar", "y"],
        ),
        (
            "use strict; use warnings; sub main { 0 } exit main();",
            &["main"],
        ),
        ("sub DESTROY { } sub AUTOLOAD { }", &["DESTROY", "AUTOLOAD"]),
        ("sub ünï { }", &["ünï"]),
        ("sub a { s/x/y/ for @l; } sub b {}", &["a", "b"]),
        (
            "sub a { my @l = sort { $a <=> $b } @n; } sub b {}",
            &["a", "b"],
        ),
        ("sub a { $x =~ m{ \\{ (\\w+) }x } sub b {}", &["a", "b"]),
        ("my $x = $y->{sub}; sub b {}", &["b"]),
        ("sub q { 1 } sub s { 2 }", &["q", "s"]),
        ("sub a { __PACKAGE__->s('x') } sub b {}", &["a", "b"]),
        (
            "sub a {\n  return\n    /}/ ? 1 : 0;\n}\nsub b {}",
            &["a", "b"],
        ),
        (
            "sub a {\n  $x =~ /^ \\s* (\\w+) # } y\n     \\s* $/x or return;\n}\nsub b {}",
            &["a", "b"],
        ),
        (
            "sub a {\r\n  return 1 if $x =~ /\r\n    \\s* '}' \r\n  /xms;\r\n}\r\nsub b {}",
            &["a", "b"],
        ),
        ("sub a { my $r = qr/\\s+/; s/\\s+//; } sub b {}", &["a", "b"]),
        (
            "has m => sub { $ENV{M} // 16 };\nsub b { 1 }\nsub c { $x =~ s/a/b/x }\n",
            &["b", "c"],
        ),
        ("sub a { $x //= 1; $y = $z // 2; } sub b {}", &["a", "b"]),
        // Without the `//` rule the second `/` would open an extended
        // regex through `/x`, swallowing the `(`.
        (
            "sub a {\n  return $x // f(\n    split /x/, $s);\n}\nsub b {}\n",
            &["a", "b"],
        ),
        // A `/.../x` regex over lines with a `{` in it.
        (
            "sub a {\n  $x =~ /^ \\{ (\\w+)\n     \\s* $/x or return;\n}\nsub b {}",
            &["a", "b"],
        ),
        (
            "sub a {\n  my ($e) = split \" \", $);\n  my ($r) = split \" \", $(;\n  return $e == $) ? 1 : 0;\n}\nsub b : prototype($) { 1 }\nsub c {}",
            &["a", "b", "c"],
        ),
        ("sub a { $x =~ m,^(.*)\\.def$,si; } sub b {}", &["a", "b"]),
        ("sub a {\n  if ($x) {\n    $ok = grep { 1 } split /\\s+/, $)\n  }\n}\nsub b {}", &["a", "b"]),
    ];
    for (src, want) in cases {
        assert_eq!(n(src), want.to_vec(), "{src}");
    }
}

#[test]
fn keywords_are_marked() {
    let out = run("sub f { return $o->sub(if => 1) if $x; }");
    let kw: Vec<&str> = out
        .tokens
        .iter()
        .filter(|t| t.class == TokenClass::Keyword)
        .map(|t| t.text.as_str())
        .collect();
    assert_eq!(kw, ["sub", "return", "if"]);
}

#[test]
fn deep_nesting_is_bounded() {
    let deep = format!("{}{}", "{ sub f { } ".repeat(300_000), "} ".repeat(300_000));
    let h = std::thread::Builder::new()
        .stack_size(64 * 1024 * 1024)
        .spawn(move || PerlExtractor.extract(&deep).symbols.len())
        .unwrap();
    assert!(h.join().unwrap() <= MAX_DEPTH);
}

/// Extracts `src` on its own thread and returns how long it took, failing
/// after 20 s: a quadratic regression (minutes on 1 MB in a debug build)
/// then fails in seconds instead of hanging the run.
fn bounded(src: String) -> std::time::Duration {
    let label: String = src.chars().take(24).collect();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let t = std::time::Instant::now();
        PerlExtractor.extract(&src);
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
        "q{",
        "q(",
        "s{a}",
        "s/",
        "s{",
        "tr/",
        "y",
        "y/",
        "qw(",
        "m!",
        "x q ",
        "/",
        "( /",
        "( /\n",
        "/x ",
        "( /\n/x\n",
        "<<",
        "<<\"A\"",
        "<<A ",
        "<<~A\n",
        "print <<A ",
        "=head1\n",
        "=cut\n",
        "#",
        "$",
        "$#",
        "$$",
        "$'",
        "@",
        "%",
        "&",
        "*",
        "sub ",
        "sub f ",
        "sub f(",
        "sub f {",
        "package ",
        "package A;",
        "package A {",
        "use constant ",
        "use constant {",
        "our ",
        "our (",
        "format =\n",
        "->",
        "-s ",
        "a'",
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
    let line = "package A { sub f($$) { s/x/y/g; return q{a} } } ".repeat(25_000);
    let heredocs: String = (0..100_000).map(|i| format!("p(<<\"A{i}\")\n")).collect();
    let many_terms = format!("$x = <<~A;\n{}A\n", "  line\n".repeat(200_000));
    let regexes = format!("$x = {}\n", "( /".repeat(400_000));
    let quotes = format!("{}\n", "q{ ".repeat(400_000));
    // `format` words that are not formats: tried once per line at most.
    let formats_line = format!("{}=", ":format ".repeat(130_000));
    let formats_spaces = format!("{}{}\n=\n", ";format".repeat(150_000), " ".repeat(1 << 20));
    let format_lines = "format X =\n".repeat(100_000);
    // Escaped slashes are not in the slash index, so their extended-regex
    // attempts share one far `/`: its flags must not be rescanned each time.
    let shared_close = format!("{}/{}", "\\/\n".repeat(2700), "a".repeat(1 << 20));
    for src in [
        line,
        heredocs,
        many_terms,
        regexes,
        quotes,
        shared_close,
        formats_line,
        formats_spaces,
        format_lines,
    ] {
        assert!(bounded(src) < std::time::Duration::from_secs(5));
    }
    let members: String = (0..100_000).map(|i| format!("sub f{i} {{ }}\n")).collect();
    let s = PerlExtractor
        .extract(&format!("package A;\n{members}"))
        .symbols;
    assert_eq!(s.len(), 100_001);
}

#[test]
fn metadata() {
    assert_eq!(PerlExtractor.language(), "perl");
    assert_eq!(PerlExtractor.extensions(), ["pl", "pm"]);
    assert!(PerlExtractor.version().starts_with("perl-scan-1+tok"));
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
        check(&src, &PerlExtractor.extract(&src));
    }

    /// Declaration soup.
    #[test]
    fn declaration_soup(parts in proptest::collection::vec(
        "(package A;|package B \\{|sub f |sub g\\(\\$\\) |sub A::h |\\{|\\}|use constant X => 1;|use constant \\{|our \\$v|our \\(|\\$x|\\$#|\\$'|\\$\"|\\$\\$|@a|%h|q\\{|qw\\(|s/a/b/|s\\{|tr/|y/|m!|/re/|\\$a / \\$b|<<\"E\"|<<E|E|=head1|=cut|__END__|format =|\\.|'|\"|`|#c|->s|-s |=>|;|\\(|\\)|\u{a0}|\u{3000}|\u{feff}|\u{2028}|\u{85}|é|\r|\n|\t| )",
        0..40,
    )) {
        let src: String = parts.concat();
        check(&src, &PerlExtractor.extract(&src));
    }

    /// The fixture with random noise inserted keeps exact spans.
    #[test]
    fn fixture_mutations(at in 0usize..1800, noise in "[{}()\\[\\]<>;=\"'`$#/*@!|&%?.\\\\\t\n\r\u{feff}\u{a0}é:-]{0,4}") {
        let mut src = SHAPES.to_string();
        let mut at = at.min(src.len());
        while !src.is_char_boundary(at) { at -= 1; }
        src.insert_str(at, &noise);
        check(&src, &PerlExtractor.extract(&src));
    }
}
