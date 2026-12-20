# Languages

Languages are detected per file from the extension, the filename (`Makefile`) or a `#!` line, so a polyglot repo needs no flags. Every file gets tokens from the generic tokenizer; these languages also get symbols:

| Language | Extensions | Extractor |
|---|---|---|
| Rust | `rs` | `syn` (full parse) |
| C# | `cs`, `csx` | token-stream scanner |
| JavaScript | `js`, `mjs`, `cjs`, `jsx` | token-stream scanner |
| TypeScript | `ts`, `tsx`, `mts`, `cts` | the JavaScript scanner plus interfaces, type aliases, enums, namespaces, abstract classes and typed class fields |
| Python | `py`, `pyw`, `pyi` | indentation scanner (classes, functions, methods, lambdas, module constants); a file with unbalanced brackets or broken indentation is flagged `has_errors` and gets tokens only |
| Java | `java` | token-stream scanner (package, classes, interfaces, enums, records, annotation types, methods, fields, constants) |
| HTML | `html`, `htm`, `xhtml` | element scanner |
| ASP.NET markup | `aspx`, `ascx`, `master` | HTML scanner plus directives, server controls, code blocks and bindings; C# symbols in `<script runat="server">` |
| SQL | `sql` | `CREATE` statement scanner (ANSI, T-SQL, PL/pgSQL, PL/SQL, MySQL) |
| Shell | `sh`, `bash`, `zsh`, `ksh` (and `#!` lines) | token-stream scanner: functions, `export` / `readonly` |
| R | `r`, `rmd`, `qmd` | token-stream scanner (R chunks only in R Markdown / Quarto) |
| F# | `fs`, `fsi`, `fsx` | layout scanner: namespaces, modules, types, `let`, members |
| Haskell | `hs`, `lhs` | layout scanner: module, data/newtype/type/class/instance, functions (signature and equations grouped); literate bird-track and `\begin{code}` |
| Elixir | `ex`, `exs` | `do`/`end` scanner: `defmodule` (a type), `def`/`defp`/`defmacro`..., `defstruct`, `defprotocol`/`defimpl` |
| GDScript | `gd` | layout scanner: `class_name` (the file class), inner classes, `func`, `signal`, `enum`, `const`, `var` |
| C | `c`, `h` | token-stream scanner (`lang-c` feature) |
| C++ | `cpp`, `cc`, `cxx`, `hpp`, `hh`, `hxx`, `ipp` | token-stream scanner (`lang-c` feature, shared with C; a `.h` stays language `c` but is scanned with the C++ rules when it contains `class`/`namespace`/`template`/`public:`) |
| Go | `go` | token-stream scanner (a receiver method is a sibling of its type, with the receiver type as its `owner`, so it rolls up under `--grain class` when the type is declared in the same file) |
| Scala | `scala`, `sc` | token-stream scanner (brace and indentation syntax; a `def` in an `object` is a function). `.sc` is also SuperCollider's extension; such files are scanned as Scala and get few or odd symbols |
| COBOL | `cbl`, `cob`, `cpy` | sentence scanner: programs, divisions, sections, paragraphs, level-01/77 items (fixed and free format) |
| RPG IV / RPGLE | `rpgle`, `sqlrpgle`, `rpgleinc`, `rpg` | token-stream scanner: procedures, subroutines, prototypes, interfaces, data structures, standalone fields, constants, tags (`**FREE`, mixed and fixed form) |
| Assembly | `asm`, `s` (not `inc`: PHP, Pascal and POV-Ray use it too) | line scanner (NASM, MASM, GNU as; x86 and ARM): labels, procs, macros, sections, segments, structs, constants |
| Terraform (language `tf`) / HCL (language `hcl`) | `tf`, `tfvars` / `hcl` | block scanner: `resource` and `data` (named `type.name`, e.g. `aws_s3_bucket.logs`), `module`, `variable`, `output`, `provider`, each `locals` key, other top-level blocks (`terraform`, Packer `source`, Terragrunt `include`, ...) and labeled nested blocks (`dynamic "ingress"`), top-level attributes (`.tfvars` values). Block labels are split into `"`, name, `"` tokens so `search` finds the bare name; other strings stay one literal with their quotes. Strings with `${...}` and heredocs are one literal each. Unbalanced brackets or an unterminated string or heredoc flag `has_errors` (tokens only) |
| Markdown (language `md`) | `md`, `markdown`, `mdx` | heading scanner: ATX (`#`..`######`, kind `module`, lang_kind `h1`..`h6`) and setext (`===` / `---` under a paragraph) headings, named by the heading text as written (without the `#`s or underline). A heading's span runs to the next heading of the same or a higher level, so sections nest. Fenced code (```` ``` ```` / `~~~`), indented code, `<!-- -->` comments and front matter (`---` / `+++` at the top) are skipped. Not handled: headings inside block quotes or list items |
| reStructuredText | `rst` | section titles (underline, or overline and underline; kind `module`, lang_kind `section`), levels in the order adornment styles are first used, nested as in Markdown; `.. _label:` hyperlink targets (kind `other`, lang_kind `target`) |
| AsciiDoc (language `adoc`) | `adoc`, `asciidoc` | `=`..`======` (and Markdown-style `#`) headings, kind `module`, lang_kind `h1`..`h6` by the number of markers (`= Document title` is `h1`), nested as in Markdown; two-line titles (a line underlined with `=`, `-`, `~`, `^` or `+` within one character of its length, levels 1 to 5); as in Asciidoctor a title starts a block, so a heading-like line right after paragraph text is text; delimited blocks (`----`, `....`, `====`, `|===`, ...) and `//` comments are skipped |
| CSS / SCSS | `css` / `scss` | block scanner: style rules (kind `other`, lang_kind `rule`, named by the selector as written with whitespace collapsed; nested rules nest), custom properties `--name` (`variable` / `custom_property`), `@media`, `@supports`, `@container`, `@layer`, ... (`module`, named by the whole prelude), `@keyframes name` (`other` / `keyframes`), `@font-face` (`other` / `font_face`); SCSS also `$variables` (`variable`), `@mixin` and `@function` (`function` / `mixin`, `function`) and `%placeholders` (`other` / `placeholder`). Strings, unquoted `url(...)` bodies and escapes outside strings (`.sm\:flex`) are one literal each; `//` is a comment in SCSS only. At most 10,000 symbols per file and 256 characters per name, so a minified file stays bounded. Unbalanced brackets or an unterminated string or comment flag `has_errors` (tokens only) |

