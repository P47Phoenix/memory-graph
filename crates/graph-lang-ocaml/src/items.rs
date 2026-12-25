//! Splits OCaml tokens into structure, signature and class items.
//!
//! One pass with a stack of what is open: brackets, `begin`, `do`, `struct`,
//! `sig` and `object` blocks, and the local `let`s that wait for their `in`.
//! Whether a keyword such as `let` starts an item or stands in an expression
//! follows from the token before it: an expression that is complete can only
//! be followed by the next item (`let x = f y let z = 1`), an operator or
//! keyword only by the rest of the expression (`let x = f (let z = 1 in z)`).
//! After a `;`, a `let` is local and every other item keyword starts an item.
//!
//! Only the top of the stack is looked at. A closer without an opener is
//! ignored, one that skips openers drops them; a new item where none can
//! stand (in brackets, or after a `let` without its `in`) drops all that is
//! open in the item before it, so an unfinished item costs only itself.
use graph_core::{TokenClass, TokenDecl};

/// OCaml's reserved words.
pub const KEYWORDS: &[&str] = &[
    "and",
    "as",
    "asr",
    "assert",
    "begin",
    "class",
    "constraint",
    "do",
    "done",
    "downto",
    "else",
    "end",
    "exception",
    "external",
    "false",
    "for",
    "fun",
    "function",
    "functor",
    "if",
    "in",
    "include",
    "inherit",
    "initializer",
    "land",
    "lazy",
    "let",
    "lor",
    "lsl",
    "lsr",
    "lxor",
    "match",
    "method",
    "mod",
    "module",
    "mutable",
    "new",
    "nonrec",
    "object",
    "of",
    "open",
    "or",
    "private",
    "rec",
    "sig",
    "struct",
    "then",
    "to",
    "true",
    "try",
    "type",
    "val",
    "virtual",
    "when",
    "while",
    "with",
];

/// Declarations nested in more than this many others are not reported, as in
/// the other scanners: the store's work for a symbol grows with its depth.
/// What follows the nest is.
pub const MAX_DEPTH: usize = 64;

/// What an item declares.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum What {
    Let,
    Module,
    ModuleType,
    Type,
    Exception,
    External,
    Val,
    Class,
    ClassType,
    Method,
    /// `val` in a class.
    ObjectVal,
}

/// A declaration: the code tokens `first..=last`.
#[derive(Debug)]
pub struct Decl {
    pub what: What,
    pub first: usize,
    /// The position after the keywords and their extension.
    pub name: usize,
    /// Whether the keyword has an extension (`let%test`).
    pub extension: bool,
    pub last: usize,
}

/// The item that is open in a block of items.
#[derive(Clone, Copy, PartialEq)]
enum Item {
    /// None, or one that declares nothing itself.
    None,
    /// `include` or `open`: its `struct` holds items.
    Include,
    Decl(What),
}

#[derive(Clone, Copy, PartialEq)]
enum Block {
    /// The file, `struct`, `sig`, or the payload of an attribute or
    /// extension node.
    Items,
    /// `object`
    Object,
    /// Any other bracket, `begin` or `do`.
    Code,
    /// A `let` that waits for its `in`.
    LetIn,
}

struct Frame {
    block: Block,
    /// What closes it: `)`, `]`, `}`, `e` (`end`), `d` (`done`), or 0.
    close: u8,
    /// Where it opens.
    at: usize,
    /// Whether its items are declarations to report.
    emit: bool,
    item: Item,
    /// The open declaration, an index into the result.
    decl: Option<usize>,
    /// The first declaration of the item (`let a = 1 and b = 2`).
    group: usize,
    /// Whether a value is complete after the closer.
    after: bool,
    /// How many reported declarations are open around it.
    depth: usize,
}

#[derive(Clone)]
pub struct Items<'a> {
    /// Code tokens (no comments, no preprocessor lines).
    pub toks: Vec<&'a TokenDecl>,
    /// Whether a token is a reserved word used as one.
    pub keyword: Vec<bool>,
    /// The closer of each bracket that has one, after [`Items::scan`].
    pub closes: Vec<Option<usize>>,
}

