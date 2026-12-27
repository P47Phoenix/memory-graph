use super::*;
use proptest::prelude::*;

type Sym = (String, SymbolKind, String, String);

fn syms(src: &str) -> Vec<Sym> {
    let ex = ShellExtractor.extract(src);
    assert!(!ex.has_errors);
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

const SRC: &str = r#"#!/usr/bin/env bash
# { not a brace
export PATH="$HOME/bin:$PATH" EDITOR=vim
readonly VERSION=1.2
declare -rx ROOT=$(cd "$(dirname "$0")" && pwd)
declare -a list=(a b)
export -f helper

greet() {
  local name=${1:-world}
  echo "hello } $name"
}

function build {
  inner() ( echo sub )
  case "$1" in
    a|b) echo ab ;;
    (c) echo c ;;
  esac
}

function foo-bar::baz() (
  case $x in
    y) true ;;
  esac
)
if true; then cleanup() { :; }; fi
echo greet() # not a definition
"#;

#[test]
fn declarations() {
    let s = syms(SRC);
    let k = |n: &str| {
        let x = find(&s, n);
        (x.1, x.2.as_str())
    };
    assert_eq!(k("PATH"), (SymbolKind::Variable, "export"));
    assert_eq!(k("EDITOR"), (SymbolKind::Variable, "export"));
    assert_eq!(k("VERSION"), (SymbolKind::Constant, "readonly"));
    assert_eq!(k("ROOT"), (SymbolKind::Constant, "declare"));
    assert_eq!(k("greet"), (SymbolKind::Function, "function"));
    assert_eq!(find(&s, "PATH").3, "export PATH=\"$HOME/bin:$PATH\"");
    assert_eq!(find(&s, "EDITOR").3, "EDITOR=vim");
    assert_eq!(
        find(&s, "ROOT").3,
        "declare -rx ROOT=$(cd \"$(dirname \"$0\")\" && pwd)"
    );
    assert_eq!(
        find(&s, "greet").3,
        "greet() {\n  local name=${1:-world}\n  echo \"hello } $name\"\n}"
    );
    let build = find(&s, "build");
    assert!(build.3.starts_with("function build {") && build.3.ends_with("esac\n}"));
    assert_eq!(find(&s, "inner").3, "inner() ( echo sub )");
    let fb = find(&s, "foo-bar::baz");
    assert!(fb.3.ends_with("esac\n)"), "{}", fb.3);
    assert_eq!(find(&s, "cleanup").3, "cleanup() { :; }");
    let names: Vec<_> = s.iter().map(|x| x.0.as_str()).collect();
    assert!(!names.contains(&"list") && !names.contains(&"helper"));
    assert_eq!(s.iter().filter(|x| x.0 == "greet").count(), 1, "{names:?}");
}

#[test]
fn export_stops_at_glued_separators() {
    let s = syms("export B=2; do_thing arg\nif true; then export Y=2; fi\n(readonly Z=1)\nexport W=$(a; b)|c\n");
    let names: Vec<_> = s.iter().map(|x| x.0.as_str()).collect();
    assert_eq!(names, ["B", "Y", "Z", "W"]);
    assert_eq!(find(&s, "B").3, "export B=2");
    assert_eq!(find(&s, "Y").3, "export Y=2");
    assert_eq!(find(&s, "Z").3, "readonly Z=1");
    assert_eq!(find(&s, "W").3, "export W=$(a; b)");
}

#[test]
fn nested_functions_nest() {
    let ex = ShellExtractor.extract(SRC);
    let span = |n: &str| ex.symbols.iter().find(|s| s.name == n).unwrap().span;
    let (outer, inner) = (span("build"), span("inner"));
    assert!(outer.start < inner.start && inner.end < outer.end);
}

#[test]
fn bom_and_non_ascii_positions() {
    let src = "\u{feff}# é\nf_é() { echo ü; }\n";
    let ex = ShellExtractor.extract(src);
    let f = &ex.symbols[0];
    assert_eq!(
        &src[f.span.start as usize..f.span.end as usize],
        "f_é() { echo ü; }"
    );
    assert_eq!((f.span.start_line, f.span.start_col), (2, 1));
    assert_eq!(f.span.end_col, 18);
}

#[test]
fn malformed_input_degrades() {
    for src in [
        "f() {",
        "function",
        "function f",
        "f() ( case x in a) ",
        "export",
        "declare -",
        "readonly A=$(",
        "}}} f() { ) }",
        "esac ) f() ( )",
    ] {
        let ex = ShellExtractor.extract(src);
        assert_nested(&ex);
        for s in &ex.symbols {
            assert!(s.span.end as usize <= src.len());
        }
    }
}

proptest! {
    #[test]
    fn token_soup_keeps_spans_valid(
        parts in proptest::collection::vec(
            prop_oneof![
                Just("f"), Just("()"), Just("{"), Just("}"), Just("("), Just(")"), Just("function"),
                Just("case"), Just("esac"), Just(";"), Just("\n"), Just("export"), Just("readonly"),
                Just("declare"), Just("-r"), Just("A=1"), Just("B="), Just("$("), Just("'q'"),
                Just("\"d\""), Just("# c\n"), Just("<<EOF\nx\nEOF\n"), Just("é"),
                Just("\\"), Just("\\\n"), Just("\\\""), Just("\\'"), Just("\\`"), Just("\\{"), Just("\\)"),
                Just("\\é"), Just("\\ #"), Just("\""), Just("'"), Just("`"), Just("$'"), Just("${x\\}}"), Just("${"),
            ],
            0..40,
        )
    ) {
        let src = parts.join(" ");
        let ex = ShellExtractor.extract(&src);
        prop_assert!(!ex.has_errors);
        for s in &ex.symbols {
            prop_assert!(s.span.start < s.span.end && s.span.end as usize <= src.len());
            prop_assert!(ex.tokens.iter().any(|t| t.span.start == s.span.start));
            prop_assert!(ex.tokens.iter().any(|t| t.span.end == s.span.end));
            prop_assert!(!s.name.is_empty());
        }
        assert_nested(&ex);
    }
}

/// #143: reserved words in command position are classed `keyword`; the same
/// words as arguments or glued to other text stay identifiers.
#[test]
fn keywords_are_classed_keyword() {
    let src = "if true; then\n  for x in a b; do echo done $if fi.txt; done\nfi\ncase y in\n  *) ;;\nesac\n";
    let toks = ShellExtractor.extract(src).tokens;
    let class = |text: &str| {
        toks.iter()
            .filter(|t| t.text == text)
            .map(|t| t.class)
            .collect::<Vec<_>>()
    };
    assert_eq!(class("then"), [TokenClass::Keyword]);
    assert_eq!(class("for"), [TokenClass::Keyword]);
    assert_eq!(class("in"), [TokenClass::Keyword, TokenClass::Keyword]);
    assert_eq!(class("do"), [TokenClass::Keyword]);
    assert_eq!(class("esac"), [TokenClass::Keyword]);
    // `echo done` is an argument; the second `done` closes the loop.
    assert_eq!(class("done"), [TokenClass::Identifier, TokenClass::Keyword]);
    // `$if` and `fi.txt` are words (whole tokens or glued pieces), never
    // keywords; the lone `fi` closes the `if`.
    assert_eq!(class("if"), [TokenClass::Keyword]);
    assert_eq!(class("fi"), [TokenClass::Identifier, TokenClass::Keyword]);
    let glued: Vec<_> = toks
        .iter()
        .filter(|t| t.span.start >= src.find("$if").unwrap() as u32)
        .take_while(|t| t.text != ";")
        .collect();
    assert!(
        glued.iter().all(|t| t.class != TokenClass::Keyword),
        "{glued:?}"
    );
    // Glued pieces (`done=1`, `-if`) stay words too.
    let more = ShellExtractor.extract("x=1 -if done=2\n").tokens;
    assert!(
        more.iter().all(|t| t.class != TokenClass::Keyword),
        "{more:?}"
    );
    assert_eq!(class("echo"), [TokenClass::Identifier]);
    assert!(ShellExtractor
        .version()
        .starts_with("shell-scan-4+kw1+deep1+tok"));
}

fn classes_of(toks: &[TokenDecl], text: &str) -> Vec<TokenClass> {
    toks.iter()
        .filter(|t| t.text == text)
        .map(|t| t.class)
        .collect()
}

