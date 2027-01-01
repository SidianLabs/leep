//! A move to another changeset builds the target's file list from the
//! working copy's record and one diff from its base, used only when its
//! root tree is the target's; else it lists every file, as before. Either
//! way the result must be the same: the same files on disk, the same
//! record, the same exit code and messages. `LEEP_LIST_BY_DIFF=0` gives the
//! listing, so each case runs on two copies and compares them.
//!
//! `LEEP_SWITCH_DIFF_CASES` sets the number of random cases (default 60)
//! and `LEEP_SWITCH_DIFF_SEED` runs one. A failure names its seed.
#![cfg(unix)]

mod common;

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use common::Mock;
use leep_core::{ChangesetId, FileKind};

/// One working copy against the shared mock, by diff or by listing.
struct Wc {
    dir: tempfile::TempDir,
    cache: tempfile::TempDir,
    by_diff: bool,
    url: String,
    /// More environment for every run.
    env: Vec<(&'static str, String)>,
}

impl Wc {
    fn new(mock: &Mock, by_diff: bool) -> Wc {
        Wc {
            dir: tempfile::tempdir().unwrap(),
            cache: tempfile::tempdir().unwrap(),
            by_diff,
            url: mock.url.clone(),
            env: Vec::new(),
        }
    }

    fn root(&self) -> &Path {
        self.dir.path()
    }

    fn run(&self, args: &[&str]) -> Output {
        let mut c = Command::new(env!("CARGO_BIN_EXE_leep"));
        for (k, _) in std::env::vars() {
            if k.starts_with("LEEP_") {
                c.env_remove(k);
            }
        }
        c.current_dir(self.root())
            .env("LEEP_CACHE_DIR", self.cache.path())
            .env("LEEP_LIST_BY_DIFF", if self.by_diff { "1" } else { "0" })
            .envs(self.env.iter().map(|(k, v)| (k, v)))
            .arg("--server")
            .arg(&self.url)
            .args(args)
            .output()
            .unwrap()
    }

