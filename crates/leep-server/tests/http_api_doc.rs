//! `docs/HTTP-API.md` is made from the doc comments of `leep_core::api`, and
//! its tables are checked against the routes and codes in the source.
//!
//! `LEEP_WRITE_DOCS=1 cargo test -p leep-server --test http_api_doc` writes it.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};

const HEADER: &str = "# HTTP API reference

<!-- Made from the doc comments in crates/leep-core/src/api.rs. Change those,
     then run: LEEP_WRITE_DOCS=1 cargo test -p leep-server --test http_api_doc -->

Every endpoint the server has under `/v1`, then the JSON types it takes and
answers. [FORMATS.md](FORMATS.md) says how the API may change (it only grows),
[DEPLOY.md](DEPLOY.md) how tokens and limits are set up.

";

const TYPES: &str = "## Types

As the server declares them, in Rust. A struct is a JSON object with these
fields and an enum one of its variants, as the `serde` lines say. `Vec` and
`BTreeSet` are arrays, `BTreeMap` an object, `Hash`, `ChangesetId` and
`RepoPath` strings. `Option` may be `null`; a field with `default` may be left
out, and one with `skip_serializing_if` is left out of answers when empty. A
client ignores fields it does not know.

";

fn crates_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..")
}

/// The source without its unit tests, with one line ending.
fn source(path: &Path) -> String {
    let mut text = std::fs::read_to_string(path).unwrap().replace("\r\n", "\n");
    while let Some(at) = text.find("\n#[cfg(test)]\nmod ") {
        let module = &text[at + 1..];
        // `mod tests;` ends on its line, `mod tests {` with rustfmt's `}`.
        let head = module.match_indices('\n').nth(1).map(|(i, _)| i);
        let len = match head {
            Some(end) if module[..end].ends_with('{') => module.find("\n}\n").map(|i| i + 2),
            end => end,
        };
        text.replace_range(at + 1..at + 1 + len.unwrap_or(module.len()), "");
    }
    text
}

fn rust_files(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            out.extend(rust_files(&path));
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
    out.sort();
    out
}

fn words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .filter(|w| !w.is_empty())
}

/// One public type that goes over the wire: its doc comment and its
/// declaration, which rustfmt ends with a line that is only `}`.
struct Type {
    doc: String,
    code: String,
}

/// The serializable types of `leep-core`, by name; `api`'s own first.
fn types() -> BTreeMap<String, Type> {
    let src = crates_dir().join("leep-core/src");
    let mut files = rust_files(&src);
    files.sort_by_key(|f| !f.ends_with("api.rs"));
    let mut out = BTreeMap::new();
    for file in files {
        let text = source(&file);
        let lines: Vec<&str> = text.lines().collect();
        for (at, line) in lines.iter().enumerate() {
            let Some(rest) = ["pub struct ", "pub enum "]
                .iter()
                .find_map(|k| line.strip_prefix(k))
            else {
                continue;
            };
            let name = words(rest).next().unwrap().to_string();
            let mut start = at;
            while start > 0 && !lines[start - 1].is_empty() && lines[start - 1] != "}" {
                start -= 1;
            }
            let above = &lines[start..at];
            if !above.iter().any(|l| l.contains("Deserialize")) {
                continue;
            }
            let doc = above
                .iter()
                .filter_map(|l| l.strip_prefix("///"))
                .map(|l| format!("{}\n", l.strip_prefix(' ').unwrap_or(l)))
                .collect();
            let mut code: Vec<&str> = above
                .iter()
                .filter(|l| l.starts_with("#[serde"))
                .copied()
                .collect();
            let end = if line.ends_with('{') {
                at + lines[at..].iter().position(|l| *l == "}").unwrap()
            } else {
                at
            };
            code.extend(&lines[at..=end]);
            out.entry(name).or_insert(Type {
                doc,
                code: code.join("\n"),
            });
        }
    }
    out
}

/// `text` with rustdoc's links as Markdown's: to the type below when it is
/// there, else only the name.
fn links(text: &str, shown: &BTreeSet<String>) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(at) = rest.find("[`") {
        out.push_str(&rest[..at]);
        rest = &rest[at + 2..];
        let Some(end) = rest.find("`]") else {
            out.push_str("[`");
            continue;
        };
        let name = rest[..end].rsplit("::").next().unwrap();
        rest = &rest[end + 2..];
        if rest.starts_with('(') {
            rest = &rest[rest.find(')').unwrap() + 1..];
        }
        if shown.contains(name) {
            out.push_str(&format!("[`{name}`](#{})", name.to_lowercase()));
        } else {
            out.push_str(&format!("`{name}`"));
        }
    }
    out + rest
}

fn module_doc() -> String {
    source(&crates_dir().join("leep-core/src/api.rs"))
        .lines()
        .map_while(|l| l.strip_prefix("//!"))
        .map(|l| format!("{}\n", l.strip_prefix(' ').unwrap_or(l)))
        .collect()
}

fn document() -> String {
    let doc = module_doc();
    let types = types();
    let mut shown = BTreeSet::new();
    let mut todo: VecDeque<&str> = words(&doc).collect();
    while let Some(name) = todo.pop_front() {
        let Some(t) = types.get(name) else { continue };
        if shown.insert(name.to_string()) {
            let fields = t.code.lines().filter(|l| !l.trim().starts_with("//"));
            todo.extend(fields.flat_map(words));
        }
    }
    let mut out = HEADER.to_string();
    let table = doc.find("| Method").expect("the endpoint table");
    out.push_str("## Endpoints\n\n");
    let body = doc[table..].replace("\n# ", "\n## ");
    out.push_str(&links(&body, &shown));
    out.push('\n');
    out.push_str(TYPES);
    for name in &shown {
        let t = &types[name];
        out.push_str(&format!("### {name}\n\n"));
        if !t.doc.is_empty() {
            out.push_str(&links(&t.doc, &shown));
            out.push('\n');
        }
        out.push_str(&format!("```rust\n{}\n```\n\n", t.code));
    }
    out.trim_end().to_string() + "\n"
}

