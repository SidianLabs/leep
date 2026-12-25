//! `leep diff --functions` (ADR 0143): for each changed file, the items
//! (functions, impl blocks, types) its changed lines fall in, and for each
//! hunk the items it touches. An item is "changed" when a changed line
//! falls in it, so a function that only moved shows as the diff shows it.

use std::collections::{HashMap, HashSet};

use leep_core::FileKind;
use serde::Serialize;

use super::diff::Item;
use crate::fmt::{hunk_lines, one_line};
use crate::source_items::{self, Holding, SourceItem, Unknown};

/// One file, as `--json` prints it.
#[derive(Clone, Debug, Serialize)]
pub struct FileItems {
    pub path: String,
    /// The old path of a detected rename, whose old side is read there.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    /// `added`, `deleted`, `renamed` or `changed`.
    pub file: &'static str,
    /// Why the items are not known; `items` and `hunks` are then null.
    pub unknown: Option<&'static str>,
    pub items: Option<Vec<ItemOut>>,
    pub hunks: Option<Vec<HunkOut>>,
    /// Whether a changed line falls in no item.
    pub outside: bool,
}

/// An item a changed line falls in.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ItemOut {
    /// Its path from the outermost item: `impl Client > fn run`.
    pub item: String,
    pub kind: &'static str,
    /// `added` (no item of this path on the old side), `deleted` (none on
    /// the new side) or `changed`.
    pub status: &'static str,
    /// Its lines on each side, where it is there.
    pub old: Option<[usize; 2]>,
    pub new: Option<[usize; 2]>,
    /// Whether another item of the file has the same path (two `cfg`
    /// variants of one function, two impl blocks of one type): then it is
    /// listed once per side it is changed on, never paired across sides.
    pub repeated: bool,
}

/// One hunk of the patch, by its `@@` numbers, and the indexes in `items`
/// of the items its changed lines fall in.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct HunkOut {
    pub old_start: usize,
    pub old_lines: usize,
    pub new_start: usize,
    pub new_lines: usize,
    pub items: Vec<usize>,
    pub outside: bool,
}

/// The items of one side of `item`: none for a side that is not there.
fn side_items(path: &str, side: Option<&[u8]>) -> Result<Vec<SourceItem>, Unknown> {
    match side {
        Some(bytes) => source_items::find(path, bytes),
        None => Ok(Vec::new()),
    }
}

fn text(b: Option<&[u8]>) -> &str {
    std::str::from_utf8(b.unwrap_or_default()).unwrap_or_default()
}

/// How many items have each path.
fn count(items: &[SourceItem]) -> HashMap<&str, usize> {
    let mut m: HashMap<&str, usize> = HashMap::new();
    for i in items {
        *m.entry(i.name.as_str()).or_default() += 1;
    }
    m
}

/// Where an entry comes from: one path paired across the sides, or one
/// occurrence of a repeated path on one side.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Key<'a> {
    Pair(&'a str),
    Old(usize),
    New(usize),
}

/// The items of every file, in order. Parsing is most of the cost (about
/// 5 ms per 1,000 lines), so the files are spread over the cores.
pub fn files_items(items: &[Item]) -> Vec<FileItems> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;
    // Each parse reserves its own large stack (`source_items`), so a few
    // workers are enough and keep within a limit on address space.
    let workers = std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .min(8)
        .min(items.len());
    if workers <= 1 {
        return items.iter().map(file_items).collect();
    }
    let next = AtomicUsize::new(0);
    let done: Mutex<Vec<Option<FileItems>>> = Mutex::new(items.iter().map(|_| None).collect());
    std::thread::scope(|s| {
        for _ in 0..workers {
            s.spawn(|| loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                let Some(item) = items.get(i) else { break };
                let f = file_items(item);
                done.lock().unwrap_or_else(|e| e.into_inner())[i] = Some(f);
            });
        }
    });
    done.into_inner()
        .unwrap_or_else(|e| e.into_inner())
        .into_iter()
        .flatten()
        .collect()
}

