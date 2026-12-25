//! Whether a claimed file is Objective-C: `.m` is also MATLAB, Octave,
//! Mathematica, Mercury, Limbo, Magma and MUMPS, and `.mm` Metamath,
//! FreeMind and groff, and an extractor cannot yet claim an extension
//! depending on the content (#437).
//!
//! 1. The first character or word after a `#!` line, blanks and C comments
//!    decides when it can start no Objective-C file (`%`, `(*`, `:-`,
//!    `function`, `classdef`, `more off`, `x =`, `[a, b] =`, `Foo[`,
//!    `# prose`, `##`, `$(`, `<map`, `LABEL ;comment`),
//!    or can start nothing else (`#import`, `@interface`, `typedef`,
//!    `static`, `extern "C"`, `- (`). A `# word` with a space is a
//!    directive when what follows is no sentence (`# pragma mark`,
//!    `# if defined(X)`, `# define X`); `# if x` and the like do not decide,
//!    and any other is a comment of Octave.
//! 2. Otherwise a line that starts with such a directive or `@` word does,
//!    or a first declaration that reads as a C function (`T f(...) {`).
use crate::lex::{block_comment, line_comment};
use graph_core::{TokenClass, TokenDecl};

/// `@` words that start a line of Objective-C.
const AT_WORDS: &[&str] = &[
    "interface",
    "implementation",
    "protocol",
    "class",
    "import",
    "end",
    "property",
    "synthesize",
    "dynamic",
    "autoreleasepool",
    "compatibility_alias",
    "optional",
    "required",
];

/// Words that start no declaration in C, but a line of the look-alikes.
const FOREIGN: &[&str] = &[
    "function",
    "classdef",
    "clear",
    "clc",
    "close",
    "if",
    "for",
    "while",
    "switch",
    "try",
    "end",
    "hold",
    "global",
    "persistent",
    "parfor",
    "pkg",
    "return",
    "more",
    "format",
    "disp",
    "figure",
    "addpath",
    "implement",
    "include",
    "intrinsic",
    "procedure",
];

/// Words that start a C or C++ declaration, when a name or a `*` follows.
const C_WORDS: &[&str] = &[
    "typedef",
    "static",
    "extern",
    "struct",
    "union",
    "enum",
    "const",
    "void",
    "int",
    "char",
    "float",
    "double",
    "long",
    "short",
    "unsigned",
    "signed",
    "inline",
    "namespace",
    "using",
    "template",
    "class",
];

/// The word at the start of `s`.
fn word(s: &str) -> &str {
    let end = s
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .unwrap_or(s.len());
    &s[..end]
}

/// Words after `# pragma`.
const PRAGMAS: &[&str] = &[
    "mark",
    "once",
    "clang",
    "GCC",
    "STDC",
    "omp",
    "pack",
    "weak",
    "message",
    "warning",
    "unused",
    "push_macro",
    "pop_macro",
];

/// Whether `name` is written as macros are: `DEBUG`, `X_1`, `__APPLE__`,
/// `__has_include`.
fn is_macro(name: &str) -> bool {
    !name.is_empty()
        && (name.starts_with("__")
            || name
                .chars()
                .all(|c| c.is_ascii_uppercase() || c == '_' || c.is_ascii_digit()))
}

/// Whether the directive at the `#` starting `s` is one of C, not a
/// comment of Octave (`# if you like`, `# error in x`) or a Mathematica slot.
fn is_directive(s: &str) -> bool {
    let after = &s[1..];
    let body = after.trim_start_matches([' ', '\t']);
    let name = word(body);
    let rest = body[name.len()..].trim_start_matches([' ', '\t']);
    match name {
        "import" | "include" | "include_next" => {
            rest.starts_with(['<', '"']) || (body.len() == after.len() && !word(rest).is_empty())
        }
        "define" | "undef" | "if" | "ifdef" | "ifndef" | "pragma" | "error" | "warning"
            if body.len() == after.len() =>
        {
            true
        }
        // After a space, only what is no English sentence: a name in
        // capitals or with a `__`, and the forms below.
        "define" | "undef" => is_macro(word(rest)),
        "if" => {
            let test = rest.trim_start_matches(['!', '(', ' ', '\t']);
            let of = test
                .strip_prefix("defined")
                .map(|t| t.trim_start_matches([' ', '\t']));
            // `# if defined(x)`, `# if defined X`.
            of.is_some_and(|t| t.starts_with('(') || is_condition(t)) || is_condition(test)
        }
        "line" => body.len() == after.len() && rest.starts_with(|c: char| c.is_ascii_digit()),
        "ifdef" | "ifndef" => !word(rest).is_empty(),
        "pragma" => PRAGMAS.contains(&word(rest)),
        _ => false,
    }
}

