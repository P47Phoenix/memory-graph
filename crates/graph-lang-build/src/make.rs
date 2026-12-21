//! Makefile: a logical-line scanner (continuations, comments, recipe
//! context, `define` bodies, conditionals).
use crate::core::{line_end, skip_blank, trim_blank_end, trim_cr, Out, PLAIN_TOKENIZER};
use graph_core::{Extraction, SymbolKind, TokenClass};

/// Directive words, classed `keyword` when they lead a line.
const DIRECTIVES: &[&str] = &[
    "ifeq", "ifneq", "ifdef", "ifndef", "else", "endif", "define", "endef", "include", "-include",
    "sinclude", "export", "unexport", "override", "private", "vpath", "undefine",
];

const CONDITIONALS: &[&str] = &["ifeq", "ifneq", "ifdef", "ifndef", "else", "endif"];

/// Modifiers that may precede an assignment or `define`.
const MODIFIERS: &[&str] = &["export", "override", "private", "unexport"];

/// An open rule: its symbols and the last token of its recipe so far.
struct Rule {
    slots: Vec<Option<usize>>,
    last: Option<usize>,
    /// Conditional nesting depth where the rule started.
    depth: usize,
}

impl Rule {
    fn close(self, out: &mut Out) {
        for s in self.slots {
            out.close_at(s, self.last);
        }
    }
}

