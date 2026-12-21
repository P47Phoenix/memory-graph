//! XML: a byte-level structure scanner (tags, comments, CDATA, processing
//! instructions, DOCTYPE), not a parser, with MSBuild, Maven, Ant and
//! property-list rules.
//!
//! One extractor, language `xml`, for the extensions in [`XML_EXTENSIONS`].
//! `.xml` files keep the name `xml`; the others move from their extension
//! (`csproj`, `vbproj`, `fsproj`, `vcxproj`, `props`, `targets`, `proj`,
//! `config`, `nuspec`, `resx`, `xaml`, `xsd`, `xsl`, `xslt`, `plist`) to
//! `xml` on re-index. A claimed file whose first character (after a BOM
//! and blanks) is not `<`, such as an INI-style `.config`, gets exactly the
//! default tokenizer's tokens and no symbols, as before. `.svg` is not
//! claimed: drawing tools give every shape an id (an Inkscape logo had
//! 563), which would be symbols nobody searches for.
//!
//! | Element | `SymbolKind` | `lang_kind` | name |
//! |---|---|---|---|
//! | any element with an identifying attribute | Other | `element` | the attribute value |
//! | MSBuild (root `Project`) `Target Name=` | Function | `target` | the name |
//! | MSBuild a child of `PropertyGroup` | Variable | `property` | the element name |
//! | MSBuild a child of `ItemGroup` with `Include` / `Update` / `Remove` | Other | `item` | the attribute value |
//! | MSBuild `Import Project=` | Other | `import` | the project path |
//! | MSBuild `UsingTask TaskName=` | Other | `using_task` | the task name |
//! | Maven (root `project`) `dependency`, `plugin`, `parent`, `extension` | Other | `dependency`, `plugin`, `parent`, `extension` | `groupId:artifactId` from its child elements (`artifactId` alone without a `groupId`) |
//! | Maven `module` | Other | `module` | its text |
//! | Maven a child of `properties` | Variable | `property` | the element name |
//! | Ant (root `project`) `target name=` | Function | `target` | the name |
//! | Ant `property name=` | Variable | `property` | the name |
//! | property list (root `plist`) `key` | Variable | `key` | its text |
//!
//! `lang_kind` is one of the closed set [`LANG_KINDS`]: the element or item
//! type (`Button`, `PackageReference`) is not part of the symbol (an open
//! set of kinds would bloat `describe`); `search` finds the element name's
//! token.
//!
//! The root `project` of a Maven or Ant file is no symbol (it takes no
//! level). Names read from element text (`groupId`, `artifactId`, `module`,
//! plist `key`) leave out comments and processing instructions and take a
//! CDATA section's content; an element with a child element gives none.
//!
//! Identifying attributes, by priority: `id` (any prefix: `android:id`,
//! `xml:id`; `ID`, `Id`), `Name` / `name` (`x:Name`, `android:name`),
//! `Key` / `key` (`x:Key`), `Include`, `Update`. An Android id reference
//! `@+id/x` or `@id/x` is named `x`. Values are named as written (entity
//! references kept), with whitespace runs collapsed.
//!
//! Spans: from the start tag's `<` through the matching end tag's `>`, or
//! the self-closing tag; symbols nest by element nesting, down to
//! [`MAX_DEPTH`] symbol levels (a symbol inside no other symbol is level 1;
//! elements that are not symbols, such as the root, take no level).
//!
//! Caps (as in `graph-lang-config`): symbols at levels 1 and 2 are kept up
//! to [`MAX_SYMBOLS`] per file, a symbol at level 3 or deeper only while
//! the file has fewer than [`MAX_DEEP_SYMBOLS`]; MSBuild items stop at
//! [`MAX_ITEM_SYMBOLS`], so a legacy `.csproj` with thousands of `Compile`
//! items keeps its targets and properties. Names are cut to
//! [`MAX_NAME_CHARS`] characters.
//!
//! Errors (`has_errors`, tokens only): an end tag that does not match the
//! open element (names are case-sensitive), an end tag with no open
//! element, an element left open at the end, a tag cut off by a `<` or the
//! end of input, an unterminated comment, CDATA section, processing
//! instruction or DOCTYPE, or nesting deeper than [`MAX_ELEMENT_DEPTH`].
//! A `<` that starts no markup (`a < b`) is text.
//!
//! Tokens: each tag, processing instruction and DOCTYPE line is tokenized
//! with the shared tokenizer's `markup` dialect (quoted attribute values are
//! one literal each, `-` and `:` join names); a comment is one comment
//! token; text and CDATA content are tokenized a line at a time with the
//! default tokenizer without `//` and `/* */` comments, so a stray quote in
//! text never runs past its line.
use graph_core::tokenizer::{tokenize, TokenizerOptions, TOKENIZER_VERSION};
use graph_core::{Extraction, Extractor, SymbolKind, TokenClass};

