use super::*;
use graph_core::{SymbolKind, TokenClass};
use proptest::prelude::*;

/// (name, kind, lang_kind, source text of the span)
type Sym = (String, SymbolKind, String, String);

const DOCKERFILE: &str = include_str!("../tests/fixtures/Dockerfile");
const MAKEFILE: &str = include_str!("../tests/fixtures/Makefile");

fn extractors() -> Vec<Box<dyn Extractor>> {
    vec![Box::new(DockerfileExtractor), Box::new(MakeExtractor)]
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

fn docker(src: &str) -> Vec<Sym> {
    syms(&DockerfileExtractor, src)
}

fn make(src: &str) -> Vec<Sym> {
    syms(&MakeExtractor, src)
}

fn names(s: &[Sym]) -> Vec<&str> {
    s.iter().map(|x| x.0.as_str()).collect()
}

fn find<'a>(s: &'a [Sym], name: &str) -> &'a Sym {
    s.iter()
        .find(|x| x.0 == name)
        .unwrap_or_else(|| panic!("{name} not in {:?}", names(s)))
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
/// crossing a symbol boundary. Linear-ish, so large inputs can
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
    assert!(!ex.has_errors);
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
            DOCKERFILE_LANG_KINDS.contains(&lk) || MAKE_LANG_KINDS.contains(&lk),
            "lang_kind {lk:?}"
        );
        assert_eq!(s.name.trim(), s.name);
        assert!(
            !crosses(sp.start) && !crosses(sp.end),
            "a token crosses {s:?} in {src:?}"
        );
        let _ = d;
    }
}

// ---------------------------------------------------------------------------
// Dockerfile
// ---------------------------------------------------------------------------

#[test]
fn dockerfile_fixture() {
    let s = docker(DOCKERFILE);
    let got: Vec<(&str, SymbolKind, &str)> = s
        .iter()
        .map(|x| (x.0.as_str(), x.1, x.2.as_str()))
        .collect();
    use SymbolKind::*;
    assert_eq!(
        got,
        [
            ("GO_VERSION", Variable, "arg"),
            ("BASE", Variable, "arg"),
            ("build", Module, "stage"),
            ("TARGETOS", Variable, "arg"),
            ("TARGETARCH", Variable, "arg"),
            ("CGO_ENABLED", Variable, "env"),
            ("GOFLAGS", Variable, "env"),
            ("${BASE}:3.19", Module, "stage"),
            ("org.opencontainers.image.source", Variable, "label"),
            ("com.example.vendor", Variable, "label"),
            ("version", Variable, "label"),
            ("PATH", Variable, "env"),
        ]
    );
    assert_eq!(find(&s, "GO_VERSION").3, "GO_VERSION=1.22");
    assert_eq!(find(&s, "GOFLAGS").3, "GOFLAGS=\"-trimpath -mod=readonly\"");
    assert_eq!(find(&s, "PATH").3, "PATH /usr/local/bin:$PATH");
    assert_eq!(
        find(&s, "com.example.vendor").3,
        "\"com.example.vendor\"=\"ACME Inc\""
    );
    // The build stage runs from its FROM through the heredoc's end, not
    // into the next stage; the heredoc's `FROM` line is not a stage.
    let build = &find(&s, "build").3;
    assert!(build.starts_with("FROM --platform"), "{build}");
    assert!(build.ends_with("./cmd/app\nEOF"), "{build}");
    assert!(!names(&s).contains(&"not-a-stage"));
    assert!(find(&s, "${BASE}:3.19").3.ends_with("\"8080\"]"));
    // Instruction words are keywords; a comment line in a continuation is
    // one comment token.
    let out = DockerfileExtractor.extract(DOCKERFILE);
    let kw: Vec<&str> = out
        .tokens
        .iter()
        .filter(|t| t.class == TokenClass::Keyword)
        .map(|t| t.text.as_str())
        .collect();
    assert_eq!(&kw[..4], ["ARG", "ARG", "FROM", "ARG"]);
    assert!(!kw.contains(&"set"));
    assert!(out
        .tokens
        .iter()
        .any(|t| t.class == TokenClass::Comment && t.text == "# download modules first"));
}

