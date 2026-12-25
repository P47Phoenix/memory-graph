//! Visual Basic (.NET) extractor: a token-stream scanner, not a parser.
//!
//! Tokens come from the shared tokenizer (default dialect, `//` and `/*`
//! not comments), except the forms [`lex`] finds first: strings, comments,
//! date literals, based numbers, line continuations and XML literals.
//! Declarations are statements, found line by line; blocks run to their
//! `End` statement. Keywords are matched in any case.
//!
//! | Visual Basic | `SymbolKind` | `lang_kind` |
//! |---|---|---|
//! | `Namespace A.B` | Module | `namespace` |
//! | `Module` / `Class` / `Structure` / `Interface` / `Enum` | Type | the keyword, in lower case |
//! | a member of an enum | Constant | `enum_member` |
//! | `Delegate Sub D(...)` | Type | `delegate` |
//! | `Sub F` / `Function F` in a type | Method | `sub` / `function` |
//! | `Sub F` / `Function F` outside a type | Function | `sub` / `function` |
//! | `Sub New` | Method | `constructor` |
//! | `Operator +`, `Widening Operator CType` | Method | `operator` |
//! | `Declare Function F Lib "..."` | Method | `declare` |
//! | `Property P` (a block, or auto-implemented) | Variable | `property` |
//! | `Event E`, `Custom Event E` | Variable | `event` |
//! | `Const C = 1` | Constant | `const` |
//! | a field (each of `Dim a, b As Integer, c = 1`) | Variable | `field` |
//!
//! A name is as written, without the brackets of an escaped one
//! (`[Class]` is `Class`) and without a type character (`Count%`). A
//! declaration spans from its first attribute or modifier through its `End`
//! statement or, when it has no body (`MustOverride`, `Declare`, `Delegate`,
//! an interface member, an auto-implemented property), the end of its
//! statement. The second and later names of a field declaration span from
//! the name.
//!
//! Procedure bodies are not scanned (no local variables). A multi-line
//! lambda is skipped through its `End Sub` / `End Function`, so it does not
//! end the procedure around it. A line in a procedure that can only declare
//! a member (`Public Sub ...`) ends a procedure whose `End` is missing; that
//! procedure then spans its header only. Both branches of an `#If` are
//! scanned when each closes the blocks it opens, else the first one; an
//! `#If False` branch is not. Types nested more than [`MAX_DEPTH`] deep are
//! not reported, nor are their members.
//!
//! Only a string that never closes sets `has_errors`, and the file then
//! gets tokens only.
//!
//! Known limits: declarations inside an XML literal's embedded expressions
//! are not looked for (there can be none but lambdas); `Get` and `Set` are
//! not symbols; Visual Basic 6 and VBScript files (`.bas`, `.cls`, `.frm`,
//! `.vbs`) are not claimed.
use graph_core::scan::{mark_keywords_ignore_case, span_between};
use graph_core::tokenizer::{TokenizerOptions, TOKENIZER_VERSION};
use graph_core::{Extraction, Extractor, Span, SymbolDecl, SymbolKind, TokenClass};
use std::collections::HashMap;

pub mod lex;

pub struct VbExtractor;

/// Tokenizer dialect for the code between the forms [`lex`] lexes itself:
/// the default, with `//` and `/*` not comments.
pub const VB_TOKENIZER: TokenizerOptions = TokenizerOptions {
    no_line_slash_comments: true,
    no_block_slash_comments: true,
    ..TokenizerOptions::DEFAULT
};

/// Every `lang_kind` the extractor emits.
pub const LANG_KINDS: &[&str] = &[
    "namespace",
    "module",
    "class",
    "structure",
    "interface",
    "enum",
    "enum_member",
    "delegate",
    "sub",
    "function",
    "constructor",
    "operator",
    "declare",
    "property",
    "event",
    "const",
    "field",
];

