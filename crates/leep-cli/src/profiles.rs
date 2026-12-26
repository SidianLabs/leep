//! Named sparse profiles (ADR 0124, "Named sparse profiles"): a tracked
//! `.leepprofiles` at the root names lists of `--prefix` paths, so a
//! working copy can say `--profile cli` and follow the list as it changes.
//! A profile only chooses what is on disk; it is not access control.
//!
//! The format is a line format, like `.leepignore`:
//!
//! ```text
//! # a comment
//! [workspace]
//! Cargo.toml
//! [cli]
//! @workspace
//! crates/leep-cli
//! ```
//!
//! `[NAME]` starts a group, `@NAME` takes in another group's paths, and
//! any other line is a path: a folder or a single file, relative to the
//! root, without globs. Any group is a profile.

use std::collections::{BTreeMap, BTreeSet};

use leep_core::{ChangesetId, RepoPath};

use crate::client::Client;
use crate::commands::Ctx;
use crate::error::{CliError, ErrorKind, Result};
use crate::fmt::{one_line, plural, short};

/// The file, at the root of the repository.
pub const FILE: &str = ".leepprofiles";
/// Every profile holds these, so the file and the ignore rules can always
/// be read and edited.
const ALWAYS: [&str; 2] = [FILE, ".leepignore"];
/// Larger files are refused: the file is read at every move.
pub const MAX_BYTES: usize = 64 * 1024;
/// The most groups a file may name.
pub const MAX_GROUPS: usize = 128;
/// The most paths one profile may resolve to.
pub const MAX_PATHS: usize = 2048;
const MAX_NAME: usize = 64;
/// Text from the file quoted in a message is cut to this many characters.
const MAX_QUOTE: usize = 80;
/// The untracked files a drop leaves behind that are named.
const MAX_LEFT_NAMED: usize = 3;