/// Every listed word, bare in command position, is a keyword (`in` after
/// `for x`).
#[test]
fn every_listed_keyword_is_classed_keyword() {
    for kw in KEYWORDS {
        let src = if *kw == "in" {
            "for x in a".to_string()
        } else {
            kw.to_string()
        };
        let toks = ShellExtractor.extract(&src).tokens;
        assert_eq!(classes_of(&toks, kw), [TokenClass::Keyword], "{kw}");
    }
}

/// Array literals, `for in in`, `\`-continued lines and each command-start
/// operator.
#[test]
fn keyword_positions_in_shell() {
    let toks = ShellExtractor
        .extract("arr=(if then fi)\nx+=(do done)\n")
        .tokens;
    assert!(
        toks.iter().all(|t| t.class != TokenClass::Keyword),
        "{toks:?}"
    );
    // The loop variable may be named `in`; the second `in` is the keyword.
    let toks = ShellExtractor.extract("for in in a; do :; done\n").tokens;
    assert_eq!(
        classes_of(&toks, "in"),
        [TokenClass::Identifier, TokenClass::Keyword]
    );
    // A `\`-continued line keeps the argument an argument.
    let toks = ShellExtractor.extract("echo \\\n  done\n").tokens;
    assert_eq!(classes_of(&toks, "done"), [TokenClass::Identifier]);
    for src in [
        "! if x",
        "{ if x",
        "( if x",
        "a && if x",
        "a | if x",
        "a; if x",
    ] {
        let toks = ShellExtractor.extract(src).tokens;
        assert_eq!(classes_of(&toks, "if"), [TokenClass::Keyword], "{src}");
    }
    // A subshell after an assignment-free `(` is still command position.
    let toks = ShellExtractor.extract("(if x; then :; fi)").tokens;
    assert_eq!(classes_of(&toks, "then"), [TokenClass::Keyword]);
}

/// At most `MAX_DEPTH` symbols nest, and what follows a deeper nest is found, in
/// the right declaration (#463).
#[test]
fn symbols_nest_to_a_limit() {
    for (open, close) in [
        ("a() { ", "; }; "),
        ("a() ( ", "); "),
        ("function a { ", "; }; "),
    ] {
        for n in [MAX_DEPTH - 2, MAX_DEPTH - 1, MAX_DEPTH, 3 * MAX_DEPTH] {
            let src = format!(
                "outer() {{ {}{}w() {{ :; }}; }}\nz() {{ :; }}",
                open.repeat(n),
                close.repeat(n)
            );
            let s = syms(&src);
            let count = |name: &str| s.iter().filter(|x| x.0 == name).count();
            assert_eq!(count("a"), n.min(MAX_DEPTH - 1), "{open:?} {n}");
            let text = |name: &str| &s.iter().find(|x| x.0 == name).expect(name).3;
            assert!(text("outer").contains(text("w").as_str()), "{open:?} {n}");
            assert!(!text("outer").contains(text("z").as_str()), "{open:?} {n}");
        }
    }
}

/// Names of the functions in `src`.
fn functions(src: &str) -> Vec<String> {
    syms(src)
        .into_iter()
        .filter(|s| s.1 == SymbolKind::Function)
        .map(|s| s.0)
        .collect()
}

/// #471: whatever is quoted or escaped in `a`, both functions are found and
/// end at their own `}`.
#[test]
fn escapes_do_not_hide_functions() {
    for body in [
        // Escaped quotes, outside a string.
        r#"echo x | cut -d\" -f2"#,
        r"echo it\'s",
        r"echo \` \`x",
        r#"echo \\\" x"#,
        // An escaped backslash escapes nothing after it.
        r#"echo \\"}" \\'}' \\`echo }`"#,
        // Escaped delimiters, separators, `$` and `#`.
        r"echo \{ \( \) \[ \$\{ \$( echo )",
        r"echo \} \}",
        r"find . \( -name a \) -exec rm {} \;",
        r#"echo \# "}""#,
        r#"echo a\ # "}""#,
        r#"echo a\ #' }"#,
        r#"echo \$"}" \$'}'"#,
        r"echo ${x#\}} ${x%\{} ${x#\'}",
        r#"echo \<<EOF "}""#,
        // Inside quotes a backslash follows the quote's own rules.
        r#"echo '\' "}" '\'"#,
        r#"echo "\"}" "\\" "\`}""#,
        r#"echo $'\'}' $'\\' "}""#,
        r#"echo $"\"}" "}""#,
        r#"echo `echo \`echo }\`` "}""#,
        r#"echo "$(echo \" "}" \) ')')" "}""#,
        "echo \"`echo \\\"}`\"",
        // In a comment it does nothing.
        "# it\\'s \\\" }\n",
        "echo x #\\\n",
        // Heredoc bodies are raw, whatever the marker's quoting.
        "cat <<EOF\n\\\" it's } \\\nEOF\n",
        "cat <<\\EOF\n\\\" it's }\nEOF\n",
        "cat <<'EOF'\n\\\" }\nEOF\n",
        "cat <<-\"E F\"\n\\' }\n\tE F\n",
        "cat <<A <<B\n\\' }\nA\n\\\" }\nB\n",
        "cat <<A\nA\n: \\\"",
        // `<<` in arithmetic shifts.
        "echo $((1<<EOF)) \\\"\n: $((1<<\\\nEOF))",
        // `case` patterns.
        "case $x in\n  \\\"*\\\") echo \\} ;;\n  \\'|\\)) ;;\n  \\\\) ;;\nesac",
        "[[ $x =~ ^\\\"(.*)\\\"$ && $y == \\'* ]]",
        // Line continuations, also with a CR.
        "echo a \\\n  b",
        "echo a \\\r\n  b\r",
    ] {
        let src = format!("a() {{\n  {body}\n}}\nb() {{\n  echo b\n}}\n");
        let s = syms(&src);
        let names: Vec<_> = s.iter().map(|x| x.0.as_str()).collect();
        assert_eq!(names, ["a", "b"], "{src}");
        assert_eq!(s[0].3, src[..src.find("\nb()").unwrap()], "{src}");
    }
}

/// A `case` in a subshell body: an escaped `)` in a pattern does not end it.
#[test]
fn escaped_parentheses_do_not_close_a_subshell_body() {
    let src = "a() (\n  case $x in \\)|b) ;; esac\n  echo \\) \\(\n)\nb() ( : )\n";
    let s = syms(src);
    assert_eq!(s.len(), 2);
    assert_eq!(s[0].3, src[..src.find("\nb()").unwrap()]);
}

/// An escaped separator or brace starts no command, a real one does.
#[test]
fn escaped_characters_are_not_command_separators() {
    assert!(functions("echo \\; f() { :; }\n").is_empty());
    assert!(functions("echo \\{ f() { :; }\n").is_empty());
    assert_eq!(functions("echo \\\\; f() { :; }\n"), ["f"]);
    // An escaped name is not a definition's parenthesis or brace.
    assert!(functions("f\\(\\) { :; }\n").is_empty());
    assert!(functions("f() \\{ :; }\n").is_empty());
}

/// A continuation joins lines: the next line is not a new command, and an
/// `export` list goes on.
#[test]
fn line_continuations_join_lines() {
    let s = syms("export A=1 \\\n  B=\\\"x \\\n\\\n  C\nD=4\n");
    let names: Vec<_> = s.iter().map(|x| x.0.as_str()).collect();
    assert_eq!(names, ["A", "B", "C"]);
    assert_eq!(find(&s, "B").3, "B=\\\"x");
    assert!(syms("env \\\n  export X=1\n").is_empty());
    assert!(syms("env \\\r\n  export X=1\r\n").is_empty());
    // An escaped space does not start a word, so no comment either.
    assert_eq!(functions("a b\\ #'x\nf() { :; }' ; g() { :; }\n"), ["g"]);
    assert_eq!(functions("function \\\n  f { :; }\n"), ["f"]);
    assert_eq!(functions("f() \\\n{ :; }\n"), ["f"]);
    // The line after a comment, an empty line, a doubled backslash or an
    // escaped space at the end is a new command.
    for src in [
        "env \\\n # c\nexport X=1\n",
        "env \\\n\nexport X=1\n",
        "env \\\\\nexport X=1\n",
        "env \\ \nexport X=1\n",
        "\\\nexport X=1\n",
        "env\n\\\nexport X=1\n",
    ] {
        assert_eq!(syms(src).len(), 1, "{src:?}");
    }
}

