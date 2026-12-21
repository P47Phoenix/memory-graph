use super::*;
use proptest::prelude::*;

/// (name, kind, lang_kind, source text of the span)
type Sym = (String, SymbolKind, String, String);

const WORKFLOW: &str = include_str!("../tests/fixtures/workflow.yml");
const K8S: &str = include_str!("../tests/fixtures/k8s.yaml");
const COMPOSE: &str = include_str!("../tests/fixtures/compose.yaml");
const PACKAGE: &str = include_str!("../tests/fixtures/package.json");
const TSCONFIG: &str = include_str!("../tests/fixtures/tsconfig.json");
const CARGO: &str = include_str!("../tests/fixtures/Cargo.toml");
const PYPROJECT: &str = include_str!("../tests/fixtures/pyproject.toml");
const SETUP_CFG: &str = include_str!("../tests/fixtures/setup.cfg");
const APP_INI: &str = include_str!("../tests/fixtures/app.ini");

fn extractors() -> Vec<Box<dyn Extractor>> {
    vec![
        Box::new(YamlExtractor),
        Box::new(JsonExtractor),
        Box::new(Json5Extractor),
        Box::new(TomlExtractor),
        Box::new(IniExtractor),
    ]
}

fn syms(ex: &dyn Extractor, src: &str) -> Vec<Sym> {
    let out = ex.extract(src);
    check(src, &out);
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

/// Exact token and symbol spans, tokens in order and disjoint and covering
/// every character but whitespace, symbols nested or disjoint, no token
/// crossing a symbol boundary.
fn check(src: &str, ex: &Extraction) {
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
        assert_eq!(line_col(src, a), (t.span.start_line, t.span.start_col));
        assert_eq!(line_col(src, b), (t.span.end_line, t.span.end_col));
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
    for s in &ex.symbols {
        let sp = &s.span;
        let (a, b) = (sp.start as usize, sp.end as usize);
        assert!(a < b && src.get(a..b).is_some(), "{sp:?} in {src:?}");
        assert_eq!(line_col(src, a), (sp.start_line, sp.start_col));
        assert_eq!(line_col(src, b), (sp.end_line, sp.end_col));
        assert!(!s.name.is_empty() && s.name.chars().count() <= MAX_NAME_CHARS);
        for o in &ex.symbols {
            let o = &o.span;
            let disjoint = sp.end <= o.start || o.end <= sp.start;
            let nested = (sp.start <= o.start && o.end <= sp.end)
                || (o.start <= sp.start && sp.end <= o.end);
            assert!(disjoint || nested, "{sp:?} {o:?} in {src:?}");
        }
        for t in &ex.tokens {
            let t = &t.span;
            let inside = sp.start <= t.start && t.end <= sp.end;
            let outside = t.end <= sp.start || sp.end <= t.start;
            assert!(inside || outside, "token {t:?} crosses {sp:?} in {src:?}");
        }
    }
}

// ---------------------------------------------------------------------------
// YAML
// ---------------------------------------------------------------------------

#[test]
fn yaml_block_mapping_nests_by_indentation() {
    let src = "a:\n  b: 1\n  c:\n    d: x\n    e:\n      f: deep\ng: 2\n";
    let s = syms(&YamlExtractor, src);
    assert_eq!(names(&s), ["a", "b", "c", "d", "e", "g"]);
    assert_eq!(
        find(&s, "a").3,
        "a:\n  b: 1\n  c:\n    d: x\n    e:\n      f: deep"
    );
    assert_eq!(find(&s, "b").3, "b: 1");
    assert_eq!(find(&s, "e").3, "e:\n      f: deep");
    assert_eq!(find(&s, "g").3, "g: 2");
    assert!(s
        .iter()
        .all(|x| x.1 == SymbolKind::Variable && x.2 == "key"));
}

#[test]
fn yaml_workflow_fixture() {
    let s = syms(&YamlExtractor, WORKFLOW);
    assert_eq!(
        names(&s),
        [
            "name",
            "on",
            "push",
            "branches",
            "pull_request",
            "env",
            "CARGO_TERM_COLOR",
            "jobs",
            "build",
            "runs-on",
            "strategy",
            "steps",
            "docs",
            "runs-on",
            "steps"
        ]
    );
    // `jobs.build.steps` is a symbol; the keys of each step are not.
    let steps = &s[11];
    assert!(steps.3.starts_with("steps:\n      - uses"), "{steps:?}");
    assert!(
        steps.3.ends_with("run: cargo clippy -- -D warnings"),
        "{steps:?}"
    );
    // A sequence at the key's own indentation belongs to it.
    assert_eq!(s[14].3, "steps:\n    - uses: actions/checkout@v4");
    let out = YamlExtractor.extract(WORKFLOW);
    assert!(!out.has_errors);
    assert!(out
        .tokens
        .iter()
        .any(|t| t.class == TokenClass::Comment && t.text == "# clippy"));
}

#[test]
fn yaml_multi_document_manifest() {
    let s = syms(&YamlExtractor, K8S);
    let n = names(&s);
    assert_eq!(
        n,
        [
            "apiVersion",
            "kind",
            "metadata",
            "name",
            "labels",
            "app.kubernetes.io/name",
            "spec",
            "replicas",
            "template",
            "spec",
            "apiVersion",
            "kind",
            "metadata",
            "name",
            "annotations",
            "spec",
            "ports"
        ]
    );
    // The first document's `spec` ends before `---`.
    assert!(
        s[6].3.ends_with("args: [\"--port\", \"8080\"]"),
        "{:?}",
        s[6]
    );
    // `spec.template.spec` is level 3; `containers` would be 4.
    assert!(s[9].3.starts_with("spec:\n      containers:"), "{:?}", s[9]);
    assert_eq!(s[16].3, "ports:\n  - port: 80\n    targetPort: 8080");
    assert_eq!(s[14].3, "annotations: {team: core, \"tier\": front}");
}

#[test]
fn yaml_compose_fixture() {
    let s = syms(&YamlExtractor, COMPOSE);
    assert_eq!(
        names(&s),
        [
            "services",
            "web",
            "image",
            "ports",
            "environment",
            "depends_on",
            "db",
            "image",
            "volumes",
            "x-defaults",
            "restart",
            "volumes",
            "db-data"
        ]
    );
    assert_eq!(
        find(&s, "x-defaults").3,
        "x-defaults: &defaults\n  restart: always"
    );
}

#[test]
fn yaml_block_scalars_are_not_keys() {
    let src = "run: |\n  key: not a key\n  - nor: this\n\n  # nor a comment\nnext: >-2\n    folded: text\nlast: 1\n";
    let s = syms(&YamlExtractor, src);
    assert_eq!(names(&s), ["run", "next", "last"]);
    assert_eq!(
        find(&s, "run").3,
        "run: |\n  key: not a key\n  - nor: this\n\n  # nor a comment"
    );
    let out = YamlExtractor.extract(src);
    assert!(!out.tokens.iter().any(|t| t.class == TokenClass::Comment));
    // A tab inside a block scalar body is content, not indentation.
    let src = "make: |\n  all:\n  \techo hi\nx: 1\n";
    let out = YamlExtractor.extract(src);
    assert!(!out.has_errors);
    assert_eq!(out.symbols.len(), 2);
}

/// A block scalar after `- ` runs while lines are indented past the dash
/// (review of #432: the `|` column was used, so the body read as keys).
#[test]
fn yaml_block_scalars_in_sequences() {
    for header in ["|", ">-", "&a |", "!tag |", "|2", "&a !t >"] {
        let src = format!("- {header}\n  key: v\n  'quoted\n  \"dq\n  [open\n  {{open\n- x\n");
        let out = YamlExtractor.extract(&src);
        check(&src, &out);
        assert!(!out.has_errors, "{src:?}");
        assert!(out.symbols.is_empty(), "{src:?}: {:?}", out.symbols);
    }
    let src = "args:\n  - |\n    echo: hi\n    'quoted\n  - b\nnext: 1\n";
    let s = syms(&YamlExtractor, src);
    assert_eq!(names(&s), ["args", "next"]);
    assert_eq!(
        find(&s, "args").3,
        "args:\n  - |\n    echo: hi\n    'quoted\n  - b"
    );
    // Nested items, and a key after the item's block scalar.
    let src = "a:\n  - - >-\n      k: v\n      \"x\n    - y\n  - z: |\n      in: body\n    w: 1\n";
    let s = syms(&YamlExtractor, src);
    assert_eq!(names(&s), ["a", "z", "w"]);
    assert_eq!(find(&s, "z").3, "z: |\n      in: body");
}

#[test]
fn yaml_quoted_keys_values_and_flow() {
    let src = "\"on\": push\n'a b': 1\nmsg: \"x: y # no\" # yes\nlist: [a, \"b, c\", {d: e}]\nmulti: \"one\n  two\"\nafter: 1\n";
    let s = syms(&YamlExtractor, src);
    assert_eq!(names(&s), ["on", "a b", "msg", "list", "multi", "after"]);
    assert_eq!(find(&s, "msg").3, "msg: \"x: y # no\"");
    assert_eq!(find(&s, "multi").3, "multi: \"one\n  two\"");
    let out = YamlExtractor.extract(src);
    let comments: Vec<&str> = out
        .tokens
        .iter()
        .filter(|t| t.class == TokenClass::Comment)
        .map(|t| t.text.as_str())
        .collect();
    assert_eq!(comments, ["# yes"]);
}

#[test]
fn yaml_flow_collections_span_lines() {
    let src = "a: [1,\n  b: 2,\n  'c']\nd: {e: [f,\n g]}\nh: 3\n";
    let s = syms(&YamlExtractor, src);
    assert_eq!(names(&s), ["a", "d", "h"]);
    assert_eq!(find(&s, "a").3, "a: [1,\n  b: 2,\n  'c']");
}

#[test]
fn yaml_anchors_aliases_tags_and_merge_keys() {
    let src = "base: &b\n  x: 1\nderived:\n  <<: *b\n  y: !!str 2\ntagged: !custom\n  z: 3\n";
    let s = syms(&YamlExtractor, src);
    assert_eq!(names(&s), ["base", "x", "derived", "y", "tagged", "z"]);
    assert_eq!(find(&s, "derived").3, "derived:\n  <<: *b\n  y: !!str 2");
}

#[test]
fn yaml_comments_and_urls() {
    let src =
        "# top\nurl: http://example.org/a#frag # c\nkey: a#b\n  # indented comment\nother: 1\n";
    let s = syms(&YamlExtractor, src);
    assert_eq!(names(&s), ["url", "key", "other"]);
    assert_eq!(find(&s, "url").3, "url: http://example.org/a#frag");
    assert_eq!(find(&s, "key").3, "key: a#b");
    let out = YamlExtractor.extract(src);
    assert!(!out.tokens.iter().any(|t| t.text.starts_with("//")));
}

#[test]
fn yaml_depth_cap_and_sequences() {
    let src = "- name: play\n  hosts: all\n  tasks:\n    - name: t\n      apt: x\n- name: two\n";
    let s = syms(&YamlExtractor, src);
    // A top-level sequence is level 1, its keys level 2, the tasks' keys 4.
    assert_eq!(names(&s), ["name", "hosts", "tasks", "name"]);
    let src = "a:\n  b:\n    c:\n      d: 1\n";
    assert_eq!(names(&syms(&YamlExtractor, src)), ["a", "b", "c"]);
    let src = "- - a: 1\n    b: 2\n";
    assert_eq!(names(&syms(&YamlExtractor, src)), ["a", "b"]);
}

#[test]
fn yaml_errors_give_tokens_only() {
    for src in [
        "a:\n\tb: 1\n",
        "a: \"open\nb: 1\n",
        "a: 'open\n",
        "a: [1, 2\nb: 3\n",
        "a: [1, 2}\n",
    ] {
        let out = YamlExtractor.extract(src);
        check(src, &out);
        assert!(out.has_errors, "{src:?}");
        assert!(out.symbols.is_empty());
        assert!(!out.tokens.is_empty());
    }
    // Tab-indented comments and blank lines are fine.
    let out = YamlExtractor.extract("a: 1\n\t# c\n\t\nb: 2\n");
    assert!(!out.has_errors);
    assert_eq!(out.symbols.len(), 2);
}

#[test]
fn yaml_bom_crlf_unicode() {
    let src = "\u{feff}clé: valeur\r\nnested:\r\n  ключ: 1\r\n  \u{a0}nbsp: 2\r\n";
    let s = syms(&YamlExtractor, src);
    assert_eq!(names(&s), ["clé", "nested", "ключ", "nbsp"]);
    assert_eq!(find(&s, "clé").3, "clé: valeur");
    assert_eq!(
        find(&s, "nested").3,
        "nested:\r\n  ключ: 1\r\n  \u{a0}nbsp: 2"
    );
    assert_eq!(find(&s, "nbsp").3, "nbsp: 2");
    let out = YamlExtractor.extract(src);
    assert_eq!(out.symbols[0].span.start_col, 1);
    // U+3000, U+2028 and U+0085 are text, not structure.
    let src = "a:\u{3000}b: c\n\u{2028}x: y\n\u{85}z: 1\n";
    check(src, &YamlExtractor.extract(src));
}

#[test]
fn yaml_document_level_block_scalar_and_directives() {
    let src = "%YAML 1.2\n--- |\n  text: here\nkey: still text\n--- \nreal: 1\n";
    let s = syms(&YamlExtractor, src);
    assert_eq!(names(&s), ["real"]);
}

// ---------------------------------------------------------------------------
// JSON
// ---------------------------------------------------------------------------

#[test]
fn json_package_fixture() {
    let s = syms(&JsonExtractor, PACKAGE);
    assert_eq!(
        names(&s),
        [
            "name",
            "version",
            "scripts",
            "build",
            "test",
            "dependencies",
            "@angular/core",
            "rxjs",
            "contributors",
            "name",
            "email",
            "private"
        ]
    );
    assert_eq!(find(&s, "name").3, "\"name\": \"conduit\"");
    assert!(find(&s, "scripts")
        .3
        .ends_with("\"ng test --watch=false\"\n  }"));
    // The JSON tokens are the default tokenizer's, unchanged.
    let out = JsonExtractor.extract(PACKAGE);
    assert_eq!(out.tokens, graph_core::tokenizer::tokenize(PACKAGE));
}

#[test]
fn json_with_comments_and_trailing_commas() {
    let s = syms(&JsonExtractor, TSCONFIG);
    assert_eq!(
        names(&s),
        [
            "compilerOptions",
            "target",
            "paths",
            "@app/*",
            "strict",
            "include"
        ]
    );
    assert_eq!(find(&s, "strict").3, "\"strict\": true");
}

#[test]
fn json_depth_cap_and_arrays() {
    let src = r#"{"a": {"b": {"c": {"d": 1}}}, "l": [{"x": 1}, [{"y": 2}]]}"#;
    let s = syms(&JsonExtractor, src);
    // `l` is level 1, its array level 2, `x` level 3; `y` would be 4.
    assert_eq!(names(&s), ["a", "b", "c", "l", "x"]);
    let s = syms(&JsonExtractor, r#"[{"k": 1}, {"k": {"m": {"n": 0}}}]"#);
    assert_eq!(names(&s), ["k", "k", "m"]);
}

#[test]
fn json_errors_give_tokens_only() {
    for src in [
        "{\"a\": 1",
        "{\"a\": [1}",
        "{\"a\": \"open}",
        "{\"a\": \"x\ny\"}",
        "{/* open",
    ] {
        let out = JsonExtractor.extract(src);
        check(src, &out);
        assert!(out.has_errors, "{src:?}");
    }
}

/// A string ending in an escaped quote is unterminated (mutation test of
/// `closed`).
#[test]
fn json_escaped_closing_quote_is_an_error() {
    let src = "{\"a\": 1}\n\"x\\\"";
    let out = JsonExtractor.extract(src);
    check(src, &out);
    assert!(out.has_errors);
    assert!(out.symbols.is_empty());
    assert!(!JsonExtractor.extract("{\"a\": \"x\\\\\"}").has_errors);
}

#[test]
fn json5_bare_keys_and_single_quotes() {
    let src = "// c\n{name: 'x', 'quoted': {inner: 1,}, list: [1, 2,],}\n";
    let s = syms(&Json5Extractor, src);
    assert_eq!(names(&s), ["name", "quoted", "inner", "list"]);
    assert_eq!(find(&s, "quoted").3, "'quoted': {inner: 1,}");
}

#[test]
fn json_unicode_keys() {
    let src = "\u{feff}{\r\n  \"clé\": 1,\r\n  \"a\\\"b\": {\"\u{3000}x\": 2}\r\n}";
    let s = syms(&JsonExtractor, src);
    assert_eq!(names(&s), ["clé", "a\\\"b", "x"]);
}

// ---------------------------------------------------------------------------
// TOML
// ---------------------------------------------------------------------------

#[test]
fn toml_cargo_fixture() {
    let s = syms(&TomlExtractor, CARGO);
    let got: Vec<(&str, &str)> = s.iter().map(|x| (x.0.as_str(), x.2.as_str())).collect();
    assert_eq!(
        got,
        [
            ("package", "table"),
            ("name", "key"),
            ("version", "key"),
            ("edition", "key"),
            ("description", "key"),
            ("dependencies", "table"),
            ("serde", "key"),
            ("serde-json", "key"),
            ("toml.workspace", "key"),
            ("dev-dependencies", "table"),
            ("proptest", "key"),
            ("bin", "array_table"),
            ("name", "key"),
            ("path", "key"),
            ("features", "table"),
            ("default", "key"),
        ]
    );
    assert_eq!(
        find(&s, "description").3,
        "description = \"\"\"\nA graph database\nfor source code.\"\"\""
    );
    assert_eq!(find(&s, "proptest").3, "proptest = \"1\"");
    assert!(find(&s, "dev-dependencies").3.ends_with("proptest = \"1\""));
    assert_eq!(
        find(&s, "default").3,
        "default = [\n    \"lang-rust\",\n    \"lang-yaml\",\n]"
    );
    assert_eq!(s[0].1, SymbolKind::Module);
    assert_eq!(s[1].1, SymbolKind::Variable);
}

#[test]
fn toml_pyproject_fixture() {
    let s = syms(&TomlExtractor, PYPROJECT);
    assert_eq!(
        names(&s),
        [
            "build-system",
            "requires",
            "build-backend",
            "project",
            "name",
            "dependencies",
            "project.scripts",
            "example-cli",
            "tool.ruff.lint",
            "select",
            "quoted key"
        ]
    );
}

/// An escaped quote inside `"""` does not close it (mutation test of
/// `multi_line_end`).
#[test]
fn toml_multi_line_string_escapes() {
    let src = "k = \"\"\"x\\\"\"\"\ny = 1\n\"\"\"\n";
    let out = TomlExtractor.extract(src);
    check(src, &out);
    assert!(!out.has_errors);
    assert_eq!(names(&syms(&TomlExtractor, src)), ["k"]);
}

#[test]
fn toml_strings_comments_and_errors() {
    let src = "a = '''x\n[not] = 1\n'''\nb = \"# not a comment\" # yes\n[t] # c\nc = 1\n";
    let s = syms(&TomlExtractor, src);
    assert_eq!(names(&s), ["a", "b", "t", "c"]);
    assert_eq!(find(&s, "t").3, "[t] # c\nc = 1");
    for src in ["a = \"open\n", "a = '''open\n", "a = [1,\n", "[t\n"] {
        let out = TomlExtractor.extract(src);
        check(src, &out);
        assert!(out.has_errors, "{src:?}");
    }
    let src = "\u{feff}[clé]\r\n\u{a0}ключ = \"v\"\r\n";
    assert_eq!(names(&syms(&TomlExtractor, src)), ["clé", "ключ"]);
}

// ---------------------------------------------------------------------------
// INI
// ---------------------------------------------------------------------------

#[test]
fn ini_fixture() {
    let s = syms(&IniExtractor, APP_INI);
    let got: Vec<(&str, &str)> = s.iter().map(|x| (x.0.as_str(), x.2.as_str())).collect();
    assert_eq!(
        got,
        [
            ("top", "key"),
            ("server", "section"),
            ("host", "key"),
            ("port", "key"),
            ("url", "key"),
            ("client \"main\"", "section"),
            ("retry", "key"),
            ("timeout", "key"),
        ]
    );
    assert_eq!(
        find(&s, "server").3,
        "[server]\nhost = example.org\nport: 8080\nurl = http://example.org/a;b # not a comment"
    );
    assert_eq!(
        find(&s, "url").3,
        "url = http://example.org/a;b # not a comment"
    );
    let out = IniExtractor.extract(APP_INI);
    assert_eq!(out.tokens[0].class, TokenClass::Comment);
}

#[test]
fn ini_setup_cfg_continuations() {
    let s = syms(&IniExtractor, SETUP_CFG);
    assert_eq!(
        names(&s),
        [
            "metadata",
            "name",
            "version",
            "options",
            "packages",
            "install_requires",
            "flake8",
            "max-line-length",
            "exclude"
        ]
    );
    assert_eq!(
        find(&s, "install_requires").3,
        "install_requires =\n    requests>=2\n    click\n    foo = bar"
    );
    assert!(find(&s, "options").3.ends_with("foo = bar"));
}

/// `.cfg` files that are not INI (HAProxy, OpenOCD Tcl, game consoles)
/// give no keys from `host:port` words or code.
#[test]
fn ini_non_ini_cfg_shapes() {
    let src = "global\n    maxconn 256\nfrontend http\n    bind *:80\n    server s1 web1.example:8000 check\n\
               if { $_ENDIAN == \"big\" } {\n   set _CPUTAPID 0x3ba00477\n}\n\
               connect play.example:27015\nbind \"w\" \"+forward\"\nalias x \"say a=b\"\n";
    assert!(syms(&IniExtractor, src).is_empty());
    // Still keys: `key:value` with a blank, and a trailing `:`.
    let s = syms(&IniExtractor, "a: 1\nb:\nc:d\nurl = http://x:80\n");
    assert_eq!(names(&s), ["a", "b", "url"]);
}

/// QA of #432 on haproxy and openocd: indented directives before any
/// header, `[cmd ...] code` lines and multi-word or code-like keys are not
/// symbols; git-style indented keys under a header still are.
#[test]
fn ini_haproxy_and_tcl_cfg_give_no_symbols() {
    let haproxy = "listen p\n    bind :8000\n    server s1 127.0.0.1:8001 weight=10\n    \
                   capture cookie toto len=10\n    http-request add-header\tX-request mode=1\n    \
                   redirect location / code 302 clear-cookie SEEN=\n    tcp-check connect addr 0.0.0.1 port=1\n";
    assert!(syms(&IniExtractor, haproxy).is_empty());
    let tcl = "[target current] configure -event x {\n  if {[info exists A]\n    && [info exists B] } { set y = 1 }\n}\n\
               [info exists CORELIST_S1] = 1\n[[target current] cget -x]\n";
    assert!(
        syms(&IniExtractor, tcl).is_empty(),
        "{:?}",
        syms(&IniExtractor, tcl)
    );
    // Legitimate shapes survive.
    let git = "[core]\n\tbare = false\n[remote \"origin\"]\n\turl = https://example.org/r.git\n";
    assert_eq!(
        names(&syms(&IniExtractor, git)),
        ["core", "bare", "remote \"origin\"", "url"]
    );
    let s = syms(
        &IniExtractor,
        "[a] ; c\nSome Key = 1\nthree word key = 2\nk\t= tab before\n",
    );
    assert_eq!(names(&s), ["a", "Some Key", "k"]);
    // A header followed by code is not a header.
    assert!(syms(&IniExtractor, "[x] y\n").is_empty());
}

/// Each INI rule on its own (mutation tests): one-word keys rejected only
/// by their characters, a `[` inside a header, an indented key before any
/// header.
#[test]
fn ini_rules_each_reject() {
    for key in [
        "a/b", "a:b", "a&b", "x$y", "a[b", "a]b", "a(b", "a*b", "a<b", "a\"b", "a;b",
    ] {
        let src = format!("[s]\n{key} = 1\nok = 2\n");
        assert_eq!(names(&syms(&IniExtractor, &src)), ["s", "ok"], "{key}");
    }
    assert!(syms(&IniExtractor, "[a[b]\n").is_empty());
    assert_eq!(names(&syms(&IniExtractor, "[a[b]\nk = 1\n")), ["k"]);
    assert!(syms(&IniExtractor, "    k = v\n").is_empty());
    assert_eq!(names(&syms(&IniExtractor, "[s]\n    k = v\n")), ["s", "k"]);
}

#[test]
fn ini_odd_input_degrades() {
    for src in [
        "",
        "[",
        "[]",
        "=",
        "[a\nb = ",
        "x =",
        "\u{a0}= 1",
        " [x]",
        "\u{feff}",
    ] {
        let out = IniExtractor.extract(src);
        check(src, &out);
        assert!(!out.has_errors);
    }
    let src = "\u{feff}[s]\r\nk\u{3000}= v\r\n";
    assert_eq!(names(&syms(&IniExtractor, src)), ["s", "k"]);
}

// ---------------------------------------------------------------------------
// Shared: caps, linearity, metadata, properties
// ---------------------------------------------------------------------------

#[test]
fn symbol_cap_per_file() {
    // A 6,000-key flat file stops at MAX_SYMBOLS (5,000).
    let yaml: String = (0..6_000).map(|i| format!("k{i}: v\n")).collect();
    let json = format!(
        "{{{}}}",
        (0..6_000)
            .map(|i| format!("\"k{i}\": 1"))
            .collect::<Vec<_>>()
            .join(",")
    );
    let toml: String = (0..6_000).map(|i| format!("k{i} = 1\n")).collect();
    let ini: String = (0..6_000).map(|i| format!("k{i} = 1\n")).collect();
    for (ex, src) in [
        (&YamlExtractor as &dyn Extractor, &yaml),
        (&JsonExtractor, &json),
        (&TomlExtractor, &toml),
        (&IniExtractor, &ini),
    ] {
        let out = ex.extract(src);
        assert_eq!(out.symbols.len(), MAX_SYMBOLS, "{}", ex.language());
        assert!(out.tokens.len() > MAX_SYMBOLS * 2);
    }
}

/// Levels 1 and 2 are kept up to MAX_SYMBOLS; level 3 only while the file
/// has fewer than MAX_DEEP_SYMBOLS symbols, in document order.
#[test]
fn depth_aware_caps() {
    assert_eq!(MAX_SYMBOLS, 5_000);
    assert_eq!(MAX_DEEP_SYMBOLS, 2_000);
    // 3,000 top-level keys: all kept (more than MAX_DEEP_SYMBOLS).
    let flat: String = (0..3_000).map(|i| format!("k{i}: v\n")).collect();
    assert_eq!(YamlExtractor.extract(&flat).symbols.len(), 3_000);
    // 100 top-level keys, each with one level-2 key holding 100 level-3
    // keys: every level 1 and 2 key is kept, level 3 stops at the budget.
    let mut yaml = String::new();
    let mut json = Vec::new();
    for i in 0..100 {
        yaml.push_str(&format!("t{i}:\n  m:\n"));
        let mut inner = Vec::new();
        for j in 0..100 {
            yaml.push_str(&format!("    d{j}: 1\n"));
            inner.push(format!("\"d{j}\": 1"));
        }
        json.push(format!("\"t{i}\": {{\"m\": {{{}}}}}", inner.join(", ")));
    }
    let json = format!("{{{}}}", json.join(", "));
    for (ex, src) in [
        (&YamlExtractor as &dyn Extractor, &yaml),
        (&JsonExtractor, &json),
    ] {
        let out = ex.extract(src);
        check(src, &out);
        let shallow = out
            .symbols
            .iter()
            .filter(|s| !s.name.starts_with('d'))
            .count();
        assert_eq!(shallow, 200, "{}", ex.language());
        let deep: Vec<&SymbolDecl> = out
            .symbols
            .iter()
            .filter(|s| s.name.starts_with('d'))
            .collect();
        assert!(
            !deep.is_empty() && deep.len() < 2_000,
            "{}: {}",
            ex.language(),
            deep.len()
        );
        // The budget ends level 3 for good: no deep key after the last one.
        let last_deep = deep.last().unwrap().span.start;
        let count_before = out
            .symbols
            .iter()
            .filter(|s| s.span.start <= last_deep)
            .count();
        assert_eq!(count_before, MAX_DEEP_SYMBOLS, "{}", ex.language());
        assert!(out.symbols.iter().any(|s| s.name == "t99"));
        // Deterministic.
        assert_eq!(ex.extract(src).symbols, out.symbols);
    }
}

#[test]
fn long_names_are_capped() {
    let key = "k".repeat(1000);
    for (ex, src) in [
        (&YamlExtractor as &dyn Extractor, format!("{key}: 1\n")),
        (&JsonExtractor, format!("{{\"{key}\": 1}}")),
        (&TomlExtractor, format!("{key} = 1\n")),
        (&IniExtractor, format!("[{key}]\n")),
    ] {
        let s = syms(ex, &src);
        assert_eq!(s[0].0.chars().count(), MAX_NAME_CHARS, "{}", ex.language());
    }
}

/// Pathological shapes stay linear: >= 1 MB each, well under 5 s.
#[test]
fn pathological_inputs_are_linear() {
    let shapes = [
        "\"", "'", "[", "{", ":", "- ", "-", "? ", "a: ", "a:", "\"a", "'a", "[\"", "{a: [", "#",
        "|", ">", "&a ", "*a ", "!t ", "\t", " ", "\n", "a\n ", "- a: [\n", "a = \"", "a = '''",
        "\"\"\"", "'''", "[[", "]]", "=", ";", "[a]\n", "a = [\n", "/*", "\\", "{\"a\":",
        "{\"a\":[", "\"a\":1,", "key:\n  ",
    ];
    for shape in shapes {
        let src = shape.repeat(1_048_576 / shape.len() + 1);
        for ex in extractors() {
            let t = std::time::Instant::now();
            let out = ex.extract(&src);
            let took = t.elapsed();
            if took > std::time::Duration::from_secs(1) {
                eprintln!("{} on {shape:?}: {took:?}", ex.language());
            }
            assert!(
                took < std::time::Duration::from_secs(5),
                "{} on {shape:?}: {took:?}",
                ex.language()
            );
            assert!(out.symbols.len() <= MAX_SYMBOLS);
        }
    }
    // Deep nesting by indentation and in flow collections.
    let deep: String = (0..1500)
        .map(|i| format!("{}k: \n", " ".repeat(i)))
        .collect();
    let flow = format!("a: {}{}\n", "[{a: ".repeat(100_000), "}]".repeat(100_000));
    let json = format!("{}1{}", "{\"a\":".repeat(200_000), "}".repeat(200_000));
    for (ex, src) in [
        (&YamlExtractor as &dyn Extractor, deep),
        (&YamlExtractor, flow),
        (&JsonExtractor, json),
    ] {
        let t = std::time::Instant::now();
        let out = ex.extract(&src);
        assert!(t.elapsed() < std::time::Duration::from_secs(5));
        assert!(out.symbols.len() <= MAX_DEPTH);
    }
}

#[test]
fn metadata() {
    let got: Vec<(String, Vec<String>, String)> = extractors()
        .iter()
        .map(|e| {
            (
                e.language().to_string(),
                e.extensions().iter().map(|x| x.to_string()).collect(),
                e.version(),
            )
        })
        .collect();
    let want = [
        ("yaml", vec!["yaml", "yml"]),
        ("json", vec!["json", "jsonc"]),
        ("json5", vec!["json5"]),
        ("toml", vec!["toml"]),
        ("ini", vec!["ini", "cfg"]),
    ];
    for ((lang, exts, version), (wl, we)) in got.iter().zip(want) {
        assert_eq!(lang, wl);
        assert_eq!(exts, &we);
        assert!(
            version.starts_with(&if wl == "ini" {
                "ini-config-1+tok".to_string()
            } else {
                format!("{wl}-scan-1+tok")
            }),
            "{version}"
        );
    }
}

#[test]
fn fixtures_have_no_errors() {
    for (ex, src) in [
        (&YamlExtractor as &dyn Extractor, WORKFLOW),
        (&YamlExtractor, K8S),
        (&YamlExtractor, COMPOSE),
        (&JsonExtractor, PACKAGE),
        (&JsonExtractor, TSCONFIG),
        (&TomlExtractor, CARGO),
        (&TomlExtractor, PYPROJECT),
        (&IniExtractor, SETUP_CFG),
        (&IniExtractor, APP_INI),
    ] {
        let out = ex.extract(src);
        check(src, &out);
        assert!(!out.has_errors, "{}", ex.language());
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

    /// Any input, every format: exact token and symbol spans, nested
    /// symbols, no token leaving a symbol, no panic.
    #[test]
    fn spans_match_source(src in "[a-z0-9:\\-?#&*!|>{}\\[\\],\"'=;.@%`/\\\\\n\r \té\u{feff}\u{a0}\u{3000}\u{2028}\u{85}]{0,200}") {
        for ex in extractors() {
            check(&src, &ex.extract(&src));
        }
    }

    /// Line-shaped soup of structural pieces.
    #[test]
    fn structured_lines(lines in proptest::collection::vec(
        (0usize..6, "(- |\\? |: |[a-zé]{1,3}: |\"[a-z]\": |'[a-z]': |\\[[a-z]\\]|\\[\\[[a-z]\\]\\]|[a-z]{1,3} = |; |# |--- |\\.\\.\\. |\\|-|>|\\{|\\}|\\[|\\]|\"\"\"|'''|&a |!!str |\u{a0}|\u{3000}|\u{feff}|\t|é|\"|'|,)*"),
        0..30,
    )) {
        let src: String = lines
            .iter()
            .map(|(ind, body)| format!("{}{body}\n", " ".repeat(*ind)))
            .collect();
        for ex in extractors() {
            check(&src, &ex.extract(&src));
        }
    }

    /// Fixtures with random noise inserted keep exact spans.
    #[test]
    fn fixture_mutations(at in 0usize..1200, noise in "[\"'{}\\[\\]:#\\-|>=;\t\n\r\u{feff}\u{a0}é]{0,4}") {
        for (ex, fixture) in [
            (&YamlExtractor as &dyn Extractor, WORKFLOW),
            (&YamlExtractor, K8S),
            (&JsonExtractor, TSCONFIG),
            (&TomlExtractor, CARGO),
            (&IniExtractor, SETUP_CFG),
        ] {
            let mut src = fixture.to_string();
            let mut at = at.min(src.len());
            while !src.is_char_boundary(at) { at -= 1; }
            src.insert_str(at, &noise);
            check(&src, &ex.extract(&src));
        }
    }
}
