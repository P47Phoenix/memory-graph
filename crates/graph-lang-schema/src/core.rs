//! The shared core of the Protobuf and GraphQL scanners: a code-token view
//! with a linear closer table, the lexical checks that decide `has_errors`,
//! and symbol candidates kept under the caps.
use graph_core::scan::{code_close_table, span_between};
use graph_core::{Extraction, SymbolDecl, SymbolKind, TokenClass, TokenDecl};

/// Most symbols kept per file.
pub const MAX_SYMBOLS: usize = 5_000;

/// Symbols at level 3 and deeper are kept only while a file has fewer
/// symbols than this.
pub const MAX_DEEP_SYMBOLS: usize = 2_000;

/// Longest symbol name kept, in characters.
pub const MAX_NAME_CHARS: usize = 256;

/// Deepest nesting of declaration bodies scanned (a Protobuf message in a
/// message ...). Deeper declarations are not reported, their enclosing
/// ones are; this bounds the recursion so no input can overflow the stack.
pub const MAX_DEPTH: usize = 32;

/// `name` trimmed and cut to [`MAX_NAME_CHARS`] characters.
pub(crate) fn cap(name: &str) -> String {
    let name = name.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
    match name.char_indices().nth(MAX_NAME_CHARS) {
        Some((i, _)) => name[..i].to_string(),
        None => name.to_string(),
    }
}

/// The code tokens of a file (an index into its tokens) with their closers.
pub(crate) struct Code<'a> {
    pub tokens: &'a [TokenDecl],
    pub code: Vec<usize>,
    closes: Vec<Option<usize>>,
}

impl<'a> Code<'a> {
    pub fn new(tokens: &'a [TokenDecl], code: Vec<usize>) -> Self {
        let closes = code_close_table(tokens, &code);
        Code {
            tokens,
            code,
            closes,
        }
    }

    pub fn len(&self) -> usize {
        self.code.len()
    }

    pub fn tok(&self, c: usize) -> &TokenDecl {
        &self.tokens[self.code[c]]
    }

    /// The text of code token `c`, or `""` at or past `hi`.
    pub fn at(&self, c: usize, hi: usize) -> &str {
        if c < hi {
            &self.tok(c).text
        } else {
            ""
        }
    }

    /// Whether code token `c` (before `hi`) is an identifier.
    pub fn ident(&self, c: usize, hi: usize) -> bool {
        c < hi && self.tok(c).class == TokenClass::Identifier
    }

    /// Whether code token `c` (before `hi`) is a literal of class `Literal`
    /// starting with a digit.
    pub fn int(&self, c: usize, hi: usize) -> bool {
        c < hi
            && self.tok(c).class == TokenClass::Literal
            && self.tok(c).text.starts_with(|ch: char| ch.is_ascii_digit())
    }

    /// Whether code token `c` (before `hi`) is a `"` string literal.
    pub fn string(&self, c: usize, hi: usize) -> bool {
        c < hi && self.tok(c).class == TokenClass::Literal && self.tok(c).text.starts_with('"')
    }

    /// The code position closing the bracket at `c`, if it is before `hi`.
    pub fn close(&self, c: usize, hi: usize) -> Option<usize> {
        self.closes.get(c).copied().flatten().filter(|&x| x < hi)
    }
}

/// Whether the brackets `( ) [ ] { }` among the code tokens balance and nest.
pub(crate) fn brackets_balanced(tokens: &[TokenDecl], code: &[usize]) -> bool {
    let mut stack = Vec::new();
    for &i in code {
        let t = &tokens[i];
        if t.class == TokenClass::Literal || t.class == TokenClass::Comment {
            continue;
        }
        match t.text.as_str() {
            "(" => stack.push(")"),
            "[" => stack.push("]"),
            "{" => stack.push("}"),
            c @ (")" | "]" | "}") => {
                if stack.pop() != Some(c) {
                    return false;
                }
            }
            _ => {}
        }
    }
    stack.is_empty()
}

/// Whether a quoted literal `text` (opened by `q`, one character, or by
/// `"""`) ends with its own closing quote: the tokenizer runs an
/// unterminated one to the end of the input. Backslash escapes as in the
/// tokenizer.
pub(crate) fn quote_closed(text: &str, open: &str) -> bool {
    let Some(body) = text.strip_prefix(open) else {
        return true;
    };
    let mut esc = false;
    for (p, ch) in body.char_indices() {
        if esc {
            esc = false;
        } else if ch == '\\' {
            esc = true;
        } else if body[p..].starts_with(open) {
            return p + open.len() == body.len();
        }
    }
    false
}

/// A symbol found by a scanner, kept or dropped by [`finish`].
pub(crate) struct Cand {
    pub name: String,
    pub kind: SymbolKind,
    pub lang_kind: &'static str,
    /// First and last token (indices into the tokens, not code positions).
    pub first: usize,
    pub last: usize,
    /// 1 for a symbol inside no other symbol.
    pub level: usize,
    /// A field or value (no body of declarations).
    pub leaf: bool,
}

impl Cand {
    /// Declarations at levels 1 and 2 first, then fields and values at
    /// levels 1 and 2, then everything deeper.
    fn rank(&self) -> usize {
        if self.level >= 3 {
            2
        } else if self.leaf {
            1
        } else {
            0
        }
    }
}

/// Which candidates are kept: rank by rank ([`Cand::rank`]), each in
/// document order, ranks 0 and 1 while fewer than [`MAX_SYMBOLS`] are kept
/// and rank 2 while fewer than [`MAX_DEEP_SYMBOLS`]. So declarations (Protobuf
/// messages, services and rpcs; GraphQL types and operations) survive a
/// file with tens of thousands of fields, and a symbol is never kept
/// without the symbols enclosing it.
pub(crate) fn keep(cands: &[Cand]) -> Vec<bool> {
    let mut keep = vec![false; cands.len()];
    let mut total = 0;
    for rank in 0..3 {
        let limit = if rank == 2 {
            MAX_DEEP_SYMBOLS
        } else {
            MAX_SYMBOLS
        };
        for (i, c) in cands.iter().enumerate() {
            if c.rank() == rank && total < limit && !c.name.is_empty() {
                keep[i] = true;
                total += 1;
            }
        }
    }
    keep
}

/// The extraction: the kept candidates as symbols, or with `has_errors`
/// the tokens alone.
pub(crate) fn finish(tokens: Vec<TokenDecl>, cands: Vec<Cand>, has_errors: bool) -> Extraction {
    if has_errors {
        return Extraction {
            symbols: Vec::new(),
            tokens,
            has_errors: true,
        };
    }
    let keep = keep(&cands);
    let symbols = cands
        .into_iter()
        .zip(keep)
        .filter(|(_, k)| *k)
        .map(|(c, _)| {
            SymbolDecl::new(
                c.name,
                c.kind,
                Some(c.lang_kind.to_string()),
                span_between(&tokens[c.first].span, &tokens[c.last].span),
            )
        })
        .collect();
    Extraction {
        symbols,
        tokens,
        has_errors: false,
    }
}