#[test]
fn dockerfile_stage_names_and_flags() {
    let s =
        docker("from ubuntu:22.04\nFROM --platform=linux/amd64 node:20 as web\nFROM scratch AS\n");
    assert_eq!(names(&s), ["ubuntu:22.04", "web", "scratch"]);
    assert_eq!(s[0].3, "from ubuntu:22.04");
    assert_eq!(s[1].3, "FROM --platform=linux/amd64 node:20 as web");
    // A FROM with nothing after it is no stage, and ends the one before.
    let s = docker("FROM a\nRUN x\nFROM\nRUN y\n");
    assert_eq!(names(&s), ["a"]);
    assert_eq!(s[0].3, "FROM a\nRUN x");
}

#[test]
fn dockerfile_arg_env_label_forms() {
    let s = docker("ARG A B=2 C=\"x y\"\nENV D=1 E=\"a b\" F\nENV G h i j\nLABEL k=v \"q r\"=s\n");
    assert_eq!(names(&s), ["A", "B", "C", "D", "E", "G", "k", "q r"]);
    assert_eq!(find(&s, "C").3, "C=\"x y\"");
    assert_eq!(find(&s, "G").3, "G h i j");
    assert_eq!(find(&s, "q r").3, "\"q r\"=s");
    // Global ARGs are level 1, stage ARGs nest in their stage.
    let s = docker("ARG V=1\nFROM a\nARG V\n");
    assert_eq!(names(&s), ["V", "a", "V"]);
    assert!(s[1].3.contains("ARG V") && !s[1].3.contains("V=1"));
}

#[test]
fn dockerfile_escape_directive_and_continuations() {
    let src = "# escape=`\nFROM mcr.microsoft.com/windows AS win\nENV A=1 `\n    B=2\nRUN dir c:\\ \nENV C=3\n";
    let s = docker(src);
    assert_eq!(names(&s), ["win", "A", "B", "C"]);
    // After the first instruction, `# escape=` is a comment: `\` still
    // continues the RUN line, so `ARG X` is part of it.
    let s = docker("FROM a\n# escape=`\nRUN dir c:\\\nARG X\n");
    assert_eq!(names(&s), ["a"]);
    // A blank line ends the directive section.
    let s = docker("\n# escape=`\nRUN dir c:\\\nARG X\n");
    assert!(s.is_empty());
    // Default `\`: comment and blank lines inside a continuation.
    let s = docker("ENV A=1 \\\n# note\n\n    B=2\nENV C=3\n");
    assert_eq!(names(&s), ["A", "B", "C"]);
    // An unknown directive is a comment and ends the directives.
    let s = docker("# foo=bar\n# escape=`\nRUN dir c:\\\nARG X\n");
    assert!(s.is_empty());
    // `syntax` and `check` directives keep the section open.
    let s = docker("# syntax=x\n# check=y\n# escape=`\nRUN dir c:\\\nARG X\n");
    assert_eq!(names(&s), ["X"]);
}

#[test]
fn dockerfile_heredocs() {
    let src = "FROM a\nCOPY <<one <<-\"two\" /dst/\nARG X\none\n\t\ttwo\nARG Y\n";
    let s = docker(src);
    assert_eq!(names(&s), ["a", "Y"]);
    // `1<<2` and `<<<` are not heredocs.
    let s = docker("FROM a\nRUN echo $((1<<2)) <<< x\nARG Z\n");
    assert_eq!(names(&s), ["a", "Z"]);
    // Only RUN, COPY and ADD take heredocs.
    let s = docker("FROM a\nENV E=<<EOF\nARG Z\n");
    assert_eq!(names(&s), ["a", "E", "Z"]);
    // `<<` inside a quoted word, after other text, or in arithmetic opens
    // nothing: later stages and ENVs are kept (BuildKit's rule).
    let s = docker("FROM a\nRUN echo \"not a heredoc <<EOF here\"\nFROM build\nARG AFTER=1\n");
    assert_eq!(names(&s), ["a", "build", "AFTER"]);
    let s = docker("FROM a\nRUN echo \"$((1<<SHIFT))\" $((1<<2)) a<<b '<<X'\nENV E1=1\nENV E2=2\n");
    assert_eq!(names(&s), ["a", "E1", "E2"]);
    // A file-descriptor prefix and quoted delimiters still open heredocs.
    let s = docker("FROM a\nRUN 3<<-'A' <<B cat\n\tA\nENV NO=1\nB\nENV YES=1\n");
    assert_eq!(names(&s), ["a", "YES"]);
    let s = docker("FROM a\nRUN cat 3<<A\nENV NO=1\nA\nENV YES=1\n");
    assert_eq!(names(&s), ["a", "YES"]);
    // ONBUILD's instruction takes heredocs too; its body is not scanned.
    let s = docker("FROM a\nONBUILD RUN <<OB\nENV inonbuild=1\nOB\nENV after=1\n");
    assert_eq!(names(&s), ["a", "after"]);
    // Unterminated: the body runs to the end.
    let s = docker("FROM a\nRUN <<EOF\nARG Z\n");
    assert_eq!(names(&s), ["a"]);
    assert!(s[0].3.ends_with("ARG Z"));
}

