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

use proc_macro2::{Delimiter, TokenStream, TokenTree};
use syn::spanned::Spanned;
use syn::visit::Visit;

/// Larger files are not read: [`Unknown::TooLarge`]. Leep's largest Rust
/// file is a quarter of this.
pub const MAX_BYTES: usize = 1 << 20;

/// The highest [`depth_bound`] a file may have. A unit of it costs the
/// parse, walk and drop at most about 41 KB of stack in a debug build
/// (measured: a reference type `&&&…u8`, the deepest per token), so this
/// needs about 82 MB of the [`STACK`]. Leep's own files reach 274.
pub const MAX_DEPTH: usize = 2000;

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
        .map_err(|_| Unknown::DoesNotParse)?
        .join()
        // A panic in the parser is a file it could not read.
        .unwrap_or(Err(Unknown::DoesNotParse))
}

/// The innermost of `items` (as [`find`] orders them) holding `line`.
pub fn holding(items: &[SourceItem], line: usize) -> Option<usize> {
    // Siblings do not overlap, so the last that holds it is the innermost.
    items.iter().rposition(|i| i.start <= line && line <= i.end)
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
    Ok(walk.items)
}

/// An upper bound on how deep the syntax tree of `tokens` nests, and so on
/// how deep the parser, the walk and the drop recurse, read without
/// recursion. Within a group, the tree nests at most one level per token
/// tree of a run (a chain of operators, method calls, `else if`, unary
/// operators, `<` of generics, closures), plus the bound of the deepest
/// group in that run. A run ends where the tree does not nest on: at `;`
/// and `,`, and after a `}` where a new statement or item starts (a word
/// or a literal but `else` and `as`), or after a `]` or `}` at the `#` of
/// an attribute. Leep's own files reach 274.
pub fn depth_bound(tokens: TokenStream) -> usize {
    struct Frame {
        it: proc_macro2::token_stream::IntoIter,
        run: usize,
        best: usize,
        after_brace: bool,
        after_group: bool,
    }
    let frame = |t: TokenStream| Frame {
        it: t.into_iter(),
        run: 0,
        best: 0,
        after_brace: false,
        after_group: false,
    };
    let mut stack = vec![frame(tokens)];
    loop {
        let top = stack.last_mut().expect("the stack holds the file's frame");
        let Some(tt) = top.it.next() else {
            let done = stack.pop().expect("just looked at");
            let depth = done.best + 1;
            match stack.last_mut() {
                Some(up) => up.best = up.best.max(up.run + depth),
                None => return depth,
            }
            continue;
        };
        let ends_run = match &tt {
            TokenTree::Punct(p) => {
                matches!(p.as_char(), ';' | ',') || (top.after_group && p.as_char() == '#')
            }
            TokenTree::Ident(i) => top.after_brace && i != "else" && i != "as",
            TokenTree::Literal(_) => top.after_brace,
            TokenTree::Group(_) => false,
        };
        if ends_run {
            top.run = 0;
        }
        top.run += 1;
        top.best = top.best.max(top.run);
        let delimiter = match &tt {
            TokenTree::Group(g) => Some(g.delimiter()),
            _ => None,
        };
        top.after_brace = delimiter == Some(Delimiter::Brace);
        top.after_group = matches!(delimiter, Some(Delimiter::Brace | Delimiter::Bracket));
        if let TokenTree::Group(g) = tt {
            stack.push(frame(g.stream()));
        }
    }
}

/// Collects items with the path of the items around them.
#[derive(Default)]
struct Walk {
    path: Vec<String>,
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
        self.path.push(part);
        inside(self);
        self.path.pop();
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
        let at = |l| holding(&items, l).map(|i| items[i].name.as_str());
        assert_eq!(at(1), None, "a use line is in no item");
        assert_eq!(
            at(3),
            Some("struct Thing"),
            "a doc comment belongs to its item"
        );
        assert_eq!(at(11), Some("impl Display for Thing > fn fmt > fn inner"));
        assert_eq!(at(12), Some("impl Display for Thing > fn fmt"));
        assert_eq!(at(8), None);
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
        ];
        for src in &cases {
            assert_eq!(
                find("x.rs", src.as_bytes()),
                Err(Unknown::TooDeep),
                "{}",
                &src[..60]
            );
        }
        // Real code with long chains still parses.
        let ok = format!(
            "fn f() {{ let x = a{}; if a {{}}{} let y = 1{}; }}",
            ".b()".repeat(100),
            " else if a {}".repeat(100),
            " + 1".repeat(300)
        );
        assert_eq!(names(&ok), [("fn f".to_string(), 1, 1)]);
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
            "Vec<".repeat(MAX_DEPTH / 3 - 5),
            ">".repeat(MAX_DEPTH / 3 - 5)
        );
        assert!(depth_bound(TokenStream::from_str(&src).unwrap()) <= MAX_DEPTH);
        assert_eq!(names(&src).len(), 1);
    }
}