/// Tokens keep the source's text: `\` and the character it escapes are one
/// token each, and what follows is lexed on its own.
#[test]
fn escaped_characters_are_tokens() {
    let toks = |src: &str| -> Vec<(String, TokenClass)> {
        ShellExtractor
            .extract(src)
            .tokens
            .into_iter()
            .map(|t| (t.text, t.class))
            .collect()
    };
    use TokenClass::{Comment, Identifier as I, Literal, Operator, Punctuation as P};
    let own = |v: &[(&str, TokenClass)]| -> Vec<(String, TokenClass)> {
        v.iter().map(|(t, c)| (t.to_string(), *c)).collect()
    };
    assert_eq!(
        toks("a\\\"b \\$c \\| \\\\ \\# x"),
        own(&[
            ("a", I),
            ("\\", P),
            ("\"", P),
            ("b", I),
            ("\\", P),
            ("$", P),
            ("c", I),
            ("\\", P),
            ("|", Operator),
            ("\\", P),
            ("\\", P),
            ("\\", P),
            ("#", P),
            ("x", I),
        ])
    );
    assert_eq!(
        toks("${x#\\}} \\é '\\' # \\\""),
        own(&[
            ("${x#\\}}", I),
            ("\\", P),
            ("é", I),
            ("'\\'", Literal),
            ("# \\\"", Comment),
        ])
    );
}

/// Pieces that open, close and escape things.
const ESCAPE_PIECES: &[&str] = &[
    "\\",
    "\\",
    "\\",
    "\"",
    "'",
    "`",
    "$",
    "$'",
    "${",
    "${x}",
    "{",
    "}",
    "(",
    ")",
    "((",
    "<",
    "<<",
    "<",
    "<",
    "E",
    "<<-E",
    "<<\\E",
    "<<'E'",
    "<<\"E\"",
    "<<'",
    "<<E-F",
    "<<-1.2",
    "<<E\"-\"F",
    "<<''",
    "\nE-F\n",
    "\nE_F\n",
    "\n\t1.2\n",
    "\n\n",
    "$(",
    "\"$(",
    "\"${",
    "${x#",
    "case a in ",
    " esac",
    "(#i)",
    "\nE\n",
    "\n\tE\n",
    "\r\nE\r\n",
    "\n",
    "\r\n",
    "\r",
    "\t",
    " ",
    " ",
    "#",
    "#",
    "a",
    "1",
    "é",
    "\u{feff}",
    "\u{a0}",
    ";",
    "&",
    "_",
    "-",
    "!",
    "f() {",
];

proptest! {
    /// [`escape::mask`] and the tokenizer agree on what is outside quotes:
    /// each string, comment, `${...}` and heredoc body of the walk is one
    /// token, and a `\` left as a token is a line continuation.
    #[test]
    fn masks_agree_with_the_tokenizer(
        parts in proptest::collection::vec(proptest::sample::select(ESCAPE_PIECES), 0..40),
        zsh: bool,
    ) {
        let src = parts.concat();
        let mut walk = escape::Walk::new(&src, zsh);
        walk.run();
        let seen = std::mem::take(&mut walk.seen);
        let masked = walk.masked().text.unwrap_or(src.clone());
        prop_assert_eq!(masked.len(), src.len());
        let toks = tokenize_with(&masked, SHELL_TOKENIZER);
        for t in &toks {
            if t.text == "\\" {
                let rest = &src[t.span.end as usize..];
                prop_assert!(rest.is_empty() || rest.starts_with(['\n', '\r']), "{:?}", src);
            }
        }
        for (from, to) in seen {
            let one = toks.iter().any(|t| (t.span.start as usize, t.span.end as usize) == (from, to));
            prop_assert!(one, "{:?} at {}..{}", src, from, to);
        }
        // The tokens still cover the source, each with its exact text.
        let ex = ShellExtractor.extract(&src);
        let mut at = 0;
        for t in &ex.tokens {
            let gap = &src[at..t.span.start as usize];
            prop_assert!(gap.chars().all(|c| c.is_whitespace() || c == '\u{feff}'), "{:?}", src);
            at = t.span.end as usize;
            prop_assert_eq!(&t.text, &src[t.span.start as usize..at]);
        }
        prop_assert!(src[at..].chars().all(|c| c.is_whitespace() || c == '\u{feff}'), "{:?}", src);
        assert_nested(&ex);
    }
}

/// A quote that opens nothing does not hide the escape after it.
#[test]
fn escapes_are_found_after_look_alike_quotes() {
    let after = "\ne \\\"\nf() { :; }\necho 'z'\n";
    for before in [
        "a=${x:-'}",
        "a=${x:-\"}",
        "a=${x#\\}'}",
        "a=$$'x\\'",
        "a=$#'x\\'",
        "a=$'x\\'y'",
        "a=$((1))\ncat <<E\nit's\nE",
        "a=$((1 << 2)) <<-E\n\tit's\n\tE",
        "cat <<\\E\nit's\nE",
        "cat << 'E' <<F\nit's\nE\nit's\nF",
        "cat <<E\r\nit's\r\nE",
        "a # it's",
        "(# it's\n)",
        "a \\# 'it\\'",
        "a 'x' \"it's\"",
        "a \"$(b \"it's\")\"",
        "a \"$(b '\"')\"",
        "a \"$(b ')' '\"')\"",
        "a \"$(b `\"`)\"",
        "a \"$(b `)` \"it's\")\"",
        "a \"$( (b) \"it's\")\"",
        "a \"$(b \\) \"it's\")\"",
        "a \"$(b \\\" it)'s\"",
        "a \"\\$(b\" \"it's\"",
        "a \"\\\"it's\"",
        "a \"$b it's\"",
        "a \"$(b) it's\"",
        "a \"$(b \"c $(d \"it's\")\")\"",
        "a `it's`",
        "a \\'",
        "a \\`",
    ] {
        assert_eq!(functions(&format!("{before}{after}")), ["f"], "{before}");
    }
}

/// A backslash within a line, in front of a character that needs no escape,
/// is not a line continuation: it stays part of the word.
#[test]
fn a_backslash_within_a_line_joins_nothing() {
    assert!(functions("\\\u{e9}() { :; }\n").is_empty());
    assert_eq!(functions("a \\\u{e9}\nb() { :; }\n"), ["b"]);
}

/// `{)` in a `case` is a pattern, not the start of a group.
#[test]
fn a_brace_pattern_does_not_open_a_group() {
    let src = "a() {\n  case $x in\n    {) : ;;\n    \\}) : ;;\n  esac\n}\nb() { :; }\n";
    assert_eq!(functions(src), ["a", "b"]);
    // Nor is it a function's body: `f` must not end at the `}` of `g`.
    assert_eq!(functions("f() {)\ng() { y; }\n"), ["g"]);
    assert!(functions("function f {)\n}\n").is_empty());
}

/// What [`paren_table`] replaced (#471): the scan for one `(`, which made
/// `export A=(` over and over quadratic.
fn close_by_scan(tokens: &[TokenDecl], code: &[usize], open: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut cases: Vec<usize> = Vec::new();
    for (k, &i) in code.iter().enumerate().skip(open) {
        let t = &tokens[i];
        match (t.class, t.text.as_str()) {
            (TokenClass::Identifier, "case") => cases.push(depth),
            (TokenClass::Identifier, "esac") => {
                cases.pop();
            }
            (TokenClass::Identifier | TokenClass::Literal, _) => {}
            (_, "(") => depth += 1,
            (_, ")") if cases.last() != Some(&depth) => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(k);
                }
            }
            _ => {}
        }
    }
    None
}

proptest! {
    #[test]
    fn the_paren_table_equals_the_scans(
        parts in proptest::collection::vec(
            proptest::sample::select(&["(", "(", ")", ")", "case", "esac", "x", "'('", "{", ";"][..]),
            0..40,
        )
    ) {
        let tokens = tokenize_with(&parts.join(" "), SHELL_TOKENIZER);
        let (code, joined) = code_index(&tokens, &[], &[]);
        let shape = Shape::default();
        let s = Scanner { tokens: &tokens, code: &code, joined: &joined, out: Vec::new(), shape };
        let table = s.loose().closers;
        for (c, &i) in code.iter().enumerate() {
            if tokens[i].text == "(" {
                prop_assert_eq!(table[c], close_by_scan(&tokens, &code, c), "{:?} at {}", parts, c);
            }
        }
    }
}

