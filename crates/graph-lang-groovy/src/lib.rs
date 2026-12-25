//! Groovy and Gradle extractors: one token-stream scanner, not a parser.
//!
//! Tokens come from the shared tokenizer (default dialect, `//` and `/*`
//! left to this crate), except the forms [`lex`] finds first: strings and
//! GStrings with their `${...}` interpolations, triple-quoted, slashy and
//! dollar-slashy strings, comments and a first-line `#!`. Declarations are
//! found at file (script) level and in type bodies; statements end at a
//! `;` or a line break that no operator continues.
//!
//! | Groovy | `SymbolKind` | `lang_kind` |
//! |---|---|---|
//! | `package a.b` (to the end of the file) | Module | `package` |
//! | `class` `interface` `trait` `enum` `record` | Type | the keyword |
//! | `@interface` | Type | `annotation` |
//! | methods in a type (typed, `def`, starting with type parameters `<T> T f()`, or named by a string: `def "adds two"()`) | Method | `method` |
//! | constructors (named by their class) | Method | `constructor` |
//! | methods of a script (file level) | Function | `method` |
//! | fields with an access modifier | Variable | `field` |
//! | fields without one (Groovy properties) | Variable | `property` |
//! | `static final` fields, interface and annotation fields | Constant | `constant` |
//! | enum constants | Constant | `enum_constant` |
//! | script variables (`def x = ...`, `String x = ...`, `boolean x`, `@Field`) | Variable | `variable` |
//! | Gradle only: `task name { }`, `task name(type: X)`, `task name doLast { }`, `task name(type: X).doLast { }`, `task('name')`, `task "name"`, `x = task name { }`, `tasks.register("name")`, `tasks.create("name")` | Function | `task` |
//!
//! [`GroovyExtractor`] (`.groovy`, `.gvy`, language `groovy`) and
//! [`GradleExtractor`] (`.gradle`, language `gradle`) differ only in the
//! last row: a Gradle script is also searched for task definitions, at
//! file level and inside its configuration blocks (`allprojects { ... }`).
//!
//! A declaration's span runs from its first annotation or modifier
//! through the `}` of its body, or to the end of its statement. Every
//! member nests in its type, so no symbol carries an owner hint. Method
//! bodies, closures, initializer blocks and enum constant bodies are not
//! scanned (no local variables, no anonymous classes). Bodies nested more
//! than [`MAX_DEPTH`] deep are not scanned. Unbalanced brackets do not set
//! `has_errors` (the scanner resynchronizes; a type whose `{` never closes
//! runs to the end of its enclosing body); only an unterminated
//! triple-quoted string does, and the file then gets tokens only.
//!
//! Known limits: Gradle's configuration blocks (`dependencies { }`,
//! `android { }`) and `ext` properties are not symbols; `tasks.named`
//! configures a task and defines none; a task whose name is computed
//! (`task "compile$variant"`, `tasks.register(name)`) is not a symbol; a
//! multi-assignment (`def (a, b) = ...`) is not a symbol; a
//! multi-declarator field (`int a, b`) is one symbol, named by its first
//! declarator; a script method without `def`, a modifier or an annotation
//! needs a capitalized or primitive return type (`String f() { }`); a
//! script variable without an initializer needs `def`, a modifier or a
//! primitive type (`Foo bar` may be a command chain); a header split over
//! lines is found only after a modifier or type parameters (`public\nString\nname()`),
//! in a script only when its parentheses read as a parameter list;
//! a generic constructor (`<T> Box(T t) { }`) is found in its type's body;
//! a task is not looked for in a type's body; a
//! slashy string never runs past its line; a file with lone-CR line ends
//! is one line.
use graph_core::scan::{code_close_table, code_index, mark_keywords, span_between};
use graph_core::tokenizer::{TokenizerOptions, TOKENIZER_VERSION};
use graph_core::{Extraction, Extractor, SymbolDecl, SymbolKind, TokenClass, TokenDecl};

pub mod lex;

/// `.groovy` and `.gvy` files, language `groovy`.
pub struct GroovyExtractor;

/// `.gradle` build scripts, language `gradle`: Groovy, plus task
/// definitions.
pub struct GradleExtractor;

/// Tokenizer dialect for the code between the forms [`lex`] lexes itself:
/// the default, with `//` and `/*` not comments (the lexer has taken the
/// comments; a `/*` left over never closes).
pub const GROOVY_TOKENIZER: TokenizerOptions = TokenizerOptions {
    no_line_slash_comments: true,
    no_block_slash_comments: true,
    ..TokenizerOptions::DEFAULT
};

/// Every `lang_kind` the extractors emit (`task` only from
/// [`GradleExtractor`]).
pub const LANG_KINDS: &[&str] = &[
    "package",
    "class",
    "interface",
    "trait",
    "enum",
    "record",
    "annotation",
    "method",
    "constructor",
    "field",
    "property",
    "constant",
    "enum_constant",
    "variable",
    "task",
];