/// Visual Basic's reserved words (matched in any case). Contextual words
/// (`Async`, `Await`, `Custom`, `From`, `Where`, ...) stay identifiers.
const KEYWORDS: &[&str] = &[
    "AddHandler",
    "AddressOf",
    "Alias",
    "And",
    "AndAlso",
    "As",
    "Boolean",
    "ByRef",
    "Byte",
    "ByVal",
    "Call",
    "Case",
    "Catch",
    "CBool",
    "CByte",
    "CChar",
    "CDate",
    "CDbl",
    "CDec",
    "Char",
    "CInt",
    "Class",
    "CLng",
    "CObj",
    "Const",
    "Continue",
    "CSByte",
    "CShort",
    "CSng",
    "CStr",
    "CType",
    "CUInt",
    "CULng",
    "CUShort",
    "Date",
    "Decimal",
    "Declare",
    "Default",
    "Delegate",
    "Dim",
    "DirectCast",
    "Do",
    "Double",
    "Each",
    "Else",
    "ElseIf",
    "End",
    "EndIf",
    "Enum",
    "Erase",
    "Error",
    "Event",
    "Exit",
    "False",
    "Finally",
    "For",
    "Friend",
    "Function",
    "Get",
    "GetType",
    "GetXMLNamespace",
    "Global",
    "GoSub",
    "GoTo",
    "Handles",
    "If",
    "Implements",
    "Imports",
    "In",
    "Inherits",
    "Integer",
    "Interface",
    "Is",
    "IsNot",
    "Let",
    "Lib",
    "Like",
    "Long",
    "Loop",
    "Me",
    "Mod",
    "Module",
    "MustInherit",
    "MustOverride",
    "MyBase",
    "MyClass",
    "NameOf",
    "Namespace",
    "Narrowing",
    "New",
    "Next",
    "Not",
    "Nothing",
    "NotInheritable",
    "NotOverridable",
    "Object",
    "Of",
    "On",
    "Operator",
    "Option",
    "Optional",
    "Or",
    "OrElse",
    "Overloads",
    "Overridable",
    "Overrides",
    "ParamArray",
    "Partial",
    "Private",
    "Property",
    "Protected",
    "Public",
    "RaiseEvent",
    "ReadOnly",
    "ReDim",
    "RemoveHandler",
    "Resume",
    "Return",
    "SByte",
    "Select",
    "Set",
    "Shadows",
    "Shared",
    "Short",
    "Single",
    "Static",
    "Step",
    "Stop",
    "String",
    "Structure",
    "Sub",
    "SyncLock",
    "Then",
    "Throw",
    "To",
    "True",
    "Try",
    "TryCast",
    "TypeOf",
    "UInteger",
    "ULong",
    "UShort",
    "Using",
    "Variant",
    "Wend",
    "When",
    "While",
    "Widening",
    "With",
    "WithEvents",
    "WriteOnly",
    "Xor",
];

/// Nesting of namespaces and types past which declarations are not
/// reported.
pub const MAX_DEPTH: usize = 64;

impl Extractor for VbExtractor {
    fn language(&self) -> &str {
        "vb"
    }

    fn extensions(&self) -> &[&str] {
        &["vb"]
    }

    fn version(&self) -> String {
        format!("vb-scan-1+tok{TOKENIZER_VERSION}")
    }

    fn extract(&self, source: &str) -> Extraction {
        let lexed = lex::tokenize(source);
        let has_errors = lexed.error;
        let symbols = if has_errors {
            Vec::new()
        } else {
            symbols(source, &lexed)
        };
        let lex::Lexed {
            mut tokens, markup, ..
        } = lexed;
        // An escaped name (`[Class]`), a member (`x.Select`, `d!Date`) and
        // the text of an XML literal are no keywords.
        let mut at = 0;
        let in_xml: Vec<bool> = tokens
            .iter()
            .map(|t| {
                while markup.get(at).is_some_and(|r| r.1 <= t.span.start as usize) {
                    at += 1;
                }
                markup.get(at).is_some_and(|r| r.0 <= t.span.start as usize)
            })
            .collect();
        mark_keywords_ignore_case(&mut tokens, KEYWORDS, |t, i| {
            in_xml[i]
                || i.checked_sub(1).is_some_and(|p| {
                    t[p].span.end == t[i].span.start
                        && matches!(t[p].text.as_str(), "[" | "." | "!")
                })
        });
        Extraction {
            symbols,
            tokens,
            has_errors,
        }
    }
}

/// A token as the scanner sees it: an escaped name and an XML literal are
/// one each; comments, continuations, directives and disabled branches are
/// left out.
struct Tok<'a> {
    text: &'a str,
    class: TokenClass,
    span: Span,
    /// It starts a line (one not continued with `_`).
    nl: bool,
    escaped: bool,
}

/// A conditional compilation directive.
struct Directive {
    /// The scanner token it comes before.
    at: usize,
    kind: DirKind,
}

#[derive(Clone, Copy, PartialEq)]
enum DirKind {
    /// `#If`
    If,
    /// `#Else`, `#ElseIf`: the directives that open and end its group.
    Else {
        open: usize,
        end: usize,
    },
    End,
}

/// Symbols in the tokens of `src`.
pub fn symbols(src: &str, lexed: &lex::Lexed) -> Vec<SymbolDecl> {
    let (toks, dirs) = scanner_tokens(src, lexed);
    let mut s = Scanner {
        parens: Vec::new(),
        lambdas: Vec::new(),
        if_depth: vec![usize::MAX; dirs.len()],
        toks,
        dirs,
        dir: 0,
        frames: Vec::new(),
        out: Vec::new(),
    };
    s.tables();
    s.run();
    s.out
}

