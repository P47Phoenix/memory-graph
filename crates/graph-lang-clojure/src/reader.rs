//! The elements of Clojure's reader over the tokens of [`crate::lex`], and
//! the forms they make. Nothing here recurses.
use graph_core::scan::span_between;
use graph_core::{Span, TokenClass, TokenDecl};

/// What an element is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// `(`, `[` or `{`.
    Open,
    Close,
    /// A symbol, a keyword, or a number.
    Atom,
    /// A string, regex or character.
    Literal,
    /// `'`, `` ` ``, `~`, `~@`, `@`: the next form is no plain code.
    Quote,
    /// `^`: the next form is metadata of the one after it.
    Meta,
    /// `#_`: the next form is not read.
    Discard,
    /// `#?`: the next list has a form for each platform.
    Conditional,
    /// `#?@`: as `#?`, with sequences of forms.
    Splice,
    /// `#inst`, `#js`, the `#` of `#(` and `#=(`: reads the next form.
    Tag,
    /// The `#` of `#{` and `#^`, the `#:a` of `#:a{`: part of the next form.
    Prefix,
}

/// An element: the tokens `first..=last`.
#[derive(Debug)]
pub struct Elem {
    pub kind: Kind,
    pub first: usize,
    pub last: usize,
}

/// A form: the elements `start..end`, of which `base` is the first after
/// its metadata and other prefixes.
#[derive(Debug)]
pub struct Form {
    pub start: usize,
    pub base: usize,
    pub end: usize,
    /// Quoted, unquoted, dereferenced or tagged.
    pub quoted: bool,
    /// Prefixed with `#?` or `#?@`.
    pub conditional: bool,
    /// Prefixed with `#?@`.
    pub splice: bool,
}

pub struct Reader<'a> {
    /// Code tokens (comments dropped).
    pub toks: Vec<&'a TokenDecl>,
    pub elems: Vec<Elem>,
    /// The closer of each opening element that has one.
    pub closes: Vec<Option<usize>>,
}

/// Whether a token always stands alone: no part of a name.
fn delimiter(t: &TokenDecl) -> bool {
    match t.class {
        TokenClass::Literal => t.text.starts_with(['"', '#', '\\']),
        _ => matches!(
            t.text.as_str(),
            "(" | ")" | "[" | "]" | "{" | "}" | "," | "`" | "~" | "@" | "^" | "#_"
        ),
    }
}

impl<'a> Reader<'a> {
    pub fn new(toks: Vec<&'a TokenDecl>) -> Self {
        let adjacent = |t: usize| t > 0 && toks[t - 1].span.end == toks[t].span.start;
        let mut elems: Vec<Elem> = Vec::new();
        let mut t = 0;
        while t < toks.len() {
            let first = t;
            t += 1;
            let mut kind = match toks[first].text.as_str() {
                "," => continue,
                "(" | "[" | "{" => Kind::Open,
                ")" | "]" | "}" => Kind::Close,
                "'" | "`" | "~" | "@" => Kind::Quote,
                "^" => Kind::Meta,
                "#_" => Kind::Discard,
                _ if delimiter(toks[first]) => Kind::Literal,
                _ => {
                    // The rest of a name.
                    while t < toks.len() && adjacent(t) && !delimiter(toks[t]) {
                        t += 1;
                    }
                    Kind::Atom
                }
            };
            if toks[first].text == "#" && kind == Kind::Atom {
                kind = match toks.get(first + 1).filter(|_| t > first + 1) {
                    None if t >= toks.len() || !adjacent(t) => continue,
                    None if toks[t].text == "(" => Kind::Tag,
                    None => Kind::Prefix,
                    Some(n) => match n.text.as_str() {
                        "?" if t == first + 2 => {
                            if t < toks.len() && adjacent(t) && toks[t].text == "@" {
                                t += 1;
                                Kind::Splice
                            } else {
                                Kind::Conditional
                            }
                        }
                        ":" => Kind::Prefix,
                        // `#'x`, `##Inf`; alone (`#'~x`) as a quote.
                        "'" if t == first + 2 => Kind::Quote,
                        "'" | "#" => Kind::Atom,
                        _ => Kind::Tag,
                    },
                };
            }
            elems.push(Elem {
                kind,
                first,
                last: t - 1,
            });
        }
        let mut r = Reader {
            closes: vec![None; elems.len()],
            toks,
            elems,
        };
        r.brackets();
        r
    }

