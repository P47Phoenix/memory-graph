//! Shell extractor (sh, bash, zsh, ksh): a token-stream scanner, not a
//! parser.
//!
//! | Shell | `SymbolKind` | `lang_kind` |
//! |---|---|---|
//! | `name() { ... }`, `function name { ... }`, `function name() ( ... )` | Function | `function` |
//! | `export NAME[=value]`, `declare -x NAME` / `typeset -x` | Variable | `export` / `declare` |
//! | `readonly NAME[=value]`, `declare -r NAME` / `typeset -r` | Constant | `readonly` / `declare` |
//!
//! A function's span runs from its first token (`function` or the name)
//! through the end of its `{ ... }` or `( ... )` body; functions defined
//! inside functions nest. Names may contain `-`, `:`, `.`, `@`, `+`, `/` and
//! the like (`foo-bar::baz()`). Of zsh's `function a b { ... }` the first name
//! has the whole definition as its span, each other one its own word. A variable's span runs from the keyword (the name
//! for the second and later names of one command) through its value.
//! Declarations are recognized where a command starts only, also after the
//! `)` of a `case` pattern.
//! A declaration nested in [`MAX_DEPTH`] (64) or more others is not a
//! symbol; what follows the nest is found as usual.
//!
//! A backslash outside quotes escapes the next character: `\"` opens no
//! string, `\{`, `\(`, `\;` and `\#` are plain text, and one before a line
//! break joins the two lines. Strings, `${...}` and here-documents end where
//! the shell ends them (see `escape.rs`).
//!
//! A file is read by the rules of POSIX shells and bash first (`grammar.rs`):
//! reserved words, `{` and `}` count only where a command starts, so
//! `echo case }` hides nothing. When anything does not fit, such as zsh's
//! `f() { echo a }`, a function with a bare command as its body, ksh's
//! `typeset -T t=( f() { ...; } )` or a brace too many, the whole file is read
//! the loose way instead: every `{` and `}` that is a token of its own counts.
//!
//! Known limits: a function whose body is a bare compound command
//! (`f() if ...; fi`) is not a symbol; `export -f` / `declare -f` and
//! `declare` without `-r`/`-x` are ignored; plain `NAME=value` assignments and
//! `local` are not symbols; nor are zsh's nameless `() { ... }`, its names
//! made by an expansion (`function {a,b}_c() ...`), and what is declared
//! inside a string or `` `...` ``. The body of a here-document is looked for
//! on the next line, also when that is inside a `$(` opened after the `<<`.
use graph_core::scan::{mark_keywords, span_between};
use graph_core::tokenizer::{tokenize_with, TokenizerOptions, TOKENIZER_VERSION};
use graph_core::{Extraction, Extractor, SymbolDecl, SymbolKind, TokenClass, TokenDecl};

mod escape;
mod grammar;

use grammar::{Close, Grammar, Word};

pub struct ShellExtractor;

/// POSIX/bash reserved words. They are only reserved in command position
/// (`in` only as the third word of `for`/`case`/`select`), so
/// `is_plain_word` keeps `echo done`, `$if` and `fi.txt` identifiers.
const KEYWORDS: &[&str] = &[
    "case", "do", "done", "elif", "else", "esac", "fi", "for", "function", "if", "in", "select",
    "then", "time", "until", "while",
];

/// Tokenizer dialect used for shell scripts.
pub const SHELL_TOKENIZER: TokenizerOptions = TokenizerOptions::SHELL;

impl Extractor for ShellExtractor {
    fn language(&self) -> &str {
        "shell"
    }

    fn extensions(&self) -> &[&str] {
        &["sh", "bash", "zsh", "ksh"]
    }

    fn version(&self) -> String {
        // `kw1`: reserved words are classed `keyword` (#143).
        // `deep1`: symbols nest to `MAX_DEPTH` at most (#463).
        // `scan-3`: a backslash outside quotes escapes the next character and
        // joins lines (#471).
        // `scan-4`: quotes, heredocs and commands are read by the shell's own
        // rules (#473).
        format!("shell-scan-4+kw1+deep1+tok{TOKENIZER_VERSION}")
    }

