//! AsciiDoc headings.
//!
//! - A heading is one to six `=` (or Markdown-style `#`) in the first column,
//!   a space or tab, then text; an optional closing run of the same marker
//!   after a space is not part of the name. The level is the number of
//!   markers (`= Document title` is 1, `== Section` is 2).
//! - Skipped: delimited blocks, from a delimiter line to the same line again
//!   (listing `----`, literal `....`, passthrough `++++`, comment `////`,
//!   example `====`, sidebar `****`, quote `____`, four or more of the
//!   character; open block `--`; tables `|===`, `,===`, `:===`, `!===`; and
//!   fenced ```` ``` ```` code), so a heading-like line inside one is not a
//!   section; and `//` comment lines.
//! - Two-line (setext-style) titles: a line starting with a letter or digit
//!   followed by an underline of `=`, `-`, `~`, `^` or `+` (levels 1 to 5)
//!   whose length differs from the title's by at most one character, as in
//!   Asciidoctor. Such an underline is a title, not a block delimiter.
use crate::{cap, lines, Head, Line};
use graph_core::SymbolKind;

pub(crate) fn heads(src: &str) -> Vec<Head> {
    let mut out = Vec::new();
    // The delimiter line that closes the open block.
    let mut block: Option<&str> = None;
    // The previous line, if it is text that a two-line title could start.
    let mut prev: Option<Line> = None;
    for line in lines(src) {
        let t = line.text(src).trim_end();
        if let Some(d) = block {
            if t == d || (d == "```" && t.starts_with("```") && t.bytes().all(|c| c == b'`')) {
                block = None;
            }
            continue;
        }
        let title = prev.take();
        if let Some(p) = title {
            let name = p.text(src).trim_end();
            if let Some(level) = underline(t, name) {
                out.push(head(p.start, level, name, line.end));
                continue;
            }
        }
        if let Some(d) = delimiter(t) {
            block = Some(d);
            continue;
        }
        if t.starts_with("//") {
            continue;
        }
        if let Some((level, name)) = heading(t) {
            out.push(head(line.start, level, name, line.end));
            continue;
        }
        if t.starts_with(char::is_alphanumeric) {
            prev = Some(line);
        }
    }
    out
}

fn head(start: usize, level: usize, name: &str, line_end: usize) -> Head {
    Head {
        start,
        level: Some(level),
        line_end,
        name: cap(name),
        kind: SymbolKind::Module,
        lang_kind: format!("h{level}"),
    }
}

/// The level a two-line title's underline `t` gives under `title`.
fn underline(t: &str, title: &str) -> Option<usize> {
    let c = *t.as_bytes().first()?;
    let level = b"=-~^+".iter().position(|&x| x == c)? + 1;
    let n = t.len();
    let m = title.chars().count();
    (n >= 2 && t != "--" && t.bytes().all(|x| x == c) && m >= 2 && n.abs_diff(m) <= 1)
        .then_some(level)
}

/// The line that closes a block opened by `t`, if `t` opens one.
fn delimiter(t: &str) -> Option<&str> {
    let b = t.as_bytes();
    let c = *b.first()?;
    if t.starts_with("```") {
        return Some("```");
    }
    if t == "--" {
        return Some(t);
    }
    let run = b.len() >= 4 && b.iter().all(|&x| x == c) && b"-.+/=*_".contains(&c);
    let table = b.len() >= 4 && b"|,:!".contains(&c) && b[1..].iter().all(|&x| x == b'=');
    (run || table).then_some(t)
}

fn heading(t: &str) -> Option<(usize, &str)> {
    let m = *t.as_bytes().first()?;
    if m != b'=' && m != b'#' {
        return None;
    }
    let level = t.bytes().take_while(|&c| c == m).count();
    if level > 6 {
        return None;
    }
    let after = &t[level..];
    if !after.starts_with([' ', '\t']) {
        return None;
    }
    let mut name = after.trim_matches([' ', '\t']);
    let closing = name.bytes().rev().take_while(|&c| c == m).count();
    if closing > 0 && closing < name.len() && name[..name.len() - closing].ends_with([' ', '\t']) {
        name = name[..name.len() - closing].trim_end_matches([' ', '\t']);
    }
    (!name.is_empty()).then_some((level, name))
}