    fn ok(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(
            out.status.success(),
            "leep {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn state_path(&self) -> PathBuf {
        self.root().join(".leep/state.json")
    }

    fn state(&self) -> serde_json::Value {
        serde_json::from_slice(&fs::read(self.state_path()).unwrap()).unwrap()
    }

    fn set_state(&self, v: &serde_json::Value) {
        fs::write(self.state_path(), serde_json::to_vec(v).unwrap()).unwrap();
    }

    /// The record without file times, which differ between two copies, or
    /// the second each commit was left behind at, as the clock may pass to
    /// the next second between the two copies' moves.
    fn record(&self) -> serde_json::Value {
        let mut v = self.state();
        if let Some(files) = v.get_mut("files").and_then(|f| f.as_object_mut()) {
            for f in files.values_mut() {
                f.as_object_mut().unwrap().remove("mtime_ns");
            }
        }
        if let Some(left) = v.get_mut("left_behind").and_then(|l| l.as_array_mut()) {
            for e in left {
                e.as_object_mut().unwrap().remove("timestamp");
            }
        }
        v
    }

    /// Every file under the root but `.leep`: bytes or link target, and
    /// whether it is executable.
    fn disk(&self) -> BTreeMap<String, (Vec<u8>, bool)> {
        let mut out = BTreeMap::new();
        let mut todo = vec![self.root().to_path_buf()];
        while let Some(d) = todo.pop() {
            for e in fs::read_dir(&d).unwrap() {
                let e = e.unwrap();
                let p = e.path();
                let rel = p
                    .strip_prefix(self.root())
                    .unwrap()
                    .to_string_lossy()
                    .into_owned();
                if rel == ".leep" {
                    continue;
                }
                let md = fs::symlink_metadata(&p).unwrap();
                if md.file_type().is_symlink() {
                    let t = fs::read_link(&p).unwrap();
                    out.insert(rel, (t.to_string_lossy().into_owned().into_bytes(), false));
                } else if md.is_dir() {
                    todo.push(p);
                } else {
                    out.insert(
                        rel,
                        (fs::read(&p).unwrap(), md.permissions().mode() & 0o111 != 0),
                    );
                }
            }
        }
        out
    }
}

/// Requests named `what` the mock answered from `since` on.
fn count(mock: &Mock, since: usize, what: &str) -> usize {
    mock.data.lock().unwrap().queries[since..]
        .iter()
        .filter(|(p, _)| p == what)
        .count()
}

fn mark(mock: &Mock) -> usize {
    mock.data.lock().unwrap().queries.len()
}

type Tree = BTreeMap<String, (String, FileKind)>;

/// Seed `tree` on `name` as a child of `parent` (whose tree is `was`).
fn seed(mock: &Mock, name: &str, parent: Option<(ChangesetId, &Tree)>, tree: &Tree) -> ChangesetId {
    let empty = Tree::new();
    let was = parent.map_or(&empty, |(_, t)| t);
    let files: Vec<(&str, &str, FileKind)> = tree
        .iter()
        .filter(|(p, v)| was.get(*p) != Some(v))
        .map(|(p, (body, kind))| (p.as_str(), body.as_str(), *kind))
        .collect();
    let deletes: Vec<&str> = was
        .keys()
        .filter(|p| !tree.contains_key(*p))
        .map(String::as_str)
        .collect();
    mock.seed_on(name, parent.map(|(id, _)| id), &files, &deletes)
}

/// `main` with twenty files and `other` two files away from it.
fn two_branches(mock: &Mock) -> (Tree, Tree) {
    let mut a = Tree::new();
    for i in 0..20 {
        a.insert(
            format!("src/m{}/f{i}.rs", i % 4),
            (format!("v1 {i}\n"), FileKind::Regular),
        );
    }
    let main = seed(mock, "main", None, &a);
    let mut b = a.clone();
    b.insert("src/m1/f1.rs".into(), ("v2\n".into(), FileKind::Regular));
    b.remove("src/m2/f2.rs");
    b.insert("docs/new.md".into(), ("new\n".into(), FileKind::Regular));
    seed(mock, "other", Some((main, &a)), &b);
    (a, b)
}

fn expect_disk(wc: &Wc, t: &Tree) {
    let want: BTreeMap<String, (Vec<u8>, bool)> = t
        .iter()
        .map(|(p, (b, _))| (p.clone(), (b.clone().into_bytes(), false)))
        .collect();
    assert_eq!(wc.disk(), want);
}

/// A switch a few files away asks for one diff and the target's root
/// tree, never for the listing, and leaves what a listing would.
#[test]
fn a_switch_a_few_files_away_lists_nothing() {
    let mock = Mock::start();
    let (_, b) = two_branches(&mock);
    let wc = Wc::new(&mock, true);
    wc.ok(&["init"]);
    let since = mark(&mock);
    wc.ok(&["switch", "other"]);
    assert_eq!(count(&mock, since, "diff"), 1);
    assert_eq!(count(&mock, since, "files"), 0);
    expect_disk(&wc, &b);
    // And back.
    let since = mark(&mock);
    wc.ok(&["switch", "main"]);
    assert_eq!(count(&mock, since, "files"), 0);
}

/// With `LEEP_LIST_BY_DIFF=0` the listing is used and no diff is asked.
#[test]
fn turned_off_it_lists() {
    let mock = Mock::start();
    let (_, b) = two_branches(&mock);
    let wc = Wc::new(&mock, false);
    wc.ok(&["init"]);
    let since = mark(&mock);
    wc.ok(&["switch", "other"]);
    assert_eq!(count(&mock, since, "diff"), 0);
    assert!(count(&mock, since, "files") >= 1);
    expect_disk(&wc, &b);
}

/// The record changed under a path the diff does not touch: its content,
/// its kind, an entry missing, an entry added. The tree differs from the
/// target's, so the listing is used and the result is the listing's.
#[test]
fn a_record_that_drifted_where_the_diff_does_not_look_is_listed() {
    type Drift = fn(&mut serde_json::Map<String, serde_json::Value>);
    let drifts: [(&str, Drift); 5] = [
        ("content", |f| {
            f["src/m0/f0.rs"]["content"] = serde_json::json!(leep_core::Hash::of_blob(b"x"));
        }),
        ("kind", |f| {
            f["src/m0/f0.rs"]["kind"] = serde_json::json!("executable")
        }),
        ("missing", |f| {
            f.remove("src/m0/f0.rs");
        }),
        ("extra", |f| {
            let mut e = f["src/m0/f0.rs"].clone();
            e["size"] = serde_json::json!(3);
            f.insert("src/m0/extra.rs".into(), e);
        }),
        // A file where the target has a folder: in a tree the folder's
        // entry would take its name, so the hash must refuse the pair.
        ("a file over a folder", |f| {
            let e = f["src/m0/f0.rs"].clone();
            f.insert("src/m1".into(), e);
        }),
    ];
    for (what, drift) in drifts {
        let mock = Mock::start();
        two_branches(&mock);
        let (by_diff, listed) = (Wc::new(&mock, true), Wc::new(&mock, false));
        for wc in [&by_diff, &listed] {
            wc.ok(&["init"]);
            let mut st = wc.state();
            drift(st["files"].as_object_mut().unwrap());
            wc.set_state(&st);
        }
        let since = mark(&mock);
        let a = by_diff.run(&["checkout", "--force", "other"]);
        assert!(
            count(&mock, since, "files") >= 1,
            "{what}: the listing was not used"
        );
        let b = listed.run(&["checkout", "--force", "other"]);
        assert_same(&by_diff, &a, &listed, &b, what);
    }
}

/// A diff answer that leaves an entry out or adds one does not give the
/// target's tree: the listing is used, and the files are right.
#[test]
fn a_diff_answer_missing_or_adding_an_entry_is_caught() {
    for extra in [false, true] {
        let mock = Mock::start();
        let (_, b) = two_branches(&mock);
        let wc = Wc::new(&mock, true);
        wc.ok(&["init"]);
        {
            let mut d = mock.data.lock().unwrap();
            d.diff_drop = !extra;
            d.diff_extra = extra;
        }
        let since = mark(&mock);
        wc.ok(&["switch", "other"]);
        assert_eq!(count(&mock, since, "diff"), 1);
        assert!(
            count(&mock, since, "files") >= 1,
            "extra {extra}: not listed"
        );
        expect_disk(&wc, &b);
    }
}

/// The proof's two requests failing in each way the review named: each
/// switch lists at once and ends as the listing does, with its output,
/// asking each request once and printing no retry.
#[test]
fn a_failed_or_unusable_proof_lists_alike() {
    type Knob = fn(&mut common::Data);
    let cases: &[(&str, Knob)] = &[
        ("diff 500", |d| d.diff_status = Some(500)),
        ("diff 404", |d| d.diff_status = Some(404)),
        ("diff 503 indexing", |d| d.diff_status = Some(503)),
        ("diff with next", |d| d.diff_next = true),
        ("log 500", |d| d.log_status = Some(500)),
        ("log 404", |d| d.log_status = Some(404)),
        ("log 503 indexing", |d| d.log_status = Some(503)),
        ("wrong root tree", |d| d.wrong_root = true),
    ];
    for (what, knob) in cases {
        let mock = Mock::start();
        let (_, b) = two_branches(&mock);
        let diff = Wc::new(&mock, true);
        let list = Wc::new(&mock, false);
        diff.ok(&["init"]);
        list.ok(&["init"]);
        knob(&mut mock.data.lock().unwrap());
        let since = mark(&mock);
        let started = std::time::Instant::now();
        let d = diff.run(&["switch", "other"]);
        let took = started.elapsed();
        let (diffs, logs, files) = (
            count(&mock, since, "diff"),
            count(&mock, since, "log"),
            count(&mock, since, "files"),
        );
        let l = list.run(&["switch", "other"]);
        assert!(
            d.status.success(),
            "{what}: {}",
            String::from_utf8_lossy(&d.stderr)
        );
        assert_same(&diff, &d, &list, &l, what);
        expect_disk(&diff, &b);
        assert_eq!(diffs, 1, "{what}: diffs");
        assert!(logs <= 1, "{what}: {logs} logs");
        assert!(files >= 1, "{what}: not listed");
        assert!(
            !String::from_utf8_lossy(&d.stderr).contains("retry"),
            "{what}: {}",
            String::from_utf8_lossy(&d.stderr)
        );
        assert!(
            took < std::time::Duration::from_secs(30),
            "{what}: took {took:?}"
        );
    }
}

/// A diff entry under one path whose side names another is not proven,
/// though the sides alone hash to the target's tree: the move lists and
/// ends as the listing does, with nothing under the entry's path.
#[test]
fn a_diff_side_naming_another_path_lists_alike() {
    let mock = Mock::start();
    let (_, b) = two_branches(&mock);
    let diff = Wc::new(&mock, true);
    let list = Wc::new(&mock, false);
    diff.ok(&["init"]);
    list.ok(&["init"]);
    mock.data.lock().unwrap().diff_wrong_entry_path = Some("elsewhere.md".into());
    let since = mark(&mock);
    let d = diff.run(&["switch", "other"]);
    assert_eq!(count(&mock, since, "diff"), 1);
    assert!(count(&mock, since, "files") >= 1, "not listed");
    let l = list.run(&["switch", "other"]);
    assert_same(&diff, &d, &list, &l, "a side naming another path");
    expect_disk(&diff, &b);
    assert!(diff.state()["files"].get("elsewhere.md").is_none());
}

/// A server that never answers the diff: once the proof's limit (set
/// short here) passes, the move lists, quietly and as the listing does.
#[test]
fn a_diff_never_answered_lists_after_the_limit() {
    let mock = Mock::start();
    let (_, b) = two_branches(&mock);
    let mut diff = Wc::new(&mock, true);
    diff.env.push(("LEEP_LIST_BY_DIFF_LIMIT_MS", "1000".into()));
    let list = Wc::new(&mock, false);
    diff.ok(&["init"]);
    list.ok(&["init"]);
    mock.data.lock().unwrap().diff_hang = true;
    let since = mark(&mock);
    let started = std::time::Instant::now();
    let d = diff.run(&["switch", "other"]);
    let took = started.elapsed();
    assert_eq!(count(&mock, since, "diff"), 1, "asked once");
    assert_eq!(count(&mock, since, "log"), 0);
    assert!(count(&mock, since, "files") >= 1, "not listed");
    assert!(took >= std::time::Duration::from_secs(1), "took {took:?}");
    assert!(took < std::time::Duration::from_secs(9), "took {took:?}");
    let l = list.run(&["switch", "other"]);
    assert_same(&diff, &d, &list, &l, "a diff never answered");
    expect_disk(&diff, &b);
}

/// A server that does not know `fields=summary` sends whole log entries;
/// the root tree is read from those, so the proof holds and nothing is
/// listed, with the listing's result.
#[test]
fn a_server_without_summary_fields_still_proves() {
    let mock = Mock::start();
    let (_, b) = two_branches(&mock);
    let diff = Wc::new(&mock, true);
    let list = Wc::new(&mock, false);
    diff.ok(&["init"]);
    list.ok(&["init"]);
    let since = mark(&mock);
    let d = diff.run(&["switch", "other"]);
    {
        let data = mock.data.lock().unwrap();
        let logs: Vec<_> = data.queries[since..]
            .iter()
            .filter(|(p, _)| p == "log")
            .collect();
        assert_eq!(logs.len(), 1, "{logs:?}");
        assert!(logs[0].1.contains("fields=summary"), "{logs:?}");
    }
    assert_eq!(count(&mock, since, "files"), 0, "listed");
    let l = list.run(&["switch", "other"]);
    assert_same(&diff, &d, &list, &l, "full entries");
    expect_disk(&diff, &b);
}

/// A file replaced by a folder: a diff answer that adds the folder's file
/// but leaves out the file's removal would give a map holding both. The
/// tree hash refuses it, so the listing is used and the file is gone.
#[test]
fn a_diff_answer_missing_the_removal_in_a_file_to_folder_swap_is_caught() {
    let mock = Mock::start();
    let a = tree_of(&[("x", "file\n"), ("keep.txt", "k\n")]);
    let main = seed(&mock, "main", None, &a);
    let b = tree_of(&[("x/y", "inside\n"), ("keep.txt", "k\n")]);
    seed(&mock, "other", Some((main, &a)), &b);
    let wc = Wc::new(&mock, true);
    wc.ok(&["init"]);
    mock.data.lock().unwrap().diff_drop_path = Some("x".into());
    let since = mark(&mock);
    wc.ok(&["switch", "other"]);
    assert_eq!(count(&mock, since, "diff"), 1);
    assert!(
        count(&mock, since, "files") >= 1,
        "the swap passed the proof"
    );
    expect_disk(&wc, &b);
    assert!(wc.state()["files"].get("x").is_none(), "{}", wc.state());
}

fn tree_of(files: &[(&str, &str)]) -> Tree {
    files
        .iter()
        .map(|(p, b)| (p.to_string(), (b.to_string(), FileKind::Regular)))
        .collect()
}

/// A checkout killed during a rename that changes only case (main's
/// a5180072) leaves a record the next move must not start a diff from:
/// still `materializing`, the old spelling recorded and, if killed later,
/// the new one too; on disk only the new spelling. `switch` refuses there;
/// the resume (`checkout` of the same changeset) and `checkout --force`
/// elsewhere move, never ask for the diff, and end as the listing does.
/// The same two-spelling record with `materializing` cleared (both files
/// on disk, so nothing is uncommitted) fails its proof and lists; only
/// where the folder keeps case, as elsewhere the two are one file.
#[test]
fn a_move_after_a_checkout_killed_in_a_case_rename_lists_alike() {
    for (old, new) in [("Read.txt", "read.txt"), ("Dir/a.txt", "dir/a.txt")] {
        for (to, recorded, guarded) in [
            ("two", false, true),
            ("two", true, true),
            ("one", true, true),
            ("two", true, false),
        ] {
            let case = format!("{old} -> {new}, to {to}, recorded {recorded}, guarded {guarded}");
            // A folder beside the working copies, as `init` would make it.
            let probe = tempfile::tempdir().unwrap();
            fs::create_dir(probe.path().join(".leep")).unwrap();
            if !guarded && leep_cli::status::folds_case(probe.path()) {
                continue;
            }
            let mock = Mock::start();
            let a = tree_of(&[(old, "one\n"), ("x.txt", "x\n")]);
            let one = seed(&mock, "main", None, &a);
            let b = tree_of(&[(new, "two\n"), ("x.txt", "x\n")]);
            let two = seed(&mock, "b", Some((one, &a)), &b);
            let copies = [Wc::new(&mock, true), Wc::new(&mock, false)];
            let mut outs = Vec::new();
            for wc in &copies {
                wc.ok(&["init"]);
                let mut st = wc.state();
                if guarded {
                    st["materializing"] = serde_json::to_value(two).unwrap();
                }
                if recorded {
                    st["files"][new] = serde_json::json!({
                        "content": leep_core::Hash::of_blob(b"two\n"),
                        "kind": FileKind::Regular,
                        "size": 4,
                        "mtime_ns": 0,
                    });
                }
                wc.set_state(&st);
                if guarded {
                    fs::remove_file(wc.root().join(old)).unwrap();
                    if let Some((d, _)) = old.rsplit_once('/') {
                        fs::remove_dir(wc.root().join(d)).unwrap();
                    }
                }
                let at = wc.root().join(new);
                fs::create_dir_all(at.parent().unwrap()).unwrap();
                fs::write(&at, "two\n").unwrap();
                let since = mark(&mock);
                let out = match (guarded, to) {
                    (true, "two") => wc.run(&["checkout", &two.to_string()]),
                    (true, _) => wc.run(&["checkout", "--force", &one.to_string()]),
                    (false, _) => wc.run(&["switch", "b"]),
                };
                assert!(
                    out.status.success(),
                    "{case}: {}",
                    String::from_utf8_lossy(&out.stderr)
                );
                if wc.by_diff {
                    let diffs = count(&mock, since, "diff");
                    if guarded {
                        assert_eq!(diffs, 0, "{case}: a diff from the killed record");
                    } else {
                        assert_eq!(diffs, 1, "{case}");
                        assert!(count(&mock, since, "files") >= 1, "{case}: not listed");
                    }
                }
                outs.push(out);
            }
            let [d, l] = &outs[..] else { unreachable!() };
            assert_same(&copies[0], d, &copies[1], l, &case);
            expect_disk(&copies[0], if to == "two" { &b } else { &a });
        }
    }
}

/// A sparse checkout never uses the diff; widening one to the whole
/// repository leaves a record that is not the base's tree, so it lists.
#[test]
fn a_sparse_checkout_or_a_changed_prefix_set_lists() {
    let mock = Mock::start();
    let (_, b) = two_branches(&mock);
    let wc = Wc::new(&mock, true);
    wc.ok(&["init", "--prefix", "src/m1"]);
    let since = mark(&mock);
    wc.ok(&["switch", "other"]);
    assert_eq!(count(&mock, since, "diff"), 0, "sparse: no diff");
    let since = mark(&mock);
    wc.ok(&["checkout", "other", "--prefix", "."]);
    assert!(count(&mock, since, "files") >= 1, "widened: listed");
    expect_disk(&wc, &b);
    // Now whole and recorded as such: the next move goes by diff.
    let since = mark(&mock);
    wc.ok(&["switch", "main"]);
    assert_eq!(count(&mock, since, "files"), 0);
}

/// A tracked file edited while the move downloads: if the move writes it,
/// both ways refuse and write nothing; if not, both finish and keep it.
#[test]
fn a_file_edited_while_downloading_is_handled_alike() {
    for touched in [true, false] {
        let mock = Mock::start();
        two_branches(&mock);
        let path = if touched {
            "src/m1/f1.rs"
        } else {
            "src/m3/f3.rs"
        };
        let copies = [Wc::new(&mock, true), Wc::new(&mock, false)];
        let mut outs = Vec::new();
        for wc in &copies {
            wc.ok(&["init"]);
            let file = wc.root().join(path);
            mock.data.lock().unwrap().on_first_blob = Some(Box::new(move || {
                fs::write(&file, "edited meanwhile\n").unwrap();
            }));
            outs.push(wc.run(&["switch", "other"]));
            assert!(
                mock.data.lock().unwrap().on_first_blob.take().is_none(),
                "the move downloaded nothing"
            );
            assert_eq!(
                fs::read_to_string(wc.root().join(path)).unwrap(),
                "edited meanwhile\n"
            );
        }
        let err = String::from_utf8_lossy(&outs[0].stderr);
        assert_eq!(!outs[0].status.success(), touched, "{err}");
        if touched {
            assert!(err.contains("changed while leep was downloading"), "{err}");
            assert!(
                !copies[0].root().join("docs/new.md").exists(),
                "wrote nothing"
            );
        }
        assert_same(&copies[0], &outs[0], &copies[1], &outs[1], "edited");
    }
}

/// Sync with an uncommitted change onto a moved branch: the new base and
/// the rebased snapshot are each one diff, and nothing is listed.
#[test]
fn a_dirty_sync_onto_a_moved_branch_lists_nothing() {
    let mock = Mock::start();
    let (a, _) = two_branches(&mock);
    let wc = Wc::new(&mock, true);
    wc.ok(&["init"]);
    let main = mock.data.lock().unwrap().refs["main"];
    let mut moved = a.clone();
    moved.insert("src/m0/f0.rs".into(), ("moved\n".into(), FileKind::Regular));
    seed(&mock, "main", Some((main, &a)), &moved);
    fs::write(wc.root().join("src/m3/f3.rs"), "mine\n").unwrap();
    let since = mark(&mock);
    wc.ok(&["sync"]);
    assert_eq!(count(&mock, since, "files"), 0);
    assert_eq!(count(&mock, since, "diff"), 2);
    assert_eq!(
        fs::read_to_string(wc.root().join("src/m0/f0.rs")).unwrap(),
        "moved\n"
    );
    assert_eq!(
        fs::read_to_string(wc.root().join("src/m3/f3.rs")).unwrap(),
        "mine\n"
    );
}

/// A merge and a cherry-pick that stop on a conflict lay the base's files
/// out by diff (an empty one: the base is the working copy's own), list
/// nothing, and end as a copy that lists.
#[test]
fn merge_and_pick_conflicts_list_nothing() {
    for command in ["merge", "cherry-pick"] {
        let mock = Mock::start();
        let base = mock.seed(
            None,
            &[
                ("a.txt", "a\n", FileKind::Regular),
                ("b.txt", "b\n", FileKind::Regular),
            ],
            &[],
        );
        mock.seed_as(
            "feature",
            "feature work",
            Some(base),
            &[
                ("a.txt", "a feature\n", FileKind::Regular),
                ("c.txt", "c\n", FileKind::Regular),
            ],
            &[],
        );
        mock.seed(Some(base), &[("a.txt", "a main\n", FileKind::Regular)], &[]);
        let copies = [Wc::new(&mock, true), Wc::new(&mock, false)];
        let mut outs = Vec::new();
        for wc in &copies {
            wc.ok(&["init"]);
            let since = mark(&mock);
            outs.push(wc.run(&[command, "feature"]));
            if wc.by_diff {
                assert_eq!(count(&mock, since, "files"), 0, "{command} listed");
            }
        }
        assert_eq!(
            outs[0].status.code(),
            Some(5),
            "{command}: {}",
            String::from_utf8_lossy(&outs[0].stderr)
        );
        assert!(fs::read_to_string(copies[0].root().join("a.txt"))
            .unwrap()
            .contains("<<<<<<<"));
        assert_same(&copies[0], &outs[0], &copies[1], &outs[1], command);
    }
}

/// A land that stops on a conflict moves the working copy onto the ref by
/// diff: nothing is listed, and the files are a listing copy's.
#[test]
fn a_conflicted_land_lists_nothing() {
    let mock = Mock::start();
    mock.seed(
        None,
        &[
            ("a.txt", "base\n", FileKind::Regular),
            ("b/c.txt", "c\n", FileKind::Regular),
        ],
        &[],
    );
    let (first, x, y) = (
        Wc::new(&mock, true),
        Wc::new(&mock, true),
        Wc::new(&mock, false),
    );
    for wc in [&first, &x, &y] {
        wc.ok(&["init"]);
    }
    for wc in [&x, &y] {
        fs::write(wc.root().join("a.txt"), "from me\n").unwrap();
        wc.ok(&["commit", "-m", "mine"]);
    }
    fs::write(first.root().join("a.txt"), "landed first\n").unwrap();
    first.ok(&["commit", "-m", "first"]);
    first.ok(&["land"]);
    let since = mark(&mock);
    let ox = x.run(&["land"]);
    assert_eq!(
        count(&mock, since, "files"),
        0,
        "{}",
        String::from_utf8_lossy(&ox.stderr)
    );
    let oy = y.run(&["land"]);
    assert_eq!(
        ox.status.code(),
        Some(5),
        "{}",
        String::from_utf8_lossy(&ox.stderr)
    );
    assert_eq!(ox.status.code(), oy.status.code());
    assert_eq!(x.disk(), y.disk());
    assert!(fs::read_to_string(x.root().join("a.txt"))
        .unwrap()
        .contains("landed first"));
}

fn assert_same(a: &Wc, ao: &Output, b: &Wc, bo: &Output, what: &str) {
    let norm = |wc: &Wc, s: &[u8]| {
        String::from_utf8_lossy(s).replace(&wc.root().to_string_lossy().into_owned(), "<wc>")
    };
    assert_eq!(ao.status.code(), bo.status.code(), "{what}: exit codes");
    assert_eq!(norm(a, &ao.stdout), norm(b, &bo.stdout), "{what}: stdout");
    assert_eq!(norm(a, &ao.stderr), norm(b, &bo.stderr), "{what}: stderr");
    assert_eq!(a.disk(), b.disk(), "{what}: files on disk");
    assert_eq!(a.record(), b.record(), "{what}: the record");
}

// ---- random cases ----

/// File paths a case draws from. Some are a folder of another (`x` and
/// `x/y`), so a move may turn a file into a folder or back; a tree takes
/// only one of each such pair.
const NAMES: &[&str] = &[
    "a",
    "b.txt",
    "x",
    "x/y",
    "x/z/w",
    "d/e",
    "d/f",
    "d/g/h",
    "d/g/i",
    "q/r/s/t",
    "q/r",
    "top.rs",
    "deep/1/2/3/4/f",
];

/// xorshift64*: enough to vary the trees, with no dependency.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
    fn chance(&mut self, percent: u64) -> bool {
        self.next() % 100 < percent
    }
}

/// A valid random tree: no path is also a folder of another.
fn random_tree(rng: &mut Rng) -> Tree {
    let mut t = Tree::new();
    for n in NAMES {
        if !rng.chance(55) {
            continue;
        }
        let clash = t
            .keys()
            .any(|p: &String| p.starts_with(&format!("{n}/")) || n.starts_with(&format!("{p}/")));
        if clash {
            continue;
        }
        let kind = match rng.below(6) {
            0 => FileKind::Executable,
            1 => FileKind::Symlink,
            _ => FileKind::Regular,
        };
        t.insert(n.to_string(), (format!("body {}\n", rng.below(4)), kind));
    }
    t
}

/// The next tree: some files changed, some gone, some new.
fn moved_tree(rng: &mut Rng, from: &Tree) -> Tree {
    let mut t = Tree::new();
    for (p, (b, k)) in from {
        if rng.chance(20) {
            continue;
        }
        let v = if rng.chance(25) {
            (format!("{b}more\n"), *k)
        } else if rng.chance(10) {
            let k = if *k == FileKind::Executable {
                FileKind::Regular
            } else {
                FileKind::Executable
            };
            (b.clone(), k)
        } else {
            (b.clone(), *k)
        };
        t.insert(p.clone(), v);
    }
    for (p, v) in random_tree(rng) {
        let clash = t.keys().any(|q: &String| {
            q == &p || q.starts_with(&format!("{p}/")) || p.starts_with(&format!("{q}/"))
        });
        if !clash && rng.chance(40) {
            t.insert(p, v);
        }
    }
    t
}

/// What a case does to both copies before the move.
fn perturb(wc: &Wc, plan: &Plan) {
    if let Some((p, body)) = &plan.untracked {
        let f = wc.root().join(p);
        if fs::create_dir_all(f.parent().unwrap()).is_ok() && !f.exists() {
            let _ = fs::write(&f, body);
        }
    }
    if let Some(p) = &plan.edit {
        let f = wc.root().join(p);
        if fs::symlink_metadata(&f).is_ok_and(|m| m.is_file()) {
            fs::write(&f, "local edit\n").unwrap();
        }
    }
    let mut st = wc.state();
    let mut changed = false;
    if let Some(drift) = plan.drift {
        if let Some(files) = st["files"].as_object_mut() {
            if let Some(k) = files.keys().nth(drift % files.len().max(1)).cloned() {
                match drift % 4 {
                    0 => {
                        files.remove(&k);
                    }
                    // A file named as a folder of another tracked file.
                    3 if k.contains('/') => {
                        let dir = k.split('/').next().unwrap().to_string();
                        let e = files[&k].clone();
                        files.insert(dir, e);
                    }
                    3 => {
                        files.remove(&k);
                    }
                    1 => files[&k]["kind"] = serde_json::json!("executable"),
                    _ => files[&k]["size"] = serde_json::json!(9999),
                }
                changed = true;
            }
        }
    }
    if let Some(m) = &plan.materializing {
        st["materializing"] = serde_json::json!(m);
        changed = true;
    }
    if changed {
        wc.set_state(&st);
    }
}

struct Plan {
    untracked: Option<(String, String)>,
    edit: Option<String>,
    edit_mid_download: Option<String>,
    drift: Option<usize>,
    materializing: Option<String>,
    sparse: Option<&'static str>,
    command: Vec<String>,
}

fn run_case(case: u64) -> bool {
    let mut rng = Rng(case.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
    let mock = Mock::start();
    let a = random_tree(&mut rng);
    let main = seed(&mock, "main", None, &a);
    let b = moved_tree(&mut rng, &a);
    let related = rng.chance(70);
    let other = seed(&mock, "other", related.then_some((main, &a)), &b);
    let pick = |rng: &mut Rng, t: &Tree| t.keys().nth(rng.below(t.len().max(1))).cloned();
    let command: Vec<&str> = match rng.below(5) {
        0 => vec!["switch", "other"],
        1 => vec!["checkout", "other"],
        2 => vec!["checkout", "--force", "other"],
        3 => vec!["reset", "--hard", "--force", "other"],
        _ => vec!["sync"],
    };
    let plan = Plan {
        untracked: rng
            .chance(25)
            .then(|| pick(&mut rng, &b))
            .flatten()
            .filter(|p| !a.contains_key(p))
            .map(|p| (p, "untracked\n".to_string())),
        edit: rng.chance(25).then(|| pick(&mut rng, &a)).flatten(),
        edit_mid_download: rng.chance(25).then(|| pick(&mut rng, &a)).flatten(),
        drift: rng.chance(20).then(|| rng.below(1000)),
        materializing: rng.chance(8).then(|| other.to_string()),
        sparse: rng.chance(15).then_some(["d", "x", "q/r"][rng.below(3)]),
        command: command.iter().map(|s| s.to_string()).collect(),
    };
    let copies = [Wc::new(&mock, true), Wc::new(&mock, false)];
    for wc in &copies {
        let mut init = vec!["init"];
        if let Some(p) = plan.sparse {
            init.extend(["--prefix", p]);
        }
        wc.ok(&init);
        perturb(wc, &plan);
    }
    if plan.command[0] == "sync" {
        // Move main to the other tree, as a land elsewhere would.
        mock.data
            .lock()
            .unwrap()
            .set_ref("main", Some(other), "test", None);
    }
    let mut outs = Vec::new();
    let mut used_diff = false;
    for wc in &copies {
        if let Some(p) = &plan.edit_mid_download {
            let file = wc.root().join(p);
            mock.data.lock().unwrap().on_first_blob = Some(Box::new(move || {
                if fs::symlink_metadata(&file).is_ok_and(|m| m.is_file()) {
                    let _ = fs::write(&file, "edited mid-download\n");
                }
            }));
        }
        let since = mark(&mock);
        let args: Vec<&str> = plan.command.iter().map(String::as_str).collect();
        outs.push(wc.run(&args));
        mock.data.lock().unwrap().on_first_blob = None;
        if wc.by_diff && count(&mock, since, "diff") > 0 && count(&mock, since, "files") == 0 {
            used_diff = true;
        }
        if plan.sparse.is_some() && wc.by_diff {
            assert_eq!(
                count(&mock, since, "diff"),
                0,
                "seed {case}: a sparse copy asked for a diff"
            );
        }
    }
    assert_same(
        &copies[0],
        &outs[0],
        &copies[1],
        &outs[1],
        &format!("seed {case} ({:?})", plan.command),
    );
    used_diff
}

#[test]
fn random_moves_by_diff_match_the_listing() {
    if let Ok(s) = std::env::var("LEEP_SWITCH_DIFF_SEED") {
        run_case(s.trim().parse().unwrap());
        return;
    }
    let cases: u64 = std::env::var("LEEP_SWITCH_DIFF_CASES")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(60);
    let used = (1..=cases).filter(|s| run_case(*s)).count() as u64;
    // Not vacuous: the diff was the way in a good share of the cases.
    assert!(
        used * 4 >= cases,
        "the diff was used in {used} of {cases} cases"
    );
    eprintln!("the diff was used in {used} of {cases} cases");
}