    fn extract(&self, source: &str) -> Extraction {
        let masked = escape::mask(source);
        let (text, blanks) = match &masked {
            Some(m) => (m.text.as_str(), &m.blanks[..]),
            None => (source, &[][..]),
        };
        let mut tokens = tokenize_with(text, SHELL_TOKENIZER);
        let symbols = scan(&tokens, blanks);
        // After the symbol scan, which reads identifiers as it always has.
        mark_keywords(&mut tokens, KEYWORDS, is_plain_word);
        if masked.is_some() {
            escape::unmask(&mut tokens, source);
        }
        Extraction {
            symbols,
            tokens,
            has_errors: false,
        }
    }
}

/// Symbols in shell tokens (as produced with [`SHELL_TOKENIZER`]; the
/// extractor hides escaped characters first). A `\` token at the end of a
/// line is a line continuation.
pub fn symbols(tokens: &[TokenDecl]) -> Vec<SymbolDecl> {
    scan(tokens, &[])
}

/// [`symbols`], with the offsets of the escaped blanks, which end no word.
fn scan(tokens: &[TokenDecl], blanks: &[usize]) -> Vec<SymbolDecl> {
    let (code, joined) = code_index(tokens, blanks);
    let mut s = Scanner {
        tokens,
        code: &code,
        joined: &joined,
        out: Vec::new(),
        shape: Shape::default(),
    };
    s.shape = s.strict().unwrap_or_else(|| s.loose());
    for c in 0..code.len() {
        if s.shape.starts[c] {
            s.function(c);
            s.variables(c);
        }
    }
    drop_overlaps(s.out)
}

/// How line continuations join a token to the one before it.
#[derive(Clone, Copy, PartialEq)]
enum Join {
    No,
    /// They are on one line.
    Line,
    /// They are one word: `a\` and, at the start of the next line, `b`; or
    /// `a\ b`.
    Word,
}

/// The tokens that are neither comments nor line continuations, and how a
/// continuation or an escaped blank joins each to the token before it.
fn code_index(tokens: &[TokenDecl], blanks: &[usize]) -> (Vec<usize>, Vec<Join>) {
    let (mut code, mut joined) = (Vec::new(), Vec::new());
    let mut blanks = blanks;
    // Last line of the last code token, and the line a continuation joins to it.
    let (mut last, mut next) = (None, None);
    // Where the word of that token goes on: at its end, or after a `\` there
    // at the start of the next line.
    let mut word_end = None;
    for (i, t) in tokens.iter().enumerate() {
        let line = t.span.start_line;
        if t.class == TokenClass::Comment {
            continue;
        }
        let touches = |end| end == Some((line, t.span.start_col));
        let start = t.span.start as usize;
        while blanks.first().is_some_and(|&b| b + 1 < start) {
            blanks = &blanks[1..];
        }
        // The blank follows its `\`, the token before.
        let escaped = blanks.first().is_some_and(|&b| b + 1 == start);
        let ends_line = tokens.get(i + 1).is_none_or(|n| n.span.start_line > line);
        if t.text == "\\" && ends_line {
            word_end = touches(word_end).then_some((line + 1, 1));
            next = (last == Some(line) || next == Some(line)).then_some(line + 1);
            continue;
        }
        code.push(i);
        joined.push(if escaped {
            Join::Word
        } else if next != Some(line) {
            Join::No
        } else if touches(word_end) {
            Join::Word
        } else {
            Join::Line
        });
        (last, next) = (Some(t.span.end_line), None);
        word_end = Some((t.span.end_line, t.span.end_col));
    }
    (code, joined)
}

/// Declarations nested in this many others or more are not reported (#463):
/// the store's work for a symbol grows with its depth. What follows the nest
/// is.
pub const MAX_DEPTH: usize = 64;

