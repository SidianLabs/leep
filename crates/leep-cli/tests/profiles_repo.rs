//! Leep's own `.leepprofiles` against its crates' manifests (ADR 0124,
//! "Named sparse profiles"): the `[workspace]` group holds every file cargo
//! needs to load the workspace, every profile takes it in, and a profile
//! that holds a crate holds the crates it depends on, dev and build
//! dependencies too. Not about the CLI: this crate's tests are where `cargo
//! test --workspace` picks the check up. The manifests are read line by
//! line, which is enough for the forms this repository uses.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use leep_cli::profiles::Profiles;
use leep_core::RepoPath;

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// The crates: their folder (`crates/NAME`) by package name.
fn crates(root: &Path) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for e in fs::read_dir(root.join("crates")).unwrap() {
        let dir = e.unwrap().file_name().into_string().unwrap();
        let manifest = root.join("crates").join(&dir).join("Cargo.toml");
        let Ok(text) = fs::read_to_string(&manifest) else {
            continue;
        };
        let name = text
            .lines()
            .find_map(|l| l.strip_prefix("name = \""))
            .and_then(|l| l.strip_suffix('"'))
            .unwrap_or_else(|| panic!("{} has no package name", manifest.display()));
        out.insert(name.to_string(), format!("crates/{dir}"));
    }
    out
}

/// The files cargo needs to load the crate in `dir`: its manifest, its
/// library, binary and build script where present, and every target the
/// manifest names by path, or a bench by name.
fn needed_files(root: &Path, dir: &str) -> Vec<String> {
    let text = fs::read_to_string(root.join(dir).join("Cargo.toml")).unwrap();
    let mut out = vec![format!("{dir}/Cargo.toml")];
    for f in ["src/lib.rs", "src/main.rs", "build.rs"] {
        if root.join(dir).join(f).exists() {
            out.push(format!("{dir}/{f}"));
        }
    }
    let mut section = String::new();
    let mut bench_path = false;
    let mut bench_name: Option<String> = None;
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') {
            unnamed_bench(&mut out, dir, &section, bench_name.take(), bench_path);
            section = line.to_string();
            bench_path = false;
            continue;
        }
        if !section.starts_with("[[") && section != "[lib]" {
            continue;
        }
        if let Some(p) = value(line, "path") {
            out.push(format!("{dir}/{p}"));
            bench_path = true;
        } else if let Some(n) = value(line, "name") {
            bench_name = Some(n);
        }
    }
    unnamed_bench(&mut out, dir, &section, bench_name, bench_path);
    out.sort();
    out.dedup();
    out
}

/// A `[[bench]]` without a path is `benches/NAME.rs`.
fn unnamed_bench(
    out: &mut Vec<String>,
    dir: &str,
    section: &str,
    name: Option<String>,
    has_path: bool,
) {
    if section == "[[bench]]" && !has_path {
        if let Some(n) = name {
            out.push(format!("{dir}/benches/{n}.rs"));
        }
    }
}

fn value(line: &str, key: &str) -> Option<String> {
    let rest = line
        .strip_prefix(key)?
        .trim_start()
        .strip_prefix('=')?
        .trim();
    Some(rest.strip_prefix('"')?.split('"').next()?.to_string())
}

/// The workspace crates `dir`'s manifest depends on, in any dependency
/// table (normal, dev, build, per target), with the table's name.
fn deps(root: &Path, dir: &str, names: &BTreeMap<String, String>) -> Vec<(String, String)> {
    let text = fs::read_to_string(root.join(dir).join("Cargo.toml")).unwrap();
    let mut out = Vec::new();
    let mut table = String::new();
    for line in text.lines().map(str::trim) {
        if let Some(h) = line.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
            table = h.to_string();
            // `[dependencies.leep-core]`
            if let Some((t, dep)) = h.rsplit_once('.') {
                if t.ends_with("dependencies") && names.contains_key(dep) {
                    out.push((dep.to_string(), t.to_string()));
                }
            }
            continue;
        }
        if !table.ends_with("dependencies") {
            continue;
        }
        let key = line
            .split(['=', '.'])
            .next()
            .unwrap_or("")
            .trim()
            .trim_matches('"');
        if names.contains_key(key) {
            out.push((key.to_string(), table.clone()));
        }
    }
    out
}

fn covers(paths: &[String], p: &str) -> bool {
    let rp = RepoPath::new(p).unwrap();
    paths.iter().any(|q| rp.is_within(q))
}