mod core;
use crate::core::Out;

/// XML, MSBuild, Maven, XAML, ...: language `xml`.
pub struct XmlExtractor;

/// The extensions claimed (all language `xml`).
pub const XML_EXTENSIONS: &[&str] = &[
    "xml", "csproj", "vbproj", "fsproj", "vcxproj", "props", "targets", "proj", "config", "nuspec",
    "resx", "xaml", "xsd", "xsl", "xslt", "plist",
];

/// Deepest symbol level (a symbol inside no other symbol is level 1).
pub const MAX_DEPTH: usize = 10;

/// Most symbols kept per file.
pub const MAX_SYMBOLS: usize = 5_000;

/// MSBuild items are kept only while a file has fewer symbols than this,
/// leaving room for its targets and properties.
pub const MAX_ITEM_SYMBOLS: usize = 4_000;

/// Every `lang_kind` the extractor emits.
pub const LANG_KINDS: &[&str] = &[
    "element",
    "target",
    "property",
    "item",
    "import",
    "using_task",
    "dependency",
    "plugin",
    "parent",
    "extension",
    "module",
    "key",
];

/// Symbols at level 3 or deeper are kept only while a file has fewer
/// symbols than this.
pub const MAX_DEEP_SYMBOLS: usize = 2_000;

/// Longest symbol name kept, in characters.
pub const MAX_NAME_CHARS: usize = 256;

/// Deepest element nesting scanned; deeper input is tokens only.
pub const MAX_ELEMENT_DEPTH: usize = 4_096;

/// Longest element text read as a name (Maven `module`, plist `key`).
const MAX_TEXT_NAME: usize = 1_024;

/// Tokenizer dialect for tags, processing instructions and DOCTYPE lines.
pub const MARKUP_TOKENIZER: TokenizerOptions = TokenizerOptions {
    markup: true,
    no_line_slash_comments: true,
    no_block_slash_comments: true,
    ..TokenizerOptions::DEFAULT
};

/// Tokenizer dialect for text and CDATA content.
pub const TEXT_TOKENIZER: TokenizerOptions = TokenizerOptions {
    no_line_slash_comments: true,
    no_block_slash_comments: true,
    ..TokenizerOptions::DEFAULT
};

impl Extractor for XmlExtractor {
    fn language(&self) -> &str {
        "xml"
    }

    fn extensions(&self) -> &[&str] {
        XML_EXTENSIONS
    }

    fn version(&self) -> String {
        format!("xml-scan-1+tok{TOKENIZER_VERSION}")
    }

    fn extract(&self, source: &str) -> Extraction {
        extract(source)
    }
}

/// The file's vocabulary, from its root element.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Dialect {
    Generic,
    /// Root `Project`.
    MsBuild,
    /// Root `project`: Maven, or Ant.
    Project,
    /// Root `plist`.
    Plist,
}

/// What an open element means for its children.
#[derive(Clone, PartialEq, Eq)]
enum Ctx {
    None,
    PropertyGroup,
    ItemGroup,
    MavenProperties,
    /// A Maven `dependency` / `plugin` / ...: collects `groupId` and
    /// `artifactId` from its children.
    Coordinates {
        group: Option<String>,
        artifact: Option<String>,
    },
    /// Named by its own text at close (Maven `module`, plist `key`).
    TextName,
    /// A `groupId` / `artifactId` child of `Coordinates`.
    Coordinate,
}

/// An attribute: the byte ranges of its name and of its value.
type Attr = ((usize, usize), (usize, usize));

struct Frame {
    /// The element name's byte range.
    name: (usize, usize),
    slot: Option<usize>,
    /// Symbol level of this element (if it is a symbol) or of its nearest
    /// symbol ancestor.
    level: usize,
    ctx: Ctx,
    /// First byte after the start tag.
    content: usize,
    has_child: bool,
}

/// How a start tag becomes a symbol.
struct Class {
    name: String,
    kind: SymbolKind,
    lang_kind: &'static str,
    /// An MSBuild item: subject to [`MAX_ITEM_SYMBOLS`].
    budgeted: bool,
}