pub(crate) fn extract(src: &str) -> Extraction {
    let b = src.as_bytes();
    let mut out = Out::new(src);
    let mut prefix = b'\t';
    let mut rule: Option<Rule> = None;
    // Depth of `ifeq` / `ifdef` / ... nesting.
    let mut cond = 0usize;
    // An open `define`: (symbol, nesting depth).
    let mut define: Option<(Option<usize>, usize)> = None;
    // A BOM is not part of the first line's text (nor a column).
    let mut i = if src.starts_with('\u{feff}') { 3 } else { 0 };
    while i < b.len() {
        let le = line_end(b, i);
        let te = trim_cr(b, i, le);
        let p = skip_blank(b, i, te);
        if let Some((slot, depth)) = define.as_mut() {
            // A `define` body is raw text up to the matching `endef`.
            let first = out.tokens.len();
            out.chunk(p, te, PLAIN_TOKENIZER);
            let w = first_word(b, skip_modifiers(b, p, te), te);
            match &src[w.0..w.1] {
                "endef" => {
                    mark_word(&mut out, first, w);
                    *depth -= 1;
                    if *depth == 0 {
                        out.close(*slot);
                        define = None;
                    }
                }
                "define" => *depth += 1,
                _ => {}
            }
            i = le + 1;
            continue;
        }
        if b[i] == prefix && i < te && rule.is_some() {
            // A recipe line, with its `\` continuations: body, not symbols.
            if prefix != b'\t' {
                out.lit(i, i + 1, TokenClass::Punctuation);
            }
            let mut j = i;
            loop {
                let le2 = line_end(b, j);
                let te2 = trim_cr(b, j, le2);
                out.chunk(if j == i { i + 1 } else { j }, te2, PLAIN_TOKENIZER);
                j = le2 + 1;
                if !continued(b, j - 1, te2) || j >= b.len() {
                    break;
                }
            }
            if let Some(r) = rule.as_mut() {
                r.last = out.last_val;
            }
            i = j;
            continue;
        }
        if p == te {
            // A blank line keeps the rule open.
            i = le + 1;
            continue;
        }
        let tab_led = b[i] == b'\t';
        // One logical line: this physical line and its continuations, as
        // (code start, comment start, line end) per line. A comment
        // continues over a `\` line end too.
        let mut parts: Vec<(usize, usize, usize)> = Vec::new();
        let mut in_comment = false;
        let mut j = i;
        let mut start = p;
        loop {
            let le2 = line_end(b, j);
            let te2 = trim_cr(b, j, le2);
            let cs = if in_comment {
                start
            } else {
                comment_start(b, start, te2).unwrap_or(te2)
            };
            in_comment = in_comment || cs < te2;
            parts.push((start, cs, te2));
            j = le2 + 1;
            if !continued(b, le2, te2) || j >= b.len() {
                break;
            }
            start = j;
        }
        let first = out.tokens.len();
        for &(a, cs, e) in &parts {
            out.chunk(a, cs, PLAIN_TOKENIZER);
            out.lit(cs, trim_blank_end(b, cs, e), TokenClass::Comment);
        }
        i = j;
        // The code of each line, without a continuation `\`.
        let last_part = parts.len() - 1;
        let code: Vec<(usize, usize)> = parts
            .iter()
            .enumerate()
            .map(|(k, &(a, cs, _))| {
                let mut e = trim_blank_end(b, a, cs);
                if k < last_part && e > a && b[e - 1] == b'\\' {
                    e = trim_blank_end(b, a, e - 1);
                }
                (a, e)
            })
            .filter(|&(a, e)| a < e)
            .collect();
        let Some(&(ca, ce)) = code.first() else {
            // A comment line keeps the rule open.
            continue;
        };
        let lead = first_word(b, ca, ce);
        let word = &src[lead.0..lead.1];
        if DIRECTIVES.contains(&word) {
            mark_word(&mut out, first, lead);
        }
        if CONDITIONALS.contains(&word) {
            // Conditionals neither nest symbols nor end a rule.
            match word {
                "else" => {}
                "endif" => cond = cond.saturating_sub(1),
                _ => cond += 1,
            }
            continue;
        }
        let mut cursor = first;
        let body = skip_modifiers(b, ca, ce);
        // Another rule ends the open rule; so does any other line, unless it
        // sits in a conditional opened inside the rule (its recipe may go
        // on after the `endif`).
        let starts_rule = !tab_led
            && body == ca
            && matches!(find_op(b, &code, body), Some(Op::Colon(c)) if !target_specific(b, &code, c));
        if let Some(r) = rule.take() {
            if starts_rule || cond <= r.depth {
                r.close(&mut out);
            } else {
                rule = Some(r);
            }
        }
        let w = first_word(b, body, ce);
        match &src[w.0..w.1] {
            "define" => {
                mark_word(&mut out, first, w);
                let n = first_word(b, w.1, ce);
                let name = trim_op(&src[n.0..n.1]);
                let slot = out
                    .range(&mut cursor, ca, ce)
                    .and_then(|(f, _)| out.open(name, SymbolKind::Variable, "define", f, 1));
                define = Some((slot, 1));
                continue;
            }
            "include" | "-include" | "sinclude" if body == ca => {
                for (wa, we) in words_in(b, &code, w.1, usize::MAX) {
                    if let Some((f, l)) = out.range(&mut cursor, wa, we) {
                        let name = word_name(src, (wa, we));
                        let slot = out.open(&name, SymbolKind::Other, "include", f, 1);
                        out.close_at(slot, Some(l));
                    }
                }
                continue;
            }
            "vpath" | "undefine" | "endef" | "load" => continue,
            _ => {}
        }
        let end = code.last().map_or(ce, |c| c.1);
        match find_op(b, &code, body) {
            Some(Op::Assign(op)) => {
                let name_end = trim_blank_end(b, body, op);
                let name = &src[body..name_end.max(body)];
                if name.is_empty() || name.bytes().any(|c| c == b' ' || c == b'\t') {
                    continue;
                }
                if name == ".RECIPEPREFIX" {
                    prefix = recipe_prefix(b, &code, op);
                }
                if let Some((f, l)) = out.range(&mut cursor, body, end) {
                    let slot = out.open(name, SymbolKind::Variable, "variable", f, 1);
                    out.close_at(slot, Some(l));
                }
            }
            // A tab-led line outside a rule is never a rule (GNU make reads
            // it as a variable or directive, or refuses it).
            Some(Op::Colon(colon)) if !tab_led && body == ca => {
                if target_specific(b, &code, colon) {
                    continue;
                }
                let mut slots = Vec::new();
                // The first target spans the rule; the others (`a b: c`)
                // span their own names, nested in it, so a recipe hit rolls
                // up to one rule rather than a chain of equal spans.
                let mut names = first;
                let range = out.range(&mut cursor, ca, end);
                if let Some((f, _)) = range {
                    for (a, e) in words_in(b, &code, ca, colon) {
                        let name = &word_name(src, (a, e));
                        if special(name) || name == "&" {
                            continue;
                        }
                        let lk = if pattern(name) {
                            "pattern_rule"
                        } else {
                            "rule"
                        };
                        if slots.is_empty() {
                            slots.push(out.open(name, SymbolKind::Function, lk, f, 1));
                        } else if let Some((nf, nl)) = out.range(&mut names, a, e) {
                            let slot = out.open(name, SymbolKind::Function, lk, nf, 1);
                            out.close_at(slot, Some(nl));
                        }
                    }
                }
                rule = Some(Rule {
                    slots,
                    last: range.map(|r| r.1),
                    depth: cond,
                });
            }
            _ => {}
        }
    }
    if let Some(r) = rule.take() {
        r.close(&mut out);
    }
    if let Some((slot, _)) = define {
        out.close(slot);
    }
    out.finish(false)
}

