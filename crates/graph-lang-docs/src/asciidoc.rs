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
//! - Two-line (setext-style) titles: a line of two or more characters that
//!   does not start with `.` or a blank and holds a letter or digit (as in
//!   Asciidoctor: `` `git status` matters `` is a title), followed by an underline of `=`, `-`, `~`, `^` or `+` (levels 1 to 5)
//!   whose length differs from the title's by at most one character, as in
//!   Asciidoctor. Such an underline is a title, not a block delimiter.
//! - Titles start a block: a heading-like line inside a paragraph (after a
//!   non-blank text line) is paragraph text, as in Asciidoctor, while a
//!   delimiter line still ends the paragraph (`text` then `----` opens a
//!   listing block). Block attribute (`[...]`, the whole line) and anchor
//!   (`[[x]]`) lines end a paragraph, block title (`.Title`) lines outside a
//!   paragraph are metadata, and may precede a title, as may
//!   attribute entries (`:name:`); conditional preprocessor lines
//!   (`ifdef::`, `ifndef::`, `ifeval::`, `endif::`) are skipped and
//!   `include::` lines end a paragraph, since Asciidoctor resolves them
//!   before parsing.
use crate::{cap, lines, Head, Line};
use graph_core::SymbolKind;

pub(crate) fn heads(src: &str) -> Vec<Head> {
    let mut out = Vec::new();
    // The delimiter line that closes the open block.
    let mut block: Option<&str> = None;
    // The previous line, if it is text that a two-line title could start.
    let mut prev: Option<Line> = None;
    // Whether the previous line is paragraph text: a heading-like line
    // there is paragraph text too (a delimiter still ends the paragraph).
    let mut in_para = false;
    for line in lines(src) {
        let t = line.text(src).trim_end();
        if let Some(d) = block {
            if t == d || (d == "```" && t.starts_with("```") && t.bytes().all(|c| c == b'`')) {
                block = None;
                in_para = false;
            }
            continue;
        }
        if let Some(p) = prev.take() {
            let name = p.text(src).trim_end();
            if let Some(level) = underline(t, name) {
                out.push(head(p.start, level, name, line.end));
                in_para = false;
                continue;
            }
        }
        if let Some(d) = delimiter(t) {
            block = Some(d);
            in_para = false;
            continue;
        }
        if t.is_empty() {
            in_para = false;
            continue;
        }
        if t.starts_with("//") || preprocessor(t) {
            // Removed before parsing in Asciidoctor (comments, conditionals).
            continue;
        }
        if t.starts_with("include::") {
            // Expanded in place: the paragraph ends here.
            in_para = false;
            continue;
        }
        if (t.starts_with('[') && t.ends_with(']')) || (!in_para && block_title(t)) {
            // Block attribute, anchor or block title lines: metadata of the
            // next block, which ends any paragraph.
            in_para = false;
            continue;
        }
        if !in_para {
            if let Some((level, name)) = heading(t) {
                out.push(head(line.start, level, name, line.end));
                continue;
            }
            // Attribute entry lines may come before a title.
            if t.starts_with(':') {
                continue;
            }
            if title_line(t) {
                prev = Some(line);
            }
        }
        in_para = true;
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
        inner_cuts: Vec::new(),
    }
}

/// A block title line: `.` then a character that is not a blank or `.`.
fn block_title(t: &str) -> bool {
    t.strip_prefix('.')
        .is_some_and(|r| !r.is_empty() && !r.starts_with([' ', '\t', '.']))
}

/// A conditional preprocessor directive line (`ifdef::x[]`, `ifndef::`,
/// `ifeval::`, `endif::`).
fn preprocessor(t: &str) -> bool {
    ["ifdef::", "ifndef::", "ifeval::", "endif::"]
        .iter()
        .any(|d| t.starts_with(d))
        && t.ends_with(']')
}

/// Whether `t` can be the first line of a two-line title (Asciidoctor's
/// `SetextSectionTitleRx`): at least two characters, not starting with `.`
/// or a blank, with a letter or digit somewhere.
fn title_line(t: &str) -> bool {
    !t.starts_with(['.', ' ', '\t'])
        && t.chars().nth(1).is_some()
        && t.chars().any(char::is_alphanumeric)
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