#[test]
fn dockerfile_bom_crlf_unicode() {
    let src = "\u{feff}FROM é:1 AS büld\r\nARG Ä=ö\r\n# ç\r\nENV X=\u{a0}y\r";
    let s = docker(src);
    assert_eq!(names(&s), ["büld", "Ä", "X"]);
    assert_eq!(find(&s, "Ä").3, "Ä=ö");
    // A lone `\r` line end is not a line break.
    let s = docker("FROM a\rARG B\n");
    assert_eq!(names(&s), ["a"]);
    // NBSP-led lines are not instructions, and nothing panics.
    let s = docker("\u{a0}FROM a\n\u{3000}ARG B\n\u{2028}\n\u{85}ENV C=1\n");
    assert!(s.is_empty());
}

#[test]
fn dockerfile_look_alikes_give_no_junk() {
    // A shell script, a Makefile and prose named Dockerfile.
    for src in [
        "#!/bin/sh\nset -e\necho FROM here\nexport A=1\n",
        "all:\n\tdocker build .\n",
        "This file explains how to build.\nRun it from the root.\n",
    ] {
        assert!(docker(src).is_empty(), "{src}");
    }
}

// ---------------------------------------------------------------------------
// Makefile
// ---------------------------------------------------------------------------

#[test]
fn makefile_fixture() {
    let s = make(MAKEFILE);
    let got: Vec<(&str, SymbolKind, &str)> = s
        .iter()
        .map(|x| (x.0.as_str(), x.1, x.2.as_str()))
        .collect();
    use SymbolKind::*;
    assert_eq!(
        got,
        [
            ("CC", Variable, "variable"),
            ("CFLAGS", Variable, "variable"),
            ("SRC", Variable, "variable"),
            ("OBJ", Variable, "variable"),
            ("PREFIX", Variable, "variable"),
            ("LDLIBS", Variable, "variable"),
            ("GIT_REV", Variable, "variable"),
            ("all", Function, "rule"),
            ("app", Function, "rule"),
            ("%.o", Function, "pattern_rule"),
            ("EXE", Variable, "variable"),
            ("EXE", Variable, "variable"),
            ("debug", Function, "rule"),
            ("install", Function, "rule"),
            ("HELP_TEXT", Variable, "define"),
            ("clean", Function, "rule"),
            ("$(SRC:.c=.d)", Other, "include"),
            ("local.mk", Other, "include"),
        ]
    );
    assert_eq!(
        find(&s, "CFLAGS").3,
        "CFLAGS := -O2 -Wall \\\n          -Wextra"
    );
    assert_eq!(find(&s, "OBJ").3, "OBJ = $(SRC:.c=.o)");
    assert_eq!(find(&s, "PREFIX").3, "PREFIX ::= /usr/local");
    assert_eq!(find(&s, "all").3, "all: app");
    assert_eq!(
        find(&s, "app").3,
        "app: $(OBJ) | build\n\t$(CC) $(CFLAGS) -o $@ $^ $(LDLIBS)\n\t@echo \"Built: $@\""
    );
    // A `#` in a recipe is shell text, not a make comment.
    assert!(find(&s, "install")
        .3
        .ends_with("$(PREFIX)/bin/app # copy it"));
    assert!(find(&s, "HELP_TEXT").3.ends_with("endef"));
    // The define body is not scanned: `targets:` is no rule.
    assert!(!names(&s).contains(&"targets"));
    let out = MakeExtractor.extract(MAKEFILE);
    let kw: Vec<&str> = out
        .tokens
        .iter()
        .filter(|t| t.class == TokenClass::Keyword)
        .map(|t| t.text.as_str())
        .collect();
    assert_eq!(
        kw,
        ["export", "override", "ifeq", "else", "endif", "define", "endef"]
    );
    assert!(out
        .tokens
        .iter()
        .any(|t| t.class == TokenClass::Comment && t.text == "# Build the example."));
}