/// `None` when the `#` starting `s` stands before the word of a directive,
/// else `Some(false)`.
fn may_be_directive(s: &str) -> Option<bool> {
    let w = word(s[1..].trim_start_matches([' ', '\t']));
    let known = [
        "define", "undef", "if", "ifdef", "ifndef", "pragma", "error", "warning", "include",
        "import", "line",
    ];
    (!known.contains(&w)).then_some(false)
}

/// Whether a condition starts with a macro, not with words (`A is set`).
fn is_condition(s: &str) -> bool {
    let name = word(s);
    is_macro(name)
        && !s[name.len()..]
            .trim_start_matches([' ', '\t'])
            .starts_with(|c: char| c.is_alphabetic())
}

/// What the first thing in the file says, or `None`.
fn first_says(src: &str) -> Option<bool> {
    let b = src.as_bytes();
    let mut i = 0;
    loop {
        let rest = src.get(i..)?;
        let trimmed = rest.trim_start_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
        i += rest.len() - trimmed.len();
        if trimmed.is_empty() {
            return Some(false);
        }
        if trimmed.starts_with("//") {
            i = line_comment(b, i);
        } else if trimmed.starts_with("/*") {
            // One that does not close is for the lexer to flag.
            match block_comment(b, i) {
                Some(end) => i = end,
                None => return Some(true),
            }
        } else {
            // The line a script starts with says nothing.
            if matches!(&src[..i], "" | "\u{feff}") && trimmed.starts_with("#!") {
                i = line_comment(b, i);
                continue;
            }
            break;
        }
    }
    let s = src.get(i..)?;
    let c = s.chars().next()?;
    match c {
        // `# define kFoo 1` or `# if you like`: later lines tell.
        '#' => {
            return if is_directive(s) {
                Some(true)
            } else {
                may_be_directive(s)
            }
        }
        '@' => return Some(AT_WORDS.contains(&word(&s[1..]))),
        '-' | '+' => return Some(s[1..].trim_start_matches([' ', '\t']).starts_with('(')),
        ';' => return None,
        '[' => return s.starts_with("[[").then_some(true).or(Some(false)),
        _ => {}
    }
    let w = word(s);
    if w.is_empty() || c.is_ascii_digit() || FOREIGN.contains(&w) {
        return Some(false);
    }
    let after = s[w.len()..].trim_start_matches([' ', '\t']);
    if C_WORDS.contains(&w)
        && (after.starts_with(|c: char| c.is_ascii_alphabetic() || matches!(c, '_' | '*' | '<'))
            || after.starts_with("/*")
            || after.starts_with("//"))
    {
        return Some(true);
    }
    if w == "extern" && (after.starts_with("\"C\"") || after.starts_with("\"C++\"")) {
        return Some(true);
    }
    // `MODULE_ID "x"`, a macro.
    if after.starts_with("::") || after.starts_with('"') && is_macro(w) {
        return None;
    }
    // `LABEL ;comment` of MUMPS.
    if after.len() < s.len() - w.len()
        && after
            .strip_prefix(';')
            .is_some_and(|t| t.starts_with(|c: char| !c.is_whitespace()))
    {
        return Some(false);
    }
    if after.starts_with([
        '=', '[', '.', ':', '\'', '"', '%', '@', ',', '/', '!', '?', '&',
    ]) {
        return Some(false);
    }
    None
}

/// Whether `src`, with tokens `tokens`, is Objective-C (or C, or C++).
pub(crate) fn is_objc(src: &str, tokens: &[TokenDecl]) -> bool {
    if let Some(says) = first_says(src) {
        return says;
    }
    let mut line = 0;
    let mut code = tokens
        .iter()
        .filter(|t| t.class != TokenClass::Comment)
        .peekable();
    while let Some(t) = code.next() {
        let first = t.span.start_line > line;
        line = t.span.end_line;
        if !first {
            continue;
        }
        let at = t.span.start as usize;
        if t.text == "#" && src.get(at..).is_some_and(is_directive) {
            return true;
        }
        let next = code.peek().filter(|n| n.span.start == t.span.end);
        if t.text == "@" && next.is_some_and(|n| AT_WORDS.contains(&n.text.as_str())) {
            return true;
        }
    }
    c_function(tokens)
}

/// Whether the first declaration reads `T name(...) {`.
fn c_function(tokens: &[TokenDecl]) -> bool {
    let mut names = 0;
    let mut depth = 0usize;
    let mut closed = false;
    for t in tokens.iter().filter(|t| t.class != TokenClass::Comment) {
        let text = t.text.as_str();
        if closed {
            return text == "{";
        }
        match text {
            "(" if names >= 2 => depth += 1,
            ")" if depth > 0 => {
                depth -= 1;
                closed = depth == 0;
            }
            ";" | "{" | "}" => return false,
            _ if depth > 0 => {}
            "*" | "<" | ">" | ":" => {}
            _ if t.class == TokenClass::Identifier => names += 1,
            _ => return false,
        }
    }
    false
}