/// Groovy's reserved words, classed `keyword`. Contextual keywords (`as`,
/// `in`, `trait`, `record`, `var`, ...) can be names and stay identifiers.
const KEYWORDS: &[&str] = &[
    "abstract",
    "assert",
    "break",
    "case",
    "catch",
    "class",
    "const",
    "continue",
    "def",
    "default",
    "do",
    "else",
    "enum",
    "extends",
    "false",
    "final",
    "finally",
    "for",
    "goto",
    "if",
    "implements",
    "import",
    "instanceof",
    "interface",
    "native",
    "new",
    "null",
    "package",
    "private",
    "protected",
    "public",
    "return",
    "static",
    "strictfp",
    "super",
    "switch",
    "synchronized",
    "this",
    "throw",
    "throws",
    "transient",
    "true",
    "try",
    "volatile",
    "while",
];

/// Words a declaration may start with before its type or name.
const MODIFIERS: &[&str] = &[
    "public",
    "private",
    "protected",
    "static",
    "final",
    "abstract",
    "synchronized",
    "native",
    "transient",
    "volatile",
    "strictfp",
    "default",
    "sealed",
    "def",
    "var",
];

/// Words that are neither a type nor a name in a declaration.
const NOT_NAMES: &[&str] = &[
    "return",
    "throw",
    "new",
    "assert",
    "import",
    "package",
    "if",
    "else",
    "for",
    "while",
    "switch",
    "case",
    "try",
    "catch",
    "finally",
    "do",
    "break",
    "continue",
    "in",
    "instanceof",
    "as",
    "extends",
    "implements",
    "throws",
    "this",
    "super",
    "null",
    "true",
    "false",
    "goto",
    "class",
    "interface",
    "enum",
];

const PRIMITIVES: &[&str] = &[
    "void", "boolean", "byte", "char", "short", "int", "long", "float", "double",
];

/// Nesting depth past which bodies are not scanned (deeper symbols are
/// dropped), so that pathological input cannot overflow the stack.
pub const MAX_DEPTH: usize = 64;

/// Tokens (a bracketed group counts as one) a type's header may take
/// between its name and its body, a `throws` clause may hold, and a
/// `<...>` type argument list may span.
const HEADER: usize = 64;

fn extract(source: &str, gradle: bool) -> Extraction {
    let (mut tokens, has_errors) = lex::tokenize(source);
    let symbols = if has_errors {
        Vec::new()
    } else {
        symbols(&tokens, gradle)
    };
    // A keyword right after `.` is a member name (`Foo.class`, `x.default`).
    mark_keywords(&mut tokens, KEYWORDS, |t, i| i > 0 && t[i - 1].text == ".");
    Extraction {
        symbols,
        tokens,
        has_errors,
    }
}

impl Extractor for GroovyExtractor {
    fn language(&self) -> &str {
        "groovy"
    }

    fn extensions(&self) -> &[&str] {
        &["groovy", "gvy"]
    }

    fn version(&self) -> String {
        format!("groovy-scan-1+tok{TOKENIZER_VERSION}")
    }

    fn extract(&self, source: &str) -> Extraction {
        extract(source, false)
    }
}

impl Extractor for GradleExtractor {
    fn language(&self) -> &str {
        "gradle"
    }

    fn extensions(&self) -> &[&str] {
        &["gradle"]
    }

    fn version(&self) -> String {
        format!("gradle-scan-1+tok{TOKENIZER_VERSION}")
    }

    fn extract(&self, source: &str) -> Extraction {
        extract(source, true)
    }
}

/// Symbols in Groovy tokens (as produced by [`lex::tokenize`]); with
/// `gradle`, Gradle task definitions too.
pub fn symbols(tokens: &[TokenDecl], gradle: bool) -> Vec<SymbolDecl> {
    let code = code_index(tokens, &[TokenClass::Comment]);
    let mut s = Scanner {
        tokens,
        closes: code_close_table(tokens, &code),
        code: &code,
        out: Vec::new(),
        depth: 0,
        gradle,
        skip_until: 0,
    };
    s.body(0, code.len(), &Ctx::File);
    s.out
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TypeKind {
    Class,
    Interface,
    Annotation,
    Trait,
    Enum,
}

/// What encloses a body.
enum Ctx<'c> {
    /// A script: methods are Functions, variables need `def`, a modifier
    /// or a type that looks like one.
    File,
    /// The body of the type named `.0`.
    Type(&'c str, TypeKind),
    /// A closure of a Gradle script: only tasks are looked for.
    Block,
}

/// The modifiers before a declaration.
#[derive(Default)]
struct Mods {
    count: usize,
    annotated: bool,
    access: bool,
    is_static: bool,
    is_final: bool,
    bodiless: bool,
}

struct Scanner<'a> {
    tokens: &'a [TokenDecl],
    code: &'a [usize],
    /// [`code_close_table`] of `code`: closers found in one linear pass.
    closes: Vec<Option<usize>>,
    out: Vec<SymbolDecl>,
    depth: usize,
    gradle: bool,
    /// No declaration is tried before this code position: a walk over
    /// annotations and modifiers from an earlier position reached it and
    /// found none.
    skip_until: usize,
}