#[test]
fn makefile_assignment_operators() {
    let s = make("a = 1\nb := 2\nc ::= 3\nd :::= 4\ne ?= 5\nf += 6\ng != echo 7\nh=8\n");
    assert_eq!(names(&s), ["a", "b", "c", "d", "e", "f", "g", "h"]);
    assert!(s.iter().all(|x| x.1 == SymbolKind::Variable));
    let s = make("export X = 1\nexport Y\nunexport Z\noverride private W := 2\nexport\n");
    assert_eq!(names(&s), ["X", "W"]);
    // Names with blanks are not variables.
    assert!(make("a b = 1\n").is_empty());
}

#[test]
fn makefile_rules_and_targets() {
    let s = make("a b c: d\n\tcmd\n");
    assert_eq!(names(&s), ["a", "b", "c"]);
    // The first target spans the rule, the others just their names.
    assert_eq!(s[0].3, "a b c: d\n\tcmd");
    assert_eq!((s[1].3.as_str(), s[2].3.as_str()), ("b", "c"));
    // Static pattern, double colon, grouped targets, order-only, `;`.
    let s = make("$(OBJS): %.o: %.c\n\tcc\nx:: y\ng1 g2 &: src\nt: | dir ; @echo hi\n");
    assert_eq!(names(&s), ["$(OBJS)", "x", "g1", "g2", "t"]);
    assert_eq!(find(&s, "t").3, "t: | dir ; @echo hi");
    // Special targets are not symbols, but open a rule context.
    let s = make(".PHONY: all\n\techo not a rule: x\n.SUFFIXES:\n.c.o:\n\tcc\n");
    assert_eq!(names(&s), [".c.o"]);
    // Target-specific variables are not rules.
    assert!(make("t: CFLAGS += -g\nt: export V := 1\n").is_empty());
    // A drive letter is part of the target (when more path and a later
    // `:` follow); `a:/tmp/x` is a rule `a`.
    let s = make("C:\\out\\app.exe: main.c\n\tcl main.c\nD:/x/y: z\na:/tmp/x\n");
    assert_eq!(names(&s), ["C:\\out\\app.exe", "D:/x/y", "a"]);
    // `$(...)` nesting carries over continuation lines.
    let s = make("$(addprefix x/,a.o \\\n\tb.o): dep\n\tcc\n");
    assert_eq!(names(&s), ["$(addprefix x/,a.o b.o)"]);
    assert_eq!(s[0].2, "rule");
    // A `%` inside a function call is no pattern rule.
    let s = make("$(patsubst %,%.html,$(PAGES)): t\n%.o: %.c\n");
    assert_eq!(s[0].2, "rule");
    assert_eq!(s[1].2, "pattern_rule");
    // `$(...)` hides colons and equals.
    let s = make("$(call f,a:b) x: y\n${D}/out: in\n");
    assert_eq!(names(&s), ["$(call f,a:b)", "x", "${D}/out"]);
}

#[test]
fn makefile_recipe_context() {
    // A tab-led line outside a rule is a variable, never a rule.
    let s = make("ifeq (a,b)\n\tCC = cl\nendif\n\t@echo \"Building: x\"\n");
    assert_eq!(names(&s), ["CC"]);
    // Blank lines, comments and conditionals keep the recipe going.
    let src = "all:\n\techo 1\n\n# note\nifdef X\n\techo 2\nendif\n\techo 3\nv = 1\n\techo 4\n";
    let s = make(src);
    assert_eq!(names(&s), ["all", "v"]);
    assert_eq!(
        find(&s, "all").3,
        "all:\n\techo 1\n\n# note\nifdef X\n\techo 2\nendif\n\techo 3"
    );
    // A non-recipe line in a conditional opened inside the rule does not end
    // it: the tab-led lines after `endif` are still its recipe.
    let src = "all:\n\techo 1\nifdef X\nV = 1\nendif\n\tFOO=bar cmd\nw = 2\n";
    let s = make(src);
    assert_eq!(names(&s), ["all", "V", "w"]);
    assert_eq!(
        find(&s, "all").3,
        "all:\n\techo 1\nifdef X\nV = 1\nendif\n\tFOO=bar cmd"
    );
    // A new rule in the conditional does end it.
    let s = make("a:\n\techo\nifdef X\nb:\nendif\n\tFOO=1\n");
    assert_eq!(names(&s), ["a", "b"]);
    assert_eq!(find(&s, "a").3, "a:\n\techo");
    // A line at the rule's own depth ends it, as before.
    let s = make("ifdef X\na:\n\techo\nV = 1\n\tW = 2\nendif\n");
    assert_eq!(names(&s), ["a", "V", "W"]);
    // A recipe line continued with `\`, even onto a line without a tab.
    let s = make("all:\n\techo 1 \\\nx: y\nz = 1\n");
    assert_eq!(names(&s), ["all", "z"]);
    // .RECIPEPREFIX.
    let s = make(".RECIPEPREFIX = >\nall:\n>echo x: y\n>a = b\nv := 1\n");
    assert_eq!(names(&s), [".RECIPEPREFIX", "all", "v"]);
    assert_eq!(find(&s, "all").3, "all:\n>echo x: y\n>a = b");
    let s = make(".RECIPEPREFIX :=\nall:\n\techo\n");
    assert_eq!(find(&s, "all").3, "all:\n\techo");
}