fn extract(src: &str) -> Extraction {
    let b = src.as_bytes();
    let mut start = if src.starts_with('\u{feff}') { 3 } else { 0 };
    while start < b.len() && matches!(b[start], b' ' | b'\t' | b'\r' | b'\n') {
        start += 1;
    }
    if b.get(start) != Some(&b'<') {
        // Not XML: exactly the fallback tokens.
        return Extraction {
            symbols: Vec::new(),
            tokens: tokenize(src),
            has_errors: false,
        };
    }
    Scanner {
        src,
        b,
        out: Out::new(src),
        stack: Vec::new(),
        dialect: None,
        errors: false,
    }
    .run(start)
}

struct Scanner<'a> {
    src: &'a str,
    b: &'a [u8],
    out: Out<'a>,
    stack: Vec<Frame>,
    dialect: Option<Dialect>,
    /// Set once the structure is broken: from then on, tokens only.
    errors: bool,
}

impl<'a> Scanner<'a> {
    fn run(mut self, mut i: usize) -> Extraction {
        let b = self.b;
        while i < b.len() {
            let lt = match b[i..].iter().position(|&c| c == b'<') {
                Some(p) => i + p,
                None => b.len(),
            };
            self.out.chunk(i, lt, TEXT_TOKENIZER);
            if lt >= b.len() {
                break;
            }
            i = self.markup(lt);
        }
        if !self.stack.is_empty() {
            self.errors = true;
        }
        self.out.finish(self.errors)
    }

    /// Scans the markup at `lt` (a `<`) and returns the index after it.
    fn markup(&mut self, lt: usize) -> usize {
        let b = self.b;
        let rest = &b[lt..];
        if rest.starts_with(b"<!--") {
            let end = find(b, lt + 4, b"-->").map(|p| p + 3);
            let e = end.unwrap_or_else(|| {
                self.errors = true;
                b.len()
            });
            self.out.lit(lt, e, TokenClass::Comment);
            return e;
        }
        if rest.starts_with(b"<![CDATA[") {
            let open = lt + 9;
            self.out.lit(lt, open, TokenClass::Punctuation);
            match find(b, open, b"]]>") {
                Some(p) => {
                    self.out.chunk(open, p, TEXT_TOKENIZER);
                    self.out.lit(p, p + 3, TokenClass::Punctuation);
                    return p + 3;
                }
                None => {
                    self.errors = true;
                    self.out.chunk(open, b.len(), TEXT_TOKENIZER);
                    return b.len();
                }
            }
        }
        if rest.starts_with(b"<!") {
            let e = self.declaration_end(lt + 2);
            self.out.chunk(lt, e, MARKUP_TOKENIZER);
            return e;
        }
        if rest.starts_with(b"<?") {
            let e = match find(b, lt + 2, b"?>") {
                Some(p) => p + 2,
                None => {
                    self.errors = true;
                    b.len()
                }
            };
            self.out.piece(lt, e, MARKUP_TOKENIZER);
            return e;
        }
        if rest.starts_with(b"</") {
            return self.end_tag(lt);
        }
        match rest.get(1) {
            Some(&c) if c.is_ascii_alphabetic() || c == b'_' || c == b':' || c >= 0x80 => {
                self.start_tag(lt)
            }
            _ => {
                // A `<` that starts no markup is text.
                self.out.chunk(lt, lt + 1, TEXT_TOKENIZER);
                lt + 1
            }
        }
    }

    /// End of a `<!...>` declaration (DOCTYPE with an internal subset,
    /// ENTITY, ...) scanned from `i`: the `>` outside quotes, comments and
    /// `[...]`. Unterminated: the end of input, an error.
    fn declaration_end(&mut self, mut i: usize) -> usize {
        let b = self.b;
        let mut depth = 0usize;
        while i < b.len() {
            match b[i] {
                q @ (b'"' | b'\'') => match b[i + 1..].iter().position(|&c| c == q) {
                    Some(p) => i += p + 2,
                    None => break,
                },
                b'<' if b[i..].starts_with(b"<!--") => match find(b, i + 4, b"-->") {
                    Some(p) => i = p + 3,
                    None => break,
                },
                b'[' => {
                    depth += 1;
                    i += 1;
                }
                b']' => {
                    depth = depth.saturating_sub(1);
                    i += 1;
                }
                b'>' if depth == 0 => return i + 1,
                _ => i += 1,
            }
        }
        self.errors = true;
        b.len()
    }