/// `code` without the lines of cppo directives (`#if`, `#else`, ...) and
/// line directives (`# 3 "a.mly"`).
pub fn without_directives(tokens: &[TokenDecl], code: Vec<usize>) -> Vec<usize> {
    let line = |k: usize| code.get(k).map(|&i| tokens[i].span.start_line);
    let text = |k: usize| code.get(k).map_or("", |&i| tokens[i].text.as_str());
    let mut out = Vec::with_capacity(code.len());
    let mut k = 0;
    while k < code.len() {
        let first = k == 0 || tokens[code[k - 1]].span.end_line < tokens[code[k]].span.start_line;
        let directive = first
            && text(k) == "#"
            && line(k) == line(k + 1)
            && match text(k + 1) {
                "if" | "ifdef" | "ifndef" | "elif" | "else" | "endif" => true,
                "define" | "undef" | "include" | "error" | "warning" => {
                    tokens[code[k]].span.start_col == 1
                }
                n => {
                    tokens[code[k]].span.start_col == 1
                        && n.bytes().all(|c| c.is_ascii_digit())
                        && (line(k) != line(k + 2) || text(k + 2).starts_with('"'))
                }
            };
        if !directive {
            out.push(code[k]);
            k += 1;
            continue;
        }
        loop {
            // A `\` at the end continues the line.
            let next = line(k) == line(k + 1) || (text(k) == "\\" && k + 1 < code.len());
            k += 1;
            if !next {
                break;
            }
        }
    }
    out
}

impl<'a> Items<'a> {
    pub fn new(toks: Vec<&'a TokenDecl>) -> Self {
        let mut items = Items {
            keyword: vec![false; toks.len()],
            closes: vec![None; toks.len()],
            toks,
        };
        for c in 0..items.toks.len() {
            items.keyword[c] = items.is_keyword(c);
        }
        items
    }

    /// The text at `c`, or `""` past the end.
    pub fn text(&self, c: usize) -> &str {
        self.toks.get(c).map_or("", |t| &t.text)
    }

    /// Whether `b` starts where `a` ends.
    pub fn adjacent(&self, a: usize, b: usize) -> bool {
        b < self.toks.len() && self.toks[a].span.end == self.toks[b].span.start
    }

    /// Whether the word at `c` is a reserved word and not the name of an
    /// attribute or extension (`[@open]`, `let%open`, `[@a.type]`), a type
    /// variable or a tag. The words before it
    /// are settled.
    fn is_keyword(&self, c: usize) -> bool {
        if self.toks[c].class != TokenClass::Identifier || !KEYWORDS.contains(&self.text(c)) {
            return false;
        }
        if c == 0 || !self.adjacent(c - 1, c) {
            return true;
        }
        match self.text(c - 1) {
            "." | "'" | "`" => false,
            "@" | "%" => {
                // At most three: `[@@@a]`.
                let mut k = c - 1;
                while k > 0
                    && c - k < 4
                    && matches!(self.text(k), "@" | "%")
                    && self.adjacent(k - 1, k)
                {
                    k -= 1;
                }
                let extension = self.text(c - 1) == "%" && k + 2 == c;
                !(self.text(k) == "[" || (extension && (self.keyword[k] || self.text(k) == ";")))
            }
            _ => true,
        }
    }

    /// The reserved word at `c`, `""` if there is none.
    fn word(&self, c: usize) -> &str {
        if self.keyword.get(c) == Some(&true) {
            self.text(c)
        } else {
            ""
        }
    }

    /// The position after the extension (`%a.b`) of the keyword or `;`
    /// before `c`.
    fn extension(&self, c: usize) -> usize {
        let next = self.path(c + 1);
        if self.text(c) == "%" && self.adjacent(c - 1, c) && next > c + 1 {
            next
        } else {
            c
        }
    }

    /// The position after the name of an attribute or extension (`a.b`) at
    /// `c`, right after the token before it; `c` if there is none.
    fn path(&self, mut c: usize) -> usize {
        let name =
            |k: usize| self.adjacent(k - 1, k) && self.toks[k].class == TokenClass::Identifier;
        if !name(c) {
            return c;
        }
        c += 1;
        while self.text(c) == "." && self.adjacent(c - 1, c) && name(c + 1) {
            c += 2;
        }
        c
    }

    /// The declarations of the file, in source order of their keywords.
    pub fn scan(&mut self) -> Vec<Decl> {
        let n = self.toks.len();
        let mut s = Scan {
            stack: vec![Frame {
                block: Block::Items,
                close: 0,
                at: 0,
                emit: true,
                item: Item::None,
                decl: None,
                group: 0,
                after: true,
                depth: 0,
            }],
            open: [0; 128],
            decls: Vec::new(),
            value: true,
        };
        let mut c = 0;
        while c < n {
            c = self.step(&mut s, c);
        }
        while let Some(f) = s.stack.pop() {
            s.end(&f, n);
        }
        s.decls
    }

