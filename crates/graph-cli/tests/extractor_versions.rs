//! Pins the extractor versions bumped by PR #150 (#72, #127, #145): their
//! token or symbol output changed, so indexed files must be re-extracted.
//! `+kw1` (#143): reserved words are classed `keyword`. `+deep1` (#463):
//! symbols nest to a limit (for Rust, #245: see its entry). JavaScript's
//! `scan-2` reads Flow (#470), shell's `scan-3` backslash escapes (#471)
//! and its `scan-4` quotes, heredocs and commands by the shell's rules (#473).
//! JavaScript's `scan-3` and TypeScript's `scan-6` read nested template
//! literals (#472) and fix overlapping symbols (#475, #476).

/// Whether every `lang-*` feature is on: all extractors are registered.
fn full_build() -> bool {
    let all = include_str!("../src/lib.rs")
        .matches("v.push(Box::new(")
        .count();
    let shipped = graph_cli::shipped_extractors().len();
    assert!(all >= shipped);
    all == shipped
}

#[test]
fn bumped_extractor_versions_are_pinned() {
    let extractors = graph_cli::shipped_extractors();
    for (lang, prefix) in [
        ("aspx", "aspx-scan-2+kw1+cb1+em1+deep1+tok"),
        ("cobol", "cobol-scan-1+kw1+dw4+deep1+tok"),
        ("asm", "asm-scan-1+kw2+cmt2+deep1+tok"),
        ("typescript", "typescript-scan-8+kw1+em1+deep1+tok"),
        ("python", "python-scan-2+kw1+deep1+tok"),
        ("csharp", "csharp-scan-1+kw1+em1+tok"),
        ("javascript", "javascript-scan-5+kw1+deep1+tok"),
        ("java", "java-scan-1+kw1+em1+tok"),
        ("go", "go-scan-2+kw1+tok"),
        ("c", "c-scan-1+kw1+em1+tok"),
        ("cpp", "cpp-scan-1+kw1+em1+tok"),
        ("scala", "scala-scan-1+kw1+tok"),
        ("haskell", "haskell-scan-1+kw1+tok"),
        ("fsharp", "fsharp-scan-1+kw1+tok"),
        ("gdscript", "gdscript-scan-2+kw1+tok"),
        ("r", "r-scan-2+kw1+deep1+tok"),
        ("sql", "sql-scan-2+kw1+tok"),
        ("shell", "shell-scan-4+kw1+deep1+tok"),
        ("elixir", "elixir-scan-1+kw1+tok"),
        ("rpg", "rpg-scan-2+kw1+tok"),
        // #411: Terraform and HCL symbols.
        ("tf", "hcl-tf-scan-1+tok"),
        ("hcl", "hcl-scan-1+tok"),
        // #429: Markdown, reStructuredText, AsciiDoc, CSS and SCSS symbols.
        ("md", "md-scan-1+tok"),
        ("rst", "rst-scan-1+tok"),
        ("adoc", "adoc-scan-1+tok"),
        ("css", "css-scan-1+tok"),
        ("scss", "scss-scan-1+tok"),
        // #432: YAML, JSON, JSON5, TOML and INI symbols.
        ("yaml", "yaml-scan-1+tok"),
        ("json", "json-scan-1+tok"),
        ("json5", "json5-scan-1+tok"),
        ("toml", "toml-scan-1+tok"),
        ("ini", "ini-config-1+tok"),
        // #435: XML, Dockerfile and Makefile symbols.
        ("xml", "xml-scan-1+tok"),
        ("dockerfile", "dockerfile-scan-1+tok"),
        ("make", "make-scan-1+tok"),
        // #438: Protobuf and GraphQL symbols.
        ("proto", "proto-scan-1+tok"),
        ("graphql", "graphql-scan-1+tok"),
        // #440: Kotlin, Swift and Dart symbols.
        ("kotlin", "kotlin-scan-1+tok"),
        ("swift", "swift-scan-1+tok"),
        ("dart", "dart-scan-1+tok"),
        // #446: Ruby, Lua and Perl symbols.
        ("ruby", "ruby-scan-1+tok"),
        ("lua", "lua-scan-1+tok"),
        ("perl", "perl-scan-1+tok"),
        // #447: PHP, Groovy / Gradle and PowerShell symbols.
        ("php", "php-scan-1+tok"),
        ("groovy", "groovy-scan-1+tok"),
        ("gradle", "gradle-scan-1+tok"),
        ("powershell", "powershell-scan-1+tok"),
        // #449: Razor, Visual Basic and Objective-C symbols.
        ("html", "html-scan-1+deep1+tok"),
        ("razor", "razor-scan-1+deep1+tok"),
        ("vb", "vb-scan-1+tok"),
        ("objc", "objc-scan-1+tok"),
        // #456: Zig (and ZON), Nim and Julia symbols.
        ("zig", "zig-scan-1+tok"),
        ("zon", "zon-scan-1+tok"),
        ("nim", "nim-scan-1+tok"),
        ("julia", "julia-scan-1+deep1+tok"),
        // #461: Erlang, Clojure (and EDN) and OCaml symbols.
        ("erlang", "erlang-scan-1+tok"),
        ("clojure", "clojure-scan-1+tok"),
        ("edn", "edn-scan-1+tok"),
        ("ocaml", "ocaml-scan-1+tok"),
        // `+deep1` (#245): Rust nested too deep for `syn` is tokens only.
        ("rust", "rust-syn-2+kw1+deep1+em1+sb1+tok"),
    ] {
        let Some(e) = extractors.iter().find(|e| e.language() == lang) else {
            assert!(!full_build(), "no {lang} extractor");
            continue;
        };
        assert!(e.version().starts_with(prefix), "{lang}: {}", e.version());
    }
}

/// `EXT_LANG` in `scripts/fetch-bench-corpus.py` counts the benchmark
/// corpus by language: it lists what the extractors claim, once each. A build
/// without some `lang-*` features claims less, so only a full one can tell
/// that the table lists too much.
#[test]
fn bench_corpus_table_lists_the_claimed_extensions() {
    let script = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../scripts/fetch-bench-corpus.py"
    );
    let text = std::fs::read_to_string(script).unwrap();
    let table = text.split("EXT_LANG = {").nth(1).unwrap();
    let table = table.split("\n}").next().unwrap();
    let mut listed: Vec<&str> = table
        .split('"')
        .filter_map(|s| s.strip_prefix('.'))
        .collect();
    let extractors = graph_cli::shipped_extractors();
    let mut claimed: Vec<&str> = extractors
        .iter()
        .flat_map(|e| e.extensions().iter().copied())
        // Rust claims none: `rs` is in graph-core's own table.
        .chain(["rs"])
        .collect();
    listed.sort_unstable();
    claimed.sort_unstable();
    if full_build() {
        assert_eq!(listed, claimed);
    }
    for ext in &claimed {
        let n = listed.iter().filter(|l| l == &ext).count();
        assert_eq!(n, 1, "{ext}");
    }
}
