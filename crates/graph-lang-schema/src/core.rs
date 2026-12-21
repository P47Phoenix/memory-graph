//! The shared core of the Protobuf and GraphQL scanners: a code-token view
//! with a linear closer table, the lexical checks that decide `has_errors`,
//! and symbol candidates kept under the caps.
use graph_core::scan::{code_close_table, span_between};
use graph_core::{Extraction, SymbolDecl, SymbolKind, TokenClass, TokenDecl};

/// Most symbols kept per file. Schema files are declarations a person
/// wrote, not data: the largest real ones measured have about 16,000
/// symbols (googleapis' `compute/v1/compute.proto`: 16,076), and GitHub's,
/// Saleor's and Artsy's public GraphQL schemas 10,000 to 14,000, so the cap
/// sits above them and only bounds adversarial or generated input. There
/// is no separate budget for deeper levels (the config and XML crates keep
/// level 3 only below 2,000): in a schema a deeper symbol is a field of a
/// nested message or a value of a nested enum, as useful as a top-level
/// one, and the rank order in [`keep`] already keeps every declaration
/// before any field.
pub const MAX_SYMBOLS: usize = 20_000;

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
            c @ (")" | "]" | "}") if stack.pop() != Some(c) => return false,
            _ => {}
        }
    }
    stack.is_empty()
}

/// Whether a quoted literal token `text` opened by `open` (`"` or `"""`) is
/// closed: the tokenizer ends a literal at its first unescaped closing quote
/// and runs an unterminated one to the end of the input, so it is closed
/// when it holds such a quote. Backslash escapes as in the tokenizer.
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
            return true;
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
    /// A field or value (no body of declarations).
    pub leaf: bool,
}

/// Which candidates are kept, at most [`MAX_SYMBOLS`]: first every
/// declaration (Protobuf messages, enums, services, rpcs, oneofs, groups,
/// extends, the package; GraphQL definitions and operations), then fields
/// and enum values, each group in document order. So a file over the cap
/// keeps all its declarations before it drops a field, and a symbol is
/// never kept without the declarations enclosing it.
pub(crate) fn keep(cands: &[Cand]) -> Vec<bool> {
    let mut keep = vec![false; cands.len()];
    let mut total = 0;
    for leaves in [false, true] {
        for (i, c) in cands.iter().enumerate() {
            if c.leaf == leaves && total < MAX_SYMBOLS && !c.name.is_empty() {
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
