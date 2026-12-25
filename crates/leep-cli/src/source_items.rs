//! The items of a source file (functions, impl blocks, modules, types) and
//! the lines each spans, for `leep diff --functions` (ADR 0143). Rust only,
//! read with a parser; every other file, and any file it cannot read
//! safely, is [`Unknown`], never a guess.
//!
//! The files come from other people, so nothing in one can stop leep: a
//! file is refused before the parse when it is too large or nests too
//! deeply for the parse thread's stack ([`MAX_DEPTH`]), and the parse, the
//! walk and the drop of the tree run on that thread.

use std::str::FromStr;

use proc_macro2::{Delimiter, Spacing, TokenStream, TokenTree};
use syn::spanned::Spanned;
use syn::visit::Visit;

/// Larger files are not read: [`Unknown::TooLarge`]. Leep's largest Rust
/// file is a quarter of this.
pub const MAX_BYTES: usize = 1 << 20;

/// The highest [`depth_bound`] a file may have. A unit of it costs the
/// parse, walk and drop at most about 31 KB of stack in a debug build
/// (measured on an 8 MiB stack: a reference type `&&&…u8` is the deepest
/// per unit, generics with commas about 25 KB), so this needs about 62 MB
/// of the [`STACK`]. Leep's own files reach 314.
pub const MAX_DEPTH: usize = 2000;

/// The most bytes the names of one file's items may take. A name holds the
/// names around it (`impl Client > fn run`), so a long outer name inside
/// which many items sit would otherwise grow as their product. Leep's own
/// files need at most 13 KB.
pub const MAX_NAME_BYTES: usize = 8 << 20;

/// The parse thread's stack: reserved, not committed, on every platform.
const STACK: usize = 256 << 20;

/// One item, `name` its path from the outermost (`impl Client > fn run`),
/// lines 1-based and inclusive, doc comments and attributes included.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceItem {
    pub name: String,
    pub kind: &'static str,
    pub start: usize,
    pub end: usize,
}

/// Why a file's items are not known.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unknown {
    /// No finder for the file's language.
    Language,
    /// Not UTF-8 text without NUL bytes.
    Binary,
    TooLarge,
    TooDeep,
    DoesNotParse,
    /// The parse thread could not be started (address space or threads
    /// exhausted): nothing about the file.
    NoThread,
    /// The items' names, each holding the names around it, would pass
    /// [`MAX_NAME_BYTES`].
    NamesTooLong,
    /// A symbolic link: its content is a path, not source.
    Symlink,
}

impl Unknown {
    /// The reason as `--functions` prints it after `unknown`.
    pub fn reason(self) -> &'static str {
        match self {
            Unknown::Language => "no finder for this kind of file",
            Unknown::Binary => "binary",
            Unknown::TooLarge => "too large",
            Unknown::TooDeep => "too deeply nested",
            Unknown::DoesNotParse => "does not parse",
            Unknown::NoThread => "no thread to read it",
            Unknown::NamesTooLong => "names too long",
            Unknown::Symlink => "a symlink",
        }
    }
}

/// Whether `path` is a file this module reads.
pub fn known_language(path: &str) -> bool {
    path.ends_with(".rs")
}

/// The items of `content`, the file at `path`, in source order (an item
/// before the items inside it).
pub fn find(path: &str, content: &[u8]) -> Result<Vec<SourceItem>, Unknown> {
    if !known_language(path) {
        return Err(Unknown::Language);
    }
    if content.len() > MAX_BYTES {
        return Err(Unknown::TooLarge);
    }
    if content.contains(&0) {
        return Err(Unknown::Binary);
    }
    let text = std::str::from_utf8(content).map_err(|_| Unknown::Binary)?;
    let src = without_shebang(text);
    std::thread::Builder::new()
        .name("leep-items".into())
        .stack_size(STACK)
        .spawn(move || rust(&src))
        .map_err(|_| Unknown::NoThread)?
        .join()
        // A panic in the parser is a file it could not read.
        .unwrap_or(Err(Unknown::DoesNotParse))
}

/// Which of a file's items holds each line: built once, so a file of many
/// items and a change of many lines cost one pass over both.
pub struct Holding(Vec<Option<usize>>);

impl Holding {
    /// For `items` as [`find`] orders them: an item before the items
    /// inside it, and siblings in source order.
    pub fn new(items: &[SourceItem]) -> Holding {
        let last = items.iter().map(|i| i.end).max().unwrap_or(0);
        let mut by_line = vec![None; last + 1];
        // The items open at a line, innermost last. One that ended stays
        // under a later one until that one ends too; only the top is read.
        let mut open: Vec<usize> = Vec::new();
        let mut next = 0;
        for (line, slot) in by_line.iter_mut().enumerate().skip(1) {
            while open.last().is_some_and(|&i| items[i].end < line) {
                open.pop();
            }
            while next < items.len() && items[next].start <= line {
                open.push(next);
                next += 1;
            }
            *slot = open.last().copied();
        }
        Holding(by_line)
    }