/// Text from the file or the disk, on one line and cut short, for a
/// message: a long or odd line cannot take over the terminal.
fn quote(text: &str) -> String {
    let line = one_line(text);
    if line.chars().count() <= MAX_QUOTE {
        return line;
    }
    let mut cut: String = line.chars().take(MAX_QUOTE).collect();
    cut.push('…');
    cut
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Item {
    Path(String),
    Group(String, usize),
}

/// A parsed `.leepprofiles`.
#[derive(Clone, Debug, Default)]
pub struct Profiles {
    groups: BTreeMap<String, Vec<Item>>,
}

impl Profiles {
    /// Parse the file's text. The error names the line.
    pub fn parse(text: &str) -> std::result::Result<Profiles, String> {
        if text.len() > MAX_BYTES {
            return Err(format!(
                "it is {} bytes, more than the {MAX_BYTES} a profile file may have",
                text.len()
            ));
        }
        let mut groups: BTreeMap<String, Vec<Item>> = BTreeMap::new();
        let mut current: Option<String> = None;
        for (i, raw) in text.lines().enumerate() {
            let n = i + 1;
            let line = strip_comment(raw).trim();
            if line.is_empty() {
                continue;
            }
            if let Some(rest) = line.strip_prefix('[') {
                let name = rest
                    .strip_suffix(']')
                    .ok_or_else(|| format!("line {n}: a group header ends with `]`"))?;
                check_name(name).map_err(|e| format!("line {n}: {e}"))?;
                if groups.contains_key(name) {
                    return Err(format!("line {n}: group [{}] is named twice", quote(name)));
                }
                if groups.len() == MAX_GROUPS {
                    return Err(format!(
                        "line {n}: more than {MAX_GROUPS} groups; a file may name at most \
                         {MAX_GROUPS}"
                    ));
                }
                groups.insert(name.to_string(), Vec::new());
                current = Some(name.to_string());
                continue;
            }
            let Some(group) = current.as_ref() else {
                return Err(format!(
                    "line {n}: `{}` comes before any group; start one with `[NAME]`",
                    quote(line)
                ));
            };
            let item = match line.strip_prefix('@') {
                Some(name) => {
                    check_name(name).map_err(|e| format!("line {n}: {e}"))?;
                    Item::Group(name.to_string(), n)
                }
                None => Item::Path(check_path(line).map_err(|e| format!("line {n}: {e}"))?),
            };
            groups.get_mut(group).expect("current group").push(item);
        }
        Ok(Profiles { groups })
    }

    /// The groups, in name order.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.groups.keys().map(String::as_str)
    }

    /// The paths of profile `name`, with the groups it takes in, plus the
    /// two files every profile holds; a path below another is left out.
    pub fn resolve(&self, name: &str) -> std::result::Result<Vec<String>, String> {
        if !self.groups.contains_key(name) {
            return Err(format!(
                "there is no profile [{}]; the file names {}",
                quote(name),
                self.list()
            ));
        }
        let mut paths: Vec<String> = Vec::new();
        let mut seen: BTreeSet<String> = BTreeSet::new();
        let mut done: BTreeSet<&str> = BTreeSet::new();
        // Each frame is a group and the next item to look at; the stack is
        // the chain of `@` lines that led there.
        let mut stack: Vec<(&str, usize)> = vec![(name, 0)];
        while let Some((group, at)) = stack.pop() {
            let items = &self.groups[group];
            let Some(item) = items.get(at) else {
                done.insert(group);
                continue;
            };
            stack.push((group, at + 1));
            match item {
                Item::Path(p) => {
                    if seen.insert(p.clone()) {
                        paths.push(p.clone());
                        if paths.len() > MAX_PATHS {
                            return Err(format!(
                                "profile [{name}] has more than {MAX_PATHS} paths"
                            ));
                        }
                    }
                }
                Item::Group(g, line) => {
                    if stack.iter().any(|(s, _)| *s == g.as_str()) {
                        let mut chain: Vec<&str> = stack.iter().map(|(s, _)| *s).collect();
                        let from = chain.iter().position(|s| *s == g.as_str()).unwrap_or(0);
                        chain.drain(..from);
                        chain.push(g);
                        return Err(format!(
                            "line {line}: groups take each other in, in a circle: {}",
                            chain
                                .iter()
                                .map(|s| format!("[{s}]"))
                                .collect::<Vec<_>>()
                                .join(" -> ")
                        ));
                    }
                    if !self.groups.contains_key(g) {
                        return Err(format!(
                            "line {line}: [{group}] takes in @{g}, but there is no group [{g}]"
                        ));
                    }
                    if !done.contains(g.as_str()) {
                        stack.push((g, 0));
                    }
                }
            }
        }
        for p in ALWAYS {
            if seen.insert(p.to_string()) {
                paths.push(p.to_string());
            }
        }
        Ok(narrowest(paths))
    }

    fn list(&self) -> String {
        if self.groups.is_empty() {
            return "no groups".to_string();
        }
        self.names()
            .map(|n| format!("[{n}]"))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// `#` starts a comment at the start of a line or after a space or tab.
fn strip_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    for (i, b) in bytes.iter().enumerate() {
        if *b == b'#' && (i == 0 || bytes[i - 1] == b' ' || bytes[i - 1] == b'\t') {
            return &line[..i];
        }
    }
    line
}

fn check_name(name: &str) -> std::result::Result<(), String> {
    let ok = !name.is_empty()
        && name.len() <= MAX_NAME
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        && !name.starts_with(['-', '.']);
    if ok {
        Ok(())
    } else {
        Err(format!(
            "`{}` is not a group name: use 1 to {MAX_NAME} letters, digits, `-`, `_` \
             or `.`, not first `-` or `.`",
            quote(name)
        ))
    }
}

/// A path as `--prefix` takes it, held to a stricter form: no leading
/// `/` or `./`, no `.` or `..` parts, no backslash, no glob, not `.leep`.
fn check_path(line: &str) -> std::result::Result<String, String> {
    let p = line.strip_suffix('/').unwrap_or(line);
    let bad = |why: &str| Err(format!("`{}` is not a profile path: {why}", quote(line)));
    if p.is_empty() || p.starts_with('/') {
        return bad("it must be relative to the root of the repository");
    }
    if p.contains('\\') {
        return bad("use `/` between its parts");
    }
    if p.contains(['*', '?', '[', ']', '{', '}', '!']) {
        return bad("globs are not read; name a folder or a file");
    }
    if p.split('/').any(|c| c.is_empty() || c == "." || c == "..") {
        return bad("it has an empty, `.` or `..` part");
    }
    if p.split('/').next() == Some(".leep") {
        return bad("`.leep` is the working copy's own folder");
    }
    // What a checkout would refuse to write, on any system: a profile is
    // shared, so one that works on Linux must work on Windows too.
    for c in p.split('/') {
        if crate::state::reserved_name(c) {
            return bad(&format!("`{}` names a control folder", quote(c)));
        }
        if c.contains(':') {
            return bad("`:` is a drive or stream separator on Windows");
        }
        if crate::state::windows_device(c) {
            return bad(&format!("`{}` is a Windows device name", quote(c)));
        }
    }
    match RepoPath::new(p) {
        Ok(_) => Ok(p.to_string()),
        Err(e) => bad(&e.to_string()),
    }
}

/// Sorted, each path once, without those below another. In the order of
/// their parts a path's descendants come right after it, so one pass that
/// keeps the last path kept drops them.
fn narrowest(mut paths: Vec<String>) -> Vec<String> {
    paths.sort_by(|a, b| a.split('/').cmp(b.split('/')));
    let mut out: Vec<String> = Vec::with_capacity(paths.len());
    for p in paths {
        if out.last().is_some_and(|k| below_or_same(&p, k)) {
            continue;
        }
        out.push(p);
    }
    out.sort();
    out
}

/// `p` is `k` or below it.
fn below_or_same(p: &str, k: &str) -> bool {
    p.strip_prefix(k)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// Paths as a set to look a path's folders up in: whether one of them, or
/// the path itself, is in the set, in as many lookups as it has parts.
struct Scope<'a>(BTreeSet<&'a str>);

impl<'a> Scope<'a> {
    fn new(paths: &'a [String]) -> Scope<'a> {
        Scope(paths.iter().map(String::as_str).collect())
    }

    fn holds(&self, path: &str) -> bool {
        let mut end = 0;
        for part in path.split('/') {
            end += part.len();
            if self.0.contains(&path[..end]) {
                return true;
            }
            end += 1;
        }
        false
    }
}

/// The text of `.leepprofiles` at `at`; `None` when it has none.
pub fn read_at(client: &Client, at: &ChangesetId) -> Result<Option<String>> {
    // Larger than a profile file may be: refused before it is downloaded.
    match client.file_within(at, FILE, MAX_BYTES) {
        Ok(None) => Err(CliError::user(format!(
            "{FILE} at {} is more than the {MAX_BYTES} bytes a profile file may have",
            short(at)
        ))),
        Ok(Some(bytes)) => String::from_utf8(bytes)
            .map(Some)
            .map_err(|_| CliError::user(format!("{FILE} at {} is not UTF-8", short(at)))),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// The prefixes of profile `name` at `at`, with `extra` added: what the
/// working copy holds. Refuses when the file is missing or wrong there, or
/// has no such profile.
pub fn prefixes_at(
    client: &Client,
    at: &ChangesetId,
    name: &str,
    extra: &[String],
) -> Result<Vec<String>> {
    let text = read_at(client, at)?.ok_or_else(|| {
        CliError::user(format!(
            "{} has no {FILE}, so it has no profiles",
            short(at)
        ))
    })?;
    let profiles = Profiles::parse(&text)
        .map_err(|e| CliError::user(format!("{FILE} at {}: {e}", short(at))))?;
    let mut paths = profiles
        .resolve(name)
        .map_err(|e| CliError::user(format!("{FILE} at {}: {e}", short(at))))?;
    paths.extend(extra.iter().cloned());
    Ok(narrowest(paths))
}

/// What a move did to a sparse copy's prefixes, for [`announce_lines`].
pub struct Followed {
    pub before: Vec<String>,
    pub added: Vec<String>,
    pub dropped: Vec<String>,
}

impl Followed {
    /// From prefixes `before` to `now`, both sparse: a path counts as added
    /// or dropped only if no path on the other side holds it.
    pub fn between(before: Vec<String>, now: &[String]) -> Followed {
        let (old, new) = (Scope::new(&before), Scope::new(now));
        let added = now.iter().filter(|p| !old.holds(p)).cloned().collect();
        let dropped = before.iter().filter(|p| !new.holds(p)).cloned().collect();
        Followed {
            before,
            added,
            dropped,
        }
    }
}

/// Before a checkout-style move to `target`, take the copy's profile as it
/// is there. Nothing for a copy without a profile, or when the list is the
/// same. When the file is gone, wrong or lacks the profile there, the copy
/// keeps its list and a warning says how to choose again; the move goes on.
pub fn follow(ctx: &mut Ctx, target: &ChangesetId) -> Result<Option<Followed>> {
    let Some(name) = ctx.wc.config.profile.clone() else {
        return Ok(None);
    };
    let extra = ctx.wc.config.extra.clone();
    let now = match prefixes_at(&ctx.client, target, &name, &extra) {
        Ok(p) => p,
        Err(e) if e.kind() == ErrorKind::User => {
            eprintln!(
                "{}",
                not_followed(&name, target, &e, ctx.wc.config.prefixes.len())
            );
            return Ok(None);
        }
        Err(e) => return Err(e),
    };
    let before = ctx.wc.config.prefixes.clone();
    if now == before {
        return Ok(None);
    }
    let f = Followed::between(before, &now);
    ctx.wc.config.prefixes = now;
    Ok(Some(f))
}

/// The warning for a profile that cannot be taken at `target` (the file
/// gone, wrong, or without it): the copy keeps its list of `kept` paths.
pub fn not_followed(name: &str, target: &ChangesetId, e: &CliError, kept: usize) -> String {
    format!(
        "warning: profile [{}] is not followed at {}: {e}; this working copy keeps its {}. \
         Choose again with `leep checkout @ --profile NAME`, or `--full`",
        quote(name),
        short(target),
        plural(kept, "path")
    )
}

/// The lines to say on stderr for a move that changed the prefixes, `who`
/// naming what changed them: what is added, in files and bytes from the
/// target's `listing`, and what is dropped, with the untracked files the
/// drop leaves behind (`left`). A large add is said, never asked.
pub fn announce_lines(
    who: &str,
    f: &Followed,
    listing: &BTreeMap<String, leep_core::api::FileInfo>,
    left: &[String],
) -> Vec<String> {
    let mut lines = Vec::new();
    if !f.added.is_empty() {
        let (new, old) = (Scope::new(&f.added), Scope::new(&f.before));
        let (mut files, mut bytes) = (0usize, 0u64);
        for (p, info) in listing {
            if new.holds(p) && !old.holds(p) {
                files += 1;
                bytes += info.size;
            }
        }
        lines.push(format!(
            "{who} adds {}: {}, {}",
            list(&f.added),
            plural(files, "file"),
            size(bytes)
        ));
    }
    if !f.dropped.is_empty() {
        let mut line = format!("{who} drops {}", list(&f.dropped));
        if !left.is_empty() {
            let named: Vec<String> = left.iter().take(MAX_LEFT_NAMED).map(|p| quote(p)).collect();
            let more = if left.len() > MAX_LEFT_NAMED {
                ", …"
            } else {
                ""
            };
            let count = if left.len() >= 10_000 {
                format!("{} or more untracked files", left.len())
            } else {
                plural(left.len(), "untracked file")
            };
            line.push_str(&format!(
                "; {count} {} left there: {}{more}",
                if left.len() == 1 { "is" } else { "are" },
                named.join(", ")
            ));
        }
        lines.push(line);
    }
    lines
}

/// Paths for a message, each quoted.
fn list(paths: &[String]) -> String {
    paths
        .iter()
        .map(|p| quote(p))
        .collect::<Vec<_>>()
        .join(", ")
}

fn size(bytes: u64) -> String {
    if bytes < 1024 * 1024 {
        plural(bytes as usize, "byte")
    } else {
        format!("{:.1} MiB", bytes as f64 / (1024.0 * 1024.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(t: &str) -> Profiles {
        Profiles::parse(t).unwrap()
    }

    #[test]
    fn a_profile_takes_in_its_groups_once_each() {
        let p = parse(
            "# top\n[base]\nCargo.toml\n\n[core]\n@base\ncrates/core # the core\n\
             [cli]\n@core\n@base\ncrates/cli/\ncrates/core/src\n",
        );
        assert_eq!(
            p.resolve("cli").unwrap(),
            [
                ".leepignore",
                ".leepprofiles",
                "Cargo.toml",
                "crates/cli",
                "crates/core"
            ]
        );
        assert_eq!(p.names().collect::<Vec<_>>(), ["base", "cli", "core"]);
    }

    #[test]
    fn a_circle_of_groups_is_refused_naming_it() {
        let p = parse("[a]\n@b\n[b]\nx\n@c\n[c]\n@a\n");
        let e = p.resolve("a").unwrap_err();
        assert!(e.contains("[a] -> [b] -> [c] -> [a]"), "{e}");
        let e = parse("[a]\n@a\n").resolve("a").unwrap_err();
        assert!(e.contains("[a] -> [a]"), "{e}");
    }

    #[test]
    fn unknown_groups_and_profiles_are_named() {
        let p = parse("[a]\n@nope\n[b]\nx\n");
        let e = p.resolve("a").unwrap_err();
        assert!(e.contains("line 2") && e.contains("no group [nope]"), "{e}");
        let e = p.resolve("c").unwrap_err();
        assert!(
            e.contains("no profile [c]") && e.contains("[a], [b]"),
            "{e}"
        );
    }

    #[test]
    fn bad_paths_and_names_are_refused_with_their_line() {
        for (text, want) in [
            ("[a]\n/etc\n", "relative"),
            ("[a]\nsrc/../x\n", "`..`"),
            ("[a]\n./src\n", "`.`"),
            ("[a]\nsrc//x\n", "empty"),
            ("[a]\nsrc\\x\n", "`/`"),
            ("[a]\nsrc/*.rs\n", "globs"),
            ("[a]\n.leep/config.json\n", "`.leep`"),
            ("[a]\n.leep\n", "`.leep`"),
            ("x\n[a]\n", "before any group"),
            ("[a b]\n", "not a group name"),
            ("[.a]\n", "not a group name"),
            ("[a]\n@\n", "not a group name"),
            ("[a\n", "ends with `]`"),
            ("[a]\n[a]\n", "named twice"),
        ] {
            let e = Profiles::parse(text).unwrap_err();
            assert!(e.contains(want), "{text:?}: {e}");
            assert!(e.starts_with("line "), "{text:?}: {e}");
        }
    }

    #[test]
    fn size_and_counts_are_bounded() {
        let big = format!("[a]\n{}", "x/".repeat(MAX_BYTES));
        assert!(Profiles::parse(&big).unwrap_err().contains("bytes"));
        let many: String = (0..=MAX_GROUPS).map(|i| format!("[g{i}]\n")).collect();
        assert!(Profiles::parse(&many).unwrap_err().contains("groups"));
        let paths: String = (0..=MAX_PATHS).map(|i| format!("p{i}\n")).collect();
        let p = parse(&format!("[a]\n{paths}"));
        assert!(p.resolve("a").unwrap_err().contains("more than"));
    }

    #[test]
    fn an_add_is_said_in_files_and_bytes() {
        use leep_core::api::FileInfo;
        use leep_core::{FileKind, Hash};
        let info = |p: &str, size: u64| {
            (
                p.to_string(),
                FileInfo {
                    path: RepoPath::new(p).unwrap(),
                    content: Hash::of_blob(p.as_bytes()),
                    kind: FileKind::Regular,
                    size,
                },
            )
        };
        let listing: BTreeMap<_, _> = [
            info("a/x", 10),
            info("b/y", 2 * 1024 * 1024),
            info("b/z", 1024 * 1024),
            info("c/w", 7),
        ]
        .into();
        let f = Followed {
            before: vec!["a".into(), "c".into()],
            added: vec!["b".into()],
            dropped: vec!["c".into()],
        };
        let lines = announce_lines("profile [cli] at 1234", &f, &listing, &[]);
        assert_eq!(
            lines,
            [
                "profile [cli] at 1234 adds b: 2 files, 3.0 MiB",
                "profile [cli] at 1234 drops c",
            ]
        );
        let left: Vec<String> = ["c/1", "c/2", "c/3", "c/4"].map(String::from).into();
        let lines = announce_lines("this checkout", &f, &listing, &left);
        assert_eq!(
            lines[1],
            "this checkout drops c; 4 untracked files are left there: c/1, c/2, c/3, …"
        );
        let lines = announce_lines("this checkout", &f, &listing, &left[..1]);
        assert_eq!(
            lines[1],
            "this checkout drops c; 1 untracked file is left there: c/1"
        );
    }

    #[test]
    fn a_path_held_by_a_wider_one_is_neither_added_nor_dropped() {
        let v = |x: &[&str]| x.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let f = Followed::between(v(&["a/b", "c", "d-x"]), &v(&["a", "d"]));
        assert_eq!(f.added, ["a", "d"]);
        assert_eq!(f.dropped, ["c", "d-x"]);
        let f = Followed::between(v(&["a"]), &v(&["a/b"]));
        assert!(f.added.is_empty());
        assert_eq!(f.dropped, ["a"]);
    }

    #[test]
    fn narrowest_keeps_siblings_that_sort_between_a_folder_and_its_files() {
        let v = |x: &[&str]| x.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            narrowest(v(&["a/b", "a-x", "a", "a.y/z", "a.y", "b", "a"])),
            ["a", "a-x", "a.y", "b"]
        );
        assert_eq!(narrowest(v(&["ab", "a/c"])), ["a/c", "ab"]);
    }

    #[test]
    fn paths_a_checkout_would_not_write_are_refused() {
        for (text, want) in [
            (
                "[a]
.git/hooks
",
                "control folder",
            ),
            (
                "[a]
src/.LEEP
",
                "control folder",
            ),
            (
                "[a]
LEEP~1
",
                "control folder",
            ),
            (
                "[a]
src/con.txt
",
                "device",
            ),
            (
                "[a]
c:x
", "`:`",
            ),
        ] {
            let e = Profiles::parse(text).unwrap_err();
            assert!(e.contains(want), "{text:?}: {e}");
        }
    }

    #[test]
    fn quoted_text_is_one_line_and_cut_short() {
        let e = Profiles::parse(&format!("{}\x1b[2J\n", "y".repeat(200))).unwrap_err();
        assert!(!e.contains('\x1b'), "{e:?}");
        assert!(e.contains('…') && e.len() < 200, "{e}");
        let e = parse("[a]\nx\n").resolve("b\u{1b}[2J").unwrap_err();
        assert!(!e.contains('\x1b'), "{e:?}");
    }

    #[test]
    fn a_wide_include_tree_resolves_without_repeating_work() {
        // 40 levels, each taking in the next twice: once each, not 2^40.
        let mut t = String::new();
        for i in 0..40 {
            t.push_str(&format!("[g{i}]\np{i}\n@g{}\n@g{}\n", i + 1, i + 1));
        }
        t.push_str("[g40]\nlast\n");
        let got = parse(&t).resolve("g0").unwrap();
        assert_eq!(got.len(), 41 + ALWAYS.len());
    }
}
