//! Dockerfile: a logical-line scanner (continuations, comment lines inside
//! them, the `# escape=` directive, heredocs).
use crate::core::{line_end, skip_blank, trim_blank_end, trim_cr, Out, PLAIN_TOKENIZER};
use graph_core::{Extraction, SymbolKind, TokenClass};

/// Instruction words (any case), classed `keyword` when they start a line.
const INSTRUCTIONS: &[&str] = &[
    "FROM",
    "RUN",
    "CMD",
    "LABEL",
    "MAINTAINER",
    "EXPOSE",
    "ENV",
    "ADD",
    "COPY",
    "ENTRYPOINT",
    "VOLUME",
    "USER",
    "WORKDIR",
    "ARG",
    "ONBUILD",
    "STOPSIGNAL",
    "HEALTHCHECK",
    "SHELL",
];

/// Longest heredoc delimiter accepted (`<<EOF`).
const MAX_DELIMITER: usize = 64;

pub(crate) fn extract(src: &str) -> Extraction {
    let b = src.as_bytes();
    let mut out = Out::new(src);
    let mut escape = b'\\';
    let mut directives = true;
    let mut stage: Option<usize> = None;
    // A BOM is not part of the first line's text (nor a column).
    let mut i = if src.starts_with('\u{feff}') { 3 } else { 0 };
    while i < b.len() {
        let le = line_end(b, i);
        let te = trim_cr(b, i, le);
        let p = skip_blank(b, i, te);
        if p == te {
            // Blank line (a lone `\r` too).
            directives = false;
            i = le + 1;
            continue;
        }
        if b[p] == b'#' {
            if directives {
                match directive(&src[p..te]) {
                    Some(Directive::Escape(e)) => escape = e,
                    Some(Directive::Other) => {}
                    None => directives = false,
                }
            }
            out.lit(p, trim_blank_end(b, p, te), TokenClass::Comment);
            i = le + 1;
            continue;
        }
        directives = false;
        // One instruction: this line and its continuations. `segs` are the
        // code parts of each physical line (comment lines left out).
        let mut segs: Vec<(usize, usize)> = Vec::new();
        let mut line = (p, te, le);
        let first_tok = out.tokens.len();
        let before = out.last_val;
        loop {
            let (a, e, l) = line;
            let code_end = trim_blank_end(b, a, e);
            let cont = code_end > a && b[code_end - 1] == escape;
            out.chunk(a, code_end, PLAIN_TOKENIZER);
            segs.push((a, if cont { code_end - 1 } else { code_end }));
            i = l + 1;
            if !cont {
                break;
            }
            // Skip comment and blank lines inside the continuation.
            let mut next = None;
            while i < b.len() {
                let le2 = line_end(b, i);
                let te2 = trim_cr(b, i, le2);
                let p2 = skip_blank(b, i, te2);
                if p2 == te2 {
                    i = le2 + 1;
                    continue;
                }
                if b[p2] == b'#' {
                    out.lit(p2, trim_blank_end(b, p2, te2), TokenClass::Comment);
                    i = le2 + 1;
                    continue;
                }
                next = Some((p2, te2, le2));
                break;
            }
            match next {
                Some(n) => line = n,
                None => break,
            }
        }
        if first_tok >= out.tokens.len() {
            continue;
        }
        let words = words(b, &segs, escape);
        let Some(&(ka, kb)) = words.first() else {
            continue;
        };
        let keyword = src[ka..kb].to_ascii_uppercase();
        if INSTRUCTIONS.contains(&keyword.as_str())
            && out.tokens[first_tok].span.start as usize == ka
            && out.tokens[first_tok].span.end as usize == kb
        {
            out.keyword(first_tok);
        }
        let args = &words[1..];
        let level = if stage.is_some() { 2 } else { 1 };
        let mut cursor = first_tok;
        match keyword.as_str() {
            "FROM" => {
                out.close_at(stage, before);
                let mut rest = args.iter().filter(|w| !src[w.0..w.1].starts_with("--"));
                let image = rest.next();
                let alias = match (rest.next(), rest.next()) {
                    (Some(a), Some(n)) if src[a.0..a.1].eq_ignore_ascii_case("as") => Some(n),
                    _ => None,
                };
                stage = alias.or(image).and_then(|w| {
                    out.open(&src[w.0..w.1], SymbolKind::Module, "stage", first_tok, 1)
                });
            }
            "ARG" => {
                for &(a, e) in args {
                    let name_end = find_eq(b, a, e).unwrap_or(e);
                    pair(&mut out, &mut cursor, src, (a, name_end), e, "arg", level);
                }
            }
            "ENV" | "LABEL" => {
                let lk = if keyword == "ENV" { "env" } else { "label" };
                match args.first() {
                    // Legacy `ENV KEY value with spaces`: one pair.
                    Some(&(a, e)) if find_eq(b, a, e).is_none() => {
                        let end = args.last().map_or(e, |w| w.1);
                        pair(&mut out, &mut cursor, src, (a, e), end, lk, level);
                    }
                    _ => {
                        for &(a, e) in args {
                            if let Some(eq) = find_eq(b, a, e) {
                                pair(&mut out, &mut cursor, src, (a, eq), e, lk, level);
                            }
                        }
                    }
                }
            }
            _ => {}
        }
        if matches!(keyword.as_str(), "RUN" | "COPY" | "ADD") {
            for (delim, strip_tabs) in heredocs(b, &segs) {
                i = heredoc_body(&mut out, b, i, &src[delim.0..delim.1], strip_tabs);
            }
        }
    }
    out.close(stage);
    out.finish(false)
}