    /// The innermost item holding `line`, an index into the items.
    pub fn at(&self, line: usize) -> Option<usize> {
        self.0.get(line).copied().flatten()
    }
}

/// `text` without a byte order mark, and with a `#!` first line (not an
/// inner attribute) blanked, so lines keep their numbers.
fn without_shebang(text: &str) -> String {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    if text.starts_with("#!") && !text[2..].trim_start().starts_with('[') {
        let end = text.find('\n').unwrap_or(text.len());
        return text[end..].to_string();
    }
    text.to_string()
}

fn rust(src: &str) -> Result<Vec<SourceItem>, Unknown> {
    // proc-macro2's lexer and its drop of a token stream do not recurse.
    let tokens = TokenStream::from_str(src).map_err(|_| Unknown::DoesNotParse)?;
    if depth_bound(tokens.clone()) > MAX_DEPTH {
        return Err(Unknown::TooDeep);
    }
    let file: syn::File = syn::parse2(tokens).map_err(|_| Unknown::DoesNotParse)?;
    let mut walk = Walk::default();
    walk.visit_file(&file);
    match walk.too_long {
        true => Err(Unknown::NamesTooLong),
        false => Ok(walk.items),
    }
}

/// An upper bound on how deep the syntax tree of `tokens` nests, and so on
/// how deep the parser, the walk and the drop recurse, read without
/// recursion. Within a group, the tree nests at most one level per token
/// tree of a run (a chain of operators, method calls, `else if`, unary
/// operators, closures), plus the bound of the deepest group in that run.
/// A run ends where a statement, an item or a match arm's pattern ends: at
/// `;` and `=>`, and after a `}` where a new one starts (a word or a
/// literal but `else` and `as`). A comma ends it too, but not inside
/// generics or closure parameters, which are not groups: a comma ends a
/// run only where no `<` is open (`<` less `>`, not counting `->`) and no
/// `|` came since the statement began, as where a closure's parameters end
/// cannot be told safely (`x | |a, b| …`). What `<` and `|` open is also
/// counted from the statement's start and added, `<` twice. An attribute
/// neither counts nor ends a run: the parser reads attributes in a loop,
/// and its bracket's depth is added like any group's, so `} #[x] fn` is
/// still a new item at `fn`. A long list of comparisons may count as too
/// deep, which is safe. Leep's own files reach 314.
pub fn depth_bound(tokens: TokenStream) -> usize {
    struct Frame {
        it: proc_macro2::token_stream::IntoIter,
        run: usize,
        /// What `<` and `|` opened since the statement began.
        open: usize,
        /// Generics open now, and `|` since the statement began.
        angle: usize,
        pipes: usize,
        best: usize,
        after_brace: bool,
        /// Inside an attribute: after its `#` (1) or `#!` (2).
        attr: u8,
        /// The last token: a `-` or `=` joined to the next one.
        joined: Option<char>,
    }
    let frame = |t: TokenStream| Frame {
        it: t.into_iter(),
        run: 0,
        open: 0,
        angle: 0,
        pipes: 0,
        best: 0,
        after_brace: false,
        attr: 0,
        joined: None,
    };
    let mut stack = vec![frame(tokens)];
    loop {
        let top = stack.last_mut().expect("the stack holds the file's frame");
        let Some(tt) = top.it.next() else {
            let done = stack.pop().expect("just looked at");
            let depth = done.best + 1;
            match stack.last_mut() {
                Some(up) => up.best = up.best.max(up.run + up.open + depth),
                None => return depth,
            }
            continue;
        };
        let punct = match &tt {
            TokenTree::Punct(p) => Some(p.as_char()),
            _ => None,
        };
        let joined = top.joined.take();
        // An attribute (`#`, an optional `!`, its bracket) neither counts
        // nor ends a run, and what came before it holds after it.
        let in_attribute = match &tt {
            TokenTree::Punct(p) if p.as_char() == '#' => Some(1),
            TokenTree::Punct(p) if p.as_char() == '!' && top.attr == 1 => Some(2),
            TokenTree::Group(g) if g.delimiter() == Delimiter::Bracket && top.attr != 0 => Some(0),
            _ => None,
        };
        top.attr = in_attribute.unwrap_or(0);
        if in_attribute.is_some() {
            if let TokenTree::Group(g) = tt {
                stack.push(frame(g.stream()));
            }
            continue;
        }
        if let TokenTree::Punct(p) = &tt {
            if matches!(p.as_char(), '-' | '=') && p.spacing() == Spacing::Joint {
                top.joined = Some(p.as_char());
            }
        }
        let ends_statement = match &tt {
            TokenTree::Punct(_) => {
                punct == Some(';') || (punct == Some('>') && joined == Some('='))
            }
            TokenTree::Ident(i) => top.after_brace && i != "else" && i != "as",
            TokenTree::Literal(_) => top.after_brace,
            TokenTree::Group(_) => false,
        };
        if ends_statement {
            top.open = 0;
            top.angle = 0;
            top.pipes = 0;
        }
        let comma = punct == Some(',') && top.angle == 0 && top.pipes == 0;
        if ends_statement || comma {
            top.run = 0;
        }
        top.run += 1;
        match punct {
            // A level of generics costs about twice a unit of stack.
            Some('<') => {
                top.open += 2;
                top.angle += 1;
            }
            Some('>') if joined != Some('-') && !ends_statement => {
                top.angle = top.angle.saturating_sub(1)
            }
            Some('|') => {
                top.open += 1;
                top.pipes += 1;
            }
            _ => {}
        }
        top.best = top.best.max(top.run + top.open);
        let delimiter = match &tt {
            TokenTree::Group(g) => Some(g.delimiter()),
            _ => None,
        };
        top.after_brace = delimiter == Some(Delimiter::Brace);
        if let TokenTree::Group(g) = tt {
            stack.push(frame(g.stream()));
        }
    }
}