/// Whether the line ending at `te` ends in an odd number of backslashes.
fn continued(b: &[u8], _le: usize, te: usize) -> bool {
    let mut k = te;
    while k > 0 && b[k - 1] == b'\\' {
        k -= 1;
    }
    (te - k) % 2 == 1
}

/// The first `#` in `b[a..e]` not escaped by a backslash.
fn comment_start(b: &[u8], a: usize, e: usize) -> Option<usize> {
    let mut i = a;
    while i < e {
        match b[i] {
            b'\\' => i += 2,
            b'#' => return Some(i),
            _ => i += 1,
        }
    }
    None
}

/// The word (run of non-blank bytes) at or after `a`, as a byte range.
fn first_word(b: &[u8], a: usize, e: usize) -> (usize, usize) {
    let a = skip_blank(b, a.min(e), e);
    let mut k = a;
    while k < e && b[k] != b' ' && b[k] != b'\t' {
        k += 1;
    }
    (a, k)
}

/// `a` moved past leading `export` / `override` / `private` / `unexport`
/// words that something follows.
fn skip_modifiers(b: &[u8], a: usize, e: usize) -> usize {
    let mut at = skip_blank(b, a, e);
    loop {
        let (wa, we) = first_word(b, at, e);
        let next = skip_blank(b, we, e);
        if next < e && MODIFIERS.iter().any(|m| m.as_bytes() == &b[wa..we]) {
            at = next;
        } else {
            return at;
        }
    }
}

/// Classes the token spanning exactly bytes `w` (from token `first` on) a
/// keyword.
fn mark_word(out: &mut Out, first: usize, w: (usize, usize)) {
    let i = (first..out.tokens.len()).find(|&k| out.tokens[k].span.start as usize >= w.0);
    if let Some(i) = i {
        let t = &out.tokens[i].span;
        if t.start as usize == w.0 && t.end as usize == w.1 {
            out.keyword(i);
        }
    }
}

/// A `define` name without a trailing assignment operator (`define X:=`).
fn trim_op(name: &str) -> &str {
    name.trim_end_matches([':', '?', '+', '!', '='])
}

/// The words of the code parts inside bytes `from..to`: split on blanks
/// outside `$(...)` / `${...}`. The nesting carries over continuation
/// lines, so `$(addprefix x/,a.o \` + `b.o)` is one word whose range spans
/// both lines (see [`word_name`]).
fn words_in(b: &[u8], code: &[(usize, usize)], from: usize, to: usize) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut depth = 0usize;
    // A word still open at the end of a part (inside `$(...)`): its start.
    let mut open: Option<usize> = None;
    let mut last_end = 0;
    for &(a, e) in code {
        let (a, e) = (a.max(from), e.min(to));
        if a >= e {
            continue;
        }
        let mut i = a;
        while i < e {
            let start = match open.take() {
                Some(s) => s,
                None => {
                    i = skip_blank(b, i, e);
                    if i >= e {
                        break;
                    }
                    i
                }
            };
            while i < e {
                match b[i] {
                    b' ' | b'\t' if depth == 0 => break,
                    b'$' if i + 1 < e && (b[i + 1] == b'(' || b[i + 1] == b'{') => {
                        depth += 1;
                        i += 1;
                    }
                    b'(' | b'{' if depth > 0 => depth += 1,
                    b')' | b'}' if depth > 0 => depth -= 1,
                    _ => {}
                }
                i += 1;
            }
            if i >= e && depth > 0 {
                open = Some(start);
            } else {
                out.push((start, i));
            }
        }
        last_end = e;
    }
    if let Some(s) = open {
        out.push((s, last_end));
    }
    out
}

/// The name of a word from [`words_in`]: its text, with a continuation
/// (`\`, the line break and the blanks around it) read as one space.
fn word_name(src: &str, (a, e): (usize, usize)) -> String {
    let mut out = String::new();
    let mut space = false;
    let mut chars = src[a..e].chars().peekable();
    while let Some(c) = chars.next() {
        let cont = c == '\\' && matches!(chars.peek(), Some('\n' | '\r'));
        if cont || matches!(c, ' ' | '\t' | '\n' | '\r') {
            space = true;
            continue;
        }
        if space && !out.is_empty() {
            out.push(' ');
        }
        space = false;
        out.push(c);
    }
    out
}