/// The scanner's view of the tokens.
fn scanner_tokens<'a>(src: &str, lexed: &'a lex::Lexed) -> (Vec<Tok<'a>>, Vec<Directive>) {
    let tokens = &lexed.tokens;
    let b = src.as_bytes();
    let mut toks: Vec<Tok> = Vec::with_capacity(tokens.len());
    let mut dirs: Vec<Directive> = Vec::new();
    // Open `#If`s: the index of each and of its `#Else`s.
    let mut open: Vec<Vec<usize>> = Vec::new();
    let mut prev_end = 0;
    let mut nl = true;
    let mut continued = false;
    let (mut xml, mut off) = (
        lexed.xml.iter().peekable(),
        lexed.disabled.iter().peekable(),
    );
    let mut i = 0;
    while let Some(t) = tokens.get(i) {
        let (start, end) = (t.span.start as usize, t.span.end as usize);
        let broke = (prev_end..start).any(|k| lex::line_break(b, k) > 0);
        prev_end = end;
        if broke {
            nl |= !continued;
            continued = false;
        }
        while off.next_if(|r| r.1 <= start).is_some() {}
        while xml.next_if(|r| r.1 <= start).is_some() {}
        if let Some(r) = xml.peek().filter(|r| r.0 <= start) {
            // An XML literal: one operand.
            let mut last = t;
            while let Some(n) = tokens.get(i).filter(|n| (n.span.start as usize) < r.1) {
                last = n;
                i += 1;
            }
            prev_end = last.span.end as usize;
            toks.push(Tok {
                text: "",
                class: TokenClass::Literal,
                span: span_between(&t.span, &last.span),
                nl,
                escaped: false,
            });
            nl = false;
            continue;
        }
        if t.class == TokenClass::Comment || off.peek().is_some_and(|r| r.0 <= start) {
            i += 1;
            continue;
        }
        if t.text == "_" && t.class == TokenClass::Punctuation {
            continued = true;
            i += 1;
            continue;
        }
        if t.text == "#" && nl {
            // A directive takes its line.
            let mut words = [""; 2];
            let mut k = i + 1;
            while let Some(w) = tokens.get(k) {
                if (prev_end..w.span.start as usize).any(|p| lex::line_break(b, p) > 0) {
                    break;
                }
                if let Some(slot) = words.get_mut(k - i - 1) {
                    *slot = &w.text;
                }
                prev_end = w.span.end as usize;
                k += 1;
            }
            let is = |w: &str| words[0].eq_ignore_ascii_case(w);
            let at = toks.len();
            if is("if") {
                open.push(Vec::new());
                dirs.push(Directive {
                    at,
                    kind: DirKind::If,
                });
                if let Some(o) = open.last_mut() {
                    o.push(dirs.len() - 1);
                }
            } else if is("else") || is("elseif") {
                if let Some(o) = open.last_mut() {
                    o.push(dirs.len());
                    // Its end is not known yet.
                    let kind = DirKind::Else {
                        open: o[0],
                        end: usize::MAX,
                    };
                    dirs.push(Directive { at, kind });
                }
            } else if is("end") && words[1].eq_ignore_ascii_case("if") {
                if let Some(o) = open.pop() {
                    let this = dirs.len();
                    for d in o {
                        if let Some(DirKind::Else { end, .. }) =
                            dirs.get_mut(d).map(|d| &mut d.kind)
                        {
                            *end = this;
                        }
                    }
                    dirs.push(Directive {
                        at,
                        kind: DirKind::End,
                    });
                }
            }
            i = k;
            continue;
        }
        let adjacent = |a: usize, b: usize| match (tokens.get(a), tokens.get(b)) {
            (Some(a), Some(b)) => a.span.end == b.span.start,
            _ => false,
        };
        let escaped = t.text == "["
            && adjacent(i, i + 1)
            && adjacent(i + 1, i + 2)
            && tokens[i + 1].class == TokenClass::Identifier
            && tokens[i + 2].text == "]";
        if escaped {
            toks.push(Tok {
                text: &tokens[i + 1].text,
                class: TokenClass::Identifier,
                span: span_between(&t.span, &tokens[i + 2].span),
                nl,
                escaped: true,
            });
            prev_end = tokens[i + 2].span.end as usize;
            i += 3;
        } else {
            toks.push(Tok {
                text: &t.text,
                class: t.class,
                span: t.span,
                nl,
                escaped: false,
            });
            i += 1;
        }
        nl = false;
    }
    (toks, dirs)
}

/// Access and other modifiers: reserved words that start a declaration and
/// (but for `Dim` and `Static`) cannot start a statement of a procedure.
const MODIFIERS: &[&str] = &[
    "public",
    "private",
    "protected",
    "friend",
    "shared",
    "shadows",
    "overloads",
    "overrides",
    "overridable",
    "notoverridable",
    "mustoverride",
    "mustinherit",
    "notinheritable",
    "partial",
    "readonly",
    "writeonly",
    "default",
    "withevents",
    "narrowing",
    "widening",
    "dim",
    "static",
];