    /// Matches the brackets. A closer without an opener is ignored; one that
    /// skips openers leaves them unmatched.
    fn brackets(&mut self) {
        let mut open: Vec<(u8, usize)> = Vec::new();
        let mut count = [0usize; 128];
        for e in 0..self.elems.len() {
            let b = self.toks[self.elems[e].first].text.as_bytes()[0];
            let kind = match (self.elems[e].kind, b) {
                (Kind::Open, _) => {
                    open.push((b, e));
                    count[b as usize] += 1;
                    continue;
                }
                (Kind::Close, b')') => b'(',
                (Kind::Close, b']') => b'[',
                (Kind::Close, _) => b'{',
                _ => continue,
            };
            if count[kind as usize] == 0 {
                continue;
            }
            while let Some((b, at)) = open.pop() {
                count[b as usize] -= 1;
                if b == kind {
                    self.closes[at] = Some(e);
                    break;
                }
            }
        }
    }

    /// Whether the token at `b` starts where the one at `a` ends.
    pub fn adjacent(&self, a: usize, b: usize) -> bool {
        self.toks[a].span.end == self.toks[b].span.start
    }

    pub fn is_open(&self, e: usize, bracket: &str) -> bool {
        self.elems
            .get(e)
            .is_some_and(|x| x.kind == Kind::Open && self.toks[x.first].text == bracket)
    }

    /// Whether the bracket of `f` is that of a set.
    pub fn is_set(&self, f: &Form) -> bool {
        let before = &self.elems[f.start.max(f.base.saturating_sub(1))];
        before.kind == Kind::Prefix && before.first == before.last
    }

    /// The span of the elements `first..=last`.
    pub fn span(&self, first: usize, last: usize) -> Span {
        let (a, b) = (self.elems[first].first, self.elems[last].last);
        span_between(&self.toks[a].span, &self.toks[b].span)
    }

    /// The text of `f` if it is a bare atom (metadata aside).
    pub fn atom(&self, f: &Form) -> Option<String> {
        let x = &self.elems[f.base];
        if x.kind != Kind::Atom || f.quoted || f.conditional {
            return None;
        }
        Some(
            self.toks[x.first..=x.last]
                .iter()
                .map(|t| t.text.as_str())
                .collect(),
        )
    }

    /// End of the form at `e`, before `hi`. A discarded form is skipped with
    /// the one after it.
    fn skip(&self, mut e: usize, hi: usize) -> usize {
        // Forms still to be read.
        let mut need = 1usize;
        while need > 0 && e < hi {
            match self.elems[e].kind {
                Kind::Close => break,
                Kind::Meta | Kind::Discard => need += 1,
                Kind::Quote | Kind::Conditional | Kind::Splice | Kind::Tag | Kind::Prefix => {}
                Kind::Open => {
                    need -= 1;
                    e = self.closes[e].filter(|&x| x < hi).unwrap_or(e);
                }
                Kind::Atom | Kind::Literal => need -= 1,
            }
            e += 1;
        }
        e
    }

    /// The first form in the elements `[lo, hi)`. An opening bracket that
    /// never closes is a form of its own, a closing one is skipped.
    pub fn form(&self, lo: usize, hi: usize) -> Option<Form> {
        let mut e = lo;
        let mut start = None;
        let (mut quoted, mut conditional, mut splice) = (false, false, false);
        while e < hi {
            match self.elems[e].kind {
                Kind::Discard => {
                    e = self.skip(e + 1, hi);
                    continue;
                }
                Kind::Close => {
                    // Prefixes without a form.
                    start = None;
                    (quoted, conditional, splice) = (false, false, false);
                    e += 1;
                    continue;
                }
                _ => {}
            }
            start = start.or(Some(e));
            match self.elems[e].kind {
                Kind::Meta => {
                    e = self.skip(e + 1, hi);
                    continue;
                }
                Kind::Quote | Kind::Tag => quoted = true,
                Kind::Prefix => {}
                Kind::Conditional => conditional = true,
                Kind::Splice => (conditional, splice) = (true, true),
                Kind::Open | Kind::Atom | Kind::Literal | Kind::Close | Kind::Discard => {
                    return Some(Form {
                        start: start?,
                        base: e,
                        end: self.closes[e].filter(|&x| x < hi).unwrap_or(e) + 1,
                        quoted,
                        conditional,
                        splice,
                    });
                }
            }
            e += 1;
        }
        None
    }
}