#[test]
fn makefile_comments_and_continuations() {
    let s = make("# a: b \\\n  c: d\nx = 1 # c: d\ny = a\\#b\nz: w \\\n  v\n\tcmd\n");
    assert_eq!(names(&s), ["x", "y", "z"]);
    assert_eq!(find(&s, "x").3, "x = 1");
    assert_eq!(find(&s, "y").3, "y = a\\#b");
    assert_eq!(find(&s, "z").3, "z: w \\\n  v\n\tcmd");
    // Multi-line target lists.
    let s = make("a \\\n b: c\n");
    assert_eq!(names(&s), ["a", "b"]);
    // An even number of backslashes is no continuation.
    let s = make("a = x\\\\\nb = y\n");
    assert_eq!(names(&s), ["a", "b"]);
}

#[test]
fn makefile_define_blocks() {
    let s =
        make("define F =\n$(1): x\ndefine G\nendef\nendef\nafter: x\noverride define H\nendef\n");
    assert_eq!(names(&s), ["F", "after", "H"]);
    assert!(find(&s, "F").3.ends_with("endef\nendef"));
    // Unterminated define: runs to the end.
    let s = make("define F\na: b\n");
    assert_eq!(names(&s), ["F"]);
}

#[test]
fn makefile_bom_crlf_unicode() {
    let s = make("\u{feff}ÄB = ö\r\ntärget: x\r\n\tcmd é\r\n");
    assert_eq!(names(&s), ["ÄB", "tärget"]);
    assert_eq!(find(&s, "tärget").3, "tärget: x\r\n\tcmd é");
    let s = make("a = 1\rb: c\r");
    assert_eq!(names(&s), ["a"]);
    let s = make("\u{a0}x = 1\n\u{3000}y: z\n\u{2028}\n\u{85}w = 2\n");
    assert!(s.iter().all(|x| !x.0.is_empty()));
}

#[test]
fn makefile_look_alikes_give_no_junk() {
    // A shell script and prose named like make files: no rules.
    let s = make("#!/bin/sh\nset -e\nfor f in *; do echo \"$f\"; done\n");
    assert!(s.is_empty(), "{s:?}");
    let s = make("Usage: run it.\nNote: see the README.\n");
    // Prose with colons reads as rules (as GNU make would); bounded, no panic.
    assert!(s.len() <= 4);
}

// ---------------------------------------------------------------------------
// Caps, robustness, metadata
// ---------------------------------------------------------------------------

#[test]
fn symbol_caps() {
    let src: String = (0..MAX_SYMBOLS + 50)
        .map(|i| format!("v{i} = 1\n"))
        .collect();
    let s = MakeExtractor.extract(&src);
    check(&src, &s);
    assert_eq!(s.symbols.len(), MAX_SYMBOLS);
    // Dockerfile stages are level 1, their ARGs level 2: both kept to the cap.
    let src: String = (0..3000)
        .map(|i| format!("FROM s{i}\nARG a{i}\n"))
        .collect();
    let s = DockerfileExtractor.extract(&src);
    check(&src, &s);
    assert_eq!(s.symbols.len(), MAX_SYMBOLS);
    assert!(crate::core::within_caps(2, MAX_DEEP_SYMBOLS));
    assert!(!crate::core::within_caps(3, MAX_DEEP_SYMBOLS));
    assert!(!crate::core::within_caps(1, MAX_SYMBOLS));
}

#[test]
fn long_names_are_capped() {
    let long = "é".repeat(MAX_NAME_CHARS + 10);
    for (ex, src) in [
        (
            &DockerfileExtractor as &dyn Extractor,
            format!("ARG {long}\n"),
        ),
        (&MakeExtractor, format!("{long} = 1\n")),
    ] {
        let s = syms(ex, &src);
        assert_eq!(s[0].0.chars().count(), MAX_NAME_CHARS);
    }
}