/// Collects items with the path of the items around them.
#[derive(Default)]
struct Walk {
    path: Vec<String>,
    /// The bytes of `path` joined with ` > `.
    path_bytes: usize,
    /// The bytes of the names made so far, and whether the next would
    /// have passed [`MAX_NAME_BYTES`]: then the walk makes no more.
    name_bytes: usize,
    too_long: bool,
    items: Vec<SourceItem>,
}

impl Walk {
    fn item(
        &mut self,
        kind: &'static str,
        name: String,
        span: proc_macro2::Span,
        inside: impl FnOnce(&mut Self),
    ) {
        // The size is known before the name is built, so a file cannot
        // make leep build more than the limit.
        let part_bytes = kind.len() + 1 + name.len();
        let joined = match self.path.is_empty() {
            true => part_bytes,
            false => self.path_bytes + 3 + part_bytes,
        };
        if self.too_long || self.name_bytes + joined > MAX_NAME_BYTES {
            self.too_long = true;
            return;
        }
        self.name_bytes += joined;
        let part = format!("{kind} {name}");
        let full = match self.path.is_empty() {
            true => part.clone(),
            false => format!("{} > {part}", self.path.join(" > ")),
        };
        self.items.push(SourceItem {
            name: full,
            kind,
            start: span.start().line,
            end: span.end().line,
        });
        let outer = std::mem::replace(&mut self.path_bytes, joined);
        self.path.push(part);
        inside(self);
        self.path.pop();
        self.path_bytes = outer;
    }
}

/// A type as an impl names it: the last segment of a path, its generics
/// left out (two impls of `Foo<A>` and `Foo<B>` share a name and are
/// listed apart, ADR 0143); `_` for a type that is not a path.
fn type_name(t: &syn::Type) -> String {
    match t {
        syn::Type::Path(p) => p
            .path
            .segments
            .last()
            .map_or_else(|| "_".to_string(), |s| s.ident.to_string()),
        syn::Type::Reference(r) => format!("&{}", type_name(&r.elem)),
        syn::Type::Paren(p) => type_name(&p.elem),
        syn::Type::Group(g) => type_name(&g.elem),
        _ => "_".to_string(),
    }
}

fn macro_name(m: &syn::Macro) -> String {
    m.path
        .segments
        .last()
        .map_or_else(|| "_".to_string(), |s| format!("{}!", s.ident))
}

