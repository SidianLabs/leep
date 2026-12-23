//! The root tree hash of a whole file map, computed as the server computes
//! it (`TreeNode`, folders pruned when empty). A listing built from the
//! working copy's record plus a diff is used only if this equals the
//! target's `root_tree`, so a record that drifted anywhere, or a diff
//! answer missing or adding an entry, falls back to the full listing.

use std::collections::HashMap;

use leep_core::tree::{TreeEntry, TreeNode};
use leep_core::{FileKind, Hash};

/// One file of the map: path, content, kind and size.
pub type Entry<'a> = (&'a str, Hash, FileKind, u64);

/// The root tree of `files`, or `None` when they are not a tree: a map
/// holding both `a` and `a/b` (at any depth, in either order) would have
/// the folder's entry replace the file's under the same name, and hash as
/// the tree without the file. Paths are repository paths (`a/b/c`).
pub fn root_of<'a>(files: impl IntoIterator<Item = Entry<'a>>) -> Option<Hash> {
    let mut nodes: HashMap<&'a str, TreeNode> = HashMap::new();
    nodes.insert("", TreeNode::default());
    for (path, content, kind, size) in files {
        let (dir, name) = split(path);
        let mut d = dir;
        // Every folder on the way up, so one holding only folders exists.
        while !nodes.contains_key(d) {
            nodes.insert(d, TreeNode::default());
            d = split(d).0;
        }
        let held = nodes.get_mut(dir).expect("inserted").entries.insert(
            name.to_string(),
            TreeEntry::File {
                content,
                kind,
                size,
            },
        );
        if held.is_some() {
            return None;
        }
    }
    let mut dirs: Vec<&str> = nodes.keys().copied().filter(|d| !d.is_empty()).collect();
    dirs.sort_unstable_by_key(|d| std::cmp::Reverse(d.bytes().filter(|b| *b == b'/').count()));
    for d in dirs {
        let node = nodes.remove(d).expect("present");
        let (parent, name) = split(d);
        let tree = node.hash();
        let held = nodes
            .get_mut(parent)
            .expect("parents are inserted with their children")
            .entries
            .insert(name.to_string(), TreeEntry::Dir { tree });
        if held.is_some() {
            return None;
        }
    }
    Some(nodes.remove("").expect("root").hash())
}

/// Parent folder and last component; the parent of a top-level name is "".
fn split(path: &str) -> (&str, &str) {
    match path.rfind('/') {
        Some(i) => (&path[..i], &path[i + 1..]),
        None => ("", path),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn h(s: &str) -> Hash {
        Hash::of_blob(s.as_bytes())
    }

    fn file(s: &str) -> TreeEntry {
        TreeEntry::File {
            content: h(s),
            kind: FileKind::Regular,
            size: s.len() as u64,
        }
    }

    #[test]
    fn an_empty_map_is_the_empty_tree() {
        assert_eq!(root_of([]), Some(TreeNode::empty_hash()));
    }

    #[test]
    fn nested_folders_hash_as_tree_nodes() {
        let mut c = TreeNode::default();
        c.entries.insert("d.txt".into(), file("d"));
        let mut b = TreeNode::default();
        b.entries
            .insert("c".into(), TreeEntry::Dir { tree: c.hash() });
        let mut root = TreeNode::default();
        root.entries.insert("a.txt".into(), file("a"));
        root.entries
            .insert("b".into(), TreeEntry::Dir { tree: b.hash() });
        let got = root_of([
            ("b/c/d.txt", h("d"), FileKind::Regular, 1),
            ("a.txt", h("a"), FileKind::Regular, 1),
        ]);
        assert_eq!(got, Some(root.hash()));
    }

    #[test]
    fn content_kind_and_size_each_change_the_hash() {
        let base = root_of([("x/y", h("y"), FileKind::Regular, 1)]);
        for other in [
            ("x/y", h("z"), FileKind::Regular, 1),
            ("x/y", h("y"), FileKind::Executable, 1),
            ("x/y", h("y"), FileKind::Regular, 2),
            ("x/z", h("y"), FileKind::Regular, 1),
        ] {
            assert_ne!(root_of([other]), base, "{other:?}");
        }
    }

    /// A file and a folder of the same name, either first, at the root or
    /// deeper down, are not a tree.
    #[test]
    fn a_file_beside_its_own_folder_is_not_a_tree() {
        let f = |p| (p, h(p), FileKind::Regular, 1);
        for files in [
            vec![f("a"), f("a/b")],
            vec![f("a/b"), f("a")],
            vec![f("x/a"), f("x/a/b/c"), f("y")],
            vec![f("x/a/b/c"), f("y"), f("x/a")],
            vec![f("x/a/b"), f("x/a/b/c")],
        ] {
            assert_eq!(root_of(files.clone()), None, "{files:?}");
        }
    }

    /// 100,000 paths, about 13 to a folder, three to six deep.
    #[test]
    #[ignore = "timing; run with --release -- --ignored --nocapture"]
    fn time_100k() {
        let paths: Vec<String> = (0..100_000u32)
            .map(|i| {
                let depth = 3 + (i % 4);
                let mut p = String::new();
                let mut n = i / 13;
                for l in 0..depth {
                    p.push_str(&format!("d{}_{}/", l, n % 9));
                    n /= 9;
                }
                p.push_str(&format!("file_{i}.rs"));
                p
            })
            .collect();
        let entries: Vec<Entry> = paths
            .iter()
            .map(|p| (p.as_str(), h(p), FileKind::Regular, 2490))
            .collect();
        let dirs: std::collections::HashSet<&str> = paths.iter().map(|p| split(p).0).collect();
        for _ in 0..5 {
            let t = std::time::Instant::now();
            let r = root_of(entries.iter().copied());
            eprintln!(
                "{} files, {} folders: {:?} ({r:?})",
                entries.len(),
                dirs.len(),
                t.elapsed()
            );
        }
    }
}
