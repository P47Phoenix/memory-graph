//! Razor extractor: ASP.NET views and pages (`.cshtml`) and Blazor
//! components (`.razor`), one language, `razor`.
//!
//! [`lex`] splits the file into markup and C#; the markup is tokenized with
//! the HTML dialect and scanned by `graph-lang-html`, the C# is tokenized
//! with the C# dialect and the members of `@code` and `@functions` blocks
//! are found by `graph-lang-csharp`. (A change of either crate's symbols
//! changes these, and needs this crate's version bumped too.)
//!
//! | Razor | `SymbolKind` | `lang_kind` | name |
//! |---|---|---|---|
//! | an element with an `id` | Other | `element` | the id |
//! | `<script>` `<style>` `<form>` `<template>` | Other | the tag | the id, else the tag |
//! | `@section Scripts { ... }` | Other | `section` | `Scripts` |
//! | `@page "/cart/{id}"` | Other | `page` | the route |
//! | `@model Cart` | Other | `model` | the type |
//! | `@using Shop.Data`, `@using D = Shop.Data` | Other | `using` | `Shop.Data`, `D` |
//! | `@inject ICart Cart` | Variable | `inject` | `Cart` |
//! | members in `@code { }`, `@functions { }` | as in C# | as in C# | as in C# |
//!
//! A tag whose name starts with a capital and has a lowercase letter
//! (`<Title>`, `<Form>`, `<Input>`) is a component, with a symbol only for
//! its `id`; any other is HTML, in either case (`<FORM>`).
//!
//! Spans of elements follow the HTML scanner's rule, those of members the C#
//! scanner's. A section runs from its `@` through its `}`, a directive to
//! the end of its line or a comment on it. `@code` itself is no symbol, so its members are at
//! the top level, or in the element around it.
//!
//! Tokens: C# in expressions, blocks, directives and the values of directive
//! attributes (`@onclick="Save"`) is C# tokens, with C#'s reserved words and
//! the directive words classed `keyword`; an attribute value with code in it
//! (`class="btn @kind"`) is split around it. A string is one token, with its
//! interpolation holes, as in C#.
//!
//! The elements in a section, and in markup inside a member, are scanned on
//! their own, so that every symbol nests in the one around it.
//! A symbol, C# or markup, nested in [`graph_lang_html::MAX_DEPTH`] (64) or
//! more others is left out; what follows the nest is found as usual.
//!
//! Never sets `has_errors`: a block or element that does not close costs
//! only itself (see [`lex`]).
//!
//! Known limits: an id computed by code gives no name (`id="row-@n"`);
//! when the branches of an `#if` in `@code` each open a brace that is closed
//! once, the members after it are missed, as in a C# file;
//! elements inside a `<script>` (an `x-template` included) are text;
//! variables in blocks and expressions, `@page` with no route and the other
//! directives (`@inherits`, `@layout`, `@attribute`, ...) are tokens only; a
//! component attribute with no `@` in its value (`Items="cart.Items"`) is one
//! string, since only the component's type tells code from text; component
//! tags (`<CartRow>`) are not references; Visual Basic views (`.vbhtml`) are not
//! claimed.
use graph_core::tokenizer::{tokenize_with, TOKENIZER_VERSION};
use graph_core::{Extraction, Extractor, Span, SymbolDecl, SymbolKind, TokenClass, TokenDecl};
use graph_lang_csharp::{mark_csharp_keywords, member_symbols, CSHARP_TOKENIZER};
use graph_lang_html::{cap_nesting, html_symbol, scan_elements, Tag, HTML_TOKENIZER};

mod lex;

use lex::{is_blank, Decl, Kind, Lexed, Seg};

pub struct RazorExtractor;

/// Every `lang_kind` the extractor emits.
pub const LANG_KINDS: &[&str] = &[
    // Markup.
    "element",
    "script",
    "style",
    "form",
    "template",
    // Razor.
    "section",
    "page",
    "model",
    "using",
    "inject",
    // C# members.
    "class",
    "struct",
    "interface",
    "record",
    "enum",
    "enum_member",
    "delegate",
    "namespace",
    "method",
    "constructor",
    "finalizer",
    "operator",
    "property",
    "indexer",
    "event",
    "field",
    "const",
];