/// Keeps symbols whose spans nest or are disjoint: on odd input (an
/// `export` value group running into a function body) a symbol that would
/// partially overlap an earlier-starting one is dropped. So is one nested in
/// [`MAX_DEPTH`] others.
fn drop_overlaps(mut syms: Vec<SymbolDecl>) -> Vec<SymbolDecl> {
    syms.sort_by_key(|s| (s.span.start, std::cmp::Reverse(s.span.end)));
    let mut open: Vec<u64> = Vec::new();
    let mut out = Vec::with_capacity(syms.len());
    for s in syms {
        let (start, end) = (u64::from(s.span.start), u64::from(s.span.end));
        while open.last().is_some_and(|&e| e <= start) {
            open.pop();
        }
        if open.len() >= MAX_DEPTH || open.last().is_some_and(|&e| end > e) {
            continue;
        }
        open.push(end);
        out.push(s);
    }
    out
}

struct Scanner<'a> {
    tokens: &'a [TokenDecl],
    code: &'a [usize],
    /// Whether a line continuation joins each code token to the one before.
    joined: &'a [Join],
    out: Vec<SymbolDecl>,
    shape: Shape,
}

/// What the tokens are to the shell, by code position.
#[derive(Debug, Default)]
struct Shape {
    /// Whether a command starts there.
    starts: Vec<bool>,
    /// The `)` or `}` closing each `(` and `{`.
    closers: Vec<Option<usize>>,
    /// Read as bash reads it: a `}` within a command is a character.
    strict: bool,
}