    /// `</name ...>` at `lt`.
    fn end_tag(&mut self, lt: usize) -> usize {
        let b = self.b;
        let ns = lt + 2;
        let ne = name_end(b, ns);
        // The `>`, unless a `<` or the end of input comes first.
        let gt = b[ne..]
            .iter()
            .position(|&c| c == b'>' || c == b'<')
            .map(|p| ne + p)
            .filter(|&p| b[p] == b'>');
        let e = gt.map_or_else(|| self.cut(ne), |p| p + 1);
        let first = self.out.tokens.len();
        self.out.piece(lt, e, MARKUP_TOKENIZER);
        if self.errors {
            return e;
        }
        let blank = b[ne..e - usize::from(gt.is_some())]
            .iter()
            .all(|c| matches!(c, b' ' | b'\t' | b'\r' | b'\n'));
        let top = self.stack.last().map(|f| f.name);
        match top {
            Some(t) if gt.is_some() && blank && ne > ns && b[t.0..t.1] == b[ns..ne] => {
                let f = self.stack.pop().expect("a top frame");
                let last = self.out.tokens.len().saturating_sub(1).max(first);
                self.close_frame(f, lt, last);
            }
            _ => self.errors = true,
        }
        e
    }

    /// `<name attr="v" ...>` or `<name .../>` at `lt`.
    fn start_tag(&mut self, lt: usize) -> usize {
        let b = self.b;
        let ns = lt + 1;
        let ne = name_end(b, ns);
        let mut attrs: Vec<Attr> = Vec::new();
        let mut i = ne;
        let mut close: Option<(usize, bool)> = None;
        while i < b.len() {
            match b[i] {
                b' ' | b'\t' | b'\r' | b'\n' => i += 1,
                b'>' => {
                    close = Some((i + 1, false));
                    break;
                }
                b'/' if b.get(i + 1) == Some(&b'>') => {
                    close = Some((i + 2, true));
                    break;
                }
                b'<' => break,
                _ => {
                    let an = i;
                    let ae = name_end(b, an);
                    if ae == an {
                        // A stray `/`, `=` or quote: skip it.
                        i += 1;
                        continue;
                    }
                    i = ae;
                    let mut j = skip_ws(b, i);
                    if b.get(j) != Some(&b'=') {
                        attrs.push(((an, ae), (ae, ae)));
                        continue;
                    }
                    j = skip_ws(b, j + 1);
                    match b.get(j) {
                        Some(&q) if q == b'"' || q == b'\'' => {
                            // The closing quote, unless a `<` comes first.
                            match b[j + 1..].iter().position(|&c| c == q || c == b'<') {
                                Some(p) if b[j + 1 + p] == q => {
                                    attrs.push(((an, ae), (j + 1, j + 1 + p)));
                                    i = j + p + 2;
                                }
                                Some(p) => {
                                    i = j + 1 + p;
                                    break;
                                }
                                None => {
                                    i = b.len();
                                    break;
                                }
                            }
                        }
                        _ => {
                            let ve = name_end(b, j);
                            attrs.push(((an, ae), (j, ve)));
                            i = ve;
                        }
                    }
                }
            }
        }
        let (e, self_closing) = match close {
            Some(c) => c,
            None => (self.cut(i), true),
        };
        let first = self.out.tokens.len();
        self.out.piece(lt, e, MARKUP_TOKENIZER);
        if self.errors || first >= self.out.tokens.len() {
            return e;
        }
        let last = self.out.tokens.len() - 1;
        self.child();
        if self.stack.len() >= MAX_ELEMENT_DEPTH {
            self.errors = true;
            return e;
        }
        let name = (ns, ne);
        let dialect = *self.dialect.get_or_insert_with(|| match &self.src[ns..ne] {
            "Project" => Dialect::MsBuild,
            "project" => Dialect::Project,
            "plist" => Dialect::Plist,
            _ => Dialect::Generic,
        });
        let parent_level = self.stack.last().map_or(0, |f| f.level);
        let parent_ctx = self.stack.last().map_or(Ctx::None, |f| f.ctx.clone());
        let root = self.stack.is_empty();
        let (class, ctx) = self.classify(dialect, name, &attrs, &parent_ctx, root);
        let mut level = parent_level;
        let slot = class.and_then(|c| {
            level = parent_level + 1;
            if level > MAX_DEPTH {
                return None;
            }
            self.out
                .open(&c.name, c.kind, c.lang_kind, first, level, c.budgeted)
        });
        let frame = Frame {
            name,
            slot,
            level,
            ctx,
            content: e,
            has_child: false,
        };
        if self_closing {
            self.close_frame(frame, e, last);
        } else {
            self.stack.push(frame);
        }
        e
    }

