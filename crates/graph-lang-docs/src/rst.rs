//! reStructuredText section titles and hyperlink targets.
//!
//! - A title is a line of text followed by an underline, or preceded by an
//!   overline too, after a blank line (or the start of the file, or another
//!   title). An adornment is one punctuation character repeated, starting in
//!   the first column, with no spaces inside (so simple-table borders such as
//!   `=====  =====` are not adornments). An underline must be at least as
//!   long as the title, or four characters or more (docutils treats a
//!   shorter one as text); an overline and its underline must match. The
//!   title text of an underline-only title must not be indented (that is a
//!   block quote).
//! - Levels follow the order in which styles (character, with or without an
//!   overline) are first used.
//! - `.. _label:` (and `` .. _`a label`: ``) at the start of a line is a
//!   target; anonymous targets (`.. __:`) are not.
//!
//! Indented blocks (literal blocks, directive bodies, comments) never hold
//! titles, since titles start in the first column.
use crate::{cap, indent, lines, Head, Line};
use graph_core::SymbolKind;

const ADORNMENT: &[u8] = b"!\"#$%&'()*+,-./:;<=>?@[\\]^_`{|}~";

pub(crate) fn heads(src: &str) -> Vec<Head> {
    let lines = lines(src);
    let text = |i: usize| lines[i].text(src);
    let blank = |i: usize| text(i).trim().is_empty();
    let mut out = Vec::new();
    let mut styles: Vec<(u8, bool)> = Vec::new();
    let mut level_of = |style: (u8, bool)| match styles.iter().position(|&s| s == style) {
        Some(p) => p + 1,
        None => {
            styles.push(style);
            styles.len()
        }
    };
    let mut i = 0;
    // Whether the previous line ends a paragraph (blank, start, or a title).
    let mut after_break = true;
    while i < lines.len() {
        let t = text(i);
        if after_break && !blank(i) {
            // Overline, title, underline.
            if let Some((c, n)) = adornment(t) {
                if i + 2 < lines.len() && !blank(i + 1) && adornment(text(i + 2)) == Some((c, n)) {
                    let title = text(i + 1).trim();
                    if title.chars().count() <= n && adornment(title).is_none() {
                        let level = level_of((c, true));
                        // `title` is a slice of `src`: its own offset, so
                        // any trimmed whitespace (NBSP, U+3000) is counted.
                        let ts = title.as_ptr() as usize - src.as_ptr() as usize;
                        let cuts = vec![
                            lines[i + 1].start,
                            ts,
                            ts + title.len(),
                            lines[i + 2].start,
                            lines[i + 2].end,
                        ];
                        out.push(section(lines[i], title, level, lines[i + 2].end, cuts));
                        i += 3;
                        after_break = true;
                        continue;
                    }
                }
            } else if indent(t).1 == 0 && i + 1 < lines.len() {
                // Title, underline.
                if let Some((c, n)) = adornment(text(i + 1)) {
                    let title = t.trim_end();
                    if n >= title.chars().count() || n >= 4 {
                        let level = level_of((c, false));
                        let cuts = vec![
                            lines[i].start + title.len(),
                            lines[i + 1].start,
                            lines[i + 1].end,
                        ];
                        out.push(section(lines[i], title, level, lines[i + 1].end, cuts));
                        i += 2;
                        after_break = true;
                        continue;
                    }
                }
            }
        }
        if let Some((label, end)) = target(t) {
            out.push(Head {
                start: lines[i].start,
                level: None,
                line_end: lines[i].start + end,
                name: cap(label),
                kind: SymbolKind::Other,
                lang_kind: "target".into(),
                inner_cuts: Vec::new(),
            });
        }
        after_break = blank(i);
        i += 1;
    }
    out
}

fn section(
    first: Line,
    title: &str,
    level: usize,
    line_end: usize,
    inner_cuts: Vec<usize>,
) -> Head {
    Head {
        start: first.start,
        level: Some(level),
        line_end,
        name: cap(title),
        kind: SymbolKind::Module,
        lang_kind: "section".into(),
        inner_cuts,
    }
}

/// `(character, length)` of an adornment line.
fn adornment(t: &str) -> Option<(u8, usize)> {
    let t = t.trim_end();
    let c = *t.as_bytes().first()?;
    (ADORNMENT.contains(&c) && t.bytes().all(|x| x == c)).then_some((c, t.len()))
}

/// The label of a `.. _label:` target line and the byte length of the
/// line's text without trailing spaces.
fn target(t: &str) -> Option<(&str, usize)> {
    let rest = t.strip_prefix(".. _")?;
    let label = if let Some(q) = rest.strip_prefix('`') {
        &q[..q.find("`:")?]
    } else {
        let mut end = None;
        for (p, c) in rest.char_indices() {
            if c == ':' && rest[p + 1..].chars().next().is_none_or(char::is_whitespace) {
                end = Some(p);
                break;
            }
        }
        &rest[..end?]
    };
    let label = label.trim();
    (!label.is_empty() && label != "_").then_some((label, t.trim_end().len()))
}