impl Scanner<'_> {
    fn tok(&self, c: usize) -> &TokenDecl {
        &self.tokens[self.code[c]]
    }

    fn text(&self, c: usize) -> &str {
        &self.tok(c).text
    }

    fn is_punct(&self, c: usize, p: &str) -> bool {
        c < self.code.len() && self.tok(c).class != TokenClass::Literal && self.text(c) == p
    }

    fn is_word(&self, c: usize, w: &str) -> bool {
        c < self.code.len() && self.tok(c).class == TokenClass::Identifier && self.text(c) == w
    }

    /// Whether `w` is all of the word at `c`: `export`, not `export=1`.
    fn is_whole_word(&self, c: usize, w: &str) -> bool {
        self.is_word(c, w) && (!self.adjacent(c, c + 1) || self.is_meta(c + 1))
    }

    fn adjacent(&self, a: usize, b: usize) -> bool {
        b < self.code.len()
            && (self.tok(a).span.end == self.tok(b).span.start || self.joined[b] == Join::Word)
    }

    /// Whether code token `b` is on the line of the one before it, `b - 1`.
    fn same_line(&self, b: usize) -> bool {
        b < self.code.len()
            && (self.joined[b] != Join::No
                || self.tok(b - 1).span.end_line == self.tok(b).span.start_line)
    }

    /// A command separator or closer that ends an `export` word list.
    fn is_separator(&self, c: usize) -> bool {
        c < self.code.len()
            && self.tok(c).class != TokenClass::Literal
            && match self.text(c) {
                ";" | "&" | "|" | ")" => true,
                // zsh: `{ export A=1 }`.
                "}" => !self.shape.strict,
                _ => false,
            }
    }

    /// Whether the word before `c` ends there, though `c` touches it.
    fn is_meta(&self, c: usize) -> bool {
        self.tok(c).class != TokenClass::Literal
            && (matches!(self.text(c), ";" | "&" | "|" | "(" | ")" | "<" | ">")
                || self.text(c).starts_with("<<"))
    }

    /// Reads the file by the rules of POSIX shells and bash, with reserved
    /// words only where a command starts. `None` when it does not fit them:
    /// zsh ends a group at any `}` (`f() { echo a }`), and odd text at any
    /// place.
    fn strict(&self) -> Option<Shape> {
        let n = self.code.len();
        let mut shape = Shape {
            starts: vec![false; n],
            closers: vec![None; n],
            strict: true,
        };
        let mut g = Grammar::new(true);
        // The heredocs whose bodies start at the next line.
        let mut heredocs = 0usize;
        let mut c = 0;
        while c < n {
            if c > 0 && !self.same_line(c) {
                g.line_break();
                if heredocs > 0 && self.tok(c).class == TokenClass::Literal {
                    // A body, which is no part of the code around it.
                    heredocs -= 1;
                    c += 1;
                    continue;
                }
                heredocs = 0;
            }
            if g.in_array() && self.defines(c) {
                return None;
            }
            let glued = c > 0 && self.adjacent(c - 1, c);
            let before = |p: &str| glued && self.is_punct(c - 1, p);
            let after = |p: &str| self.adjacent(c, c + 1) && self.is_punct(c + 1, p);
            let mut end = c + 1;
            let text = match self.tok(c).class {
                TokenClass::Literal | TokenClass::Identifier => "",
                _ => self.text(c),
            };
            match text {
                "{" if glued && self.text(c - 1).as_bytes() == [escape::COMMANDS] => {
                    g.substitution(c);
                }
                ";" if after(";") || after("&") || after("|") => {
                    g.case_separator();
                    end = c + 2;
                    if self.is_punct(c + 1, ";") && self.adjacent(c + 1, end) {
                        end += usize::from(self.is_punct(end, "&"));
                    }
                }
                "&" if before("<") || before(">") || after(">") => {}
                "|" if before(">") => {}
                ";" | "&" | "|" => g.separator(),
                "(" => {
                    let touching = glued.then(|| self.text(c - 1).chars().next_back());
                    let touching = touching.flatten();
                    // `; (`: an operator is no part of a word.
                    let touching = touching.filter(|&t| !";&|()".contains(t));
                    let empty = self.is_punct(c + 1, ")") && self.same_line(c + 1);
                    g.paren(c, touching, after("("), empty);
                }
                ")" => match g.close(|| self.pattern_goes_on(c + 1)) {
                    Close::Paren(open) => shape.closers[open] = Some(c),
                    Close::Pattern | Close::Group => {}
                    Close::Nothing => return None,
                },
                _ if text == "<" || text == ">" || text.starts_with("<<") => {
                    // `<%`: a `<<` that `escape.rs` hid from the tokenizer.
                    heredocs += usize::from(text.len() > 1 || text == "<" && after("%"));
                    g.redirect();
                }
                _ => {
                    let starts = !glued
                        || self.is_meta(c - 1) && (!self.is_punct(c - 1, ")") || g.expects_word());
                    if starts {
                        // `[[` and `]]` are two tokens.
                        let two = match text {
                            "[" if after("[") => Some("[["),
                            "]" if after("]") => Some("]]"),
                            _ => None,
                        };
                        let last = c + usize::from(two.is_some());
                        let whole = !self.adjacent(last, last + 1) || self.is_meta(last + 1);
                        let literal = self.tok(c).class == TokenClass::Literal;
                        let bare = (whole && !literal).then(|| two.unwrap_or(self.text(c)));
                        match g.word(c, bare) {
                            Word::First => shape.starts[c] = true,
                            Word::Closes(open) => shape.closers[open] = Some(c),
                            Word::Other => {}
                        }
                    }
                }
            }
            if g.bad {
                return None;
            }
            c = end;
        }
        g.complete().then_some(shape)
    }

    /// Whether a line starts at `c` with `function name {`, as in ksh's
    /// compound variables.
    fn defines(&self, c: usize) -> bool {
        self.is_whole_word(c, "function")
            && c > 0
            && !self.same_line(c)
            && self
                .name(c + 1)
                .is_some_and(|(_, last)| self.is_punct(last + 1, "{"))
    }

    /// Whether the pattern of a `case` that starts with `(...)`, before `c`,
    /// goes on: zsh's `(a|b)c)`.
    fn pattern_goes_on(&self, c: usize) -> bool {
        if c >= self.code.len() || !self.same_line(c) {
            return false;
        }
        if self.is_punct(c, ")") || self.is_punct(c, "|") && !self.is_punct(c + 1, "|") {
            return true;
        }
        let mut open = 0usize;
        let mut k = c;
        while self.adjacent(k - 1, k) && !self.is_punct(k, ";") && !self.is_punct(k, "&") {
            if self.is_punct(k, "(") {
                open += 1;
            } else if self.is_punct(k, ")") {
                match open.checked_sub(1) {
                    Some(n) => open = n,
                    None => return true,
                }
            }
            k += 1;
        }
        false
    }

    /// Reads what [`Self::strict`] does not: every `{` and `}` that is a token
    /// counts, and so do `case` and `esac` anywhere. A `)` directly inside
    /// `case ... esac` ends a pattern, it closes nothing.
    fn loose(&self) -> Shape {
        let n = self.code.len();
        let mut closers = vec![None; n];
        let mut starts = Vec::with_capacity(n);
        let (mut parens, mut braces): (Vec<usize>, Vec<usize>) = (Vec::new(), Vec::new());
        // How many parentheses were open at each `case`.
        let mut cases: Vec<usize> = Vec::new();
        // The `(` and the `)` of the last pattern.
        let (mut first, mut last) = (None, None);
        for k in 0..n {
            starts.push(self.command_position(k) || k > 0 && last == Some(k - 1));
            match (self.tok(k).class, self.text(k)) {
                (TokenClass::Identifier, "case") => cases.push(parens.len()),
                (TokenClass::Identifier, "esac") => {
                    cases.pop();
                }
                (TokenClass::Identifier | TokenClass::Literal, _) => {}
                (_, "(") => {
                    if cases.last() == Some(&parens.len()) && self.starts_pattern(k) {
                        first = Some(k);
                    }
                    parens.push(k);
                }
                (_, ")") if cases.last() == Some(&parens.len()) => last = Some(k),
                (_, ")") => {
                    if let Some(open) = parens.pop() {
                        closers[open] = Some(k);
                        if first == Some(open) && !self.pattern_goes_on(k + 1) {
                            last = Some(k);
                        }
                    }
                }
                // `{)` is a `case` pattern: no group starts with `)`.
                (_, "{") if !self.is_punct(k + 1, ")") => braces.push(k),
                (_, "}") => {
                    if let Some(open) = braces.pop() {
                        closers[open] = Some(k);
                    }
                }
                _ => {}
            }
        }
        Shape {
            starts,
            closers,
            strict: false,
        }
    }

    /// Whether a pattern of a `case` can start at `c`: after `in` or `;;`.
    fn starts_pattern(&self, c: usize) -> bool {
        c > 0 && self.is_word(c - 1, "in")
            || c > 1
                && self.is_punct(c - 2, ";")
                && self.adjacent(c - 2, c - 1)
                && matches!(self.text(c - 1), ";" | "&" | "|")
    }

    /// Whether a command starts at `c`, by the token before it.
    fn command_position(&self, c: usize) -> bool {
        if c == 0 || !self.same_line(c) {
            return true;
        }
        let p = c - 1;
        matches!(self.text(p), ";" | "&" | "|" | "{" | "(")
            && self.tok(p).class != TokenClass::Literal
            || ["then", "do", "else"].iter().any(|w| self.is_word(p, w))
    }

    /// A function name starting at `c`: adjacent pieces that are neither
    /// quoted nor expanded. Returns (name, last code position of the name).
    fn name(&self, c: usize) -> Option<(String, usize)> {
        let piece = |k: usize| {
            let t = self.tok(k);
            match t.class {
                TokenClass::Identifier => !t.text.starts_with('$'),
                // A number, not a quoted string.
                TokenClass::Literal => t.text.starts_with(|c: char| c.is_ascii_digit()),
                TokenClass::Comment => false,
                // What `escape.rs` puts in place of others is not here.
                _ => {
                    matches!(
                        t.text.as_str(),
                        "-" | ":" | "." | "@" | "+" | "/" | "~" | "!" | "^" | "?" | "#"
                    ) || !t.text.is_ascii()
                }
            }
        };
        if c >= self.code.len() || !piece(c) {
            return None;
        }
        let mut name = self.text(c).to_string();
        let mut last = c;
        while self.adjacent(last, last + 1) && piece(last + 1) {
            last += 1;
            name.push_str(self.text(last));
        }
        Some((name, last))
    }

    /// `name() body` or `function name... [()] body` at `c`.
    fn function(&mut self, c: usize) {
        let keyword = self.is_whole_word(c, "function");
        let mut k = c + usize::from(keyword);
        // zsh gives one body several names.
        let mut names = Vec::new();
        while names.is_empty() || keyword {
            if k > c && !self.same_line(k) {
                break;
            }
            let Some((name, last)) = self.name(k) else {
                break;
            };
            names.push((name, k, last));
            k = last + 1;
        }
        let Some((name, ..)) = names.first() else {
            return;
        };
        if name.starts_with(".sh.math.") {
            // ksh: what follows are the parameters.
            names.truncate(1);
        }
        let name = &names[0].0;
        let parens = self.is_punct(k, "(") && self.is_punct(k + 1, ")");
        // zsh's nameless `() { ... }` can follow a word: `then () { ... }`.
        if !keyword
            && (!parens || !self.same_line(k) || name == "!" || KEYWORDS.contains(&name.as_str()))
        {
            return;
        }
        if parens {
            k += 2;
        }
        // Nothing else is a string there: `cat <<E; f()`, the heredoc's body
        // and then the function's.
        while self.shape.strict
            && !self.same_line(k)
            && k < self.code.len()
            && self.tok(k).class == TokenClass::Literal
        {
            k += 1;
        }
        // `{)` opens nothing (see `loose`).
        let group = self.is_punct(k, "{") && !self.is_punct(k + 1, ")");
        if !(group || self.is_punct(k, "(")) {
            return;
        }
        let Some(close) = self.shape.closers[k] else {
            return;
        };
        for (n, (name, from, last)) in names.into_iter().enumerate() {
            // The first name has the body, the others their own word, as in
            // `export A=1 B=2`.
            let (from, to) = if n == 0 { (c, close) } else { (from, last) };
            self.out.push(SymbolDecl {
                owner: None,
                name,
                kind: SymbolKind::Function,
                lang_kind: Some("function".into()),
                span: span_between(&self.tok(from).span, &self.tok(to).span),
            });
        }
    }

    /// Whether the word at `c` starts a declaration read by `variables`.
    fn declares(&self, c: usize) -> bool {
        ["export", "readonly", "declare", "typeset"]
            .iter()
            .any(|w| self.is_whole_word(c, w))
    }

    /// `export` / `readonly` / `declare -r|-x` / `typeset -r|-x` at `c`.
    fn variables(&mut self, c: usize) {
        if !self.declares(c) {
            return;
        }
        let kw = self.text(c).to_string();
        let n = self.code.len();
        let mut k = c + 1;
        let mut flags = String::new();
        // Options: `-rx`, `+x`, `--`.
        while self.same_line(k) && matches!(self.text(k), "-" | "+") {
            let mut e = k;
            while self.adjacent(e, e + 1)
                && self.tok(e + 1).class != TokenClass::Literal
                && !self.is_meta(e + 1)
            {
                e += 1;
                flags.push_str(self.text(e));
            }
            k = e + 1;
        }
        if flags.contains(['f', 'F', 'n', 'p']) {
            return;
        }
        let (kind, lang) = match kw.as_str() {
            "export" => (SymbolKind::Variable, "export"),
            "readonly" => (SymbolKind::Constant, "readonly"),
            _ if flags.contains('r') => (SymbolKind::Constant, "declare"),
            _ if flags.contains('x') => (SymbolKind::Variable, "declare"),
            _ => return,
        };
        let mut first = true;
        while k < n && self.same_line(k) {
            // The next declaration reads the rest (`export A={export B=...`
            // on one long line would be read once per `export`).
            if self.is_separator(k) || self.declares(k) && self.shape.starts[k] {
                break;
            }
            let start = k;
            // The word runs through adjacent tokens (and groups after `$`/`=`).
            let mut last = k;
            let mut e = k;
            // `{` open in it, as in `A={a,b}`.
            let mut braces = 0usize;
            loop {
                if self.is_punct(e, "(") && e > start {
                    match self.shape.closers[e] {
                        Some(close) => e = close,
                        None => break,
                    }
                } else if self.is_punct(e, "{") {
                    braces += 1;
                }
                last = e;
                let closes = braces > 0 && self.is_punct(e + 1, "}");
                braces -= usize::from(closes);
                if !self.adjacent(e, e + 1)
                    || self.is_separator(e + 1) && !closes
                    || self.declares(e + 1) && self.shape.starts[e + 1]
                {
                    break;
                }
                e += 1;
            }
            let t = self.tok(start);
            let is_name = t.class == TokenClass::Identifier
                && !t.text.starts_with('$')
                && (start == last
                    || self.is_punct(start + 1, "=")
                    || self.is_punct(start + 1, "+"));
            if is_name {
                let from = if first { c } else { start };
                let span = span_between(&self.tok(from).span, &self.tok(last).span);
                self.out.push(SymbolDecl {
                    owner: None,
                    name: t.text.clone(),
                    kind,
                    lang_kind: Some(lang.into()),
                    span,
                });
                first = false;
            }
            k = last + 1;
        }
    }
}

