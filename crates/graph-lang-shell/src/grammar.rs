//! Where commands start and which brackets belong together, fed one word or
//! operator at a time. Both readers use it: `escape.rs` on the characters of a
//! `$(...)` in a string, and the symbol scanner on the tokens of the file.
//!
//! Reserved words (`case`, `{`, `then`, ...) count only where the shell reads
//! them: `echo case }` is a command with two arguments.

/// What the next word can be.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Start {
    /// A command, or a reserved word.
    Command,
    /// After `}`, `fi`, `)` and the like: a reserved word only.
    Reserved,
    /// After a command's first word: `()` makes it a function's name.
    Named,
    /// After `function`: names, up to the body.
    Names,
    /// After `f()` or `function f`: the function's body.
    Body,
    /// After `for` or `select`: the variable.
    For,
    /// An argument.
    No,
}

/// The words that a function's body can start with.
const BODIES: &[&str] = &["{", "[[", "case", "for", "if", "select", "until", "while"];

/// What is open.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Open {
    /// `( ... )` around commands, and what can follow it.
    Code(usize, Start),
    /// `( ... )` around anything else: an array, arithmetic, a pattern.
    Data(usize, Start),
    /// `a=( ... )`.
    Array(usize),
    /// `{ ... }`, and what can follow it.
    Brace(usize, Start),
    /// `[[ ... ]]`.
    Test,
    /// `case` before its `in`; whether its word was read.
    Subject(bool),
    /// A pattern of a `case`.
    Pattern {
        /// Nothing of it was read.
        first: bool,
    },
    /// The commands after a pattern.
    Body,
}

/// What a word is.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Word {
    /// The first word of a command.
    First,
    /// The `}` closing the group opened at this position.
    Closes(usize),
    Other,
}

/// What an operator closes.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Close {
    /// The parenthesis opened at this position.
    Paren(usize),
    /// Something around all that was read.
    Outside,
    Nothing,
}

#[derive(Debug)]
pub(crate) struct Grammar {
    open: Vec<Open>,
    start: Start,
    /// Whether the outermost level holds commands.
    code: bool,
    /// Within a word.
    pub(crate) in_word: bool,
    /// Something did not fit: this is no POSIX or bash code (or zsh's own).
    pub(crate) bad: bool,
}

impl Grammar {
    /// For commands, or (`code` false) for arithmetic.
    pub(crate) fn new(code: bool) -> Self {
        Self {
            open: Vec::new(),
            start: if code { Start::Command } else { Start::No },
            code,
            in_word: false,
            bad: false,
        }
    }

    /// Whether everything was read and closed.
    pub(crate) fn complete(&self) -> bool {
        !self.bad && self.open.is_empty()
    }

    /// How much is open.
    pub(crate) fn depth(&self) -> usize {
        self.open.len()
    }

    /// Whether commands are read here.
    pub(crate) fn in_code(&self) -> bool {
        match self.open.last() {
            None => self.code,
            Some(Open::Code(..) | Open::Brace(..) | Open::Body) => true,
            Some(_) => false,
        }
    }

    /// Whether this is in an array, or ksh's compound variable: `a=( ... )`.
    pub(crate) fn in_array(&self) -> bool {
        matches!(self.open.last(), Some(Open::Array(_)))
    }

    /// `;`, `&` or `|`.
    fn separator(&mut self) {
        if self.in_code() {
            // A function without a body.
            self.bad |= matches!(self.start, Start::Body | Start::Names);
            self.start = Start::Command;
        }
    }

    /// A line break.
    pub(crate) fn line_break(&mut self) {
        self.in_word = false;
        if self.in_code() {
            self.start = match self.start {
                Start::Body | Start::Names => Start::Body,
                _ => Start::Command,
            };
        }
    }

    /// The `{` of a `${ command; }` (ksh, bash 5.3) at `at`, wherever it is.
    pub(crate) fn substitution(&mut self, at: usize) {
        self.open.push(Open::Brace(at, Start::No));
        self.start = Start::Command;
        self.in_word = false;
    }

    /// `;;`, `;&`, `;;&` or `;|`.
    fn case_separator(&mut self) {
        match self.open.last_mut() {
            Some(top @ Open::Body) => *top = Open::Pattern { first: true },
            _ => self.separator(),
        }
    }

    /// `<` or `>`, whose file is the next word.
    pub(crate) fn redirect(&mut self) {
        self.start = Start::No;
        self.in_word = false;
    }

    /// The operator character `c` at `at`; `before` and `next` are those that
    /// touch it (0 for none), and `empty` tells that a `(` is that of `()`.
    /// Returns how many characters the operator has, and what it closes.
    pub(crate) fn operator(
        &mut self,
        at: usize,
        c: u8,
        before: u8,
        next: [u8; 2],
        empty: bool,
    ) -> (usize, Close) {
        self.in_word = false;
        match (c, next) {
            (b';', [b';', b'&']) => {
                self.case_separator();
                return (3, Close::Nothing);
            }
            (b';', [b';' | b'&' | b'|', _]) => {
                self.case_separator();
                return (2, Close::Nothing);
            }
            (b'(', _) => self.paren(at, before, next[0] == b'(', empty),
            (b')', _) => {
                let closed = self.close();
                // `f(){` and `(a)then`, but `$(a)b`.
                self.in_word = !(self.in_code()
                    && matches!(self.start, Start::Command | Start::Reserved | Start::Body));
                return (1, closed);
            }
            (b'<' | b'>', _) => self.redirect(),
            // `2>&1`, `&>x`, `>|x`.
            (b'&', _) if matches!(before, b'<' | b'>') || next[0] == b'>' => {}
            (b'|', _) if before == b'>' => {}
            _ => self.separator(),
        }
        (1, Close::Nothing)
    }