/// Keywords that declare a type.
const TYPES: &[&str] = &["module", "class", "structure", "interface", "enum"];

/// Other words that start a declaration.
const DECLARATORS: &[&str] = &[
    "namespace",
    "sub",
    "function",
    "operator",
    "property",
    "event",
    "delegate",
    "declare",
];

/// Words of a query, which can start a line of an expression.
const QUERY: &[&str] = &[
    "from",
    "aggregate",
    "where",
    "select",
    "order",
    "group",
    "join",
    "let",
    "take",
    "skip",
    "distinct",
    "into",
    "on",
    "equals",
    "ascending",
    "descending",
    "while",
    "by",
];

/// Words an expression goes on after, across a line break.
const BINARY: &[&str] = &[
    "and",
    "or",
    "andalso",
    "orelse",
    "xor",
    "not",
    "is",
    "isnot",
    "like",
    "mod",
    "with",
    "in",
    "as",
    "of",
    "implements",
    "handles",
];

/// An open namespace or type.
struct Frame {
    /// `namespace` or one of [`TYPES`].
    kind: &'static str,
    /// Its symbol, unless nested too deep.
    symbol: Option<usize>,
    /// Its first token.
    first: usize,
}

struct Scanner<'a> {
    toks: Vec<Tok<'a>>,
    dirs: Vec<Directive>,
    /// The next directive to look at.
    dir: usize,
    /// How many frames were open at each `#If` (`MAX` for one inside a
    /// procedure body).
    if_depth: Vec<usize>,
    /// The closer of each `(` and `{`.
    parens: Vec<Option<usize>>,
    /// The `End` of each multi-line lambda, by its keyword.
    lambdas: Vec<Lambda>,
    frames: Vec<Frame>,
    out: Vec<SymbolDecl>,
}

/// What a `Sub` / `Function` token is, as a lambda.
#[derive(Clone, Copy, PartialEq)]
enum Lambda {
    /// Not a lambda, or one on one line.
    No,
    /// Its `End` was not found.
    Unclosed,
    /// The `Sub` / `Function` after its `End`.
    To(usize),
}