/// Stands for a piece of code in the markup the HTML scanner sees.
const CODE: u8 = 1;

impl Extractor for RazorExtractor {
    fn language(&self) -> &str {
        "razor"
    }

    fn extensions(&self) -> &[&str] {
        &["cshtml", "razor"]
    }

    fn version(&self) -> String {
        // `deep1`: symbols nest to a limit (#463).
        format!("razor-scan-1+deep1+tok{TOKENIZER_VERSION}")
    }

    fn extract(&self, source: &str) -> Extraction {
        let lexed = lex::lex(source);
        let mut out = Vec::new();
        for (k, s) in lexed.segs.iter().enumerate() {
            code_tokens(source, s, k as u32, &mut out);
        }
        let elements = markup(source, &lexed, &mut out);
        out.sort_by_key(|(t, _)| t.span.start);
        place(source, &mut out);
        let (mut tokens, segs): (Vec<TokenDecl>, Vec<u32>) = out.into_iter().unzip();

        let mut symbols = members(&lexed, &tokens, &segs);
        // After the member scan, which reads identifiers. Each piece on its
        // own: the `@` before the first word is Razor's.
        let mut i = 0;
        for run in segs.chunk_by(|a, b| a == b) {
            let code = lexed.segs.get(run[0] as usize);
            if code.is_some_and(|s| s.kind == Kind::Code) {
                mark_csharp_keywords(&mut tokens[i..i + run.len()]);
            }
            i += run.len();
        }
        symbols.extend(elements);
        symbols.extend(
            lexed
                .decls
                .iter()
                .filter_map(|d| declaration(source, d, &tokens)),
        );
        for s in &mut symbols {
            locate(&tokens, &mut s.span);
        }
        symbols.sort_by_key(|s| (s.span.start, std::cmp::Reverse(s.span.end)));
        cap_nesting(&mut symbols);
        Extraction {
            symbols,
            tokens,
            has_errors: false,
        }
    }
}

/// A span with its bytes only; [`place`] and [`locate`] do the rest.
fn bytes(start: usize, end: usize) -> Span {
    Span {
        start: start as u32,
        end: end as u32,
        start_line: 0,
        start_col: 0,
        end_line: 0,
        end_col: 0,
    }
}

/// The tokens of the piece `s`, number `k`.
fn code_tokens(source: &str, s: &Seg, k: u32, out: &mut Vec<(TokenDecl, u32)>) {
    let text = source.get(s.start..s.end).unwrap_or_default();
    match s.kind {
        Kind::One(class) => out.push((
            TokenDecl {
                text: text.to_string(),
                class,
                span: bytes(s.start, s.end),
            },
            k,
        )),
        Kind::Code => out.extend(tokenize_with(text, CSHARP_TOKENIZER).into_iter().map(|t| {
            // A string that does not close may end in blanks.
            let text = t.text.trim_end_matches(is_blank).to_string();
            let start = s.start + t.span.start as usize;
            let span = bytes(start, start + text.len());
            (TokenDecl { span, text, ..t }, k)
        })),
    }
}

/// Tokenizes the markup and returns its elements. Each area (the page, a
/// section, markup in a member) is tokenized and scanned on its own, with
/// everything else in it blanked out.
fn markup(source: &str, lexed: &Lexed, out: &mut Vec<(TokenDecl, u32)>) -> Vec<SymbolDecl> {
    let blank = |text: &mut [u8]| {
        text.fill(b' ');
        if let Some(first) = text.first_mut() {
            *first = CODE;
        }
    };
    let mut masked = source.as_bytes().to_vec();
    for s in &lexed.segs {
        blank(&mut masked[s.start..s.end]);
    }
    let mut elements = Vec::new();
    let page = [(0, source.len())];
    let areas: Vec<(usize, usize)> = page.iter().chain(&lexed.areas).copied().collect();
    for (k, &(start, end)) in areas.iter().enumerate() {
        let mut text = masked[start..end].to_vec();
        // The areas directly in this one.
        let mut next = k + 1;
        let mut from = start;
        let mut holes = Vec::new();
        while let Some(&(a, b)) = areas.get(next).filter(|a| a.0 < end) {
            if a >= from {
                blank(&mut text[a - start..b - start]);
                holes.push((a, b));
                from = b;
            }
            next += 1;
        }
        // Pieces were blanked whole, so this is UTF-8.
        let text = String::from_utf8(text).unwrap_or_default();
        let mut tokens = tokenize_with(&text, HTML_TOKENIZER);
        for t in &mut tokens {
            t.span = bytes(start + t.span.start as usize, start + t.span.end as usize);
        }
        // `<Title>` is a component, not the HTML element: out of the way of
        // the HTML scanner, which ignores case.
        let components: Vec<usize> = (1..tokens.len())
            .filter(|&i| {
                let after = &tokens[i - 1].text;
                (after == "<" || after == "/") && lex::is_component(&tokens[i].text)
            })
            .collect();
        for &i in &components {
            tokens[i].text.push('.');
        }
        elements.extend(scan_elements(&tokens, &[], element));
        for &i in &components {
            tokens[i].text.pop();
        }
        split(source, lexed, &holes, tokens, out);
    }
    elements
}