impl<'a> Visit<'a> for Walk {
    fn visit_item_fn(&mut self, i: &'a syn::ItemFn) {
        self.item("fn", i.sig.ident.to_string(), i.span(), |w| {
            syn::visit::visit_item_fn(w, i)
        });
    }
    fn visit_impl_item_fn(&mut self, i: &'a syn::ImplItemFn) {
        self.item("fn", i.sig.ident.to_string(), i.span(), |w| {
            syn::visit::visit_impl_item_fn(w, i)
        });
    }
    fn visit_trait_item_fn(&mut self, i: &'a syn::TraitItemFn) {
        self.item("fn", i.sig.ident.to_string(), i.span(), |w| {
            syn::visit::visit_trait_item_fn(w, i)
        });
    }
    fn visit_item_impl(&mut self, i: &'a syn::ItemImpl) {
        let name = match &i.trait_ {
            Some((_, t, _)) => format!(
                "{} for {}",
                t.segments
                    .last()
                    .map_or_else(|| "_".to_string(), |s| s.ident.to_string()),
                type_name(&i.self_ty)
            ),
            None => type_name(&i.self_ty),
        };
        self.item("impl", name, i.span(), |w| {
            syn::visit::visit_item_impl(w, i)
        });
    }
    fn visit_item_trait(&mut self, i: &'a syn::ItemTrait) {
        self.item("trait", i.ident.to_string(), i.span(), |w| {
            syn::visit::visit_item_trait(w, i)
        });
    }
    fn visit_item_mod(&mut self, i: &'a syn::ItemMod) {
        self.item("mod", i.ident.to_string(), i.span(), |w| {
            syn::visit::visit_item_mod(w, i)
        });
    }
    fn visit_item_struct(&mut self, i: &'a syn::ItemStruct) {
        self.item("struct", i.ident.to_string(), i.span(), |w| {
            syn::visit::visit_item_struct(w, i)
        });
    }
    fn visit_item_enum(&mut self, i: &'a syn::ItemEnum) {
        self.item("enum", i.ident.to_string(), i.span(), |w| {
            syn::visit::visit_item_enum(w, i)
        });
    }
    fn visit_item_union(&mut self, i: &'a syn::ItemUnion) {
        self.item("union", i.ident.to_string(), i.span(), |w| {
            syn::visit::visit_item_union(w, i)
        });
    }
    fn visit_item_const(&mut self, i: &'a syn::ItemConst) {
        self.item("const", i.ident.to_string(), i.span(), |w| {
            syn::visit::visit_item_const(w, i)
        });
    }
    fn visit_impl_item_const(&mut self, i: &'a syn::ImplItemConst) {
        self.item("const", i.ident.to_string(), i.span(), |w| {
            syn::visit::visit_impl_item_const(w, i)
        });
    }
    fn visit_trait_item_const(&mut self, i: &'a syn::TraitItemConst) {
        self.item("const", i.ident.to_string(), i.span(), |w| {
            syn::visit::visit_trait_item_const(w, i)
        });
    }
    fn visit_item_static(&mut self, i: &'a syn::ItemStatic) {
        self.item("static", i.ident.to_string(), i.span(), |w| {
            syn::visit::visit_item_static(w, i)
        });
    }
    fn visit_item_type(&mut self, i: &'a syn::ItemType) {
        self.item("type", i.ident.to_string(), i.span(), |w| {
            syn::visit::visit_item_type(w, i)
        });
    }
    fn visit_impl_item_type(&mut self, i: &'a syn::ImplItemType) {
        self.item("type", i.ident.to_string(), i.span(), |w| {
            syn::visit::visit_impl_item_type(w, i)
        });
    }
    fn visit_trait_item_type(&mut self, i: &'a syn::TraitItemType) {
        self.item("type", i.ident.to_string(), i.span(), |w| {
            syn::visit::visit_trait_item_type(w, i)
        });
    }
    fn visit_foreign_item_fn(&mut self, i: &'a syn::ForeignItemFn) {
        self.item("fn", i.sig.ident.to_string(), i.span(), |w| {
            syn::visit::visit_foreign_item_fn(w, i)
        });
    }
    fn visit_foreign_item_static(&mut self, i: &'a syn::ForeignItemStatic) {
        self.item("static", i.ident.to_string(), i.span(), |w| {
            syn::visit::visit_foreign_item_static(w, i)
        });
    }
    fn visit_foreign_item_type(&mut self, i: &'a syn::ForeignItemType) {
        self.item("type", i.ident.to_string(), i.span(), |w| {
            syn::visit::visit_foreign_item_type(w, i)
        });
    }
    fn visit_item_macro(&mut self, i: &'a syn::ItemMacro) {
        // `macro_rules! name` names its macro; another call at item level
        // is named by the macro it calls.
        let name = match &i.ident {
            Some(id) => id.to_string(),
            None => macro_name(&i.mac),
        };
        self.item("macro", name, i.span(), |w| {
            syn::visit::visit_item_macro(w, i)
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(src: &str) -> Vec<(String, usize, usize)> {
        find("x.rs", src.as_bytes())
            .unwrap()
            .into_iter()
            .map(|i| (i.name, i.start, i.end))
            .collect()
    }

    #[test]
    fn items_nest_with_their_docs_and_attributes() {
        let src = "\
use std::fmt;

/// A thing.
#[derive(Debug)]
struct Thing {
    a: u8,
}

impl fmt::Display for Thing {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        fn inner() {}
        write!(f, \"t\")
    }
}

impl<T> Wrap<T> {}

#[cfg(test)]
mod tests {
    #[test]
    fn one() {}
}
";
        assert_eq!(
            names(src),
            [
                ("struct Thing".to_string(), 3, 7),
                ("impl Display for Thing".into(), 9, 14),
                ("impl Display for Thing > fn fmt".into(), 10, 13),
                ("impl Display for Thing > fn fmt > fn inner".into(), 11, 11),
                ("impl Wrap".into(), 16, 16),
                ("mod tests".into(), 18, 22),
                ("mod tests > fn one".into(), 20, 21),
            ]
        );
        let items = find("x.rs", src.as_bytes()).unwrap();
        let holding = Holding::new(&items);
        let at = |l| holding.at(l).map(|i| items[i].name.as_str());
        assert_eq!(at(1), None, "a use line is in no item");
        assert_eq!(
            at(3),
            Some("struct Thing"),
            "a doc comment belongs to its item"
        );
        assert_eq!(at(11), Some("impl Display for Thing > fn fmt > fn inner"));
        assert_eq!(at(12), Some("impl Display for Thing > fn fmt"));
        assert_eq!(at(8), None);
        assert_eq!(at(1000), None, "past the last item");
    }

    /// The table answers as a scan for the last item holding the line,
    /// also where items share a line.
    #[test]
    fn the_line_table_holds_the_innermost_item() {
        let src = "mod a {\n    fn b() {} fn c() {\n    }\n    fn d() {}\n}\nfn e() {} fn f() {}\n";
        let items = find("x.rs", src.as_bytes()).unwrap();
        let holding = Holding::new(&items);
        for line in 0..10 {
            let scan = items.iter().rposition(|i| i.start <= line && line <= i.end);
            assert_eq!(holding.at(line), scan, "line {line}");
        }
    }

    #[test]
    fn items_in_an_extern_block_are_items() {
        let src = "extern \"C\" {\n    fn strlen(s: *const u8) -> usize;\n    static ERRNO: i32;\n    type Opaque;\n}\n";
        assert_eq!(
            names(src),
            [
                ("fn strlen".to_string(), 2, 2),
                ("static ERRNO".into(), 3, 3),
                ("type Opaque".into(), 4, 4),
            ]
        );
    }

    #[test]
    fn two_items_of_one_path_are_both_listed() {
        let src = "#[cfg(unix)]\nfn f() {}\n#[cfg(not(unix))]\nfn f() {}\nimpl A<u8> {}\nimpl A<u16> {}\n";
        assert_eq!(
            names(src),
            [
                ("fn f".to_string(), 1, 2),
                ("fn f".into(), 3, 4),
                ("impl A".into(), 5, 5),
                ("impl A".into(), 6, 6),
            ]
        );
    }

    #[test]
    fn macros_shebangs_and_bad_files() {
        let src = "#!/usr/bin/env run\nmacro_rules! m { () => {} }\nthread_local! { static X: u8 = 1; }\nm!();\n";
        assert_eq!(
            names(src),
            [
                ("macro m".to_string(), 2, 2),
                ("macro thread_local!".into(), 3, 3),
                ("macro m!".into(), 4, 4),
            ]
        );
        assert_eq!(find("x.md", b"fn f() {}"), Err(Unknown::Language));
        assert_eq!(find("x.rs", b"fn f( {"), Err(Unknown::DoesNotParse));
        assert_eq!(find("x.rs", b"fn f() { \0 }"), Err(Unknown::Binary));
        assert_eq!(find("x.rs", &[0xff, 0xfe]), Err(Unknown::Binary));
        let big = "// x\n".repeat(MAX_BYTES / 5 + 1);
        assert_eq!(find("x.rs", big.as_bytes()), Err(Unknown::TooLarge));
    }

    /// Files built to nest deeply end as too deeply nested, never as a
    /// crash: in brackets, and in chains that nest in the tree but not in
    /// brackets. Each would overflow an 8 MB stack if parsed.
    #[test]
    fn hostile_nesting_is_refused_not_parsed() {
        let n = 5000;
        let cases = [
            format!("fn f() {{ let x = {}1{}; }}", "(".repeat(n), ")".repeat(n)),
            format!("fn f() {}{}", "{".repeat(n), "}".repeat(n)),
            format!("{}{}", "mod m {".repeat(n), "}".repeat(n)),
            format!("fn f() {{ let x = 1{}; }}", " + 1".repeat(n)),
            format!("fn f() {{ let x = a{}; }}", ".b()".repeat(n)),
            format!("fn f() {{ if a {{}}{} }}", " else if a {}".repeat(n)),
            format!("fn f() {{ let x = {}a; }}", "!".repeat(n)),
            format!("fn f() {{ {}1; }}", "a = ".repeat(n)),
            format!("fn f() {{ {}1; }}", "return ".repeat(n)),
            format!("fn f() {{ let x = {}1; }}", "|a| ".repeat(n)),
            format!("type T = {}u8{};", "Vec<".repeat(n), ">".repeat(n)),
            format!("type T = {}u8;", "&".repeat(n)),
            // `<` and `|` open what a comma does not close.
            format!("fn f() {{ {}0; }}", "|a,b|".repeat(n)),
            format!("type T = {}u8{};", "A<u8,".repeat(n), ",u8>".repeat(n)),
            format!(
                "fn f() {{ let x = {}0; }}",
                "|a, #[c] b: A<u8, u8>| ".repeat(n)
            ),
        ];
        // Attributes in a row once hid the nesting around them.
        let attributes = [
            "|a,b|#[a]#[b]",
            "return #[a]#[b]",
            "a=#[a]#[b]",
            "|#[a]#[b] c| ",
            "-#[a]#[b]",
            "&#[a]#[b]",
        ];
        let cases = cases.into_iter().chain(
            attributes
                .iter()
                .map(|a| format!("fn f() {{ let z = {}x; }}", a.repeat(60_000))),
        );
        for src in cases {
            assert_eq!(
                find("x.rs", src.as_bytes()),
                Err(Unknown::TooDeep),
                "{}",
                &src[..60]
            );
        }
        // Long module docs (`//!`, attributes in a row) are not nesting.
        let docs = format!(
            "{}fn f() {{}}\n",
            "//! A line of the module's doc.\n".repeat(5000)
        );
        assert!(depth_bound(TokenStream::from_str(&docs).unwrap()) < 10);
        // Real code with long chains still parses.
        let ok = format!(
            "fn f() {{ let x = a{}; if a {{}}{} let y = 1{}; }}",
            ".b()".repeat(100),
            " else if a {}".repeat(100),
            " + 1".repeat(300)
        );
        assert_eq!(names(&ok), [("fn f".to_string(), 1, 1)]);
    }

    /// A long outer name with many items inside it, and many items deep
    /// in nested modules: the names would hold the outer names once per
    /// item, so past [`MAX_NAME_BYTES`] the file is refused before they
    /// are built.
    #[test]
    fn names_that_repeat_their_outer_names_are_bounded() {
        let wide = format!(
            "mod {} {{ {} }}",
            "m".repeat(100_000),
            "fn a(){}\n".repeat(5000)
        );
        let deep = format!(
            "{}{}{}",
            "mod m {".repeat(450),
            "fn a(){}\n".repeat(5000),
            "}".repeat(450)
        );
        for src in [&wide, &deep] {
            let started = std::time::Instant::now();
            assert_eq!(find("x.rs", src.as_bytes()), Err(Unknown::NamesTooLong));
            assert!(started.elapsed() < std::time::Duration::from_secs(10));
        }
        // Under the limit, the same shapes are read.
        let fewer = format!("mod {} {{ fn a(){{}} }}", "m".repeat(100_000));
        assert_eq!(find("x.rs", fewer.as_bytes()).unwrap().len(), 2);
    }

    /// Just under the limit, the deepest shape per token parses on the
    /// parse thread without overflowing it.
    #[test]
    fn the_deepest_shape_under_the_limit_parses() {
        let src = format!("type T = {}u8;", "&".repeat(MAX_DEPTH - 10));
        assert!(depth_bound(TokenStream::from_str(&src).unwrap()) <= MAX_DEPTH);
        assert_eq!(names(&src).len(), 1);
        let src = format!(
            "type T = {}u8{};",
            "Vec<".repeat(MAX_DEPTH / 5 - 5),
            ">".repeat(MAX_DEPTH / 5 - 5)
        );
        assert!(depth_bound(TokenStream::from_str(&src).unwrap()) <= MAX_DEPTH);
        assert_eq!(names(&src).len(), 1);
    }

    /// A fixed sequence of numbers for the generated files.
    struct Rng(u64);

    impl Rng {
        fn pick(&mut self, n: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 % n as u64) as usize
        }
    }

    /// An expression nesting `d` levels down one random branch, built of
    /// the pieces that nest: groups, operators, calls, closures (with
    /// commas), generics, blocks with attributes and items in them.
    fn expr(r: &mut Rng, d: usize) -> String {
        if d == 0 {
            return ["a", "1", "x.y", "f()"][r.pick(4)].to_string();
        }
        // `a`, used by every form, goes deep; the others stay shallow.
        let a = expr(r, d - 1);
        let mut shallow = || {
            let d = r.pick(2).min(d - 1);
            expr(r, d)
        };
        let (b, e) = (shallow(), shallow());
        let t = ty(r, d - 1);
        match r.pick(20) {
            0 => format!("({a})"),
            1 => format!("[{a}, {b}]"),
            2 => format!("{{ ({a}) }}"),
            3 => format!("{a} + {b}"),
            4 => format!("{a}.m({b}, {e})"),
            5 => format!("!{a}"),
            6 => format!("|p, q| {a}"),
            7 => format!("|p: {t}, #[c] q| {a}"),
            8 => format!("if ({a}) {{ ({b}) }} else if q {{ ({e}) }} else {{ 1 }}"),
            9 => format!("f::<{t}, u8>({a}, {b})"),
            10 => format!("S {{ a: {a}, b: {b} }}"),
            11 => format!("match ({a}) {{ _ => {b}, _ => {e} }}"),
            12 => format!("({a} as {t})"),
            13 => format!("&{a}"),
            14 => format!("{a}?"),
            15 => format!("(p < {a})"),
            16 => format!("{{ #[c] let x: {t} = {a}; ({b}) }}"),
            17 => format!("{{ #[c] fn g<T: A<{t}>, U>(p: T) -> u8 {{ ({a}) }} ({b}) }}"),
            18 => format!("(return {a})"),
            _ => format!("x[{a}]"),
        }
    }

    fn ty(r: &mut Rng, d: usize) -> String {
        if d == 0 || r.pick(3) == 0 {
            return "u8".to_string();
        }
        let a = ty(r, d - 1);
        match r.pick(9) {
            0 => format!("Vec<{a}, u8>"),
            1 => format!("&{a}"),
            2 => format!("({a}, u8)"),
            3 => format!("[{a}; 1]"),
            4 => format!("fn({a}, u8) -> u8"),
            5 => format!("A<u8, B = {a}>"),
            6 => format!("(dyn Fn({a}) -> u8)"),
            7 => format!("<{a} as A<u8>>::B"),
            _ => format!("(impl A<{a}> + B)"),
        }
    }

    /// How deep the tree nests, counted at the nodes that recurse.
    #[derive(Default)]
    struct Depth {
        now: usize,
        max: usize,
    }

    macro_rules! count_depth {
        ($($f:ident: $t:ty),* $(,)?) => {
            impl<'a> Visit<'a> for Depth {
                $(fn $f(&mut self, n: &'a $t) {
                    self.now += 1;
                    self.max = self.max.max(self.now);
                    syn::visit::$f(self, n);
                    self.now -= 1;
                })*
            }
        };
    }

    count_depth!(
        visit_expr: syn::Expr,
        visit_type: syn::Type,
        visit_pat: syn::Pat,
        visit_stmt: syn::Stmt,
        visit_item: syn::Item,
        visit_block: syn::Block,
        visit_generic_argument: syn::GenericArgument,
        visit_generic_param: syn::GenericParam,
        visit_type_param_bound: syn::TypeParamBound,
        visit_path_segment: syn::PathSegment,
        visit_attribute: syn::Attribute,
        visit_arm: syn::Arm,
        visit_field_value: syn::FieldValue,
        visit_signature: syn::Signature,
    );

    /// Generated files mixing every piece that nests, with and without
    /// commas, attributes and braces between them: the tree never nests
    /// deeper than the bound (about half of it at most), so no shape
    /// escapes it.
    #[test]
    fn the_bound_follows_the_depth_of_generated_trees() {
        // The generator, the parse and the walk all recurse: give them the
        // parse thread's stack, not the test's.
        std::thread::Builder::new()
            .stack_size(STACK)
            .spawn(generated_trees)
            .unwrap()
            .join()
            .unwrap();
    }

    fn generated_trees() {
        let mut r = Rng(0x9e37_79b9_7f4a_7c15);
        let mut worst = 0.0f64;
        for _ in 0..400 {
            let d = 1 + r.pick(60);
            let (t, e, e2) = (ty(&mut r, d), expr(&mut r, d), expr(&mut r, d / 2));
            let src = format!(
                "#[c]\nfn f<T: B<{t}>>(p: {t}) -> u8 {{ let x: {t} = {e}; ({e2}); }}\n\
                 #[cfg(x)]\nstruct S {{ a: {t} }}\ntype T = {t};\n"
            );
            let tokens = TokenStream::from_str(&src).unwrap();
            let bound = depth_bound(tokens.clone());
            let file: syn::File = syn::parse2(tokens).unwrap_or_else(|e| panic!("{e}: {src}"));
            let mut depth = Depth::default();
            depth.visit_file(&file);
            worst = worst.max(depth.max as f64 / bound as f64);
            if std::env::var_os("LEEP_TEST_SHOW_RATIO").is_some() {
                eprintln!("depth {} bound {bound} ratio {worst:.2}", depth.max);
            }
            assert!(
                depth.max <= bound,
                "depth {} bound {bound}: {src}",
                depth.max
            );
        }
        // The two shapes the commas once hid grow with their length.
        for n in [10, 100] {
            for src in [
                format!("fn f() {{ {}0; }}", "|a,b|".repeat(n)),
                format!("type T = {}u8{};", "A<u8,".repeat(n), ",u8>".repeat(n)),
            ] {
                let bound = depth_bound(TokenStream::from_str(&src).unwrap());
                assert!(bound >= n, "{bound} for {n}");
            }
        }
        assert!(worst > 0.0);
    }

    /// Pieces of Rust that open, join or close what nests: punctuation,
    /// a name, a literal, attributes, closures, generics, groups, and the
    /// keywords that start or join expressions, types and patterns.
    const PIECES: &[&str] = &[
        "+", "-", "*", "!", "&", "&&", "=", ".", ",", ";", ":", "::", "?", "..", "->", "=>", "<",
        "|", "'a", "a", "1", "#[a]", "#![a]", "|a|", "|a, b|", "A<", ">", "{}", "S{}", "()", "[0]",
        "return", "break", "move", "if", "else", "match", "for", "in", "while", "let", "as", "dyn",
        "impl", "fn", "unsafe", "where", "mut", "const", "async", "await",
    ];

    /// The shape `open` repeated `n` times, then `close` as often, in an
    /// expression, a type and a pattern.
    fn shape_files(open: &str, close: &str, n: usize) -> [String; 3] {
        let body = format!("{}{}", open.repeat(n), close.repeat(n));
        [
            format!("fn f() {{ let z = {body} x; }}"),
            format!("type T = {body} u8;"),
            format!("fn f() {{ let {body} x = 1; }}"),
        ]
    }

    /// The bound and the tree's depth, where the file parses.
    fn bound_and_depth(src: &str) -> Option<(usize, usize)> {
        let tokens = TokenStream::from_str(src).ok()?;
        let bound = depth_bound(tokens.clone());
        let file: syn::File = syn::parse2(tokens).ok()?;
        let mut depth = Depth::default();
        depth.visit_file(&file);
        Some((bound, depth.max))
    }

    /// Random shapes from [`PIECES`], not only the ones someone thought
    /// of: wherever a shape parses at 20 and 60 repeats and the tree grows
    /// with them, the bound holds the depth at both. Returns how many
    /// files grew, and the shapes the bound missed.
    fn search_shapes(seed: u64, shapes: usize) -> (usize, Vec<String>) {
        let mut r = Rng(seed);
        let (mut grew, mut missed) = (0, Vec::new());
        for _ in 0..shapes {
            let open: String = (0..1 + r.pick(6))
                .map(|_| format!("{} ", PIECES[r.pick(PIECES.len())]))
                .collect();
            let close = match r.pick(2) {
                0 => String::new(),
                _ => format!("{} ", PIECES[r.pick(PIECES.len())]),
            };
            let small = shape_files(&open, &close, 20);
            let large = shape_files(&open, &close, 60);
            for (s, l) in small.iter().zip(&large) {
                let (Some((bs, ds)), Some((bl, dl))) = (bound_and_depth(s), bound_and_depth(l))
                else {
                    continue;
                };
                if dl <= ds {
                    continue;
                }
                grew += 1;
                if bs < ds || bl < dl {
                    missed.push(format!(
                        "{open:?} {close:?}: depth {ds}/{dl} bound {bs}/{bl}"
                    ));
                }
            }
        }
        (grew, missed)
    }

    /// A few seconds of the search; `LEEP_TEST_NEST_SHAPES` runs more.
    #[test]
    fn random_shapes_stay_within_the_bound() {
        let shapes = std::env::var("LEEP_TEST_NEST_SHAPES")
            .ok()
            .and_then(|n| n.parse().ok())
            .unwrap_or(1500);
        let (grew, missed) = std::thread::Builder::new()
            .stack_size(STACK)
            .spawn(move || search_shapes(0x2545_f491_4f6c_dd1d, shapes))
            .unwrap()
            .join()
            .unwrap();
        if std::env::var_os("LEEP_TEST_SHOW_RATIO").is_some() {
            eprintln!(
                "{shapes} shapes, {grew} files grew, {} missed",
                missed.len()
            );
        }
        assert!(grew > 0);
        assert!(missed.is_empty(), "{}", missed.join("\n"));
    }
}