/// The copy's prefixes when it is a sparse Leep working copy: paths
/// outside them cannot be checked for on disk.
fn sparse_prefixes(root: &Path) -> Vec<String> {
    let Ok(text) = fs::read_to_string(root.join(".leep/config.json")) else {
        return Vec::new();
    };
    let v: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
    v["prefixes"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|p| p.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

#[test]
fn leeps_profiles_hold_what_their_crates_need() {
    let root = repo();
    let text = fs::read_to_string(root.join(".leepprofiles")).unwrap();
    let profiles = Profiles::parse(&text).unwrap_or_else(|e| panic!(".leepprofiles: {e}"));
    let names = crates(&root);
    let mut problems = Vec::new();

    // The workspace group: the root files and every crate's load files.
    let workspace = profiles.resolve("workspace").expect("a [workspace] group");
    let mut need: Vec<String> = ["Cargo.toml", "Cargo.lock", "rust-toolchain.toml"]
        .iter()
        .filter(|f| root.join(f).exists())
        .map(|f| f.to_string())
        .collect();
    for dir in names.values() {
        need.extend(needed_files(&root, dir));
    }
    for f in &need {
        if !covers(&workspace, f) {
            problems.push(format!("[workspace] lacks {f}: add it"));
        }
    }

    let sparse = sparse_prefixes(&root);
    for name in profiles.names() {
        let paths = profiles
            .resolve(name)
            .unwrap_or_else(|e| panic!("[{name}]: {e}"));
        for p in &paths {
            // Every profile holds these two, whether or not they exist.
            let always = p == ".leepignore" || p == ".leepprofiles";
            let checkable = !always && (sparse.is_empty() || covers(&sparse, p));
            if checkable && !root.join(p).exists() {
                problems.push(format!("[{name}] names {p}, which is not in the tree"));
            }
        }
        if name == "workspace" {
            continue;
        }
        for f in &workspace {
            if !covers(&paths, f) {
                problems.push(format!("[{name}] does not take in @workspace ({f})"));
            }
        }
        // Each crate it holds whole, and what that crate needs, in turn.
        let mut todo: Vec<String> = names
            .values()
            .filter(|d| covers(&paths, d))
            .cloned()
            .collect();
        let mut seen: BTreeSet<String> = todo.iter().cloned().collect();
        while let Some(dir) = todo.pop() {
            for (dep, table) in deps(&root, &dir, &names) {
                let d = &names[&dep];
                if !covers(&paths, d) {
                    problems.push(format!(
                        "[{name}] holds {dir}, whose [{table}] names {dep}: add {d}"
                    ));
                }
                if seen.insert(d.clone()) {
                    todo.push(d.clone());
                }
            }
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

/// The manifest reading above, on the shapes it has to handle.
#[test]
fn manifests_are_read_in_the_forms_used_here() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let c = root.join("crates/a");
    fs::create_dir_all(c.join("src")).unwrap();
    fs::create_dir_all(root.join("crates/b/src")).unwrap();
    fs::write(
        root.join("crates/b/Cargo.toml"),
        "[package]\nname = \"b\"\n",
    )
    .unwrap();
    fs::write(c.join("src/lib.rs"), "").unwrap();
    fs::write(c.join("build.rs"), "").unwrap();
    fs::write(
        c.join("Cargo.toml"),
        "[package]\nname = \"a\"\n\n[[bin]]\nname = \"x\"\npath = \"src/x.rs\"\n\n\
         [[bench]]\nname = \"speed\"\nharness = false\n\n[dependencies]\nb.workspace = true\n\
         serde = \"1\"\n\n[target.'cfg(unix)'.dev-dependencies]\nb = { workspace = true }\n",
    )
    .unwrap();
    let names = crates(root);
    assert_eq!(names["a"], "crates/a");
    assert_eq!(
        needed_files(root, "crates/a"),
        [
            "crates/a/Cargo.toml",
            "crates/a/benches/speed.rs",
            "crates/a/build.rs",
            "crates/a/src/lib.rs",
            "crates/a/src/x.rs"
        ]
    );
    assert_eq!(
        deps(root, "crates/a", &names),
        [
            ("b".to_string(), "dependencies".to_string()),
            (
                "b".to_string(),
                "target.'cfg(unix)'.dev-dependencies".to_string()
            )
        ]
    );
}