/// A `name[=value]` symbol: the tokens from the name through byte `end`.
fn pair(
    out: &mut Out,
    cursor: &mut usize,
    src: &str,
    name: (usize, usize),
    end: usize,
    lang_kind: &'static str,
    level: usize,
) {
    let text = unquote(&src[name.0..name.1]);
    if text.is_empty() {
        return;
    }
    if let Some((first, last)) = out.range(cursor, name.0, end) {
        let slot = out.open(text, SymbolKind::Variable, lang_kind, first, level);
        out.close_at(slot, Some(last));
    }
}

/// `text` without surrounding quotes when it is one quoted string.
fn unquote(text: &str) -> &str {
    let t = text.as_bytes();
    if t.len() >= 2 && (t[0] == b'"' || t[0] == b'\'') && t[t.len() - 1] == t[0] {
        &text[1..text.len() - 1]
    } else {
        text
    }
}

/// The first `=` in the word `b[a..e]` outside quotes.
fn find_eq(b: &[u8], a: usize, e: usize) -> Option<usize> {
    let mut quote = 0u8;
    for (i, &c) in b.iter().enumerate().take(e).skip(a) {
        match c {
            b'"' | b'\'' if quote == 0 => quote = c,
            c if c == quote => quote = 0,
            b'=' if quote == 0 => return Some(i),
            _ => {}
        }
    }
    None
}

/// The words of an instruction: runs of non-blank bytes, a quoted part
/// (`"a b"`, `'a b'`) staying in one word; a word never spans two physical
/// lines. Byte ranges, each starting and ending at a character boundary
/// (blanks and quotes are ASCII).
fn words(b: &[u8], segs: &[(usize, usize)], escape: u8) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    for &(a, e) in segs {
        let mut i = a;
        loop {
            while i < e && matches!(b[i], b' ' | b'\t' | b'\r') {
                i += 1;
            }
            if i >= e {
                break;
            }
            let start = i;
            let mut quote = 0u8;
            while i < e {
                let c = b[i];
                if quote == 0 && (c == b' ' || c == b'\t' || c == b'\r') {
                    break;
                }
                if c == escape && quote != b'\'' && i + 1 < e && b[i + 1].is_ascii() {
                    i += 2;
                    continue;
                }
                if quote == 0 && (c == b'"' || c == b'\'') {
                    quote = c;
                } else if c == quote {
                    quote = 0;
                }
                i += 1;
            }
            out.push((start, i));
        }
    }
    out
}

/// Heredoc openers in an instruction, in order: (delimiter byte range,
/// `<<-`). `<<EOF`, `<<-EOF`, `<<"EOF"`, `<<'EOF'`; the delimiter is a
/// name (`[A-Za-z_][A-Za-z0-9_]*`), so `1<<2` is not one.
fn heredocs(b: &[u8], segs: &[(usize, usize)]) -> Vec<((usize, usize), bool)> {
    let mut found = Vec::new();
    for &(a, e) in segs {
        let mut i = a;
        while i + 2 < e {
            if b[i] != b'<' || b[i + 1] != b'<' || (i > a && b[i - 1] == b'<') {
                i += 1;
                continue;
            }
            let mut j = i + 2;
            let dash = j < e && b[j] == b'-';
            if dash {
                j += 1;
            }
            let quote = if j < e && (b[j] == b'"' || b[j] == b'\'') {
                j += 1;
                b[j - 1]
            } else {
                0
            };
            let ns = j;
            if j < e && (b[j].is_ascii_alphabetic() || b[j] == b'_') {
                j += 1;
                while j < e && (b[j].is_ascii_alphanumeric() || b[j] == b'_') {
                    j += 1;
                }
            }
            let ok = j > ns
                && j - ns <= MAX_DELIMITER
                && (quote == 0 || (j < e && b[j] == quote));
            if ok {
                found.push(((ns, j), dash));
                i = j;
            } else {
                i += 2;
            }
        }
    }
    found
}

/// Tokenizes a heredoc body from line start `i` through its delimiter line
/// (or the end of input) and returns the index after it.
fn heredoc_body(out: &mut Out, b: &[u8], mut i: usize, delim: &str, strip_tabs: bool) -> usize {
    while i < b.len() {
        let le = line_end(b, i);
        let te = trim_cr(b, i, le);
        let mut p = i;
        if strip_tabs {
            while p < te && b[p] == b'\t' {
                p += 1;
            }
        }
        out.chunk(i, te, PLAIN_TOKENIZER);
        i = le + 1;
        if &b[p..te] == delim.as_bytes() {
            break;
        }
    }
    i
}

enum Directive {
    Escape(u8),
    Other,
}

/// A parser directive line (`# escape=\``, `# syntax=...`, `# check=...`);
/// `None` for an ordinary comment.
fn directive(line: &str) -> Option<Directive> {
    let rest = line.strip_prefix('#')?;
    let (key, value) = rest.split_once('=')?;
    let key = key.trim_matches([' ', '\t']).to_ascii_lowercase();
    let value = value.trim_matches([' ', '\t']);
    match key.as_str() {
        "escape" => match value {
            "\\" => Some(Directive::Escape(b'\\')),
            "`" => Some(Directive::Escape(b'`')),
            _ => None,
        },
        "syntax" | "check" => Some(Directive::Other),
        _ => None,
    }
}