impl Scanner<'_> {
    fn tok(&self, c: usize) -> &TokenDecl {
        &self.tokens[self.code[c]]
    }

    fn text(&self, c: usize) -> &str {
        &self.tok(c).text
    }

    fn is_ident(&self, c: usize) -> bool {
        let t = self.tok(c);
        t.class == TokenClass::Identifier
            && t.text
                .starts_with(|ch: char| ch.is_alphabetic() || ch == '_' || ch == '$')
    }

    /// An identifier that can be a type or a name.
    fn is_name(&self, c: usize) -> bool {
        self.is_ident(c) && !NOT_NAMES.contains(&self.text(c))
    }

    fn is_literal(&self, c: usize) -> bool {
        self.tok(c).class == TokenClass::Literal
    }

    /// A punctuation or operator token with this text (never a literal).
    fn is(&self, c: usize, text: &str) -> bool {
        !self.is_literal(c) && self.text(c) == text
    }

    fn close(&self, c: usize, hi: usize) -> Option<usize> {
        self.closes[c].filter(|&x| x < hi)
    }

    fn adjacent(&self, a: usize, b: usize) -> bool {
        self.tok(a).span.end == self.tok(b).span.start
    }

    fn new_line(&self, c: usize) -> bool {
        c > 0 && self.tok(c).span.start_line > self.tok(c - 1).span.end_line
    }

    fn push(&mut self, name: String, kind: SymbolKind, lang: &str, first: usize, last: usize) {
        self.out.push(SymbolDecl::new(
            name,
            kind,
            Some(lang.to_string()),
            span_between(&self.tok(first).span, &self.tok(last).span),
        ));
    }

    /// The text inside a quoted string token (`'a b'`, `"a b"`, triple
    /// quoted too), trimmed: a method named by a string. `None` for other
    /// literals, an empty name or one over several lines.
    fn string_name(&self, c: usize) -> Option<String> {
        if !self.is_literal(c) {
            return None;
        }
        let t = self.text(c);
        let inner = ["'''", "\"\"\"", "'", "\""].iter().find_map(|q| {
            t.strip_prefix(q)
                .and_then(|r| r.strip_suffix(q))
                .filter(|_| t.len() >= 2 * q.len())
        })?;
        let name = inner.trim();
        (!name.is_empty() && !name.contains(['\n', '\r'])).then(|| name.to_string())
    }

    /// [`Self::string_name`] of a string without interpolation or escapes:
    /// a task's name.
    fn plain_string(&self, c: usize) -> Option<String> {
        self.string_name(c).filter(|n| !n.contains(['$', '\\']))
    }

    /// Whether the line starting at `j` continues the statement before
    /// it: the line before ends with an operator (not `++` or `--`), a
    /// `,` or a `.`, or this one starts with `.`, `?`, `:`, `&` or `|`.
    fn continues(&self, j: usize) -> bool {
        if j == 0 {
            return false;
        }
        let p = j - 1;
        if !self.is_literal(p) {
            let t = self.text(p);
            let doubled =
                matches!(t, "+" | "-") && p > 0 && self.is(p - 1, t) && self.adjacent(p - 1, p);
            // `import a.b.*`
            let star_import = t == "*" && p > 0 && self.is(p - 1, ".");
            if !doubled
                && !star_import
                && matches!(
                    t,
                    "=" | "+"
                        | "-"
                        | "*"
                        | "/"
                        | "%"
                        | "&"
                        | "|"
                        | "^"
                        | "?"
                        | ":"
                        | ","
                        | "."
                        | "!"
                        | "~"
                        | "instanceof"
                        | "as"
                        | "new"
                )
            {
                return true;
            }
        }
        !self.is_literal(j) && matches!(self.text(j), "." | "?" | ":" | "&" | "|")
    }

    /// Whether a statement may start at `c` in a body starting at `lo`.
    fn candidate(&self, c: usize, lo: usize) -> bool {
        c == lo
            || self.is(c - 1, ";")
            || self.is(c - 1, "}")
            || (self.new_line(c) && !self.continues(c))
    }

    /// The last position of the statement holding `k`, within `[k, hi)`:
    /// before a `;`, an unmatched closer or a line break that does not
    /// continue it, groups skipped.
    fn stmt_end(&self, k: usize, hi: usize) -> usize {
        let mut last = k;
        let mut j = k + 1;
        while j < hi {
            if !self.is_literal(j) {
                let t = self.text(j);
                if matches!(t, ";" | ")" | "]" | "}") {
                    break;
                }
                if self.new_line(j) && !self.continues(j) {
                    break;
                }
                if matches!(t, "(" | "[" | "{") {
                    if let Some(x) = self.close(j, hi) {
                        last = x;
                        j = x + 1;
                        continue;
                    }
                }
            } else if self.new_line(j) && !self.continues(j) {
                break;
            }
            last = j;
            j += 1;
        }
        last
    }

    /// Declarations in code positions `[lo, hi)`.
    fn body(&mut self, lo: usize, hi: usize, ctx: &Ctx) {
        if self.depth >= MAX_DEPTH {
            return;
        }
        self.depth += 1;
        self.body_inner(lo, hi, ctx);
        self.depth -= 1;
    }

    fn body_inner(&mut self, lo: usize, hi: usize, ctx: &Ctx) {
        let mut c = lo;
        if let Ctx::Type(name, TypeKind::Enum) = ctx {
            c = self.enum_constants(lo, hi, name);
        }
        // The members start here, whatever ended the constants.
        let lo = c;
        let tasks = self.gradle && !matches!(ctx, Ctx::Type(..));
        while c < hi {
            if c >= self.skip_until && self.candidate(c, lo) {
                if let Some(next) = self.statement(c, hi, ctx) {
                    c = next;
                    continue;
                }
            }
            if tasks {
                let next = self.tasks_call(c, hi).or_else(|| self.assigned_task(c, hi));
                if let Some(next) = next {
                    c = next;
                    continue;
                }
            }
            c = match self.text(c) {
                "(" | "[" if !self.is_literal(c) => self.close(c, hi).map_or(c + 1, |x| x + 1),
                "{" if !self.is_literal(c) => match self.close(c, hi) {
                    Some(x) => {
                        if tasks {
                            self.body(c + 1, x, &Ctx::Block);
                        }
                        x + 1
                    }
                    None => c + 1,
                },
                _ => c + 1,
            };
        }
    }

    /// The declaration starting at `c`, if there is one: returns the
    /// position after it.
    fn statement(&mut self, c: usize, hi: usize, ctx: &Ctx) -> Option<usize> {
        if self.gradle
            && !matches!(ctx, Ctx::Type(..))
            && self.is_ident(c)
            && self.text(c) == "task"
        {
            if let Some(next) = self.task(c, hi) {
                return Some(next);
            }
        }
        if matches!(ctx, Ctx::Block) {
            return None;
        }
        let mut reached = c;
        let r = self.declaration(c, hi, ctx, &mut reached);
        if r.is_none() {
            // A walk from any annotation or modifier in between ends at
            // the same place with fewer modifiers, and fails too.
            self.skip_until = self.skip_until.max(reached);
        }
        r
    }

    /// Position after the annotation starting at the `@` at `k`.
    fn after_annotation(&self, k: usize, hi: usize) -> Option<usize> {
        let mut p = k + 1;
        if p >= hi || !self.is_ident(p) {
            return None;
        }
        p += 1;
        while p + 1 < hi && self.is(p, ".") && self.is_ident(p + 1) {
            p += 2;
        }
        if p < hi && self.is(p, "(") && !self.new_line(p) {
            p = self.close(p, hi)? + 1;
        }
        Some(p)
    }

    fn declaration(
        &mut self,
        c: usize,
        hi: usize,
        ctx: &Ctx,
        reached: &mut usize,
    ) -> Option<usize> {
        let mut m = Mods::default();
        let mut k = c;
        loop {
            *reached = k;
            if k >= hi {
                return None;
            }
            let t = self.text(k);
            if self.is(k, "@") {
                if k + 1 < hi && self.text(k + 1) == "interface" && self.adjacent(k, k + 1) {
                    break;
                }
                k = self.after_annotation(k, hi)?;
                m.annotated = true;
                continue;
            }
            // `non-sealed` is three tokens.
            if t == "non"
                && k + 2 < hi
                && self.is(k + 1, "-")
                && self.text(k + 2) == "sealed"
                && self.adjacent(k, k + 1)
                && self.adjacent(k + 1, k + 2)
            {
                k += 3;
                continue;
            }
            if self.is_ident(k) && MODIFIERS.contains(&t) {
                m.count += 1;
                match t {
                    "public" | "private" | "protected" => m.access = true,
                    "static" => m.is_static = true,
                    "final" => m.is_final = true,
                    "abstract" | "native" => m.bodiless = true,
                    _ => {}
                }
                k += 1;
                continue;
            }
            break;
        }
        // A type declaration.
        let at = self.is(k, "@");
        let kw = if at { k + 1 } else { k };
        if kw < hi && self.is_ident(kw) {
            let lang = match self.text(kw) {
                "interface" if at => Some("annotation"),
                _ if at => None,
                "class" => Some("class"),
                "interface" => Some("interface"),
                "enum" => Some("enum"),
                "trait" => Some("trait"),
                "record" => Some("record"),
                _ => None,
            };
            if let Some(lang) = lang {
                let n = kw + 1;
                let named = n < hi && self.is_name(n) && !self.new_line(n);
                // `trait` and `record` are names too (`def record = 1`).
                let contextual = matches!(lang, "trait" | "record");
                let follows = n + 1 < hi
                    && matches!(self.text(n + 1), "{" | "<" | "(" | "extends" | "implements");
                if named && (!contextual || follows) {
                    return self.type_decl(c, kw, hi, lang);
                }
                if !contextual {
                    return None;
                }
            }
        }
        if at {
            return None;
        }
        if self.text(k) == "package" && self.is_ident(k) {
            return match ctx {
                Ctx::File if m.count == 0 => self.package(c, k, hi),
                _ => None,
            };
        }
        // The type parameters of a generic method: `static <T> T f()`.
        // With no modifier before them (`<T> T f()`) they must read as
        // type parameters, and only a typed method may follow: `a < b >
        // c(d)` never starts with the `<`, and a line that does is no
        // comparison.
        let mut generic = false;
        if self.is(k, "<") {
            k = if m.count > 0 {
                self.angle_end(k, hi)?
            } else {
                generic = true;
                self.type_params_end(k, hi)?
            } + 1;
            if k >= hi {
                return None;
            }
        }
        let string_method = |s: &Self, p: usize| {
            p + 1 < hi && s.string_name(p).is_some() && s.is(p + 1, "(") && !s.new_line(p + 1)
        };
        if string_method(self, k) {
            return self.method(c, k, hi, ctx, &m, None);
        }
        if !self.is_name(k) {
            return None;
        }
        let te = self.type_end(k, hi);
        // A header split over lines (`public\nString\ntoString() {`): the
        // name may start a line after a modifier or type parameters and a
        // type that looks like one. (Without those, `x\nfoo(1) { }` is a
        // statement and a call.)
        let split = te + 1 < hi
            && self.new_line(te)
            && (m.count > 0 || generic)
            && self.is_name(te)
            && self.is(te + 1, "(")
            && !self.new_line(te + 1)
            && self.typey(k, te)
            && (matches!(ctx, Ctx::Type(..))
                || self
                    .close(te + 1, hi)
                    .is_some_and(|close| self.params_like(te + 1, close)));
        // A generic constructor (`<T> Box(T t) { }`): no type, so the name
        // at `k` is checked as a method's without one below (in a script
        // that needs `def` or a modifier).
        let constructor = te < hi && self.is(te, "(");
        if generic
            && !constructor
            && !(te + 1 < hi
                && (split || !self.new_line(te))
                && self.is_name(te)
                && self.is(te + 1, "(")
                && !self.new_line(te + 1))
        {
            return None;
        }
        if te < hi && (split || !self.new_line(te)) {
            if string_method(self, te) {
                return self.method(c, te, hi, ctx, &m, Some(k));
            }
            if self.is_name(te) {
                if te + 1 < hi && self.is(te + 1, "(") && !self.new_line(te + 1) {
                    return self.method(c, te, hi, ctx, &m, Some(k));
                }
                return self.field(c, te, hi, ctx, &m, Some(k));
            }
        }
        // No type: the one word at `k` is the name.
        if te != k + 1 {
            return None;
        }
        if te < hi && self.is(te, "(") && !self.new_line(te) {
            return self.method(c, k, hi, ctx, &m, None);
        }
        if m.count == 0 {
            return None;
        }
        self.field(c, k, hi, ctx, &m, None)
    }

    /// The position after the type starting with the name at `k`:
    /// `a.b.C<T>[]`.
    fn type_end(&self, k: usize, hi: usize) -> usize {
        let mut p = k + 1;
        while p + 1 < hi
            && self.is(p, ".")
            && self.is_name(p + 1)
            && !self.new_line(p)
            && !self.new_line(p + 1)
        {
            p += 2;
        }
        if p < hi && self.is(p, "<") && self.adjacent(p - 1, p) {
            match self.angle_end(p, hi) {
                Some(x) => p = x + 1,
                None => return p,
            }
        }
        while p + 1 < hi && self.is(p, "[") && self.is(p + 1, "]") {
            p += 2;
        }
        // Varargs: `String... args`.
        while p < hi && self.is(p, ".") && self.adjacent(p - 1, p) {
            p += 1;
        }
        p
    }

    /// Whether the type starting at `k` (before the name at `name`) looks
    /// like one: a primitive, or a capitalized last segment.
    fn typey(&self, k: usize, name: usize) -> bool {
        let mut p = k;
        while p + 2 < name && self.is(p + 1, ".") && self.is_ident(p + 2) {
            p += 2;
        }
        let t = self.text(p);
        PRIMITIVES.contains(&t) || t.starts_with(char::is_uppercase)
    }

    /// The `>` closing the `<` at `open`, within `[open, hi)` and
    /// [`HEADER`] tokens: angle brackets counted, groups skipped, `->` not
    /// a closer. Gives up at a `{`, `=`, `;` or closer outside groups.
    fn angle_end(&self, open: usize, hi: usize) -> Option<usize> {
        let mut depth = 0usize;
        let mut k = open;
        let mut steps = 0;
        while k < hi {
            steps += 1;
            if steps > HEADER || self.is_literal(k) {
                return None;
            }
            match self.text(k) {
                "<" => depth += 1,
                ">" if !(k > 0 && self.text(k - 1) == "-" && self.adjacent(k - 1, k)) => {
                    depth = depth.checked_sub(1)?;
                    if depth == 0 {
                        return Some(k);
                    }
                }
                "(" | "[" => k = self.close(k, hi)?,
                "{" | "}" | "=" | ";" | ")" | "]" => return None,
                _ => {}
            }
            k += 1;
        }
        None
    }

    /// The `>` closing the type parameters whose `<` is at `open`
    /// (`<T>`, `<K, V extends List<? super K>>`), within [`HEADER`]
    /// tokens: a capitalized name first, then only names, `,`, `.`, `?`,
    /// `&`, `[`, `]` and nested angle brackets.
    fn type_params_end(&self, open: usize, hi: usize) -> Option<usize> {
        let first = open + 1;
        if !(first < hi && self.is_ident(first) && self.text(first).starts_with(char::is_uppercase))
        {
            return None;
        }
        let mut depth = 0usize;
        for k in open..hi.min(open.saturating_add(HEADER)) {
            if self.is_literal(k) {
                return None;
            }
            match self.text(k) {
                "<" => depth += 1,
                ">" => {
                    depth = depth.checked_sub(1)?;
                    if depth == 0 {
                        return Some(k);
                    }
                }
                "," | "." | "?" | "&" | "[" | "]" => {}
                _ if self.is_ident(k) => {}
                _ => return None,
            }
        }
        None
    }

    /// Whether the group `(open ... close)` reads as a parameter list:
    /// every parameter starts with a name (or an annotation) and ends with
    /// one before its default value, and none is a named argument.
    fn params_like(&self, open: usize, close: usize) -> bool {
        let mut p = open + 1;
        let mut first = true;
        let mut defaulted = false;
        while p < close {
            let t = self.text(p);
            let lit = self.is_literal(p);
            if first {
                if !(self.is_ident(p) || self.is(p, "@")) {
                    return false;
                }
                first = false;
                defaulted = false;
            }
            if !lit && !defaulted {
                match t {
                    ":" => return false,
                    "," | "=" => {
                        if !self.is_ident(p - 1) {
                            return false;
                        }
                        first = t == ",";
                        defaulted = t == "=";
                    }
                    _ => {}
                }
            } else if !lit && t == "," {
                first = true;
            }
            if !lit && matches!(t, "(" | "[" | "{") {
                if let Some(x) = self.close(p, close) {
                    p = x;
                }
            }
            p += 1;
        }
        first && close == open + 1 || !first && (defaulted || self.is_ident(close - 1))
    }

    /// A method whose name is at `name` (followed by `(`), declared from
    /// `c`, with its return type at `typed` if it has one.
    fn method(
        &mut self,
        c: usize,
        name: usize,
        hi: usize,
        ctx: &Ctx,
        m: &Mods,
        typed: Option<usize>,
    ) -> Option<usize> {
        let open = name + 1;
        let close = self.close(open, hi)?;
        let nm = match self.string_name(name) {
            Some(s) => s,
            None => self.text(name).to_string(),
        };
        let constructor = matches!(ctx, Ctx::Type(cls, _) if typed.is_none()
            && !self.is_literal(name)
            && *cls == nm);
        if typed.is_none() && m.count == 0 && !constructor {
            return None;
        }
        let mut p = close + 1;
        if p < hi && self.text(p) == "throws" {
            p += 1;
            // `A, b.C`: names joined by `,` or `.`. A name after a name is
            // the next declaration (`throws A\n void next()`).
            let mut steps = 0;
            let mut want_name = true;
            while p < hi && steps < HEADER {
                if want_name && self.is_name(p) {
                    want_name = false;
                } else if !want_name && (self.is(p, ".") || self.is(p, ",")) {
                    want_name = true;
                } else {
                    break;
                }
                p += 1;
                steps += 1;
            }
        }
        let last = if p < hi && self.is(p, "{") {
            self.close(p, hi)?
        } else {
            // No body: an abstract or interface method, or an annotation
            // member (`String value() default ""`).
            let ok = match ctx {
                Ctx::Type(_, kind) => {
                    m.bodiless
                        || matches!(
                            kind,
                            TypeKind::Interface | TypeKind::Annotation | TypeKind::Trait
                        )
                }
                _ => false,
            };
            if !ok || (constructor && m.count == 0) {
                return None;
            }
            self.stmt_end(p - 1, hi)
        };
        if let (Ctx::File, Some(ty)) = (ctx, typed) {
            // `println foo(x) { ... }` is a call with a closure.
            if m.count == 0
                && !m.annotated
                && !(self.typey(ty, name) && self.params_like(open, close))
            {
                return None;
            }
        }
        let (kind, lang) = match ctx {
            Ctx::Type(..) if constructor => (SymbolKind::Method, "constructor"),
            Ctx::Type(..) => (SymbolKind::Method, "method"),
            _ => (SymbolKind::Function, "method"),
        };
        self.push(nm, kind, lang, c, last);
        Some(last + 1)
    }

    /// A field, property or script variable whose name is at `name`,
    /// declared from `c`, with its type at `typed` if it has one.
    fn field(
        &mut self,
        c: usize,
        name: usize,
        hi: usize,
        ctx: &Ctx,
        m: &Mods,
        typed: Option<usize>,
    ) -> Option<usize> {
        let n = name + 1;
        let assigned = n < hi && self.is(n, "=") && !self.new_line(n);
        if assigned && n + 1 < hi && self.is(n + 1, "=") && self.adjacent(n, n + 1) {
            // `a == b`
            return None;
        }
        if !(n >= hi || assigned || self.new_line(n) || self.is(n, ",") || self.is(n, ";")) {
            return None;
        }
        let (kind, lang) = match ctx {
            Ctx::File => {
                // `Foo bar = ...` needs a type that looks like one; a
                // plain `foo bar` is a call.
                // Without an initializer only a primitive type declares
                // (`boolean flag`): `Foo bar` may be a command chain.
                if m.count == 0 && !m.annotated {
                    let ty = typed?;
                    let declares = if assigned {
                        self.typey(ty, name)
                    } else {
                        PRIMITIVES.contains(&self.text(ty)) && self.text(ty) != "void"
                    };
                    if !declares {
                        return None;
                    }
                }
                (SymbolKind::Variable, "variable")
            }
            Ctx::Type(_, kind) => {
                if (m.is_static && m.is_final)
                    || matches!(kind, TypeKind::Interface | TypeKind::Annotation)
                {
                    (SymbolKind::Constant, "constant")
                } else if m.access {
                    (SymbolKind::Variable, "field")
                } else {
                    (SymbolKind::Variable, "property")
                }
            }
            Ctx::Block => return None,
        };
        let last = self.stmt_end(name, hi);
        self.push(self.text(name).to_string(), kind, lang, c, last);
        if self.gradle && !matches!(ctx, Ctx::Type(..)) {
            // `def t = tasks.register("name") { ... }`
            // and `final lint = task lintAll { ... }`.
            let mut p = n;
            while p <= last {
                p = self
                    .tasks_call(p, last + 1)
                    .or_else(|| self.assigned_task(p, last + 1))
                    .unwrap_or(p + 1);
            }
        }
        Some(last + 1)
    }

    /// A class, interface, trait, enum, record or annotation type whose
    /// keyword is at `kw`, declared from `c`.
    fn type_decl(&mut self, c: usize, kw: usize, hi: usize, lang: &'static str) -> Option<usize> {
        let name = kw + 1;
        // The header up to the body: names, type arguments, `extends` and
        // `implements` lists, a record's components.
        let mut k = name + 1;
        let mut steps = 0;
        let open = loop {
            steps += 1;
            if k >= hi || steps > HEADER || self.is_literal(k) {
                return None;
            }
            match self.text(k) {
                "{" => break k,
                "(" | "[" => k = self.close(k, hi)? + 1,
                "," | "." | "<" | ">" | "?" | "&" | "@" => k += 1,
                _ if self.is_ident(k) => k += 1,
                _ => return None,
            }
        };
        // A body that never closes runs to the end of the enclosing one.
        let (close, last) = match self.close(open, hi) {
            Some(x) => (x, x),
            None => (hi, hi - 1),
        };
        let nm = self.text(name).to_string();
        self.push(nm.clone(), SymbolKind::Type, lang, c, last);
        let kind = match lang {
            "interface" => TypeKind::Interface,
            "annotation" => TypeKind::Annotation,
            "trait" => TypeKind::Trait,
            "enum" => TypeKind::Enum,
            _ => TypeKind::Class,
        };
        self.body(open + 1, close, &Ctx::Type(&nm, kind));
        Some(last + 1)
    }

    /// The constants of the enum `cls` whose body is `[lo, hi)`; returns
    /// where its members start (after the `;` ending the constants, at the
    /// first thing that is not one, or after a constant that no `,`
    /// follows).
    fn enum_constants(&mut self, lo: usize, hi: usize, cls: &str) -> usize {
        let mut c = lo;
        while c < hi {
            if self.is(c, ";") {
                return c + 1;
            }
            if self.is(c, ",") {
                c += 1;
                continue;
            }
            let mut k = c;
            while k < hi && self.is(k, "@") {
                match self.after_annotation(k, hi) {
                    Some(n) => k = n,
                    None => return c,
                }
            }
            if k >= hi || !self.is_name(k) || MODIFIERS.contains(&self.text(k)) {
                return c;
            }
            let mut last = k;
            let mut n = k + 1;
            if n < hi && self.is(n, "(") && !self.new_line(n) {
                // `Name(...)` is the enum's constructor.
                if self.text(k) == cls {
                    return c;
                }
                match self.close(n, hi) {
                    Some(x) => (last, n) = (x, x + 1),
                    None => return c,
                }
            }
            if n < hi && self.is(n, "{") && !self.new_line(n) {
                match self.close(n, hi) {
                    Some(x) => (last, n) = (x, x + 1),
                    None => return c,
                }
            }
            let listed = n < hi && (self.is(n, ",") || self.is(n, ";"));
            if !(listed || n >= hi || self.new_line(n)) {
                return c;
            }
            self.push(
                self.text(k).to_string(),
                SymbolKind::Constant,
                "enum_constant",
                c,
                last,
            );
            if !listed {
                return n;
            }
            c = n;
        }
        hi
    }

    /// `package a.b` at `kw`, running to the end of `hi`.
    fn package(&mut self, c: usize, kw: usize, hi: usize) -> Option<usize> {
        let mut p = kw + 1;
        let mut name = String::new();
        while p < hi && !self.new_line(p) && (self.is_ident(p) || self.is(p, ".")) {
            name.push_str(self.text(p));
            p += 1;
        }
        if name.is_empty() || name.starts_with('.') || name.ends_with('.') {
            return None;
        }
        self.push(name, SymbolKind::Module, "package", c, hi - 1);
        self.body(p, hi, &Ctx::File);
        Some(hi)
    }

    /// A Gradle task defined by the `task` keyword at `c`: `task name`,
    /// `task name { }`, `task name(type: X) { }`, `task name << { }`,
    /// `task "name"`, `task('name', type: X) { }`, `task(name: 'x')`.
    fn task(&mut self, c: usize, hi: usize) -> Option<usize> {
        let n = c + 1;
        if n >= hi || self.new_line(n) {
            return None;
        }
        let (name, mut after) = if self.is(n, "(") {
            let close = self.close(n, hi)?;
            let a = n + 1;
            let name = if a >= close {
                None
            } else if let Some(s) = self.plain_string(a) {
                Some(s)
            } else if self.is_name(a) && (a + 1 == close || self.is(a + 1, ",")) {
                Some(self.text(a).to_string())
            } else {
                self.named_arg(a, close)
            };
            (name?, close + 1)
        } else {
            let name = match self.plain_string(n) {
                Some(s) => s,
                None if self.is_name(n) => self.text(n).to_string(),
                None => return None,
            };
            let mut after = n + 1;
            if after < hi && self.is(after, "(") && !self.new_line(after) {
                after = self.close(after, hi)? + 1;
            }
            (name, after)
        };
        let mut last = after - 1;
        if after < hi && !self.new_line(after) {
            if self.is(after, "{") {
                last = self.close(after, hi)?;
                after = last + 1;
            } else if self.is(after, "<")
                || self.is(after, ",")
                || (after > n + 1
                    && !self.is(n, "(")
                    && self.is(after, ".")
                    && after + 1 < hi
                    && self.is_ident(after + 1))
            {
                // `task a << { ... }`, `task a, type: X`,
                // `task a(type: X).doLast { ... }`
                last = self.stmt_end(after, hi);
                after = last + 1;
            } else if self.is_ident(after)
                && after + 1 < hi
                && self.is(after + 1, "{")
                && !self.new_line(after + 1)
            {
                // `task a doLast { ... }`, `task a(dependsOn: b) doLast {`
                last = self.close(after + 1, hi)?;
                after = last + 1;
            } else if !self.is(after, ";") && !self.is(after, "}") && !self.is(after, ")") {
                // `task = 1`, `task.x`, `task x y`
                return None;
            }
        }
        self.push(name, SymbolKind::Function, "task", c, last);
        Some(after)
    }

    /// A task defined on the right of an assignment (`x = task name { }`)
    /// with its `task` at `c`.
    fn assigned_task(&mut self, c: usize, hi: usize) -> Option<usize> {
        // Not `==`, `!=`, `<=`, `>=`.
        let compared = c > 1
            && !self.is_literal(c - 2)
            && matches!(self.text(c - 2), "=" | "!" | "<" | ">")
            && self.adjacent(c - 2, c - 1);
        if c > 0 && self.is(c - 1, "=") && !compared && self.is_ident(c) && self.text(c) == "task" {
            self.task(c, hi)
        } else {
            None
        }
    }

    /// The string value of `name: '...'` among the arguments `[a, close)`.
    fn named_arg(&self, a: usize, close: usize) -> Option<String> {
        let mut p = a;
        while p + 2 < close {
            if self.is_ident(p) && self.text(p) == "name" && self.is(p + 1, ":") {
                return self.plain_string(p + 2);
            }
            p = match self.text(p) {
                "(" | "[" | "{" if !self.is_literal(p) => {
                    self.close(p, close).map_or(p + 1, |x| x + 1)
                }
                _ => p + 1,
            };
        }
        None
    }

    /// A Gradle task defined by `tasks.register("name", ...)` or
    /// `tasks.create(...)` at `c` (the `tasks`), with its configuration
    /// closure: returns the position after it.
    fn tasks_call(&mut self, c: usize, hi: usize) -> Option<usize> {
        if !(c + 4 < hi
            && self.text(c) == "tasks"
            && self.is_ident(c)
            && self.is(c + 1, ".")
            && matches!(self.text(c + 2), "register" | "create")
            && self.is(c + 3, "("))
        {
            return None;
        }
        let close = self.close(c + 3, hi)?;
        let a = c + 4;
        let name = if a >= close {
            None
        } else {
            self.plain_string(a).or_else(|| self.named_arg(a, close))
        }?;
        let mut last = close;
        if close + 1 < hi && self.is(close + 1, "{") && !self.new_line(close + 1) {
            last = self.close(close + 1, hi)?;
        }
        self.push(name, SymbolKind::Function, "task", c, last);
        Some(last + 1)
    }
}

#[cfg(test)]
mod tests;