/// Declarations one inside the other's value on one line: each is read once,
/// and an ordinary nested one is still found.
#[test]
fn nested_value_lists() {
    let names = |src: &str| syms(src).into_iter().map(|s| s.0).collect::<Vec<_>>();
    assert_eq!(names("export A=$(export B=1; c) D=2\n"), ["A", "B", "D"]);
    assert_eq!(names("export A={export B=1\n"), ["A", "B"]);
    assert_eq!(names("export export=1 readonly\n"), ["export", "readonly"]);
    // Only a declaration word where a command starts ends the value.
    for (src, want) in [
        ("export A=x-export B=2\n", ["export A=x-export", "B=2"]),
        ("export A={x-y B=2\n", ["export A={x-y", "B=2"]),
        ("export A={export B=2\n", ["export A={export", "B=2"]),
    ] {
        let got: Vec<_> = syms(src).into_iter().map(|s| s.3).collect();
        assert_eq!(got, want, "{src}");
    }
}

/// `\` at the end of a word joins it to the start of the next line.
#[test]
fn a_continuation_within_a_word() {
    let vars = |src: &str| -> Vec<(String, String)> {
        syms(src).into_iter().map(|s| (s.0, s.3)).collect()
    };
    let own = |s: &[(&str, &str)]| -> Vec<(String, String)> {
        s.iter()
            .map(|(a, b)| (a.to_string(), b.to_string()))
            .collect()
    };
    for nl in ["\n", "\r\n"] {
        let a = format!("export A=a\\{nl}b");
        assert_eq!(vars(&format!("{a} C\n")), own(&[("A", &a), ("C", "C")]));
        let a = format!("export A=a\\{nl}\\{nl}b");
        assert_eq!(vars(&format!("{a} C\n")), own(&[("A", &a), ("C", "C")]));
        // A space on either side ends the word.
        for gap in [
            format!(" \\{nl}"),
            format!("\\{nl} "),
            format!("\\{nl} \\{nl}"),
            format!(" \\{nl}\\{nl}"),
        ] {
            assert_eq!(
                vars(&format!("export A=a{gap}b C\n")),
                own(&[("A", "export A=a"), ("b", "b"), ("C", "C")]),
                "{gap:?}"
            );
        }
        assert_eq!(functions(&format!("f\\{nl}g() {{ :; }}\n")), ["fg"]);
    }
}

/// The `{` of an escaped `\${` opens no group.
#[test]
fn an_escaped_parameter_opens_no_group() {
    for arg in [
        "\\${",
        "\\${ ;",
        "\\${a",
        "\\${a\\}",
        "\\${\\${",
        "\\${a}",
        "\\${a:-b}",
        "\\${}",
        "a\\${b}c",
        "\\$a",
        "\\${\"a\"\\}",
        "\\${ x",
        "$([[ $x == *\\${* ]])",
    ] {
        for f in [
            format!("f() {{ echo {arg}; }}"),
            format!("f() {{\n echo {arg}\n}}"),
        ] {
            let src = format!("{f}\ng() {{ :; }}\n");
            assert_eq!(functions(&src), ["f", "g"], "{arg}");
            // To its own `}`, not to one of the argument.
            assert_eq!(syms(&src)[0].3, f, "{arg}");
            // Also when the file is read the loose way.
            assert_eq!(syms(&format!("{f}\ng() {{ echo a }}\n"))[0].3, f, "{arg}");
        }
    }
}

/// Look-aheads that fail, or that end late, are not repeated (#470 review).
#[test]
fn look_aheads_are_linear() {
    for unit in [
        "\nf() {)",
        "\nfunction f {)",
        "<<'a' ",
        "<<\"a\" ",
        "<<'a ",
        "\\<<'a' ",
    ] {
        let src = unit.repeat(400_000 / unit.len());
        let t = std::time::Instant::now();
        ShellExtractor.extract(&src);
        let took = t.elapsed();
        assert!(took.as_secs() < 5, "{unit:?}: {took:?}");
    }
}

/// `(name, text)` of each symbol.
fn named(src: &str) -> Vec<(String, String)> {
    syms(src).into_iter().map(|s| (s.0, s.3)).collect()
}

/// #473: with `body` in `a`, both functions are found and `a` ends at its own
/// `}`.
fn assert_hides_nothing(body: &str) {
    let a = format!("a() {{\n  {body}\n}}");
    let src = format!("{a}\nb() {{\n  echo b\n}}\n");
    let got = named(&src);
    let names: Vec<_> = got.iter().map(|s| s.0.as_str()).collect();
    assert_eq!(names, ["a", "b"], "{src}");
    assert_eq!(got[0].1, a, "{src}");
}

/// The same, and `body` does not make the file read the loose way: there the
/// argument `}` would end `a`.
fn assert_fits(body: &str) {
    assert_hides_nothing(body);
    assert_hides_nothing(&format!("{body}\n  echo }}"));
    assert_hides_nothing(&format!("echo }}\n  {body}"));
}

#[test]
fn quotes_and_parameters_hide_nothing() {
    for body in [
        // The first `}` that is not quoted ends a `${...}`.
        "echo ${x#*{\\\"name\\\":\\\"} ${x%{*}",
        "echo ${x:-'}'} ${x:-\"}\"} ${x:-\\}} \"${x:-'}'}\"",
        "echo ${x:-${y:-'}'}} ${x//\\'/\\{}",
        "echo \"${x//\"'\"}\" \"${x%\"}\"}\" }",
        "echo ${x:-{}} \"${x:-{}}\"",
        "echo \"${x:?can't}\"\n echo \"${y:?won't}\"",
        "echo \"${x:-a\nb}\" ${x:-\"}\"\n}",
        "echo $# $$ ${#x} ${x#a} $'\\'}'",
        // zsh counts braces.
        "echo ${${x:#*{a}}:-b}",
        // Strings hold commands with strings, comments and heredocs in them.
        "echo \"$(echo \"}\" ')' \\) \"$(echo \")\")\")\"",
        "echo \"$(echo # it's )\n)\" }",
        "echo \"$(cat <<EOF\nit's } \" )\nEOF\n)\" }",
        "echo \"$(cat <<-'E F'\n\tit's } \" )\n\tE F\n)\" }",
        "echo \"$(case $x in a) echo \"}\";; (b) ;; esac)\" }",
        "echo \"$(echo case \")\")\" }",
        "echo \"$((1 << 2)) $(( (1) ))\" }",
        "echo \"$(a() { echo ')'; }; a)\" }",
        "echo \"`echo '\"'`\" }",
        // ksh's and bash 5.3's commands without a subshell.
        "echo \"${ echo \"}\"; }\" }",
        "x=${ echo a; }; y=${\n echo b\n}",
        "x=\"${| REPLY='}'; }\"",
    ] {
        assert_fits(body);
    }
    // `$#` starts no comment, `a#` neither.
    assert_eq!(
        functions("f() { echo $#; }; g() { echo a#; }\n"),
        ["f", "g"]
    );
}

