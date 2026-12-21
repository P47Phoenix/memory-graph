//! INI: a line scanner. `[section]` headers, `key = value` / `key: value`
//! entries (the first `=`, or `:` followed by a blank or the line end,
//! splits them; a key is one or two words without `{ } ( ) [ ] $ " ' * < >
//! ; & / :`, a backtick or a tab, and a header has nothing but a comment
//! after its `]`, so code and other config syntax in a non-INI `.cfg`, such
//! as HAProxy directives or OpenOCD Tcl, give no symbols), full-line `;` and `#`
//! comments (one Comment token each; a `;` or `#` after a value is part of
//! the value, as in Python's `configparser`). A line indented further than
//! the key before it continues that key's value (`setup.cfg`'s
//! `install_requires =` lists), so it is part of the key's span and never a
//! key itself; keys indented under a header (git-config style) are keys,
//! but an indented line before the first header is not.
//! Lines that are neither are tokens only. Each line is tokenized on its
//! own.
use crate::{line_end, trim_cr, Out, PLAIN_TOKENIZER as PLAIN};
use graph_core::{Extraction, SymbolKind, TokenClass};

pub(crate) fn extract(src: &str) -> Extraction {
    let b = src.as_bytes();
    let mut out = Out::new(src);
    let mut section: Option<usize> = None;
    // The open key: (symbol slot, indentation in bytes).
    let mut key: Option<(Option<usize>, usize)> = None;
    let mut seen_header = false;
    let mut ls = if src.starts_with('\u{feff}') { 3 } else { 0 };
    while ls < b.len() {
        let nl = line_end(b, ls);
        let le = trim_cr(b, ls, nl);
        let next = nl + 1;
        let mut c = ls;
        while c < le && (b[c] == b' ' || b[c] == b'\t') {
            c += 1;
        }
        let indent = c - ls;
        if c == le {
            ls = next;
            continue;
        }
        if b[c] == b';' || b[c] == b'#' {
            let mut e = le;
            while e > c && (b[e - 1] == b' ' || b[e - 1] == b'\t') {
                e -= 1;
            }
            out.lit(c, e, TokenClass::Comment);
            ls = next;
            continue;
        }
        if key.is_some_and(|(_, ki)| indent > ki) {
            // A continuation line.
            out.chunk(c, le, PLAIN);
            ls = next;
            continue;
        }
        if let Some((slot, _)) = key.take() {
            out.close(slot);
        }
        let close = (b[c] == b'[')
            .then(|| b[c + 1..le].iter().position(|&x| x == b']'))
            .flatten()
            .map(|r| c + 1 + r);
        let header = close.filter(|&r| {
            r > c + 1 && !b[c + 1..r].contains(&b'[') && {
                let mut q = r + 1;
                while q < le && (b[q] == b' ' || b[q] == b'\t') {
                    q += 1;
                }
                q == le || b[q] == b';' || b[q] == b'#'
            }
        });
        if let Some(r) = header {
            seen_header = true;
            out.close(section);
            let first = out.tokens.len();
            out.chunk(c, r + 1, PLAIN);
            section = out.open(&src[c + 1..r], SymbolKind::Module, "section", first, 1);
            rest(&mut out, b, r + 1, le);
        } else {
            let first = out.tokens.len();
            out.chunk(c, le, PLAIN);
            // An indented line before any header is not a key: the indented
            // directives of HAProxy and similar `.cfg` files.
            let may_key = indent == 0 || seen_header;
            if let Some(s) = separator(b, c, le).filter(|&s| may_key && plain_key(&b[c..s])) {
                let level = if seen_header { 2 } else { 1 };
                let slot = out.open(&src[c..s], SymbolKind::Variable, "key", first, level);
                key = Some((slot, indent));
            }
        }
        ls = next;
    }
    if let Some((slot, _)) = key {
        out.close(slot);
    }
    out.close(section);
    out.finish(false)
}

/// The key/value separator of the line `b[c..le]`: the first `=`, or the
/// first `:` followed by a blank or the line end, whichever comes first
/// (so `host:port` in a non-INI `.cfg` is not one).
fn separator(b: &[u8], c: usize, le: usize) -> Option<usize> {
    (c..le).find(|&i| {
        b[i] == b'=' || (b[i] == b':' && (i + 1 == le || b[i + 1] == b' ' || b[i + 1] == b'\t'))
    })
}

/// Whether the text before a separator looks like an INI key: one or two
/// words (spaces and tabs around it trimmed), none of them holding the
/// characters that mark code or other config syntax (`if { $x == 1 }` and
/// `[info exists X] &&` in a Tcl `.cfg`, `bind *:80` or `server s1
/// 127.0.0.1` in HAProxy), and no tab inside.
fn plain_key(key: &[u8]) -> bool {
    let mut a = 0;
    let mut e = key.len();
    while a < e && (key[a] == b' ' || key[a] == b'\t') {
        a += 1;
    }
    while e > a && (key[e - 1] == b' ' || key[e - 1] == b'\t') {
        e -= 1;
    }
    let key = &key[a..e];
    let words = key.split(|&c| c == b' ').filter(|w| !w.is_empty()).count();
    (1..=2).contains(&words)
        && !key.iter().any(|c| {
            matches!(
                c,
                b'{' | b'}'
                    | b'('
                    | b')'
                    | b'['
                    | b']'
                    | b'$'
                    | b'"'
                    | b'\''
                    | b'*'
                    | b'<'
                    | b'>'
                    | b';'
                    | b'&'
                    | b'/'
                    | b':'
                    | b'`'
                    | b'\t'
            )
        })
}

/// After a header's `]`: a comment, or other text as tokens.
fn rest(out: &mut Out, b: &[u8], p: usize, le: usize) {
    let mut p = p;
    while p < le && (b[p] == b' ' || b[p] == b'\t') {
        p += 1;
    }
    if p < le && (b[p] == b';' || b[p] == b'#') {
        let mut e = le;
        while e > p && (b[e - 1] == b' ' || b[e - 1] == b'\t') {
            e -= 1;
        }
        out.lit(p, e, TokenClass::Comment);
    } else {
        out.chunk(p, le, PLAIN);
    }
}