/// The HTML rule; an id that is blank or has code in it names nothing.
fn element(tag: &Tag) -> Option<(String, String)> {
    let named = tag
        .attr("id")
        .is_none_or(|id| !id.contains(CODE as char) && !id.trim_matches(is_blank).is_empty());
    let symbol = if named {
        html_symbol(tag)
    } else {
        html_symbol(&Tag {
            name: tag.name.clone(),
            attrs: Vec::new(),
            ..*tag
        })
    };
    symbol.map(|(name, lang)| (name.trim_matches(is_blank).to_string(), lang))
}

/// Adds the markup tokens without what they have of code and inner areas.
fn split(
    source: &str,
    lexed: &Lexed,
    holes: &[(usize, usize)],
    tokens: Vec<TokenDecl>,
    out: &mut Vec<(TokenDecl, u32)>,
) {
    let first = tokens.first().map_or(0, |t| t.span.start as usize);
    let mut segs = lexed.segs[lexed.segs.partition_point(|s| s.end <= first)..]
        .iter()
        .map(|s| (s.start, s.end))
        .peekable();
    let mut holes = holes.iter().copied().peekable();
    for t in tokens {
        let end = t.span.end as usize;
        let mut from = t.span.start as usize;
        // An unclosed quote takes the blanks before the end of the file.
        let mut whole = t.text.trim().len() == t.text.len();
        loop {
            while segs.next_if(|s| s.1 <= from).is_some() {}
            while holes.next_if(|h| h.1 <= from).is_some() {}
            // An area holds pieces, and never the reverse.
            let hole = match (segs.peek(), holes.peek()) {
                (Some(&s), Some(&h)) => Some(if h.0 <= s.0 { h } else { s }),
                (s, h) => s.or(h).copied(),
            };
            let cut = hole.filter(|h| h.0 < end);
            if cut.is_none() && whole {
                out.push((t, u32::MAX));
                break;
            }
            whole = false;
            let to = cut.map_or(end, |h| h.0).max(from);
            let text = source.get(from..to).unwrap_or_default();
            let start = from + text.len() - text.trim_start_matches(is_blank).len();
            let text = text.trim_matches(is_blank);
            if !text.is_empty() {
                let quotes = text.chars().all(|c| c == '"' || c == '\'');
                let class = if quotes {
                    TokenClass::Punctuation
                } else {
                    t.class
                };
                out.push((
                    TokenDecl {
                        text: text.to_string(),
                        class,
                        span: bytes(start, start + text.len()),
                    },
                    u32::MAX,
                ));
            }
            let Some((_, hole_end)) = cut else { break };
            if hole_end >= end {
                break;
            }
            from = hole_end;
        }
    }
}

/// Lines and columns of the tokens, in order (columns in Unicode scalar
/// values, a BOM not counted, as in the shared tokenizer).
fn place(source: &str, tokens: &mut [(TokenDecl, u32)]) {
    let (mut i, mut line, mut col) = (0usize, 1u32, 1u32);
    let mut advance = |to: u32| {
        for c in source.get(i..to as usize).unwrap_or_default().chars() {
            if c == '\n' {
                line += 1;
                col = 1;
            } else if c != '\u{feff}' {
                col += 1;
            }
        }
        i = to as usize;
        (line, col)
    };
    for (t, _) in tokens {
        (t.span.start_line, t.span.start_col) = advance(t.span.start);
        (t.span.end_line, t.span.end_col) = advance(t.span.end);
    }
}