#[test]
fn heredocs_end_at_their_word() {
    for (marker, end) in [
        ("End-Of-Usage", "End-Of-Usage"),
        ("!", "!"),
        ("E.O.F", "E.O.F"),
        ("1x", "1x"),
        ("}", "}"),
        ("\\E-F", "E-F"),
        ("E\"O\"F", "EOF"),
        ("'E'OF", "EOF"),
        ("E\\ F", "E F"),
        ("\"a \\\"b\"", "a \"b"),
        ("''", ""),
        ("'a\"b'", "a\"b"),
        ("\"a'b\"", "a'b"),
        ("'a\\b'", "a\\b"),
        ("'a\\'", "a\\"),
        ("$'A B'", "A B"),
        ("$'E\\'F'", "E'F"),
        ("$\"A\"", "A"),
        ("\"\"", ""),
        ("'}'", "}"),
        ("\"E-F\"", "E-F"),
    ] {
        let text = "it's } \" ` $( ${ ) x() {\nEnd_Of_Usage\nE_F\n_x\nE_O_F\n_\nit's } \"\n";
        assert_fits(&format!("cat <<{marker}\n{text}{end}\n"));
        assert_fits(&format!("cat <<{marker}\n{{\n\"\n{end}\n"));
        assert_fits(&format!("cat << {marker} | tr a b\n{text}{end}\n"));
        assert_fits(&format!("cat <<-{marker}\n{text}\t{end}\n"));
        // Several on one line, of every style.
        assert_fits(&format!(
            "cat <<A <<{marker} <<'B C'\nit's }}\nA\n{text}{end}\n\" }}\nB C\n"
        ));
        // The line goes on: the bodies start after it.
        assert_fits(&format!("cat <<{marker} | \\\n  tr a b\n{text}{end}\n"));
        assert_fits(&format!("cat <<{marker}\r\n{text}{end}\r\n"));
    }
    assert_fits(&format!("# {}\ncat <<A-B\n}}\nA-B", "x".repeat(300)));
    // A long word, and one after shifts that look like heredocs.
    let word = "A-".repeat(75);
    assert_fits(&format!("cat <<{word}\n}}\n{word}"));
    assert_fits(&format!("{}cat <<!\n}}\n!", "a[1<<2]=3\n".repeat(50)));
    // A body with nothing in it, as short as its word.
    assert_eq!(functions("cat <<!\n!\nf() { :; }\n"), ["f"]);
    assert_fits("cat <<A-B <<''\nx\nA-B\n}\n\n");
    assert_fits("cat \\<<<A-B\nit's }\nA-B");
    // No heredocs, so nothing after them is hidden.
    for marker in ["$'a\\'b'", "a$'\\''", "", "'A"] {
        assert_eq!(
            functions(&format!("cat <<{marker}\nf() {{ :; }}\n\nA\n")),
            ["f"],
            "{marker}"
        );
    }
    // Neither is a word on two lines, nor a comment what follows `\;`.
    for before in ["cat <<'A\nB'\necho \\\"", "echo \\;#\\\""] {
        assert_eq!(functions(&format!("{before}\nf() {{ :; }}\n")), ["f"]);
    }
    // Text that is not ASCII at the ends of a body.
    assert_eq!(
        functions("cat <<''\na\n\u{e9}\n\necho \\\"\nf() { :; }\n"),
        ["f"]
    );
    assert_eq!(functions("cat <<''\n\u{e9}\nx\n\nf() { :; }\n"), ["f"]);
    let ex = ShellExtractor.extract("cat <<''\n\u{e9} x\n\nb");
    let x = ex.tokens.iter().find(|t| t.text.ends_with('x')).unwrap();
    assert_eq!((x.span.end_line, x.span.end_col), (2, 4));
    // The marker of a common one is one token.
    for marker in ["<<EOF", "<<E_1", "<<_E", "<<\\EOF", "<<'E F'", "<<\"}\""] {
        let end = marker.trim_matches(|c: char| "<\\'\"".contains(c));
        let ex = ShellExtractor.extract(&format!("cat {marker}\nx\n{end}\n"));
        assert_eq!(ex.tokens[1].text, marker);
        assert_eq!(ex.tokens.len(), 3, "{marker}");
    }
    // One where a pattern can start, and one before a function's body.
    assert_fits("case $x in a) cat <<E;;\n}\nE\nesac");
    assert_eq!(
        functions("cat <<E; f()\nit's {\nE\n{ :; }\ng() { :; }\n"),
        ["f", "g"]
    );
    assert_eq!(functions("cat <<<A-B\nf() { :; }\nA-B\n"), ["f"]);
    // Without its end it is no heredoc, and a shift never is one.
    assert_eq!(functions("a[1<<2-3]=3\nf() { :; }\n"), ["f"]);
    assert_eq!(functions("cat <<A-B\nf() { :; }\n"), ["f"]);
    assert_eq!(functions("((x << 2-3))\nf() { :; }\n"), ["f"]);
    // The text of the marker and the body are kept.
    let src = "cat <<A-B\nx }\nA-B\n";
    let ex = ShellExtractor.extract(src);
    let texts: Vec<_> = ex.tokens.iter().map(|t| t.text.as_str()).collect();
    assert_eq!(texts, ["cat", "<", "<", "A", "-", "B", "x }\nA-B"]);
}

#[test]
fn reserved_words_count_where_a_command_starts() {
    for body in [
        "echo { } case esac do done if then",
        "echo }; echo {",
        "echo a} {b {c,d} {}",
        "for i in { } case; do echo $i; done",
        "x=} y={ echo }",
        "[[ $x == { || $x == } ]]",
        "[[ $x =~ ^[{()]$ ]] && echo",
        "arr=({ } case)",
        "case } in {) echo } ;; }|{) ;; (case) ;; esac",
        "case in in in) ;; esac",
        "case in in esac",
        "case $x in +(a|b)) echo ;; @(c)d) ;; esac",
        "[ $# ; { a; }",
        "> case; < } x",
        "{ if a; then b; fi }",
        "{ for x in y; do z; done }",
        "echo $((case + 1)) $(( (case) + 1 )); (( case > 1 ))",
        "cat <((a); case x in b) ;; esac) < <(case x in b) ;; esac)",
        "x=${ case a in\n b) ;; esac\n}",
        "x=( $( ) <( ) )",
        "echo \"${x:?can't}\" \"$(echo \"; } \")\"",
        "echo \"$$(a\" \"$(echo \"; } \")\"",
        "case $x in esac",
        "case $x in a) ;;& b) ;& c) esac",
        "case $x in a) (echo) ;; b) $(echo) ;; esac",
        "echo x >} 2>&1 >&2 &>{ >|}",
        "(( x < 2 )) && for ((i = 0; i < 3; i++)) { echo; }",
        "if ! { true; }; then echo; fi",
        "select x in }; do echo; done",
        "time { echo; }",
        "{ echo; } always { echo; }",
        "always { b",
        "case $x in a) ;; +(case|{)) ;; esac",
        "until false; do { echo; }; done | { cat; }",
        "echo function f; echo x function g",
        "echo x &>y } | cat 2>|z } & wait",
        "echo x&>y;(echo) >y",
        "case $x in\n a) echo ;&\n b) echo ;;&\n c) echo ;|\n (d) echo\n esac",
        "case $x in a);;b);;esac",
        "x=(a)b; x=$(a)b; y=(\n a\n # }\n b\n)",
        "[ a = b ] && [[ a = b ]] && [ [ a ] ]",
        "[[ a ]]&& [[ (a) ]]||echo",
        "(a);(b)&(c)|(d)",
        "{ (a);}",
        "$(a) ${b}c \"d\"e >f<g",
        "if(a)then(b)elif(c)then(d)else(e)fi",
        "while(a)do(b)done",
        "for x in a b;do(c)done;for y do(d)done",
        "a=<(b) c >(d) $((1)) $(( (1) + 2 )) ((e))",
        "coproc { a; }",
        "coproc W { cat; }",
        "coproc W (cat); coproc (cat); coproc ((case + 1))",
        "coproc cat { }",
        "coproc while a; do b; done; coproc W case a in b) ;; esac",
        "case-x a; done.sh b; if=1; {a,b} c; [[a b",
        "x=(function f { a); y=(\n function\n functions f {\n)",
        "echo #a)) it's",
        "cat \\<<<E\nit's }\nE",
        "! a | b",
        "a=1 { b",
        "\"case\" x 'if' \\{ \"{\"",
    ] {
        assert_fits(body);
    }
}

#[test]
fn declarations_after_a_case_pattern() {
    let src = "case $x in\n a) export A=1 ;;\n (b|c) readonly B=2;;\n d) f() { :; } ;;\n \
               *) declare -x C=3\nesac\nexport D=4\n";
    assert_eq!(
        named(src),
        [
            ("A", "export A=1"),
            ("B", "readonly B=2"),
            ("f", "f() { :; }"),
            ("C", "declare -x C=3"),
            ("D", "export D=4")
        ]
        .map(|(a, b)| (a.to_string(), b.to_string()))
    );
    // Also when the file is read the loose way (zsh's `{ echo }`).
    let zsh = format!("z() {{ echo }}\n{src}");
    assert_eq!(named(&zsh)[1..], named(src));
    // The `)` of an array, a subshell or a function starts no command.
    assert!(named("x=(a) export A=1\n").is_empty());
    assert!(named("z() { echo }\nx=(a) export A=1\n").len() == 1);
    // A pattern is no command.
    assert!(named("case $x in export) ;; esac\n").is_empty());
}

#[test]
fn values_and_names_of_exports() {
    for (src, want) in [
        ("export A=My\\ App B\n", vec!["export A=My\\ App", "B"]),
        ("export A=a\\\tb\n", vec!["export A=a\\\tb"]),
        ("export A={a,b} B\n", vec!["export A={a,b}", "B"]),
        ("{ export A={a,b}; }\n", vec!["export A={a,b}"]),
        (
            "z() { echo }\n{ export A={a} }\n",
            vec!["z() { echo }", "export A={a}"],
        ),
        (
            "export A=\"$(echo \"a b\")\" B\n",
            vec!["export A=\"$(echo \"a b\")\"", "B"],
        ),
        ("export -a;-f A\n", vec![]),
        ("export -- A\n", vec!["export -- A"]),
        ("export A=1 && b c\n", vec!["export A=1"]),
        ("while a; do b; done < <(export A=1)\n", vec!["export A=1"]),
        ("export A+=b C-d $E\n", vec!["export A+=b"]),
        // After `;` a `(` starts no pattern.
        (
            "z() { : }\ncase $x in a) b; (c) export A=1;; esac\n",
            vec!["z() { : }"],
        ),
        // Another word than `export`, `function`.
        ("export=1 A=2\n", vec![]),
        ("export\"\" A\n", vec![]),
        ("export-x A\n", vec![]),
        ("function-x() { :; }\n", vec!["function-x() { :; }"]),
    ] {
        let got: Vec<_> = syms(src).into_iter().map(|s| s.3).collect();
        assert_eq!(got, want, "{src}");
    }
}