/// The items of `item`'s change.
pub fn file_items(item: &Item) -> FileItems {
    let from = item.from.as_ref().map(|(f, _)| f.clone());
    let old_path = from.as_deref().unwrap_or(&item.path);
    let (old, new) = (item.old_bytes(), item.new_bytes());
    let file = match (old.is_some(), new.is_some(), from.is_some()) {
        (false, _, _) => "added",
        (_, false, _) => "deleted",
        (_, _, true) => "renamed",
        _ => "changed",
    };
    let mut out = FileItems {
        path: item.path.clone(),
        from: from.clone(),
        file,
        unknown: None,
        items: None,
        hunks: None,
        outside: false,
    };
    // Nothing changed in the content (a change of mode, an exact rename):
    // no items, whatever the file is.
    if item.unchanged() {
        out.items = Some(Vec::new());
        out.hunks = Some(Vec::new());
        return out;
    }
    let link = |k: Option<FileKind>| k == Some(FileKind::Symlink);
    let (old_kind, new_kind) = item.kinds();
    if link(old_kind) || link(new_kind) {
        out.unknown = Some(Unknown::Symlink.reason());
        return out;
    }
    let sides = (side_items(old_path, old), side_items(&item.path, new));
    let (old_items, new_items) = match sides {
        (Ok(o), Ok(n)) => (o, n),
        (Err(e), _) | (_, Err(e)) => {
            out.unknown = Some(e.reason());
            return out;
        }
    };
    let (old_count, new_count) = (count(&old_items), count(&new_items));
    // Both sides are UTF-8 text here: `find` refused anything else.
    let (old_text, new_text) = (text(old), text(new));
    let repeated = |name: &str| {
        old_count.get(name).copied().unwrap_or(0) > 1
            || new_count.get(name).copied().unwrap_or(0) > 1
    };
    // The lines of each path, read only for a path that is not repeated.
    let lines = |items: &[SourceItem]| -> HashMap<String, [usize; 2]> {
        let mut m = HashMap::new();
        for i in items {
            m.entry(i.name.clone()).or_insert([i.start, i.end]);
        }
        m
    };
    let (old_lines, new_lines) = (lines(&old_items), lines(&new_items));
    let (old_holding, new_holding) = (Holding::new(&old_items), Holding::new(&new_items));
    let mut items: Vec<ItemOut> = Vec::new();
    let mut index: HashMap<Key, usize> = HashMap::new();
    let mut hunks = Vec::new();
    // Adds the entry for the item at `at` on one side, once.
    let mut touch = |old_side: bool, at: usize, items: &mut Vec<ItemOut>| -> usize {
        let (mine, theirs, theirs_count) = match old_side {
            true => (&old_items, &new_lines, &new_count),
            false => (&new_items, &old_lines, &old_count),
        };
        let it = &mine[at];
        let rep = repeated(&it.name);
        let key = match (rep, old_side) {
            (false, _) => Key::Pair(it.name.as_str()),
            (true, true) => Key::Old(at),
            (true, false) => Key::New(at),
        };
        if let Some(&k) = index.get(&key) {
            return k;
        }
        let there = theirs_count.get(it.name.as_str()).copied().unwrap_or(0) > 0;
        let status = match (there, old_side) {
            (true, _) => "changed",
            (false, true) => "deleted",
            (false, false) => "added",
        };
        let span = Some([it.start, it.end]);
        let other = if rep {
            None
        } else {
            theirs.get(&it.name).copied()
        };
        let (o, n) = match old_side {
            true => (span, other),
            false => (other, span),
        };
        items.push(ItemOut {
            item: it.name.clone(),
            kind: it.kind,
            status,
            old: o,
            new: n,
            repeated: rep,
        });
        index.insert(key, items.len() - 1);
        items.len() - 1
    };
    for h in hunk_lines(old_text, new_text) {
        let mut touched = Vec::new();
        let mut seen = HashSet::new();
        let mut outside = false;
        for &(old_side, line) in &h.changed {
            let side = if old_side { &old_holding } else { &new_holding };
            match side.at(line) {
                Some(at) => {
                    let k = touch(old_side, at, &mut items);
                    if seen.insert(k) {
                        touched.push(k);
                    }
                }
                None => outside = true,
            }
        }
        out.outside |= outside;
        hunks.push(HunkOut {
            old_start: h.old_start,
            old_lines: h.old_lines,
            new_start: h.new_start,
            new_lines: h.new_lines,
            items: touched,
            outside,
        });
    }
    out.items = Some(items);
    out.hunks = Some(hunks);
    out
}

/// The text form: the file, what became of it, and its items indented
/// under it. Names come from files, so they are escaped as paths are.
pub fn file_text(f: &FileItems) -> String {
    let mut out = String::new();
    out.push_str(&one_line(&f.path));
    match (f.file, &f.from) {
        ("added", _) => out.push_str(" (new file)"),
        ("deleted", _) => out.push_str(" (deleted)"),
        (_, Some(from)) => out.push_str(&format!(" (renamed from {})", one_line(from))),
        _ => {}
    }
    out.push('\n');
    out.push_str(&items_text(f));
    out
}

/// The indented item lines of [`file_text`].
pub fn items_text(f: &FileItems) -> String {
    let mut out = String::new();
    if let Some(why) = f.unknown {
        out.push_str(&format!("    unknown  ({why})\n"));
        return out;
    }
    for i in f.items.iter().flatten() {
        let lines = match (i.repeated, i.old, i.new) {
            (false, _, _) => String::new(),
            (true, _, Some([a, b])) => format!(" (lines {a}-{b})"),
            (true, Some([a, b]), None) => format!(" (old lines {a}-{b})"),
            (true, None, None) => String::new(),
        };
        out.push_str(&format!(
            "    {:<8} {}{lines}\n",
            i.status,
            one_line(&i.item)
        ));
    }
    if f.outside {
        out.push_str("    outside  (changed lines in no item)\n");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Names come from files and go to a terminal: a control character in
    /// a path or an item name is escaped, never printed.
    #[test]
    fn names_are_escaped_for_the_terminal() {
        let f = FileItems {
            path: "src/\u{1b}[31mred.rs".into(),
            from: Some("src/\u{202e}old.rs".into()),
            file: "renamed",
            unknown: None,
            items: Some(vec![ItemOut {
                item: "impl \u{1b}]0;title\u{7} > fn x".into(),
                kind: "fn",
                status: "changed",
                old: None,
                new: None,
                repeated: false,
            }]),
            hunks: Some(Vec::new()),
            outside: false,
        };
        let text = file_text(&f);
        assert!(!text.contains('\u{1b}'), "{text:?}");
        assert!(!text.contains('\u{7}'), "{text:?}");
        assert!(!text.contains('\u{202e}'), "{text:?}");
        assert_eq!(text.lines().count(), 2, "{text:?}");
    }
}
