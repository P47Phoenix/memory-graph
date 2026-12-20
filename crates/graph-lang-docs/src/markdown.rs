//! Markdown headings (CommonMark rules where they matter for headings).
//!
//! - ATX: up to three spaces, one to six `#`, then a space, a tab or the end
//!   of the line (`#hashtag` is text); an optional closing run of `#`s after
//!   a space is not part of the name.
//! - Setext: one or more paragraph lines followed by a line of `=` (level 1)
//!   or `-` (level 2); the name is the paragraph's lines joined by a space.
//!   A `---` after a blank line, a list item or a block quote is a thematic
//!   break, not an underline.
//! - Skipped: fenced code (```` ``` ```` and `~~~`, any info string, closed
//!   by a fence of the same character at least as long; an unclosed fence
//!   runs to the end of the file), indented code (four or more columns,
//!   unless it continues a paragraph), HTML comments `<!-- -->` that start a
//!   line, and front matter (`---` or `+++` on the first line, up to the
//!   matching closing line).
//!
//! Not handled: headings inside block quotes or list items (`> # x`,
//! `- # x`), and HTML blocks other than comments.
use crate::{cap, indent, lines, Head};
use graph_core::SymbolKind;

pub(crate) fn heads(src: &str) -> Vec<Head> {
    let lines = lines(src);
    let mut out = Vec::new();
    let mut i = front_matter_end(src, &lines);
    // Open fence: (character, run length).
    let mut fence: Option<(u8, usize)> = None;
    let mut comment = false;
    // First line of the paragraph that a setext underline would close.
    let mut para: Option<usize> = None;
    while i < lines.len() {
        let line = lines[i];
        let text = line.text(src);
        i += 1;
        if let Some((ch, n)) = fence {
            if closes_fence(text, ch, n) {
                fence = None;
            }
            continue;
        }
        if comment {
            if text.contains("-->") {
                comment = false;
            }
            continue;
        }
        let (cols, lead) = indent(text);
        let rest = &text[lead..];
        if rest.is_empty() {
            para = None;
            continue;
        }
        if cols >= 4 {
            // Indented code, or a paragraph's continuation line.
            continue;
        }
        if let Some(f) = opens_fence(rest) {
            fence = Some(f);
            para = None;
            continue;
        }
        if let Some(after) = rest.strip_prefix("<!--") {
            if !after.contains("-->") {
                comment = true;
            }
            para = None;
            continue;
        }
        if let Some((level, name)) = atx(rest) {
            if !name.is_empty() {
                out.push(head(line.start + lead, level, name, line.end));
            }
            para = None;
            continue;
        }
        if let Some(p) = para {
            if let Some(level) = underline(rest) {
                let name: Vec<&str> = lines[p..i - 1].iter().map(|l| l.text(src).trim()).collect();
                let first = lines[p];
                let start = first.start + indent(first.text(src)).1;
                out.push(head(start, level, &name.join(" "), line.end));
                para = None;
                continue;
            }
        }
        if thematic_break(rest) || interrupts(rest) {
            para = None;
            continue;
        }
        if para.is_none() {
            para = Some(i - 1);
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
        inner_cuts: Vec::new(),
    }
}

/// Index of the first line after front matter (0 if there is none).
fn front_matter_end(src: &str, lines: &[crate::Line]) -> usize {
    let Some(first) = lines.first() else {
        return 0;
    };
    let open = first.text(src).trim_end();
    let closers: &[&str] = match open {
        "---" => &["---", "..."],
        "+++" => &["+++"],
        _ => return 0,
    };
    lines[1..]
        .iter()
        .position(|l| closers.contains(&l.text(src).trim_end()))
        .map_or(0, |p| p + 2)
}

/// `(level, name)` of an ATX heading line (indentation already removed).
fn atx(rest: &str) -> Option<(usize, &str)> {
    let level = rest.bytes().take_while(|&c| c == b'#').count();
    if level == 0 || level > 6 {
        return None;
    }
    let after = &rest[level..];
    if !(after.is_empty() || after.starts_with([' ', '\t'])) {
        return None;
    }
    let mut name = after.trim_matches([' ', '\t']);
    // A closing sequence: `#`s preceded by a space or tab (or the whole
    // content).
    let hashes = name.bytes().rev().take_while(|&c| c == b'#').count();
    if hashes == name.len() {
        name = "";
    } else if hashes > 0 && name[..name.len() - hashes].ends_with([' ', '\t']) {
        name = name[..name.len() - hashes].trim_end_matches([' ', '\t']);
    }
    Some((level, name))
}

/// The level a setext underline gives (indentation already removed).
fn underline(rest: &str) -> Option<usize> {
    let t = rest.trim_end_matches([' ', '\t']);
    let c = t.bytes().next()?;
    if !matches!(c, b'=' | b'-') || !t.bytes().all(|x| x == c) {
        return None;
    }
    Some(if c == b'=' { 1 } else { 2 })
}

/// `***`, `---`, `___` (three or more, spaces allowed between).
fn thematic_break(rest: &str) -> bool {
    let Some(c) = rest.bytes().next() else {
        return false;
    };
    matches!(c, b'*' | b'-' | b'_')
        && rest.bytes().all(|x| x == c || x == b' ' || x == b'\t')
        && rest.bytes().filter(|&x| x == c).count() >= 3
}

/// Lines that cannot be (or continue) a setext heading's paragraph: block
/// quotes, list items, tables and HTML.
fn interrupts(rest: &str) -> bool {
    let b = rest.as_bytes();
    if matches!(b[0], b'>' | b'|' | b'<') {
        return true;
    }
    let bullet =
        matches!(b[0], b'-' | b'*' | b'+') && b.get(1).is_none_or(|c| matches!(c, b' ' | b'\t'));
    let digits = b.iter().take_while(|c| c.is_ascii_digit()).count();
    let ordered = (1..=9).contains(&digits)
        && matches!(b.get(digits), Some(b'.' | b')'))
        && b.get(digits + 1).is_none_or(|c| matches!(c, b' ' | b'\t'));
    bullet || ordered
}

/// A fence opener (indentation already removed): its character and length.
fn opens_fence(rest: &str) -> Option<(u8, usize)> {
    let c = *rest.as_bytes().first()?;
    if !matches!(c, b'`' | b'~') {
        return None;
    }
    let n = rest.bytes().take_while(|&x| x == c).count();
    if n < 3 || (c == b'`' && rest[n..].contains('`')) {
        return None;
    }
    Some((c, n))
}

fn closes_fence(text: &str, ch: u8, n: usize) -> bool {
    let (cols, lead) = indent(text);
    let rest = &text[lead..];
    let run = rest.bytes().take_while(|&x| x == ch).count();
    cols < 4 && run >= n && rest[run..].trim_matches([' ', '\t']).is_empty()
}