#[test]
fn function_names() {
    for name in [
        "a.b",
        ".a",
        "+a",
        "a/b",
        "a::b",
        "_a-b",
        "a@b",
        "1st",
        "\u{e9}t\u{e9}",
        "a?",
        "~a",
        // Reserved elsewhere only.
        "in",
    ] {
        assert_eq!(functions(&format!("{name}() {{ :; }}\n")), [name]);
        assert_eq!(functions(&format!("function {name} {{ :; }}\n")), [name]);
    }
    for src in [
        "$a() { :; }\n",
        "\"a\"() { :; }\n",
        "! () { :; }\n",
        "echo a () b\n",
        // zsh's nameless functions.
        "() { :; }\n",
        "if a; then () { :; }; fi\n",
        "if a; then\n  :\nfi\n() { :; }\n",
        "echo\n() { :; }\n",
    ] {
        assert!(functions(src).is_empty(), "{src}");
    }
}

/// zsh: one body with several names. The first has it, as in an `export`.
#[test]
fn zsh_functions_with_several_names() {
    let own = |s: &[(&str, &str)]| -> Vec<(String, String)> {
        s.iter()
            .map(|(a, b)| (a.to_string(), b.to_string()))
            .collect()
    };
    for f in [
        "function a b-c d { :; }",
        "function a b-c d () { :; }",
        "function a b-c d\n{ :; }",
    ] {
        assert_eq!(
            named(&format!("{f}\n")),
            own(&[("a", f), ("b-c", "b-c"), ("d", "d")])
        );
    }
    assert!(named("function a b\necho\n").is_empty());
    assert!(named("function a\nb { :; }\n").is_empty());
    assert!(named("function a \"b\" { :; }\n").is_empty());
    // ksh: the parameters of a function for arithmetic.
    let f = "function .sh.math.add x y { .sh.value=x+y; }";
    assert_eq!(named(f), own(&[(".sh.math.add", f)]));
}

/// What only zsh or ksh reads makes the whole file read the loose way, where
/// every `}` that is a token of its own closes a `{`.
#[test]
fn zsh_and_ksh_code() {
    for (src, want) in [
        ("a() { echo a }\nb() { echo b }\n", &["a", "b"][..]),
        ("a() {echo a}\nb() { :; }\n", &["a", "b"]),
        (
            "a() { case $x in (#i)b|(c|d)e) echo ;; esac }\nb() { : }\n",
            &["a", "b"],
        ),
        (
            "a() { [[ $x = (#b)(*)(#c0,2) ]]; }\nb() { :; }\n",
            &["a", "b"],
        ),
        (
            "a() { (( #x + 1 )); echo $(( #x )); }\nb() { :; }\n",
            &["a", "b"],
        ),
        (
            "typeset -T T=(\n f() {\n :\n }\n function g {\n :\n }\n)\nh() { :; }\n",
            &["f", "g", "h"],
        ),
        (
            "typeset -T T=(\n function g {\n :\n }\n)\nh() { :; }\n",
            &["g", "h"],
        ),
        (
            "typeset -T T=(\n f() {\n :\n }\n)\nh() { :; }\n",
            &["f", "h"],
        ),
        // `return 1 }` hides one `}`, without `always` its `{` would make up
        // for it (zsh-syntax-highlighting).
        (
            "a() {\n x || { return 1 }\n}\nb() {\n { :\n } always {\n :\n }\n}\n",
            &["a", "b"],
        ),
        // Every `{` in a `${...}` counts (zimfw, zsh-vi-mode).
        (
            "f() {\n a=${1//{}/x}\n b=(${z//\\\"${H}\\//\\\"\\${H}/})\n \
             c=${x#{a}b}\n d=${x/{b}/c}\n}\ng() { : }\n",
            &["f", "g"],
        ),
        (
            "f() { a=${(L)$(( [##16] #c ))} b=${x:-'}'} }\ng() { : }\n",
            &["f", "g"],
        ),
        // Not in ksh, where they need not balance; the next line is tried again.
        (
            "f() {\n a=${x%{*} b=${x#*{}\n c=${x#{a}b}\n}\ng() { : }\n",
            &["f", "g"],
        ),
        (
            "f() { a=\"${x%{*}$(b ${x%{*})\"; }\ng() { : }\n",
            &["f", "g"],
        ),
        ("f() {\n a=${x%{*}\n}\ng() { : }\n", &["f", "g"]),
        // The next `function` reads its own names.
        ("z() { : }\nfunction a do function b { :; }\n", &["z", "b"]),
        // No `()`: a pattern.
        ("z() { : }\ncase $x in\n a\"b\") { :; } ;;\nesac\n", &["z"]),
        ("a() {\n :\n}\n}\nb() { :; }\n", &["a", "b"]),
        ("a() {\n (\n}\nb() { :; }\n", &["a", "b"]),
    ] {
        assert_eq!(functions(src), want, "{src}");
    }
    // `(#x` elsewhere is a comment.
    assert_eq!(functions("(#it's\n:)\n(#)'\n:)\nb() { :; }\n"), ["b"]);
}

/// Braces count in a `${...}` for zsh.
#[test]
fn parameters_in_loosely_read_code() {
    for word in [
        "${${x:-{{a}}}#${y:-{b}}}",
        "${:-{a}b}",
        "${${x}#}",
        "${x//{}/y}",
        "${(L)$(( [##16] #c ))}",
        "\"$(a ${${x:-{{b}}c}} \")\")\"",
    ] {
        let tokens = ShellExtractor
            .extract(&format!("z() {{ : }}\necho {word} x\n"))
            .tokens;
        assert!(tokens.iter().any(|t| t.text == word), "{word}: {tokens:?}");
    }
}

/// The whole function, not only its name, in what a review tried.
#[test]
fn loosely_read_functions_end_at_their_brace() {
    for value in [
        "${${x//\n/ }//{}/z}",
        "${(@)x/(#s)/\n${y}{\n}}",
        "${${(f)x}:#(a|\n{b,c})}",
        "${x:-\n {a}\n}",
        "\\${ x",
        "\\${",
        "\\${x}",
        "$x; [[ $x == *\\${* ]]",
    ] {
        let f = format!("f() {{\n a={value}\n export B=1\n}}");
        let got = syms(&format!("{f}\ng() {{ echo a }}\n"));
        assert_eq!(got[0].3, f, "{value}");
        assert_eq!(got.len(), 3, "{value}");
    }
}

/// The loose way: a `)` that ends a pattern closes no group.
#[test]
fn case_patterns_in_loosely_read_code() {
    for body in [
        "case $x in a) b ;; esac",
        "case $x in (a) b ;; esac",
        "case $x in (a|b)c) b ;; (d) e ;; esac",
        "case $x in a) (b) ;; (c) (d) ;; esac",
        "case $x in {) b ;; esac",
        "case $x in a) x=(b c) ;; esac",
    ] {
        let a = format!("a() (\n  {body}\n)");
        let src = format!("z() {{ echo }}\n{a}\nb() {{ :; }}\n");
        let got = named(&src);
        let names: Vec<_> = got.iter().map(|s| s.0.as_str()).collect();
        assert_eq!(names, ["z", "a", "b"], "{src}");
        assert_eq!(got[1].1, a);
    }
    assert_eq!(
        functions("z() { echo }\na() {\n case $x in {) b ;; esac\n}\nb() { :; }\n"),
        ["z", "a", "b"]
    );
    let loose = |case: &str| functions(&format!("z() {{ echo }}\n{case}\n"));
    assert_eq!(
        loose("case $x in (a) f() { :; } ;; b) g() { :; } ;; esac"),
        ["z", "f", "g"]
    );
    assert_eq!(loose("case $x in (a)f() { :; } ;; esac"), ["z", "f"]);
    assert_eq!(loose("case $x in (a)f(b)) f() { :; } ;; esac"), ["z", "f"]);
    assert_eq!(loose("case $x in a) x=(b) f() { :; } ;; esac"), ["z"]);
}