    /// Reads the token at `c`; returns the position after what was read.
    fn step(&mut self, s: &mut Scan, c: usize) -> usize {
        let t = self.toks[c];
        if !self.keyword[c] {
            match t.text.as_str() {
                "(" => s.open(Block::Code, b')', c),
                "{" => s.open(Block::Code, b'}', c),
                "[" => return self.bracket(s, c),
                close @ (")" | "]" | "}") => {
                    if let Some(at) = s.close(close.as_bytes()[0], c) {
                        self.closes[at] = Some(c);
                    }
                }
                ";;" => {
                    s.unwind(c);
                    s.end_item(c);
                }
                ";" => {
                    s.value = false;
                    return self.extension(c + 1);
                }
                // `function _ -> .`
                "." => {
                    s.value = c > 1
                        && self.text(c - 1) == ">"
                        && self.text(c - 2) == "-"
                        && self.adjacent(c - 2, c - 1);
                }
                _ => s.value = matches!(t.class, TokenClass::Identifier | TokenClass::Literal),
            }
            return c + 1;
        }
        let next = self.extension(c + 1);
        let top = s.top();
        let (block, item) = (top.block, top.item);
        match t.text.as_str() {
            "true" | "false" => s.value = true,
            "begin" => s.open(Block::Code, b'e', c),
            "do" => s.open(Block::Code, b'd', c),
            "end" => {
                s.close(b'e', c);
            }
            "done" => {
                s.close(b'd', c);
            }
            "struct" | "sig" => {
                let emit = s.holds(|i| {
                    matches!(
                        i,
                        Item::Include | Item::Decl(What::Module | What::ModuleType)
                    )
                });
                s.open(Block::Items, b'e', c);
                s.top().emit = emit;
                s.value = true;
            }
            "object" => {
                let emit = s.holds(|i| matches!(i, Item::Decl(What::Class | What::ClassType)));
                s.open(Block::Object, b'e', c);
                s.top().emit = emit;
            }
            "let" => {
                // No item but a `let` or an expression holds a `let`.
                let starts = block == Block::Items
                    && !matches!(item, Item::None | Item::Decl(What::Let | What::Class));
                if s.value || starts {
                    s.unwind(c);
                    s.start(What::Let, c, next, next > c + 1);
                } else {
                    s.open(Block::LetIn, 0, c);
                }
                s.value = false;
            }
            "in" => {
                if block == Block::LetIn {
                    s.stack.pop();
                } else if block == Block::Items && item == Item::Decl(What::Let) {
                    // `let x = 1 in ...` was an expression.
                    let group = top.group;
                    top.item = Item::None;
                    top.decl = None;
                    s.decls.truncate(group);
                }
                s.value = false;
            }
            "and" => {
                if let (Block::Items, Item::Decl(what)) = (block, item) {
                    let grouped = match what {
                        What::Let | What::Type | What::Class | What::ClassType => true,
                        // Not `S with type t = a and type u = b`.
                        What::Module => !matches!(self.word(next), "type" | "module"),
                        _ => false,
                    };
                    if grouped {
                        s.and(what, c, next);
                    }
                }
                s.value = false;
            }
            word @ ("type" | "module" | "open" | "include" | "exception" | "external" | "class"
            | "val") => {
                let object = block == Block::Object && word == "val";
                // `f x; type t`: a last `;` may end an expression.
                let starts = s.value
                    || object
                    || self.text(c - 1) == ";"
                    || (block == Block::Items
                        && match item {
                            // Types may end with a `>`, `..` or `|`.
                            Item::Decl(
                                What::Type | What::Exception | What::External | What::Val,
                            ) => true,
                            Item::Include | Item::Decl(What::Module | What::ModuleType) => {
                                !matches!(word, "type" | "module" | "val")
                                    || self.text(c - 1) == ">"
                            }
                            _ => false,
                        });
                s.value = false;
                if !starts {
                    return next;
                }
                if object {
                    s.start(What::ObjectVal, c, next, false);
                    return next;
                }
                s.unwind(c);
                let typed = self.word(next) == "type";
                let what = match word {
                    "type" => What::Type,
                    "module" if typed => What::ModuleType,
                    "module" => What::Module,
                    "exception" => What::Exception,
                    "external" => What::External,
                    "class" if typed => What::ClassType,
                    "class" => What::Class,
                    "val" => What::Val,
                    _ => {
                        s.end_item(c);
                        s.top().item = Item::Include;
                        s.value = false;
                        return next;
                    }
                };
                let name = next + usize::from(typed && matches!(word, "module" | "class"));
                s.start(what, c, name, next > c + 1);
                return name;
            }
            word @ ("method" | "inherit" | "initializer" | "constraint") => {
                if word != "constraint" {
                    while s.top().block == Block::LetIn {
                        s.stack.pop();
                    }
                }
                if s.top().block == Block::Object {
                    if word == "method" {
                        s.start(What::Method, c, next, false);
                    } else {
                        s.end_item(c);
                    }
                }
                s.value = false;
            }
            _ => s.value = false,
        }
        next
    }