impl Scanner<'_> {
    fn text(&self, c: usize) -> &str {
        self.toks.get(c).map_or("", |t| t.text)
    }

    /// Whether `c` is the word `w` (lower case), not an escaped name.
    fn word(&self, c: usize, w: &str) -> bool {
        self.toks.get(c).is_some_and(|t| {
            t.class == TokenClass::Identifier && !t.escaped && t.text.eq_ignore_ascii_case(w)
        })
    }

    /// The word of `words` at `c`.
    fn one_of(&self, c: usize, words: &[&'static str]) -> Option<&'static str> {
        let t = self.toks.get(c)?;
        if t.class != TokenClass::Identifier || t.escaped {
            return None;
        }
        words
            .iter()
            .find(|w| t.text.eq_ignore_ascii_case(w))
            .copied()
    }

    fn punct(&self, c: usize, p: &str) -> bool {
        self.toks.get(c).is_some_and(|t| {
            t.text == p && matches!(t.class, TokenClass::Punctuation | TokenClass::Operator)
        })
    }

    fn is_ident(&self, c: usize) -> bool {
        self.toks
            .get(c)
            .is_some_and(|t| t.class == TokenClass::Identifier)
    }

    fn nl(&self, c: usize) -> bool {
        self.toks.get(c).is_none_or(|t| t.nl)
    }

    /// A name on the line of the word before it.
    fn name(&self, c: usize) -> bool {
        self.is_ident(c) && !self.nl(c)
    }

    /// Whether a statement can start at `c`: a line, or after a `:` that is
    /// not a named argument's `:=`.
    fn stmt_start(&self, c: usize) -> bool {
        self.nl(c) || (c > 0 && self.separator(c - 1))
    }

    fn separator(&self, c: usize) -> bool {
        self.punct(c, ":")
            && !(self.punct(c + 1, "=") && self.toks[c].span.end == self.toks[c + 1].span.start)
    }

    /// Whether a member or type declaration starts at `c`, in a form that
    /// is no statement of a procedure.
    fn declares(&self, c: usize) -> bool {
        let mut k = c;
        while self.one_of(k, MODIFIERS).is_some() {
            if self.word(k, "dim") || self.word(k, "static") {
                return false;
            }
            k += 1;
            if self.nl(k) {
                return false;
            }
        }
        if k > c {
            // An accessor (`Private Set`) belongs to its property.
            return !(self.word(k, "get") || self.word(k, "set"));
        }
        if self.word(c, "async") || self.word(c, "iterator") {
            k += 1;
        }
        if self.word(c, "custom") {
            return self.word(c + 1, "event") && self.name(c + 1);
        }
        let known = self.one_of(k, DECLARATORS).is_some() || self.one_of(k, TYPES).is_some();
        known && (self.name(k + 1) || (self.word(k, "operator") && !self.nl(k + 1)))
    }

    /// Fills the tables of closers.
    fn tables(&mut self) {
        let n = self.toks.len();
        self.parens = vec![None; n];
        self.lambdas = vec![Lambda::No; n];
        let mut open: Vec<(usize, &str)> = Vec::new();
        for c in 0..n {
            // A bracket left open does not reach into the next member.
            if self.toks[c].nl && !open.is_empty() && self.declares(c) {
                open.clear();
            }
            if self.punct(c, "(") {
                open.push((c, ")"));
            } else if self.punct(c, "{") {
                open.push((c, "}"));
            } else if (self.punct(c, ")") || self.punct(c, "}"))
                && open.last().is_some_and(|o| o.1 == self.toks[c].text)
            {
                if let Some((o, _)) = open.pop() {
                    self.parens[o] = Some(c);
                }
            }
        }
        // Multi-line lambdas: (keyword, is a function).
        let mut open: Vec<(usize, bool)> = Vec::new();
        // How many were open at each `#If`: a later branch starts there.
        let mut at_if: HashMap<usize, usize> = HashMap::new();
        let mut dirs = self.dirs.iter().enumerate().peekable();
        for c in 0..n {
            while let Some((d, dir)) = dirs.next_if(|(_, d)| d.at <= c) {
                match dir.kind {
                    DirKind::If => {
                        at_if.insert(d, open.len());
                    }
                    DirKind::Else { open: d, .. } => {
                        open.truncate(at_if.get(&d).copied().unwrap_or(usize::MAX));
                    }
                    DirKind::End => {}
                }
            }
            if self.stmt_start(c) {
                if self.word(c, "end") {
                    let function = self.word(c + 1, "function");
                    if !self.nl(c + 1)
                        && (function || self.word(c + 1, "sub"))
                        && open.iter().rev().take(64).any(|o| o.1 == function)
                    {
                        while let Some((o, f)) = open.pop() {
                            if f == function {
                                self.lambdas[o] = Lambda::To(c + 1);
                                break;
                            }
                        }
                    }
                } else if !open.is_empty() && self.declares(c) {
                    open.clear();
                }
            }
            if let Some(function) = self.lambda_block(c) {
                self.lambdas[c] = Lambda::Unclosed;
                open.push((c, function));
            }
        }
    }

    /// Whether a multi-line lambda starts at `c`, and if it is a function:
    /// its header ends its line, or has an `As` clause.
    fn lambda_block(&self, c: usize) -> Option<bool> {
        let function = self.word(c, "function");
        if !(function || self.word(c, "sub")) || !self.punct(c + 1, "(") {
            return None;
        }
        if c > 0 && (self.word(c - 1, "end") || self.word(c - 1, "exit") || self.punct(c - 1, "."))
        {
            return None;
        }
        let close = self.parens[c + 1]?;
        (self.nl(close + 1) || self.word(close + 1, "as")).then_some(function)
    }

    fn push(&mut self, name: String, kind: SymbolKind, lang: &str, first: usize, last: usize) {
        if self.frames.len() > MAX_DEPTH {
            return;
        }
        let span = span_between(&self.toks[first].span, &self.toks[last].span);
        self.out
            .push(SymbolDecl::new(name, kind, Some(lang.to_string()), span));
    }

    fn in_type(&self) -> Option<&'static str> {
        self.frames
            .last()
            .map(|f| f.kind)
            .filter(|k| *k != "namespace")
    }

    /// Closes the innermost frame, which ends at `last`.
    fn close(&mut self, last: usize) {
        if let Some(f) = self.frames.pop() {
            if let Some(s) = f.symbol {
                let last = last.max(f.first);
                self.out[s].span = span_between(&self.toks[f.first].span, &self.toks[last].span);
            }
        }
    }

    fn run(&mut self) {
        let n = self.toks.len();
        let mut c = 0;
        while c < n {
            let to = self.directives(c);
            if to > c {
                c = to;
                continue;
            }
            if !self.stmt_start(c) {
                c += 1;
                continue;
            }
            c = self.statement(c).max(c + 1);
        }
        while !self.frames.is_empty() {
            self.close(n - 1);
        }
    }

    /// Passes the directives before `c`; returns where to go on: `c`, or
    /// past the later branches of an `#If` whose first branch left a block
    /// open.
    fn directives(&mut self, c: usize) -> usize {
        while let Some(d) = self.dirs.get(self.dir).filter(|d| d.at <= c) {
            let at = d.at;
            match d.kind {
                DirKind::If => {
                    // One before `c` is inside what was just passed.
                    if at == c {
                        self.if_depth[self.dir] = self.frames.len();
                    }
                }
                DirKind::Else { open, end } => {
                    if at == c && self.if_depth[open] != self.frames.len() {
                        if let Some(e) = self.dirs.get(end) {
                            let to = e.at;
                            self.dir = end + 1;
                            if to > c {
                                return to;
                            }
                            continue;
                        }
                    }
                }
                DirKind::End => {}
            }
            self.dir += 1;
        }
        c
    }

    /// The statement at `c`; returns where to go on.
    fn statement(&mut self, c: usize) -> usize {
        // Attributes, on their own lines or not.
        let mut k = c;
        let mut first = c;
        while self.punct(k, "<") {
            let Some(close) = self.attributes(k) else {
                return k + 1;
            };
            // An attribute of the file is a statement of its own.
            let of_file = (self.word(k + 1, "assembly") || self.word(k + 1, "module"))
                && self.punct(k + 2, ":");
            k = close + 1;
            if of_file {
                first = k;
            }
        }
        // Modifiers.
        let modifiers = k;
        let mut must_override = false;
        while let Some(m) = self.one_of(k, MODIFIERS) {
            must_override |= m == "mustoverride";
            k += 1;
            if self.nl(k) {
                return k;
            }
        }
        while (self.word(k, "async") || self.word(k, "iterator")) && self.name(k + 1) {
            // `Async` may also name a field or an enum member.
            if self.word(k + 1, "as") {
                break;
            }
            k += 1;
        }
        if k == modifiers && self.word(k, "end") && !self.nl(k + 1) {
            return self.end_statement(k);
        }
        let in_type = self.in_type();
        if let Some(kind) = self.one_of(k, TYPES) {
            if !self.name(k + 1) {
                return k + 1;
            }
            // An enum holds no types: its `End` is missing.
            if in_type == Some("enum") {
                self.close(first - 1);
            }
            let name = self.text(k + 1).to_string();
            self.open(kind, name, SymbolKind::Type, first, k + 1);
            return k + 2;
        }
        if self.word(k, "namespace") && self.name(k + 1) {
            let mut last = k + 1;
            let mut name = self.text(last).to_string();
            while self.punct(last + 1, ".") && self.is_ident(last + 2) {
                last += 2;
                name.push('.');
                name.push_str(self.text(last));
            }
            self.open("namespace", name, SymbolKind::Module, first, last);
            return last + 1;
        }
        if in_type == Some("enum") {
            if k == modifiers && self.is_ident(k) && !self.goes_on(k) {
                let end = self.stmt_end(k + 1);
                let name = self.text(k).to_string();
                self.push(name, SymbolKind::Constant, "enum_member", first, end - 1);
                return end;
            }
            return k + 1;
        }
        let bodiless = must_override || in_type == Some("interface");
        if self.word(k, "sub") || self.word(k, "function") {
            return self.procedure(first, k, bodiless);
        }
        if self.word(k, "operator") && !self.nl(k + 1) {
            return self.operator(first, k);
        }
        if self.word(k, "property") && self.name(k + 1) {
            return self.property(first, k, bodiless);
        }
        let custom = self.word(k, "custom") && self.word(k + 1, "event") && self.name(k + 1);
        if custom || self.word(k, "event") {
            let n = k + 1 + usize::from(custom);
            if !self.name(n) {
                return n;
            }
            let end = self.stmt_end(n + 1);
            let (last, next) = if custom {
                self.block(end, "event", n)
            } else {
                (end - 1, end)
            };
            let name = self.text(n).to_string();
            self.push(name, SymbolKind::Variable, "event", first, last);
            return next;
        }
        if self.word(k, "delegate") && (self.word(k + 1, "sub") || self.word(k + 1, "function")) {
            if !self.name(k + 2) {
                return k + 2;
            }
            let end = self.stmt_end(k + 3);
            let name = self.text(k + 2).to_string();
            self.push(name, SymbolKind::Type, "delegate", first, end - 1);
            return end;
        }
        if self.word(k, "declare") {
            let charset = self
                .one_of(k + 1, &["ansi", "unicode", "auto"])
                .map_or(0, |_| 1);
            let n = k + 2 + charset;
            if !(self.word(n - 1, "sub") || self.word(n - 1, "function")) || !self.name(n) {
                return k + 1;
            }
            let end = self.stmt_end(n + 1);
            let name = self.text(n).to_string();
            let kind = self.callable();
            self.push(name, kind, "declare", first, end - 1);
            return end;
        }
        let constant = self.word(k, "const");
        if constant || k > modifiers {
            // `Const` may come before more modifiers (`Const Public`, rare).
            k += usize::from(constant);
            while constant && self.one_of(k, MODIFIERS).is_some() {
                k += 1;
            }
            return self.fields(first, k, constant);
        }
        k + 1
    }

    /// Opens a namespace or type named at `last`.
    fn open(
        &mut self,
        kind: &'static str,
        name: String,
        sk: SymbolKind,
        first: usize,
        last: usize,
    ) {
        let symbol = (self.frames.len() < MAX_DEPTH).then_some(self.out.len());
        if symbol.is_some() {
            self.push(name, sk, kind, first, last);
        }
        self.frames.push(Frame {
            kind,
            symbol,
            first,
        });
    }

    /// `End X` at `c`: closes the innermost open `X` and what is open
    /// inside it.
    fn end_statement(&mut self, c: usize) -> usize {
        let kind = self
            .one_of(c + 1, TYPES)
            .or_else(|| self.one_of(c + 1, &["namespace"]));
        if let Some(kind) = kind {
            // Frames above the cap are not searched: a run of stray `End`s
            // under a deep stack stays linear.
            let at = self
                .frames
                .iter()
                .rev()
                .take(MAX_DEPTH)
                .position(|f| f.kind == kind);
            if let Some(at) = at {
                for _ in 0..at {
                    self.close(c - 1);
                }
                self.close(c + 1);
            }
        }
        c + 2
    }

    /// The `>` of the attributes opened by the `<` at `c`: on its logical
    /// line (it goes on after a `,`, and inside parentheses).
    fn attributes(&self, c: usize) -> Option<usize> {
        let mut k = c + 1;
        while k < self.toks.len() {
            if self.punct(k, ">") {
                return Some(k);
            }
            let goes_on = self.punct(k - 1, ",") || self.punct(k - 1, "<") || self.punct(k, ",");
            if self.punct(k, "<") || (self.toks[k].nl && !goes_on) {
                return None;
            }
            k = self.parens[k].map_or(k + 1, |close| close + 1);
        }
        None
    }

    /// Whether the token at `c` goes on with the statement before it.
    fn goes_on(&self, c: usize) -> bool {
        let Some(p) = c.checked_sub(1) else {
            return false;
        };
        let after = matches!(
            self.text(p),
            "," | "(" | "{" | "=" | "+" | "-" | "*" | "/" | "\\" | "^" | "&" | "<" | "."
        ) && self.toks[p].class != TokenClass::Literal;
        let after = after || (self.one_of(p, BINARY).is_some() && p > 0 && !self.punct(p - 1, "."));
        after || self.punct(c, ".") || self.punct(c, ")") || self.punct(c, "}")
    }

    /// The end (exclusive) of the statement whose tokens go on at `c`: the
    /// next line that does not continue it, or a `:`. Brackets and
    /// multi-line lambdas are passed as a whole.
    fn stmt_end(&self, c: usize) -> usize {
        self.stmt_end_or_comma(c, false, false)
    }

    fn stmt_end_or_comma(&self, mut c: usize, comma: bool, query: bool) -> usize {
        let start = c;
        while c < self.toks.len() {
            if self.separator(c) || (comma && self.punct(c, ",")) {
                break;
            }
            if self.toks[c].nl {
                // A line that declares ends any statement, however it ended.
                let new = self.declares(c) || self.word(c, "end") || self.punct(c, "<");
                let query = query && self.one_of(c, QUERY).is_some();
                // `a >` and `From`, whose `{` stands on the next line. (Not in
                // `goes_on`: a line after `<Attribute>` starts anew.)
                let more = c > start && self.punct(c - 1, ">") || self.punct(c, "{");
                if new || !(self.goes_on(c) || query || more) {
                    break;
                }
            }
            c = match (self.parens[c], self.lambdas[c]) {
                (Some(close), _) => close + 1,
                (_, Lambda::To(end)) => end + 1,
                _ => c + 1,
            };
        }
        c.max(start)
    }

    /// The block of kind `kind` whose body starts at `c`: its last token
    /// and where to go on. Without its `End`, it ends at `header`.
    fn block(&mut self, mut c: usize, kind: &str, header: usize) -> (usize, usize) {
        let from = c;
        let n = self.toks.len();
        // Directives of the header are behind.
        while self.dirs.get(self.dir).is_some_and(|d| d.at < from) {
            self.dir += 1;
        }
        let mut dir = self.dir;
        while c < n {
            // Later branches of an `#If` opened before the body belong to
            // another header.
            while let Some(d) = self.dirs.get(dir).filter(|d| d.at <= c) {
                dir += 1;
                if let DirKind::Else { open, end } = d.kind {
                    if self.dirs[open].at < from {
                        if let Some(e) = self.dirs.get(end) {
                            c = c.max(e.at);
                            dir = end + 1;
                        }
                    }
                }
            }
            if c >= n {
                break;
            }
            if self.stmt_start(c) {
                if self.word(c, "end") && !self.nl(c + 1) {
                    if self.word(c + 1, kind) {
                        self.dir = dir;
                        return (c + 1, c + 2);
                    }
                    let outer = self.one_of(c + 1, TYPES).is_some()
                        || self.word(c + 1, "namespace")
                        || self.word(c + 1, "property");
                    if outer {
                        return (header, c);
                    }
                    c += 2;
                    continue;
                }
                if self.declares(c) {
                    return (header, c);
                }
            }
            c = match self.lambdas[c] {
                Lambda::To(end) => end + 1,
                _ => c + 1,
            };
        }
        (header, n)
    }

    /// A procedure's kind: a method in a type.
    fn callable(&self) -> SymbolKind {
        if self.in_type().is_some() {
            SymbolKind::Method
        } else {
            SymbolKind::Function
        }
    }

    /// `Sub NAME(...)` or `Function NAME(...)` with its keyword at `k`.
    fn procedure(&mut self, first: usize, k: usize, bodiless: bool) -> usize {
        let n = k + 1;
        if !self.name(n) {
            return n;
        }
        let lang = if self.word(k, "sub") {
            "sub"
        } else {
            "function"
        };
        let name = self.text(n).to_string();
        let end = self.stmt_end(n + 1);
        let (last, next) = if bodiless {
            (end - 1, end)
        } else {
            self.block(end, lang, end - 1)
        };
        let constructor = lang == "sub" && self.word(n, "new");
        let lang = if constructor { "constructor" } else { lang };
        let kind = self.callable();
        self.push(name, kind, lang, first, last);
        next
    }

    /// `Operator +(...)` with its keyword at `k`.
    fn operator(&mut self, first: usize, k: usize) -> usize {
        let mut name = String::from("Operator ");
        let mut n = k + 1;
        // At most `<>`, `>=`, `<<`, ... or a word.
        while n <= k + 2 && !self.nl(n) && !self.punct(n, "(") {
            name.push_str(self.text(n));
            n += 1;
        }
        if n == k + 1 {
            return n;
        }
        let end = self.stmt_end(n);
        let (last, next) = self.block(end, "operator", end - 1);
        let kind = self.callable();
        self.push(name, kind, "operator", first, last);
        next
    }

    /// `Property NAME ...` with its keyword at `k`.
    fn property(&mut self, first: usize, k: usize, bodiless: bool) -> usize {
        let n = k + 1;
        let end = self.stmt_end(n + 1);
        let (last, next) = if !bodiless && self.accessor(end) {
            self.block(end, "property", end - 1)
        } else {
            (end - 1, end)
        };
        let name = self.text(n).to_string();
        self.push(name, SymbolKind::Variable, "property", first, last);
        next
    }

    /// Whether an accessor (`Get`, `Private Set(...)`) starts at `c`.
    fn accessor(&self, mut c: usize) -> bool {
        while self.separator(c) {
            c += 1;
        }
        while self.punct(c, "<") {
            match self.attributes(c) {
                Some(close) => c = close + 1,
                None => return false,
            }
        }
        while self.one_of(c, MODIFIERS).is_some() || self.word(c, "iterator") {
            c += 1;
        }
        (self.word(c, "get") || self.word(c, "set"))
            && (self.nl(c + 1) || self.punct(c + 1, "(") || self.separator(c + 1))
    }

    /// The fields of a declaration whose first name is at `n`.
    fn fields(&mut self, first: usize, mut n: usize, constant: bool) -> usize {
        if !matches!(self.in_type(), Some("module" | "class" | "structure")) {
            return n;
        }
        let (kind, lang) = if constant {
            (SymbolKind::Constant, "const")
        } else {
            (SymbolKind::Variable, "field")
        };
        let mut from = first;
        loop {
            if !self.is_ident(n) {
                return n;
            }
            // The commas of a query are not between names.
            let query = self.query_ahead(n + 1);
            let end = self.stmt_end_or_comma(n + 1, !query, query);
            let name = self.text(n).to_string();
            self.push(name, kind, lang, from, end - 1);
            if !self.punct(end, ",") {
                return end;
            }
            from = end + 1;
            n = end + 1;
        }
    }

    /// Whether a query (`= From x In y`) is the initializer of the name
    /// before `c`, before any comma.
    fn query_ahead(&self, mut c: usize) -> bool {
        while c < self.toks.len() && !(self.toks[c].nl || self.punct(c, ",")) {
            if self.punct(c, "=") {
                return (self.word(c + 1, "from") || self.word(c + 1, "aggregate"))
                    && self.is_ident(c + 2);
            }
            c = self.parens[c].map_or(c + 1, |close| close + 1);
        }
        false
    }
}

#[cfg(test)]
mod tests;
