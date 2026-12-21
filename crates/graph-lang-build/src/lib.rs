//! Build files: Dockerfile and Makefile. Logical-line scanners, not parsers.
//!
//! | Extractor | language | files |
//! |---|---|---|
//! | [`DockerfileExtractor`] | `dockerfile` | `Dockerfile`, `Containerfile`, `Dockerfile.<x>` / `Containerfile.<x>` (`x` neither in the built-in extension table nor `dockerignore` or a documentation, data or script extension), extensions `dockerfile`, `containerfile` |
//! | [`MakeExtractor`] | `make` | `Makefile`, `makefile`, `GNUmakefile`, extensions `mk`, `mak` |
//!
//! The file names come from `graph_core`'s well-known-name table; the
//! extensions are claimed here. `dockerfile` and `make` are the names those
//! files already had; `.mk`, `.mak` and `.containerfile` files move from
//! `mk`, `mak` and `containerfile` to `make` / `dockerfile`, and
//! `Dockerfile.<x>` / `Containerfile` files from `<x>` / `unknown` to
//! `dockerfile`, on re-index. Not claimed: `Makefile.am`, `Makefile.in`
//! (automake templates) and other `Makefile.<x>` names.
//!
//! | Format | Symbol | `SymbolKind` | `lang_kind` | name |
//! |---|---|---|---|---|
//! | Dockerfile | `FROM image [AS name]` | Module | `stage` | the alias, else the image as written |
//! | Dockerfile | each `ARG name[=default]` | Variable | `arg` | the name |
//! | Dockerfile | each `ENV` key (`K=V ...` or legacy `K V`) | Variable | `env` | the key |
//! | Dockerfile | each `LABEL` key | Variable | `label` | the key without quotes |
//! | Makefile | each target of a rule | Function | `rule`, or `pattern_rule` with a `%` | the target as written |
//! | Makefile | `NAME = value` (`:=`, `::=`, `:::=`, `?=`, `+=`, `!=`; after `export` / `override` / `private`) | Variable | `variable` | the name |
//! | Makefile | `define NAME` ... `endef` | Variable | `define` | the name |
//! | Makefile | each file of `include` / `-include` / `sinclude` | Other | `include` | the word as written |
//!
//! Spans: a stage runs from its `FROM` to the last token before the next
//! `FROM` (its instructions nest in it); an `ARG` / `ENV` / `LABEL` pair
//! from the key through its value. A rule runs from its first target
//! through its last recipe line (in `a b: c`, `a` spans the rule and `b`
//! only its name, nested in `a`, so a recipe hit rolls up to one rule); an
//! assignment from its name through the end of its value; a
//! `define` through its `endef`.
//!
//! Dockerfile: instructions (any case) are recognized at the start of a
//! logical line only: continuation lines (ending in the escape character,
//! `\` or the `` ` `` set by a `# escape=` directive before the first
//! instruction), comment and blank lines inside a continuation, and heredoc
//! bodies are part of the instruction. Heredocs follow BuildKit: `RUN`,
//! `COPY` and `ADD` (also after `ONBUILD`), opened by a shell word of the
//! form optional digits, `<<`, optional `-`, delimiter (`<<EOF`, `<<-EOF`,
//! `<<"EOF"`, several per line; not `"x <<EOF"` or `$((1<<2))`). A `#` after an instruction word is text.
//! `FROM` flags (`--platform=...`) are skipped. `EXPOSE`, `CMD` and the
//! other instructions are tokens only. Never flags `has_errors`.
//!
//! Makefile: a line starting with the recipe prefix (a tab, or the
//! `.RECIPEPREFIX` character) after a rule is recipe text, never a symbol;
//! blank lines, comment lines and conditionals (`ifeq` ... `endif`) keep
//! the rule open, any other line ends it unless it sits in a conditional
//! opened inside the rule (a new rule always ends it). A drive letter
//! (`C:\out: x`) is part of a target. A tab-led line outside a rule is
//! read as a variable or directive, never as a rule. Conditionals do not
//! nest symbols. `$(...)` and `${...}` are skipped when looking for the `:`
//! or `=` (`$(SRC:.c=.o)`), a `#` not escaped by `\` starts a comment
//! (continued over a `\` line end), and `t: V = x` (a target-specific
//! variable) is not a rule. Special targets (`.PHONY`, `.SUFFIXES`, ...:
//! `.` then capitals) are not symbols, but their lines open a rule
//! context. Never flags `has_errors`.
//!
//! Tokens: each line is tokenized on its own with the default tokenizer
//! without `//` and `/* */` comments, so a stray quote never runs past its
//! line; comment lines (Dockerfile: a line starting with `#`; Makefile:
//! from an unescaped `#`) are one comment token per line. Instruction words
//! and make directives (`ifeq`, `define`, `include`, `export`, ...) are
//! classed `keyword`.
//!
//! Caps: at most [`MAX_SYMBOLS`] symbols per file; level 3 and deeper
//! symbols (none today) only while the file has fewer than
//! [`MAX_DEEP_SYMBOLS`]. Names are cut to [`MAX_NAME_CHARS`] characters.
use graph_core::tokenizer::TOKENIZER_VERSION;
use graph_core::{Extraction, Extractor};

mod core;
mod docker;
mod make;

pub use crate::core::{MAX_DEEP_SYMBOLS, MAX_NAME_CHARS, MAX_SYMBOLS, PLAIN_TOKENIZER};

/// Every `lang_kind` the Dockerfile extractor emits.
pub const DOCKERFILE_LANG_KINDS: &[&str] = &["stage", "arg", "env", "label"];

/// Every `lang_kind` the Makefile extractor emits.
pub const MAKE_LANG_KINDS: &[&str] = &["rule", "pattern_rule", "variable", "define", "include"];

/// Dockerfile (and Containerfile), language `dockerfile`.
pub struct DockerfileExtractor;

/// Makefile, language `make`.
pub struct MakeExtractor;

impl Extractor for DockerfileExtractor {
    fn language(&self) -> &str {
        "dockerfile"
    }

    fn extensions(&self) -> &[&str] {
        &["dockerfile", "containerfile"]
    }

    fn version(&self) -> String {
        format!("dockerfile-scan-1+tok{TOKENIZER_VERSION}")
    }

    fn extract(&self, source: &str) -> Extraction {
        docker::extract(source)
    }
}

impl Extractor for MakeExtractor {
    fn language(&self) -> &str {
        "make"
    }

    fn extensions(&self) -> &[&str] {
        &["mk", "mak"]
    }

    fn version(&self) -> String {
        format!("make-scan-1+tok{TOKENIZER_VERSION}")
    }

    fn extract(&self, source: &str) -> Extraction {
        make::extract(source)
    }
}

#[cfg(test)]
mod tests;