Everything else (YAML, ...) is tokenized with exact spans and no symbols; the same happens to a Rust file if the Rust extractor is not registered (a library build without it). Language names are lowercased, a UTF-8 BOM is ignored, and paths are normalized (`./a.rs` = `a.rs`).

A release that adds an extractor (Terraform/HCL in #411; Markdown, reStructuredText, AsciiDoc, CSS and SCSS in #429) re-extracts the files it claims on the next `index` (unchanged files of other languages are skipped). Renames: `.tfvars` files move from language `tfvars` to `tf` (#411); `.markdown` and `.mdx` files from `markdown` and `mdx` to `md`, and `.asciidoc` files from `asciidoc` to `adoc` (#429), so a `--language markdown` filter stops matching. Markdown, reStructuredText and AsciiDoc files with headings are tokenized one section at a time, so an unmatched quote or a `/*` in prose no longer runs to the end of the file (backtick and quote pairing restarts at each heading, so the token streams of documents with headings can differ from before: no text loses its tokens, and a few more identifiers are found); a file without headings (or, in reStructuredText, `.. _label:` targets) keeps exactly its tokens. CSS and SCSS tokens change (strings, `url(...)` bodies and hyphenated names are single tokens, and `//` is no longer a comment in CSS); CSS-heavy repos index somewhat slower because of the new symbols (bulma about 30%). The new extractor also changes the extractors hash that cluster nodes compare, so upgrade every node of a cluster together.

## Tokenizer dialects

The generic tokenizer treats `r"a\"b"` as an identifier `r` and a string with Python-style escapes. The Rust extractor uses the `rust_literals` dialect, where raw strings (`r"..."`, `r#"..."#`, `br#"..."#`) and byte literals (`b"..."`, `b'x'`) are single literal tokens and an unterminated raw string runs to end of input.

## Adding a language

Implement the `Extractor` trait in its own crate: see [docs/adding-a-language.md](../adding-a-language.md) and [examples/toy-extractor](../../examples/toy-extractor).