    /// A word at `at`, or more of one; `bare` is all of it when it is plain
    /// text, which a reserved word must be.
    pub(crate) fn word(&mut self, at: usize, bare: Option<&str>) -> Word {
        if std::mem::replace(&mut self.in_word, true) {
            return Word::Other;
        }
        match self.open.last_mut() {
            Some(Open::Data(..) | Open::Array(_)) => return Word::Other,
            Some(Open::Test) => {
                if bare == Some("]]") {
                    self.open.pop();
                    self.start = Start::Reserved;
                }
                return Word::Other;
            }
            Some(top @ Open::Subject(_)) => {
                *top = match bare {
                    Some("in") if *top == Open::Subject(true) => Open::Pattern { first: true },
                    _ => Open::Subject(true),
                };
                return Word::Other;
            }
            Some(Open::Pattern { first }) => {
                if std::mem::replace(first, false) && bare == Some("esac") {
                    self.open.pop();
                    self.start = Start::Reserved;
                }
                return Word::Other;
            }
            None if !self.code => return Word::Other,
            None | Some(Open::Code(..) | Open::Brace(..) | Open::Body) => {}
        }
        let mut start = self.start;
        if start == Start::Body {
            // Not for zsh, where `f() echo a` and `f() {echo a}` are functions.
            self.bad |= !bare.is_some_and(|w| BODIES.contains(&w));
            start = Start::Reserved;
        }
        self.start = match (start, bare) {
            (Start::Names, Some("{")) => {
                self.open.push(Open::Brace(at, Start::Reserved));
                Start::Command
            }
            (Start::Names, _) => Start::Names,
            (Start::For, _) => Start::Reserved,
            (Start::Command | Start::Reserved, Some(word)) => match word {
                "{" => {
                    self.open.push(Open::Brace(at, Start::Reserved));
                    Start::Command
                }
                "}" => {
                    if let Some(&Open::Brace(open, after)) = self.open.last() {
                        self.open.pop();
                        self.start = after;
                        return Word::Closes(open);
                    }
                    self.bad = true;
                    Start::Reserved
                }
                "case" => {
                    self.open.push(Open::Subject(false));
                    Start::No
                }
                "esac" => {
                    if self.open.last() == Some(&Open::Body) {
                        self.open.pop();
                    } else {
                        self.bad = true;
                    }
                    Start::Reserved
                }
                "[[" => {
                    self.open.push(Open::Test);
                    Start::No
                }
                "function" => Start::Names,
                "for" | "select" => Start::For,
                "fi" | "done" => Start::Reserved,
                "if" | "then" | "elif" | "else" | "while" | "until" | "do" | "!" | "time"
                | "coproc" => Start::Command,
                _ if start == Start::Command => Start::Named,
                _ => Start::No,
            },
            (Start::Command, None) => Start::Named,
            (Start::Reserved | Start::Named | Start::No | Start::Body, _) => Start::No,
        };
        if start == Start::Command {
            Word::First
        } else {
            Word::Other
        }
    }

    /// A `(` at `at`, right after `before` if that touches it; `double` when
    /// another `(` touches it, `empty` when the next thing is its `)`.
    fn paren(&mut self, at: usize, before: u8, double: bool, empty: bool) {
        let substitution = matches!(before, b'$' | b'<' | b'>');
        // ksh: `typeset -T a=( f() { ...; } )`. No array holds a `()`.
        self.bad |= empty && self.in_array() && !substitution && before != b'=';
        let in_code = self.in_code();
        let opened = if substitution {
            if double && before == b'$' {
                Open::Data(at, Start::No)
            } else {
                Open::Code(at, Start::No)
            }
        } else {
            match self.open.last_mut() {
                Some(Open::Pattern { first }) if *first => {
                    *first = false;
                    return;
                }
                _ if before == b'=' => Open::Array(at),
                _ if !in_code => Open::Data(at, Start::No),
                // `f()`, `function f()`, and zsh's nameless `()`.
                _ if empty => Open::Data(at, Start::Body),
                _ => match self.start {
                    Start::Command | Start::Reserved | Start::Body if double => {
                        Open::Data(at, Start::Reserved)
                    }
                    Start::Command | Start::Reserved | Start::Body | Start::Names => {
                        Open::Code(at, Start::Reserved)
                    }
                    Start::For => Open::Data(at, Start::Reserved),
                    Start::Named | Start::No => Open::Data(at, Start::No),
                },
            }
        };
        self.open.push(opened);
        self.start = if matches!(opened, Open::Code(..)) {
            Start::Command
        } else {
            Start::No
        };
    }

    /// A `)`.
    fn close(&mut self) -> Close {
        loop {
            match self.open.pop() {
                None => {
                    self.bad = true;
                    return Close::Outside;
                }
                Some(Open::Code(at, after) | Open::Data(at, after)) => {
                    self.start = after;
                    return Close::Paren(at);
                }
                Some(Open::Array(at)) => {
                    self.start = Start::No;
                    return Close::Paren(at);
                }
                Some(Open::Pattern { .. }) => {
                    self.open.push(Open::Body);
                    self.start = Start::Command;
                    return Close::Nothing;
                }
                Some(Open::Brace(..) | Open::Test | Open::Subject(_) | Open::Body) => {
                    self.bad = true;
                }
            }
        }
    }
}