/// Whether `name` has a `%` outside `$(...)` / `${...}` (a pattern rule).
fn pattern(name: &str) -> bool {
    let b = name.as_bytes();
    let mut depth = 0usize;
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'$' if i + 1 < b.len() && (b[i + 1] == b'(' || b[i + 1] == b'{') => {
                depth += 1;
                i += 1;
            }
            b'(' | b'{' if depth > 0 => depth += 1,
            b')' | b'}' if depth > 0 => depth -= 1,
            b'%' if depth == 0 => return true,
            _ => {}
        }
        i += 1;
    }
    false
}

enum Op {
    /// An assignment; the byte where its operator starts.
    Assign(usize),
    /// A rule's `:`.
    Colon(usize),
}

/// The first assignment operator or rule colon at or after byte `from`
/// outside `$(...)` / `${...}`, scanning the code parts in order; `None`
/// past a `;`.
fn find_op(b: &[u8], code: &[(usize, usize)], from: usize) -> Option<Op> {
    let mut depth = 0usize;
    for &(a, e) in code {
        let a = a.max(from);
        let mut i = a;
        while i < e {
            let c = b[i];
            if c == b'$' && i + 1 < e && (b[i + 1] == b'(' || b[i + 1] == b'{') {
                depth += 1;
                i += 2;
                continue;
            }
            if depth > 0 {
                match c {
                    b'(' | b'{' => depth += 1,
                    b')' | b'}' => depth -= 1,
                    _ => {}
                }
                i += 1;
                continue;
            }
            match c {
                b'=' => {
                    let mut s = i;
                    if s > a && matches!(b[s - 1], b'?' | b'+' | b'!') {
                        s -= 1;
                    }
                    return Some(Op::Assign(s));
                }
                b':' => {
                    // A drive letter (`C:\x`, `C:/x`) is part of a word.
                    // (Only when more path follows and a later `:` ends
                    // the target: `a:/tmp/x` is a rule `a`.)
                    let drive = i > a
                        && b[i - 1].is_ascii_alphabetic()
                        && (i - 1 == a || matches!(b[i - 2], b' ' | b'\t'))
                        && matches!(b.get(i + 1), Some(b'\\' | b'/'))
                        && i + 2 < e
                        && !matches!(b[i + 2], b' ' | b'\t')
                        && b[i + 2..e].contains(&b':');
                    if drive {
                        i += 1;
                        continue;
                    }
                    let mut k = i;
                    while k < e && b[k] == b':' && k - i < 3 {
                        k += 1;
                    }
                    if k < e && b[k] == b'=' {
                        return Some(Op::Assign(i));
                    }
                    return Some(Op::Colon(i));
                }
                b';' => return None,
                _ => {}
            }
            i += 1;
        }
    }
    None
}

/// `t: VAR = value` (a target-specific variable, not a rule): an assignment
/// after the colon (or `::`) and before any `;`.
fn target_specific(b: &[u8], code: &[(usize, usize)], colon: usize) -> bool {
    let mut k = colon;
    while k < b.len() && b[k] == b':' {
        k += 1;
    }
    matches!(find_op(b, code, k), Some(Op::Assign(_)))
}

/// A special target such as `.PHONY` or `.SUFFIXES`: `.` and capitals.
fn special(name: &str) -> bool {
    name.len() > 1
        && name.starts_with('.')
        && name[1..]
            .bytes()
            .all(|c| c.is_ascii_uppercase() || c == b'_')
}

/// The `.RECIPEPREFIX` set by the value after the operator at `op`: its
/// first character if that is a printable ASCII byte, else a tab.
fn recipe_prefix(b: &[u8], code: &[(usize, usize)], op: usize) -> u8 {
    let Some(&(_, e)) = code.iter().find(|c| c.0 <= op && op < c.1) else {
        return b'\t';
    };
    let mut k = op;
    while k < e && b[k] != b'=' {
        k += 1;
    }
    let v = skip_blank(b, k + 1, e);
    match b.get(v) {
        Some(&c) if v < e && c.is_ascii_graphic() => c,
        _ => b'\t',
    }
}