#[test]
fn the_reference_is_up_to_date() {
    let path = crates_dir().join("../docs/HTTP-API.md");
    let want = document();
    if std::env::var_os("LEEP_WRITE_DOCS").is_some() {
        std::fs::write(&path, &want).unwrap();
        return;
    }
    let have = std::fs::read_to_string(&path)
        .unwrap_or_default()
        .replace("\r\n", "\n");
    let line = have.lines().zip(want.lines()).position(|(a, b)| a != b);
    assert!(
        have == want,
        "docs/HTTP-API.md is not what the doc comments say (first difference at line {}). Run:\n  \
         LEEP_WRITE_DOCS=1 cargo test -p leep-server --test http_api_doc",
        line.map_or("the end".into(), |l| (l + 1).to_string())
    );
}

/// A path with every `{name}` alike, as the table and the router name
/// parameters differently.
fn shape(path: &str) -> String {
    let mut out = String::new();
    let mut inside = false;
    for c in path.chars() {
        match c {
            '{' => {
                inside = true;
                out.push_str("{}");
            }
            '}' => inside = false,
            _ if !inside => out.push(c),
            _ => {}
        }
    }
    out
}

/// `METHOD /path` of every row of the endpoint table.
fn documented() -> BTreeSet<String> {
    module_doc()
        .lines()
        .filter_map(|l| {
            let mut cells = l.strip_prefix("| ")?.split('|').map(str::trim);
            let method = cells.next()?;
            let path = cells.next()?.strip_prefix('`')?;
            let path = path.split(['`', '?']).next()?;
            path.starts_with('/')
                .then(|| format!("{method} {}", shape(path)))
        })
        .collect()
}

/// `METHOD /path` of every `.route(...)` in the server's source.
fn routed() -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for file in rust_files(&Path::new(env!("CARGO_MANIFEST_DIR")).join("src")) {
        let text = source(&file);
        for call in text.split(".route(").skip(1) {
            // To the bracket that closes the call.
            let mut depth = 1;
            let end = call.find(|c: char| {
                depth += match c {
                    '(' => 1,
                    ')' => -1,
                    _ => 0,
                };
                depth == 0
            });
            let call = &call[..end.unwrap()];
            // Another method of that name takes no handler.
            let Some((path, handlers)) = call.split_once(',') else {
                continue;
            };
            let path = match path.trim() {
                "events::PATH" => "/v1/events",
                p => p.trim_matches('"'),
            };
            assert!(path.starts_with('/'), "{path}: name this constant's path");
            if !path.starts_with("/v1/") {
                continue;
            }
            for method in ["get", "put", "post", "delete", "patch"] {
                let calls = format!("{method}(");
                let found = handlers.match_indices(&calls).any(|(i, _)| {
                    !handlers[..i].ends_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
                });
                if found {
                    out.insert(format!("{} {}", method.to_uppercase(), shape(path)));
                }
            }
        }
    }
    out
}

#[test]
fn the_endpoint_table_lists_every_route() {
    let (documented, routed) = (documented(), routed());
    assert!(routed.len() > 50, "the routes were not found: {routed:?}");
    let missing: Vec<_> = routed.difference(&documented).collect();
    assert!(
        missing.is_empty(),
        "not in leep_core::api's table: {missing:?}"
    );
    // Served by the handler of `/v1/refs/{name}`, whose name may hold `/`.
    let shared = [
        "GET /v1/refs/{}/checks",
        "GET /v1/refs/{}/culprits",
        "POST /v1/refs/{}/rebase-onto",
    ];
    let gone: Vec<_> = documented
        .difference(&routed)
        .filter(|d| !shared.contains(&d.as_str()))
        .collect();
    assert!(gone.is_empty(), "in the table but not routed: {gone:?}");
}

/// The error table has every code of `error_code`, with the status its own
/// doc comment starts with.
#[test]
fn the_error_table_lists_every_code_with_its_status() {
    let text = source(&crates_dir().join("leep-core/src/api.rs"));
    let module = &text[text.find("pub mod error_code {").unwrap()..];
    let module = &module[..module.find("\n}\n").unwrap()];
    let mut want = BTreeSet::new();
    let mut status = None;
    for line in module.lines().map(str::trim) {
        if let Some(doc) = line.strip_prefix("/// ") {
            status = status.or_else(|| doc.get(..3).map(str::to_string));
        } else if line.starts_with("pub const ") && line.contains(": &str =") {
            let code = line.split('"').nth(1).unwrap();
            want.insert(format!("{} {code}", status.take().unwrap()));
        } else {
            status = None;
        }
    }
    assert_eq!(want.len(), leep_core::api::error_code::ALL.len());
    let have: BTreeSet<String> = module_doc()
        .lines()
        .filter_map(|l| {
            let (status, rest) = l.strip_prefix("| ")?.split_once(" | `")?;
            status.parse::<u16>().ok()?;
            Some(format!("{status} {}", rest.split('`').next()?))
        })
        .collect();
    assert_eq!(have, want);
}