/// Whether the reserved word at `i` is used as a plain word: glued to a
/// neighbour (`$if`, `-do`, `fi.txt`, `done=1`) or not in command position
/// (an argument, as in `echo done`). `in` is reserved only as the third word
/// of `for`/`case`/`select`.
fn is_plain_word(t: &[TokenDecl], i: usize) -> bool {
    let code = |j: &usize| t[*j].class != TokenClass::Comment;
    if let Some(n) = t.get(i + 1) {
        if t[i].span.end == n.span.start && !n.text.starts_with([';', '&', '|', ')', '(']) {
            return true;
        }
    }
    let Some(p) = (0..i).rev().find(code) else {
        return false;
    };
    if in_array_literal(t, i) {
        return true;
    }
    if t[i].text == "in" {
        let pp = (0..p).rev().find(code);
        return !pp.is_some_and(|q| matches!(t[q].text.as_str(), "for" | "case" | "select"));
    }
    let op = t[p].text.ends_with([';', '&', '|', '(', '{', '!', '`']);
    if t[p].span.end == t[i].span.start && !op {
        return true;
    }
    let new_line = t[p].span.end_line < t[i].span.start_line && t[p].text != "\\";
    let after_kw = matches!(
        t[p].text.as_str(),
        "then" | "do" | "else" | "elif" | "if" | "while" | "until" | "time"
    );
    !(new_line || op || after_kw)
}

/// Whether `i` sits inside an array literal `name=( ... )` (or `+=(`): the
/// nearest unclosed `(` before it directly follows a glued `=`. The walk back
/// is bounded, so a huge file stays linear.
fn in_array_literal(t: &[TokenDecl], i: usize) -> bool {
    let mut depth = 0usize;
    for j in (i.saturating_sub(512)..i).rev() {
        match t[j].text.as_str() {
            ")" => depth += 1,
            "(" if depth > 0 => depth -= 1,
            "(" => {
                return j > 0
                    && t[j - 1].text.ends_with('=')
                    && t[j - 1].span.end == t[j].span.start;
            }
            _ => {}
        }
    }
    false
}

#[cfg(test)]
mod tests;
