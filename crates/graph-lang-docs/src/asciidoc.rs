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
//!
//! Not handled: two-line (setext-style) titles from older AsciiDoc.
use crate::{cap, lines, Head};
use graph_core::SymbolKind;

pub(crate) fn heads(src: &str) -> Vec<Head> {
    let mut out = Vec::new();
    // The delimiter line that closes the open block.
    let mut block: Option<&str> = None;
    for line in lines(src) {
        let t = line.text(src).trim_end();
        if let Some(d) = block {
            if t == d || (d == "```" && t.starts_with("```") && t.bytes().all(|c| c == b'`')) {
                block = None;
            }
            continue;
        }
        if let Some(d) = delimiter(t) {
            block = Some(d);
            continue;
        }
        if t.starts_with("//") {
            continue;
        }
        if let Some((level, name)) = heading(t) {
            out.push(Head {
                start: line.start,
                level: Some(level),
                line_end: line.end,
                name: cap(name),
                kind: SymbolKind::Module,
                lang_kind: format!("h{level}"),
            });
        }
    }
    out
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