    /// The `[` at `c`: a list, or the payload of an attribute or extension
    /// node, which may hold items.
    fn bracket(&self, s: &mut Scan, c: usize) -> usize {
        let marks = |mark: &str| {
            (1..4)
                .take_while(|&k| self.text(c + k) == mark && self.adjacent(c + k - 1, c + k))
                .count()
        };
        let (attribute, extension) = (marks("@"), marks("%"));
        if attribute + extension == 0 {
            s.open(Block::Code, b']', c);
            return c + 1;
        }
        // `[@@@...]` and `[%%...]` are items.
        let item = (attribute == 3 || extension >= 2) && s.top().block == Block::Items;
        if item {
            s.end_item(c);
        }
        let emit = item && extension > 0 && s.top().emit;
        // An attribute changes nothing about what it stands after.
        let after = attribute != 1 || s.value;
        s.open(Block::Items, b']', c);
        let f = s.top();
        f.emit = emit;
        f.after = after;
        s.value = true;
        // `[%%name: type t]` holds a signature, not a type.
        let name = c + attribute + extension;
        let next = self.path(name + 1);
        next + usize::from(next > name + 1 && self.text(next) == ":")
    }
}

/// The state of [`Items::scan`].
struct Scan {
    stack: Vec<Frame>,
    /// How many frames are open for each closer.
    open: [usize; 128],
    decls: Vec<Decl>,
    /// Whether the token before completes a value, so that an item can start.
    value: bool,
}

impl Scan {
    fn top(&mut self) -> &mut Frame {
        let last = self.stack.len() - 1;
        &mut self.stack[last]
    }

    fn open(&mut self, block: Block, close: u8, at: usize) {
        // Whether items in it are reported, passed on through parentheses.
        let emit = false;
        // In parentheses the item around them goes on: `(struct ... end : S)`.
        let top = self.top();
        let item = if block == Block::Code && close == b')' && self_holds(top) {
            top.item
        } else {
            Item::None
        };
        let depth = top.depth + usize::from(top.decl.is_some());
        self.open[close as usize] += 1;
        self.stack.push(Frame {
            block,
            close,
            at,
            emit,
            item,
            decl: None,
            group: 0,
            after: true,
            depth,
        });
        self.value = false;
    }

    /// Whether the innermost item is reported and `is` one of those asked
    /// for, with nothing but parentheses around the current token.
    fn holds(&mut self, is: impl Fn(Item) -> bool) -> bool {
        let top = self.top();
        self_holds(top) && is(top.item)
    }

    /// Closes the innermost frame that `close` closes, at `c`, and all above
    /// it. Returns where it opened.
    fn close(&mut self, close: u8, c: usize) -> Option<usize> {
        self.value = true;
        if self.open[close as usize] == 0 {
            return None;
        }
        while self.stack.len() > 1 {
            let f = self.pop(c)?;
            if f.close == close {
                self.value = f.after;
                return Some(f.at);
            }
        }
        None
    }

    fn pop(&mut self, c: usize) -> Option<Frame> {
        let f = self.stack.pop()?;
        self.open[f.close as usize] -= 1;
        self.end(&f, c);
        Some(f)
    }

    /// Ends the declaration open in `f` before `c`.
    fn end(&mut self, f: &Frame, c: usize) {
        if let Some(d) = f.decl {
            self.decls[d].last = c - 1;
        }
    }

    /// Drops what is open in the current item, at `c`.
    fn unwind(&mut self, c: usize) {
        while self.top().block != Block::Items {
            self.pop(c);
        }
        self.value = true;
    }

    /// Ends the item of the innermost block of items before `c`.
    fn end_item(&mut self, c: usize) {
        let top = self.top();
        top.item = Item::None;
        if let Some(d) = top.decl.take() {
            self.decls[d].last = c - 1;
        }
        self.value = true;
    }

    /// Starts an item at `c`, whose name is at `name`.
    fn start(&mut self, what: What, c: usize, name: usize, extension: bool) {
        self.end_item(c);
        let group = self.decls.len();
        self.top().group = group;
        self.top().item = Item::Decl(what);
        self.declare(what, c, name, extension);
    }

    /// The `and` at `c`: one more declaration of the item.
    fn and(&mut self, what: What, c: usize, name: usize) {
        if let Some(d) = self.top().decl.take() {
            self.decls[d].last = c - 1;
        }
        self.declare(what, c, name, false);
    }

    fn declare(&mut self, what: What, c: usize, name: usize, extension: bool) {
        self.value = false;
        if self.top().emit && self.top().depth < MAX_DEPTH {
            let d = self.decls.len();
            self.top().decl = Some(d);
            self.decls.push(Decl {
                what,
                first: c,
                name,
                extension,
                last: c,
            });
        }
    }
}

/// Whether the item of `f` is one to report, or `f` a parenthesis in one.
fn self_holds(f: &Frame) -> bool {
    match f.block {
        Block::Items => f.emit,
        Block::Code => f.item != Item::None,
        _ => false,
    }
}