#[test]
fn functions_touch_what_is_around_them() {
    let src = "f () (echo }); g(){ :; };h ()\n{ echo }; }\nfunction z { :; }>x\nfunction y()(a);x()(b)|c\necho }\n";
    assert_eq!(functions(src), ["f", "g", "h", "z", "y", "x"]);
    assert_eq!(
        functions(&format!("a() {{\n{src}}}\nb() {{ :; }}\n")).len(),
        8
    );
}

/// Each of these is one word, and one token, whatever it holds.
#[test]
fn quoted_words_are_one_token() {
    for word in [
        // Quotes and parameters.
        r#""a""#,
        r#""\" $ $$ $# $? ' ` ` # ( ) { }""#,
        r#""${x}${y:-"}"}${z#\}}""#,
        r#""${x:?can't}""#,
        r#""${x:-'"'}""#,
        r#""${x:-'}'}""#,
        r#""${x/\'/a}""#,
        "\"${x:?can't}\nit's\"",
        r#""${x:-$'}'}""#,
        r#""${x:-${y:-{}""#,
        "\"${x:-\n}\"",
        "${x:-\n'}'\n}",
        "${x:-\"\\\\\"\n\"${y}\"}",
        r"${x:-'}'}",
        r"${x:-'${'}",
        r#"${x:-"}"}"#,
        r"${x:-$'\'}'}",
        r"${x:-`echo }`}",
        r#"${x:-$(echo "}" })}"#,
        r"${x#*{}",
        r"${x:-{}}",
        r"${x:-\}\{}",
        r"${x:-$#$$$}",
        // Commands in strings.
        r#""$(a "b" 'c")' \" \))""#,
        r##""$(a "$(b "$(c ")")")" "${d:-"$(e ')')"}")""##,
        r#""$(case a in b) c ")" ;; (d|e) ;; f);;g) ;& h);;& i) esac)""#,
        r#""$(case a in b) case c in d) ;; esac ;; esac; echo ")")""#,
        r#""$(case a in (b) c ")" ;; (d | e) f;; (g)|h) ;; (i)(j)) ;; esac)""#,
        r#""$(case a in (b)c;d ")";; (e)f&g ")" ;; (h) k ")";; esac)""#,
        "\"$(case a in\n(b)\nc \")\" ;;\n(d);;esac)\"",
        "\"$(case a\nin\nb) \")\" ;;\nesac)\"",
        "\"$(if a; then case b in c) \")\";; esac fi)\"",
        "\"$(for x in case; do a; done; echo \")\")\"",
        "\"$(for case in a; do case b in c) \")\";; esac; done)\"",
        "\"$(a|case b in c) \")\";; esac&case d in e) \")\";; esac)\"",
        "\"$({ case b in c) \")\";; esac; }; ( case d in e) \")\";; esac ))\"",
        "\"$(a() { case b in c) \")\";; esac; }; function b { case c in d) \")\";; esac; })\"",
        "\"$(a ()\n{ case b in c) \")\";; esac; })\"",
        "\"$(a 2>&1 case; b >&2 case &>c case >|d case; echo \")\")\"",
        "\"$(a <(b) >(case c in d) \")\";; esac) case)\"",
        "\"$([[ a == case && ( b ) ]]; case b in c) \")\";; esac)\"",
        "\"$(! case b in c) \")\";; esac; echo case; echo \"\" case; echo '' case; echo \\a case)\"",
        "\"$(''case ')'; \\case ')'; $a case ')'; a'b'case ')')\"",
        "\"$(cases ')'; case- ')'; \u{e9}case ')')\"",
        "\"$(case\ta in b) \")\";; esac)\"",
        "\"$(x=(case a \")\"); y=( ( ) ); echo \")\")\"",
        "\"$(((1 << 2) + (3) )) $(( ((1)) ))\"",
        "\"$(( x#a )) $(( 16#ff ))\"",
        "\"$( ( (a) ) )\"",
        // Only where a command starts is `case` one: not after these.
        "\"$(a 2>&1 case b in; echo \")\")\"",
        "\"$(a >&2 case b in; echo \")\")\"",
        "\"$(a &>c case b in; echo \")\")\"",
        "\"$(a &> case b in; echo \")\")\"",
        "\"$(a >| case b in; echo \")\")\"",
        "\"$(a < case b in; echo \")\")\"",
        "\"$(a > case b in; echo \")\")\"",
        "\"$(a <<E case b in; echo \")\"\nE\n)\"",
        "\"$(a << case\nb in \" )\ncase\n)\"",
        "\"$(a 'x' case b in; echo \")\")\"",
        "\"$(x=(b) case b in; echo \")\")\"",
        "\"$(a (b)case b in; echo \")\")\"",
        "\"$(\ta & case b in c) \")\";; esac)\"",
        "\"$( (b)&case c in d) \")\";; esac)\"",
        "\"$(case a in b) c;& d) \")\" ;; e) f;;& g) \")\" ;; h) i;| j) \")\";; esac)\"",
        // Its flags for patterns, and what looks like them.
        "\"$(a (#a1)b (#c0,2) (#c) (#qN) (#q.:t) (#bi) ')')\"",
        "\"$( (#it's\")\na) )\"",
        "\"$( (#a)\nb) (#a1x)\nb) (#q)\nb) (#z)\nb) (#)\nb) )\"",
        // Comments and heredocs in them.
        "\"$(a # it's \" )\n)\"",
        "\"$(# it's \" )\n)\"",
        "\"$(a;# it's \" )\n)\"",
        "\"$(a;#it's \" )\n)\"",
        "\"$( (# it's \" )\na) )\"",
        "\"$(a# ')' b#c \\#d $#e '#' f)\"",
        "\"$(a (#i)b ')')\"",
        "\"$(cat <<E\nit's \" )\nE\n)\"",
        "\"$(cat <<E; a\nit's \" )\nE\n b ')')\"",
        "\"$(cat <<A <<-\"B C\"\nit's \" )\nA\n\" )\n\tB C\n)\"",
        "\"$(cat <<<a; cat <<< 'b)'; cat < c)\"",
        "\"$(cat <<E |\n\" )\nE\ncase b in c) \")\";; esac)\"",
        // With a string in it, which only the shell's rules read past.
        "\"$(a# \")\" b#c \\#d $#e \"#\" $a# f)\"",
        "\"$(a (#i)b \")\"; c (#a1) (#c0,2) (#qN) \")\")\"",
        "\"$( (#a)\nb) (#a1x)\nb) (#q)\nb) (#z)\nb) (#c0x)\nb); a \")\")\"",
        "\"$( (#it's\")\na); b \")\")\"",
        "\"$(( 1 << 2 + (3 << b) ))$(b \")\")\"",
        "\"$( (( # )) it's\n1 )); b \")\")\"",
        "\"$(a > # it's\nb; c \")\")\"",
        "\"$(a ># \")\"; c)\"",
        "\"$(a 2>&1 b \")\"; c &>d; e<<<f \")\")\"",
        "\"$(a $$ $# $? \")\")\"",
        "\"$(a \\\n case b in \")\")\"",
        "\"$(\\\ncase a in b) \")\";; esac)\"",
        "\"$(\\a case b in; echo \")\")\"",
        "\"$$(a\"",
        "\"$(a \"$'\" \")\")\"",
        "\"$((1 << 2\n))$(b \")\")\"",
        "\"$(cat <<<a\nb \")\")\"",
        "\"$(cat <<''\nit's \")\n\n)\"",
        "\"$(a $(b)#c \")\")\"",
        // Commands without a subshell.
        "\"${ a \"}\"; }\"",
        "\"${ { a; }; b \"}\"; }\"",
        "\"${ a \"b\"\n}\"",
        "\"${ a; }}\"",
        "\"${\ta \"}\"; }\"",
        "\"${ (a }); }\"",
        "\"${| case a in b) \"}\";; esac; }\"",
        "\"${ a; }${ b; }$(c)\"",
        // Backquotes.
        r#""`a \"b\" "c)" \`d\``""#,
        r#"`a "b" 'c' \`d\` $(e`"#,
    ] {
        for (before, after) in [("echo ", " x"), ("(", ")"), ("a=(", " b)")] {
            let src = format!("{before}{word}{after}\n");
            let tokens = ShellExtractor.extract(&src).tokens;
            assert!(tokens.iter().any(|t| t.text == word), "{word}: {tokens:?}");
        }
        // Also next to others, and in a file with heredocs of each style.
        assert_eq!(
            functions(&format!("f() {{ echo }} {word}\n}}\ng() {{ :; }}\n")),
            ["f", "g"],
            "{word}"
        );
    }
}