    /// Marks the open element as having a child element.
    fn child(&mut self) {
        if let Some(f) = self.stack.last_mut() {
            f.has_child = true;
        }
    }

    /// The end of a tag cut off at `i` (a `<` or the end of input): an
    /// error; trailing blanks are left to the text that follows.
    fn cut(&mut self, i: usize) -> usize {
        self.errors = true;
        i.min(self.b.len())
    }

    /// Closes `f`, whose end tag starts at `end_lt` and ends at token `last`.
    fn close_frame(&mut self, f: Frame, end_lt: usize, last: usize) {
        let text = || -> Option<String> {
            if f.has_child || end_lt < f.content || end_lt - f.content > MAX_TEXT_NAME {
                return None;
            }
            Some(element_text(&self.src[f.content..end_lt]))
        };
        match &f.ctx {
            Ctx::TextName => {
                let t = text().unwrap_or_default();
                self.out.rename(f.slot, &t);
            }
            Ctx::Coordinate => {
                let t = text().map(|t| t.trim().to_string());
                let is_group = &self.src[f.name.0..f.name.1] == "groupId";
                if let Some(Ctx::Coordinates { group, artifact }) =
                    self.stack.last_mut().map(|p| &mut p.ctx)
                {
                    if is_group {
                        *group = t;
                    } else {
                        *artifact = t;
                    }
                }
            }
            Ctx::Coordinates { group, artifact } => {
                let name = match (group, artifact) {
                    (Some(g), Some(a)) if !g.is_empty() => format!("{g}:{a}"),
                    (_, Some(a)) => a.clone(),
                    _ => String::new(),
                };
                self.out.rename(f.slot, &name);
            }
            _ => {}
        }
        self.out.close_at(f.slot, last);
    }

    /// The symbol (if any) and child context of a start tag.
    fn classify(
        &self,
        dialect: Dialect,
        name: (usize, usize),
        attrs: &[Attr],
        parent: &Ctx,
        root: bool,
    ) -> (Option<Class>, Ctx) {
        let src = self.src;
        let tag = &src[name.0..name.1];
        let attr = |want: &str| {
            attrs
                .iter()
                .find(|(n, _)| &src[n.0..n.1] == want)
                .map(|(_, v)| &src[v.0..v.1])
                .filter(|v| !v.trim().is_empty())
        };
        let make = |name: &str, kind, lang_kind: &'static str, budgeted| Class {
            name: name.to_string(),
            kind,
            lang_kind,
            budgeted,
        };
        let deferred = |kind, lang_kind: &'static str| make("", kind, lang_kind, false);
        match dialect {
            Dialect::MsBuild => {
                if *parent == Ctx::PropertyGroup {
                    return (
                        Some(make(tag, SymbolKind::Variable, "property", false)),
                        Ctx::None,
                    );
                }
                if *parent == Ctx::ItemGroup {
                    let id = attr("Include").or(attr("Update")).or(attr("Remove"));
                    return (
                        id.map(|v| make(v, SymbolKind::Other, "item", true)),
                        Ctx::None,
                    );
                }
                let special = match tag {
                    "PropertyGroup" => return (None, Ctx::PropertyGroup),
                    "ItemGroup" => return (None, Ctx::ItemGroup),
                    "Target" => {
                        attr("Name").map(|v| make(v, SymbolKind::Function, "target", false))
                    }
                    "Import" => {
                        attr("Project").map(|v| make(v, SymbolKind::Other, "import", false))
                    }
                    "UsingTask" => {
                        attr("TaskName").map(|v| make(v, SymbolKind::Other, "using_task", false))
                    }
                    _ => None,
                };
                if special.is_some() {
                    return (special, Ctx::None);
                }
            }
            Dialect::Project => {
                // The root (Maven's or Ant's `project`) is no symbol.
                if root {
                    return (None, Ctx::None);
                }
                if *parent == Ctx::MavenProperties {
                    return (
                        Some(make(tag, SymbolKind::Variable, "property", false)),
                        Ctx::None,
                    );
                }
                if matches!(parent, Ctx::Coordinates { .. })
                    && (tag == "groupId" || tag == "artifactId")
                {
                    return (None, Ctx::Coordinate);
                }
                match tag {
                    "dependency" | "plugin" | "parent" | "extension" => {
                        let lk = match tag {
                            "dependency" => "dependency",
                            "plugin" => "plugin",
                            "parent" => "parent",
                            _ => "extension",
                        };
                        let ctx = Ctx::Coordinates {
                            group: None,
                            artifact: None,
                        };
                        return (Some(deferred(SymbolKind::Other, lk)), ctx);
                    }
                    "module" => {
                        return (Some(deferred(SymbolKind::Other, "module")), Ctx::TextName);
                    }
                    "properties" => return (None, Ctx::MavenProperties),
                    "property" => {
                        if let Some(v) = attr("name") {
                            return (
                                Some(make(v, SymbolKind::Variable, "property", false)),
                                Ctx::None,
                            );
                        }
                    }
                    "target" => {
                        if let Some(v) = attr("name") {
                            return (
                                Some(make(v, SymbolKind::Function, "target", false)),
                                Ctx::None,
                            );
                        }
                    }
                    _ => {}
                }
            }
            Dialect::Plist => {
                if tag == "key" {
                    return (
                        Some(make("", SymbolKind::Variable, "key", false)),
                        Ctx::TextName,
                    );
                }
            }
            Dialect::Generic => {}
        }
        let id = identifying(src, attrs);
        (
            id.map(|v| make(v, SymbolKind::Other, "element", false)),
            Ctx::None,
        )
    }
}