/// Pathological shapes stay linear: >= 1 MB each, well under 5 s.
#[test]
fn pathological_inputs_are_linear() {
    let shapes = [
        "\"",
        "'",
        "\\",
        "\\\n",
        "`\n",
        "$(",
        "${",
        "(",
        ":",
        "=",
        ":=",
        "#",
        "<<",
        "<<EOF ",
        "<<-\"E\" ",
        "\t",
        " ",
        "\n",
        "\r",
        "a: \\\n",
        "\ta\\\n",
        "define x\n",
        "endef\n",
        "FROM a\n",
        "ARG a=1 ",
        "ENV a ",
        "LABEL \"",
        "RUN <<A\n",
        "a:\n\t",
        "ifeq\n",
        "\u{a0}",
    ];
    for shape in shapes {
        let src = shape.repeat(1_048_576 / shape.len() + 1);
        for ex in extractors() {
            let t = std::time::Instant::now();
            let out = ex.extract(&src);
            let took = t.elapsed();
            assert!(
                took < std::time::Duration::from_secs(5),
                "{} on {shape:?}: {took:?}",
                ex.language()
            );
            assert!(out.symbols.len() <= MAX_SYMBOLS);
        }
    }
    // One 1 MB logical line of pairs, and one with many heredocs.
    let env = format!("ENV {}\n", "a=1 ".repeat(300_000));
    let here = format!("RUN {}\n", "<<E ".repeat(300_000));
    let rule = format!("{}: x\n", "t ".repeat(500_000));
    for (ex, src) in [
        (&DockerfileExtractor as &dyn Extractor, env),
        (&DockerfileExtractor, here),
        (&MakeExtractor, rule),
    ] {
        let t = std::time::Instant::now();
        let out = ex.extract(&src);
        assert!(t.elapsed() < std::time::Duration::from_secs(5));
        assert!(out.symbols.len() <= MAX_SYMBOLS);
    }
}

#[test]
fn metadata() {
    assert_eq!(DockerfileExtractor.language(), "dockerfile");
    assert_eq!(
        DockerfileExtractor.extensions(),
        ["dockerfile", "containerfile"]
    );
    assert!(DockerfileExtractor
        .version()
        .starts_with("dockerfile-scan-1+tok"));
    assert_eq!(MakeExtractor.language(), "make");
    assert_eq!(MakeExtractor.extensions(), ["mk", "mak"]);
    assert!(MakeExtractor.version().starts_with("make-scan-1+tok"));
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
    fn spans_match_source(src in "[a-zA-Z0-9:=?+!$(){}%#@<>\\-|&;.,\"'`\\\\/\n\r \té\u{feff}\u{a0}\u{3000}\u{2028}\u{85}]{0,200}") {
        for ex in extractors() {
            check(&src, &ex.extract(&src));
        }
    }

    /// Line-shaped soup of structural pieces.
    #[test]
    fn structured_lines(lines in proptest::collection::vec(
        "(FROM |from |ARG |ENV |LABEL |RUN |COPY |AS |as |--platform=x |<<EOF|<<-E|EOF|E|\t\tE|# escape=`|# escape=\\\\|`|\\\\|[a-zé]{1,3}=|[a-zé]{1,3}|\"|'|:|::|:=|\\?=|\\+=|!=|=|\\$\\(|\\)|\\$\\{|\\}|%|\\.PHONY|\\.RECIPEPREFIX = >|>|define |endef|ifeq |endif|include |export |\t| |#|;|\u{a0}|\u{3000}|\u{feff}|\u{2028}|\u{85}|é|\r)*",
        0..30,
    )) {
        let src: String = lines.iter().map(|l| format!("{l}\n")).collect();
        for ex in extractors() {
            check(&src, &ex.extract(&src));
        }
    }

    /// Fixtures with random noise inserted keep exact spans.
    #[test]
    fn fixture_mutations(at in 0usize..1200, noise in "[\"'`\\\\:=#$(){}<\\-\t\n\r\u{feff}\u{a0}é]{0,4}") {
        for (ex, fixture) in [
            (&DockerfileExtractor as &dyn Extractor, DOCKERFILE),
            (&MakeExtractor, MAKEFILE),
        ] {
            let mut src = fixture.to_string();
            let mut at = at.min(src.len());
            while !src.is_char_boundary(at) { at -= 1; }
            src.insert_str(at, &noise);
            check(&src, &ex.extract(&src));
        }
    }
}