/// Where a here-document's body and an unbalanced `${...}` end.
#[test]
fn what_follows_is_code() {
    let texts = |src: &str| -> Vec<String> {
        let tokens = ShellExtractor.extract(src).tokens;
        tokens.into_iter().map(|t| t.text).collect()
    };
    for nl in ["\n", "\r\n"] {
        assert_eq!(
            texts(&format!("cat <<E | \\{nl}tr a{nl}x{nl}E{nl}b")),
            [
                "cat",
                "<",
                "<",
                "E",
                "|",
                "\\",
                "tr",
                "a",
                &format!("x{nl}E"),
                "b"
            ]
        );
    }
    // A body made one string, whatever it starts with.
    assert_eq!(
        texts("cat <<''\n\u{e9} it's\n x\n\nb")[4..],
        ["\u{e9} it's\n x", "b"]
    );
    assert_eq!(texts("${x:-{}}}"), ["${x:-{}}", "}"]);
    assert_eq!(texts("${x:-{{}}}}"), ["${x:-{{}}}", "}"]);
    assert_eq!(texts("${x:-{} }"), ["${x:-{}", "}"]);
    assert_eq!(texts("${x:-{\"{\"}}"), ["${x:-{\"{\"}}"]);
    assert_eq!(texts("${x:-a\n}\"b }\"")[1..], ["\"b }\""]);
    assert_eq!(texts("\"a\"${x:-\n}")[0], "\"a\"");
}

/// Text that is cut off, or that no shell reads, ends at the next quote.
#[test]
fn unclosed_strings_end_at_the_next_quote() {
    for (src, want) in [
        ("\"$(a\" b", "\"$(a\""),
        ("\"${a\" b", "\"${a\""),
        ("\"$(a ' )\" b", "\"$(a ' )\""),
        ("\"$(a ` )\" b", "\"$(a ` )\""),
        ("\"$(a <<E )\" b", "\"$(a <<E )\""),
    ] {
        let tokens = ShellExtractor.extract(src).tokens;
        assert_eq!(tokens[0].text, want, "{src}");
    }
}

/// Which operators start a command.
#[test]
fn commands_start_after_separators_only() {
    for (src, want) in [
        ("echo & export A=1", &["A"][..]),
        ("echo&export A=1", &["A"]),
        ("echo | export A=1", &["A"]),
        ("echo|export A=1", &["A"]),
        ("echo || export A=1 && export B=1", &["A", "B"]),
        ("echo >& export A=1", &[]),
        ("echo <& export A=1", &[]),
        ("echo &> export A=1", &[]),
        ("echo >| export A=1", &[]),
        ("echo > export A=1", &[]),
        ("echo < export A=1", &[]),
        ("echo 2>&1 export A=1", &[]),
        ("echo <<< export A=1", &[]),
        ("x=(a)export A=1", &[]),
        ("x=(a) export A=1", &[]),
        ("$(a)export A=1", &[]),
        (
            "case x in export) export A=1;;& export) export B=1;& export) export C=1;; esac",
            &["A", "B", "C"],
        ),
        (
            "case x in a) echo;;export) export B=1;;&export) export C=1;&export) export D=1; esac",
            &["B", "C", "D"],
        ),
        ("case x in a)export A=1;;(b)export B=1;; esac", &["A", "B"]),
        ("case x in a) echo\n;; export) export B=1; esac", &["B"]),
        ("cat <<E\nx\nE\n\"a\" export A=1\nexport B=1", &["B"]),
        (
            "cat <<E\nx\nE\n\"a\" b\n\"a\" export A=1\nexport B=1",
            &["B"],
        ),
        (
            "cat <<A <<B\nx\nA\ny\nB\n\"a\" export A=1\nexport B=1",
            &["B"],
        ),
        ("cat <x\n\"a\" export A=1", &[]),
        ("export -a&export B=1", &["B"]),
        ("export -\"p\" A=1", &["A"]),
        ("[[ a ]] && export A=1", &["A"]),
        ("[ a ] && export A=1", &["A"]),
        ("[ [ export A=1", &[]),
        ("for x do export A=1; done", &["A"]),
        ("for x in export A=1; do :; done", &[]),
        (
            "if export A=1; then export B=1; elif export C=1; then :; else export D=1; fi",
            &["A", "B", "C", "D"],
        ),
        ("! export A=1", &["A"]),
        ("(export A=1); { export B=1; }", &["A", "B"]),
        ("x=(\nexport A=1\n)", &[]),
        ("(( x )) && export A=1", &["A"]),
        ("\"export\" A=1; \\export B=1", &[]),
    ] {
        // The argument `}` keeps the loose way out.
        let src = format!("a() {{ echo }}; }}\n{src}\necho }}\n");
        let mut names = functions(&src);
        names.extend(
            syms(&src)
                .into_iter()
                .filter(|s| s.1 != SymbolKind::Function)
                .map(|s| s.0),
        );
        assert_eq!(names[0], "a", "{src}");
        assert_eq!(names[1..], *want, "{src}");
    }
    // `}` ends a list of exports in the loose way only.
    assert_eq!(named("echo }\nexport A=1 } B=2\n").len(), 2);
    assert_eq!(named("z() { echo }\n{ export A=1 } B=2\n").len(), 2);
    let vars = |src: &str| named(&format!("z() {{ echo }}\n{src}\n")).split_off(1);
    assert_eq!(vars("{ export A=1}")[0].1, "export A=1");
    assert_eq!(
        vars("{ export A={a,{b,c}} B={d}}")[0].1,
        "export A={a,{b,c}}"
    );
    assert_eq!(vars("{ export A={a,{b,c}} B={d}}")[1].1, "B={d}");
}

/// The function for tokens that others made.
#[test]
fn symbols_of_tokens() {
    let tokens = tokenize_with("f() { :; }\nexport A=1\n", SHELL_TOKENIZER);
    let names: Vec<_> = symbols(&tokens).into_iter().map(|s| s.name).collect();
    assert_eq!(names, ["f", "A"]);
}

/// Text that is nothing, or cut off, costs only what it hides.
#[test]
fn unclosed_text_degrades() {
    for src in [
        "f() { :; }\necho \"${x\ng() { :; }\n",
        "f() { :; }\necho ${x:-'a}\ng() { :; }\n",
        "f() { :; }\necho ${\ng() { :; }\n",
    ] {
        assert_eq!(functions(src)[0], "f", "{src}");
    }
    assert_eq!(functions("echo ${x:-'a}\ng() { :; }\n"), ["g"]);
    // After one that never closes, all end at the next quote.
    let tokens = ShellExtractor
        .extract("\"$(a <<E\n)\" \"$(b \"c\")\"")
        .tokens;
    let texts: Vec<_> = tokens.iter().map(|t| t.text.as_str()).collect();
    assert_eq!(texts, ["\"$(a <<E\n)\"", "\"$(b \"", "c", "\")\""]);
    assert_eq!(functions("echo \"$(\" ; g() { :; }\n"), ["g"]);
}

/// The shapes of #442, #469 and #473, at a size where a scan per repeat
/// takes minutes.
#[test]
fn hostile_shapes_are_linear() {
    for unit in [
        "\"${",
        "${",
        "\"$(",
        "${(",
        "\"${(",
        "\"${x'",
        "<<''",
        "<<\"\"",
        "cat <<'A'; ",
        "<<A-B ",
        "f() (",
        "export A=$(",
        "export A={",
        "readonly A=(",
        "\"$(case a in (a)",
        "\"$(cat <<E\n",
        "<<E \\\n",
        "function a ",
        "case a in (",
        "$((#a",
        "=(export -",
        "cat <<A \\\n b\né",
        "<<''\né\n",
        "(#i",
        "<<$'\\''",
        "<<a$'\\''",
        "export -{",
        "{export -",
        "function a do ",
    ] {
        // The second makes sure that the file is read the loose way.
        for before in ["", "f() { "] {
            let src = before.to_string() + &unit.repeat(1_000_000 / unit.len());
            let t = std::time::Instant::now();
            ShellExtractor.extract(&src);
            let took = t.elapsed();
            assert!(took.as_secs() < 10, "{before:?} {unit:?}: {took:?}");
        }
    }
}