/// The value of the identifying attribute with the best priority, if any.
fn identifying<'s>(src: &'s str, attrs: &[Attr]) -> Option<&'s str> {
    let mut best: Option<(usize, &str)> = None;
    for &(n, v) in attrs {
        let full = &src[n.0..n.1];
        let (prefix, local) = match full.rsplit_once(':') {
            Some((p, l)) => (p, l),
            None => ("", full),
        };
        if prefix == "xmlns" || full == "xmlns" {
            continue;
        }
        let rank = match local {
            "id" | "ID" | "Id" => 0,
            "Name" | "name" => 1,
            "Key" | "key" => 2,
            "Include" if prefix.is_empty() => 3,
            "Update" if prefix.is_empty() => 4,
            _ => continue,
        };
        let value = &src[v.0..v.1];
        if value.trim().is_empty() {
            continue;
        }
        let value = if rank == 0 {
            value
                .strip_prefix("@+id/")
                .or_else(|| value.strip_prefix("@id/"))
                .unwrap_or(value)
        } else {
            value
        };
        if best.is_none_or(|(r, _)| rank < r) {
            best = Some((rank, value));
        }
    }
    best.map(|(_, v)| v)
}

/// The text of an element with no child elements: comments and processing
/// instructions left out, CDATA sections as their content.
fn element_text(s: &str) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some(p) = rest.find('<') {
        out.push_str(&rest[..p]);
        let r = &rest[p..];
        let (skip, keep) = if r.starts_with("<!--") {
            (r.find("-->").map_or(r.len(), |q| q + 3), "")
        } else if let Some(body) = r.strip_prefix("<![CDATA[") {
            let q = body.find("]]>").unwrap_or(body.len());
            ((9 + q + 3).min(r.len()), &body[..q])
        } else if r.starts_with("<?") {
            (r.find("?>").map_or(r.len(), |q| q + 2), "")
        } else {
            (1, "<")
        };
        out.push_str(keep);
        rest = &r[skip..];
    }
    out.push_str(rest);
    out
}

/// End of the name starting at `i`: the first blank, `=`, `>`, `/`, `<`,
/// quote, `?` or `!` (all ASCII, so the result is a character boundary).
fn name_end(b: &[u8], mut i: usize) -> usize {
    while i < b.len()
        && !matches!(
            b[i],
            b' ' | b'\t' | b'\r' | b'\n' | b'=' | b'>' | b'/' | b'<' | b'"' | b'\'' | b'?' | b'!'
        )
    {
        i += 1;
    }
    i
}

fn skip_ws(b: &[u8], mut i: usize) -> usize {
    while i < b.len() && matches!(b[i], b' ' | b'\t' | b'\r' | b'\n') {
        i += 1;
    }
    i
}

/// Index of the first `needle` in `b` at or after `from`.
fn find(b: &[u8], from: usize, needle: &[u8]) -> Option<usize> {
    if from > b.len() {
        return None;
    }
    b[from..]
        .windows(needle.len())
        .position(|w| w == needle)
        .map(|p| from + p)
}

#[cfg(test)]
mod tests;