/// Line and column of a span that starts and ends with a token.
fn locate(tokens: &[TokenDecl], span: &mut Span) {
    let first = tokens.partition_point(|t| t.span.start < span.start);
    let last = tokens.partition_point(|t| t.span.end < span.end);
    if let (Some(a), Some(b)) = (tokens.get(first), tokens.get(last)) {
        (span.start_line, span.start_col) = (a.span.start_line, a.span.start_col);
        (span.end_line, span.end_col) = (b.span.end_line, b.span.end_col);
    }
}

/// The C# members of each `@code` and `@functions` block.
fn members(lexed: &Lexed, tokens: &[TokenDecl], segs: &[u32]) -> Vec<SymbolDecl> {
    let mut blocks: Vec<Vec<TokenDecl>> = vec![Vec::new(); lexed.blocks as usize];
    for (t, &k) in tokens.iter().zip(segs) {
        let block = lexed.segs.get(k as usize).map_or(0, |s| s.block as usize);
        if let Some(b) = block.checked_sub(1).and_then(|b| blocks.get_mut(b)) {
            b.push(t.clone());
        }
    }
    blocks
        .iter()
        // Without the braces of the block.
        .filter_map(|b| b.get(1..b.len().checked_sub(1)?))
        .flat_map(member_symbols)
        .collect()
}

/// The text of the directive line from `from` to `to`, a comment in it read
/// as a blank, and where its last token that is no comment ends.
fn without_comments(
    source: &str,
    tokens: &[TokenDecl],
    from: usize,
    to: usize,
) -> Option<(String, usize)> {
    let at = |p: usize| tokens.partition_point(|t| (t.span.start as usize) < p);
    let mut text = String::new();
    let mut end = None;
    let mut comment = false;
    for t in &tokens[at(from)..at(to)] {
        if t.class == TokenClass::Comment {
            comment = true;
            continue;
        }
        match end {
            Some(_) if comment => {
                // `List<A /* a */, B>`
                if !t.text.starts_with([',', '.', ';', ')', ']', '>']) {
                    text.push(' ');
                }
            }
            Some(end) => text.push_str(source.get(end..t.span.start as usize)?),
            None => {}
        }
        comment = false;
        text.push_str(&t.text);
        end = Some(t.span.end as usize);
    }
    Some((text, end?))
}

/// The symbol of a section or a directive that names something.
fn declaration(source: &str, d: &Decl, tokens: &[TokenDecl]) -> Option<SymbolDecl> {
    let symbol = |name: String, kind, lang: &str, start, end| {
        (!name.is_empty())
            .then(|| SymbolDecl::new(name, kind, Some(lang.to_string()), bytes(start, end)))
    };
    let (word, start, text, end) = match d {
        Decl::Section { name, start, end } => {
            return symbol(name.clone(), SymbolKind::Other, "section", *start, *end);
        }
        Decl::Line {
            word,
            start,
            text,
            end,
        } => (*word, *start, *text, *end),
    };
    let (text, end) = without_comments(source, tokens, text, end)?;
    let text = text.trim_end_matches(';').trim_end();
    let join = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
    match word {
        "page" => {
            let route = text.trim_matches('@').trim_matches('"').trim();
            symbol(route.to_string(), SymbolKind::Other, "page", start, end)
        }
        "model" => symbol(join(text), SymbolKind::Other, "model", start, end),
        "using" => {
            let name = match text.split_once('=') {
                Some((alias, _)) => alias,
                None => text.strip_prefix("static ").unwrap_or(text),
            };
            symbol(join(name), SymbolKind::Other, "using", start, end)
        }
        "inject" => {
            // The type, then the name of the property.
            let from = text
                .rfind(|c: char| !(c.is_alphanumeric() || c == '_'))
                .map(|p| p + text[p..].chars().next().map_or(1, char::len_utf8))?;
            let name = text[from..].to_string();
            symbol(name, SymbolKind::Variable, "inject", start, end)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests;
