//! Every combination, for one path `p.txt`, of its content where the
//! operation's change starts, where it ends and on the working copy's base
//! (each absent or one of up to three contents, as canonical labels), of an
//! ignore rule for it, of the operation (cherry-pick, revert, merge), of a
//! kill while the operation writes, and of what the user does at the stop.
//! Each is run through `--abort`, and through `--abort` killed while it
//! writes and run again, following each refusal's hint. The functions are
//! called in this process against the in-memory mock server.
//!
//! What must hold for every combination:
//! - `--abort` finishes, or refuses with a hint that, followed, lets it
//!   finish; the folder then holds the base and the user's own changes;
//! - every byte the user wrote is in the folder, in the commit they made,
//!   or in a file the output lists as discarded; the count is that list's;
//! - the last run's list names every path whose edit is gone, also those
//!   a killed earlier run threw away (the kills include one after the
//!   abort's last write, before it saves), with a listed path edited
//!   between the killed run and the rerun too;
//! - discarded, kept, not reached and replaced never contradict each other
//!   or the folder: a discarded path is as the base has it, every path
//!   that differs from the base is kept.
#![cfg(unix)]

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};

use common::Mock;
use leep_cli::cache::Cache;
use leep_cli::commands::commit::{self, CommitArgs};
use leep_cli::commands::init::{self, InitArgs};
use leep_cli::commands::integrate::ABORT_WRITTEN;
use leep_cli::commands::merge::{self, MergeArgs};
use leep_cli::commands::pick::{self, CherryPickArgs, RevertArgs};
use leep_cli::commands::resolve::{self, ResolveArgs};
use leep_cli::commands::Ctx;
use leep_cli::error::CliError;
use leep_cli::state::WorkCopy;
use leep_core::stdout::capture;
use leep_core::{ChangesetId, FileKind, Hash};

const P: &str = "p.txt";
const REG: FileKind = FileKind::Regular;
const KILLED: &str = "abort table: killed at the test's point";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Op {
    Pick,
    Revert,
    Merge,
}

impl Op {
    fn name(self) -> &'static str {
        match self {
            Op::Pick => "cherry-pick",
            Op::Revert => "revert",
            Op::Merge => "merge",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Act {
    Nothing,
    Edit,
    Delete,
    TakeTheirs,
    Folder,
    EditOther,
    /// Edit `f.txt`, which always conflicts.
    EditF,
    CommitByHand,
}

const ACTS: [Act; 8] = [
    Act::Nothing,
    Act::Edit,
    Act::Delete,
    Act::TakeTheirs,
    Act::Folder,
    Act::EditOther,
    Act::EditF,
    Act::CommitByHand,
];

/// Each position absent or a label, labels numbered as they first appear.
fn tuples() -> Vec<[Option<u8>; 3]> {
    fn go(at: usize, used: u8, cur: &mut [Option<u8>; 3], out: &mut Vec<[Option<u8>; 3]>) {
        if at == 3 {
            out.push(*cur);
            return;
        }
        cur[at] = None;
        go(at + 1, used, cur, out);
        for k in 0..=used {
            cur[at] = Some(k);
            go(at + 1, used.max(k + 1), cur, out);
        }
    }
    let mut out = Vec::new();
    go(0, 0, &mut [None; 3], &mut out);
    out
}

fn body(v: Option<u8>) -> Option<String> {
    v.map(|k| format!("content {k}\n"))
}

fn f_txt(l5: &str) -> String {
    (1..=10)
        .map(|i| {
            if i == 5 {
                format!("{l5}\n")
            } else {
                format!("l{i}\n")
            }
        })
        .collect()
}

#[derive(Clone, Copy, Debug)]
struct Case {
    /// `p.txt` where the change starts, where it ends, and on the base.
    vals: [Option<u8>; 3],
    ignored: bool,
    op: Op,
}

fn seed(
    mock: &Mock,
    name: &str,
    msg: &str,
    parent: Option<ChangesetId>,
    files: &[(&str, Option<String>)],
) -> ChangesetId {
    let put: Vec<(&str, &str, FileKind)> = files
        .iter()
        .filter_map(|(p, b)| b.as_deref().map(|b| (*p, b, REG)))
        .collect();
    let del: Vec<&str> = files
        .iter()
        .filter(|(_, b)| b.is_none())
        .map(|(p, _)| *p)
        .collect();
    mock.seed_as(name, msg, parent, &put, &del)
}

struct World {
    mock: Mock,
    cache: tempfile::TempDir,
    tmp: tempfile::TempDir,
    /// What the operation is run with.
    rev: String,
    base: ChangesetId,
    /// `p.txt` on the other side of the operation.
    theirs: Option<String>,
    /// The base has an ignore rule for `p.txt`.
    ignored: bool,
}

/// The change goes from `x` to `c` at `p.txt` and from `l5` to `c5` in
/// `f.txt`; the base has `m` and `m5` (so `f.txt` always conflicts) and the
/// ignore rule. A cherry-pick and a merge take it from `side`; a revert
/// undoes it from the base's own history, where it went from `c` to `x`.
fn world(c: Case) -> World {
    let mock = Mock::start();
    let [x, cc, m] = c.vals.map(body);
    let (from, to) = match c.op {
        Op::Revert => (cc.clone(), x.clone()),
        _ => (x.clone(), cc.clone()),
    };
    let mut o = vec![("f.txt", Some(f_txt("l5"))), ("g.txt", Some("g\n".into()))];
    if from.is_some() {
        o.push((P, from.clone()));
    }
    let o = seed(&mock, "main", "O", None, &o);
    let mut change = vec![("f.txt", Some(f_txt("c5")))];
    if to != from {
        change.push((P, to.clone()));
    }
    let mut base_files = vec![("f.txt", Some(f_txt("m5")))];
    if c.ignored {
        base_files.push((".gitignore", Some(format!("{P}\n"))));
    }
    let (rev, base, theirs) = match c.op {
        Op::Revert => {
            let changed = seed(&mock, "main", "the change", Some(o), &change);
            if m != to {
                base_files.push((P, m.clone()));
            }
            let base = seed(&mock, "main", "M", Some(changed), &base_files);
            (changed.to_string(), base, from)
        }
        _ => {
            seed(&mock, "side", "the change", Some(o), &change);
            if m != from {
                base_files.push((P, m.clone()));
            }
            let base = seed(&mock, "main", "M", Some(o), &base_files);
            ("side".to_string(), base, to)
        }
    };
    World {
        mock,
        cache: tempfile::tempdir().unwrap(),
        tmp: tempfile::tempdir().unwrap(),
        rev,
        base,
        theirs,
        ignored: c.ignored,
    }
}

fn open(w: &World, dir: &Path) -> Ctx {
    Ctx {
        wc: WorkCopy::open(dir).unwrap(),
        client: leep_cli::client::Client::new(&w.mock.url),
        cache: Cache::new(w.cache.path()),
        json: true,
    }
}

fn copy_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for e in fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        let (src, dst) = (e.path(), to.join(e.file_name()));
        if e.file_type().unwrap().is_dir() {
            copy_dir(&src, &dst);
        } else {
            fs::copy(&src, &dst).unwrap();
        }
    }
}

fn walk(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut out = BTreeMap::new();
    let mut todo = vec![dir.to_path_buf()];
    while let Some(d) = todo.pop() {
        let Ok(rd) = fs::read_dir(&d) else { continue };
        for e in rd {
            let e = e.unwrap();
            let p = e.path();
            let rel = p.strip_prefix(dir).unwrap().to_string_lossy().into_owned();
            if rel == ".leep" {
                continue;
            }
            if e.file_type().unwrap().is_dir() {
                todo.push(p);
            } else {
                out.insert(rel, fs::read(&p).unwrap());
            }
        }
    }
    out
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

fn doc(out: &str) -> serde_json::Value {
    let mut last = serde_json::Value::Null;
    for v in serde_json::Deserializer::from_str(out).into_iter::<serde_json::Value>() {
        last = v.unwrap_or_else(|e| panic!("bad json {e}: {out}"));
    }
    last
}

enum Ran {
    Done(i32, serde_json::Value),
    Refused(CliError),
    Killed,
}

/// Run `f`, panicking just before the first write of `kill` if it gets
/// there, as a kill would stop it.
fn run(
    ctx: &mut Ctx,
    kill: Option<&str>,
    f: impl FnOnce(&mut Ctx) -> Result<i32, CliError>,
) -> Ran {
    let at = kill.map(str::to_string);
    let mut armed = true;
    let _hook = leep_cli::materialize::test_hook::set(move |p| {
        if armed && at.as_deref() == Some(p) {
            armed = false;
            std::panic::panic_any(KILLED);
        }
    });
    let r = catch_unwind(AssertUnwindSafe(|| capture::output(|| f(ctx))));
    match r {
        Err(p) => {
            assert_eq!(
                p.downcast_ref::<&str>().copied(),
                Some(KILLED),
                "another panic"
            );
            Ran::Killed
        }
        Ok((Ok(code), out)) => Ran::Done(code, doc(&out)),
        Ok((Err(e), _)) if e.exit_code() == 5 => Ran::Done(5, serde_json::Value::Null),
        Ok((Err(e), _)) => Ran::Refused(e),
    }
}

fn start_op(ctx: &mut Ctx, w: &World, op: Op) -> Result<i32, CliError> {
    match op {
        Op::Pick => pick::cherry_pick(
            ctx,
            &CherryPickArgs {
                rev: Some(w.rev.clone()),
                ..Default::default()
            },
        ),
        Op::Revert => pick::revert(
            ctx,
            &RevertArgs {
                rev: Some(w.rev.clone()),
                ..Default::default()
            },
        ),
        Op::Merge => merge::run(
            ctx,
            &MergeArgs {
                rev: Some(w.rev.clone()),
                author: Some("tester".into()),
                ..Default::default()
            },
        ),
    }
}

fn abort_op(ctx: &mut Ctx, op: Op) -> Result<i32, CliError> {
    match op {
        Op::Pick => pick::cherry_pick(
            ctx,
            &CherryPickArgs {
                abort: true,
                ..Default::default()
            },
        ),
        Op::Revert => pick::revert(
            ctx,
            &RevertArgs {
                abort: true,
                ..Default::default()
            },
        ),
        Op::Merge => merge::run(
            ctx,
            &MergeArgs {
                abort: true,
                ..Default::default()
            },
        ),
    }
}

struct Run<'a> {
    w: &'a World,
    dir: PathBuf,
    aside: PathBuf,
    ctx: Ctx,
    mine: Vec<(String, Vec<u8>)>,
    /// Paths the user changed to something not unique to them (a deletion,
    /// the other side's content): their own changes where they stay.
    theirs_too: BTreeSet<String>,
    committed: Option<ChangesetId>,
    /// Paths the operation never wrote: an edit of one stays in the folder.
    untouched: BTreeSet<String>,
    /// Paths moved out of the folder by following a hint.
    moved: BTreeSet<String>,
    serial: usize,
    what: String,
}

impl Run<'_> {
    fn reopen(&mut self) {
        self.ctx = open(self.w, &self.dir);
    }

    fn write(&mut self, path: &str, tag: &str) {
        self.serial += 1;
        let bytes = format!("the user's {tag} {}\n", self.serial).into_bytes();
        let abs = self.dir.join(path);
        if let Some(d) = abs.parent() {
            fs::create_dir_all(d).unwrap();
        }
        fs::write(&abs, &bytes).unwrap();
        self.mine.retain(|(p, _)| p != path);
        self.mine.push((path.to_string(), bytes));
    }

    /// An edit of `path` between a killed abort and its rerun. Writing over
    /// the user's own edit drops it by their own hand; an edit the killed
    /// run already threw away must still be named.
    fn edit_between(&mut self, path: &str) {
        let abs = self.dir.join(path);
        if abs.is_dir() {
            return;
        }
        if let Ok(now) = fs::read(&abs) {
            self.mine.retain(|(p, b)| !(p == path && contains(&now, b)));
        }
        self.serial += 1;
        let bytes = format!("the user's edit between runs {}\n", self.serial).into_bytes();
        fs::write(&abs, &bytes).unwrap();
        self.mine.push((path.to_string(), bytes));
    }

    fn move_out(&mut self, path: &str) {
        self.serial += 1;
        let to = self.aside.join(self.serial.to_string()).join(path);
        fs::create_dir_all(to.parent().unwrap()).unwrap();
        fs::rename(self.dir.join(path), &to)
            .unwrap_or_else(|e| panic!("{}: move {path}: {e}", self.what));
        self.moved.insert(path.to_string());
    }

    fn follow(&mut self, e: &CliError) -> bool {
        let hint = e.hint().unwrap_or("");
        if let Some(rest) = hint.strip_prefix("move ") {
            if let Some((paths, _)) = rest.split_once(" out of the folder") {
                for p in paths.split(' ') {
                    if fs::symlink_metadata(self.dir.join(p)).is_ok() {
                        self.move_out(p);
                    }
                }
                return true;
            }
        }
        hint.contains("looks at it anew") || hint.contains("runs it again")
    }

    fn files_of(&self, id: ChangesetId) -> BTreeMap<String, Hash> {
        self.ctx
            .client
            .files(&id, "")
            .unwrap()
            .files
            .into_iter()
            .map(|f| (f.path.to_string(), f.content))
            .collect()
    }

    fn holds(&self, id: ChangesetId, bytes: &[u8]) -> bool {
        let d = self.w.mock.data.lock().unwrap();
        d.changesets.get(&id).is_some_and(|cs| {
            cs.changes.values().any(|ch| match ch {
                leep_core::FileChange::Modify { content, .. } => {
                    d.blobs.get(content).is_some_and(|b| contains(b, bytes))
                }
                _ => false,
            })
        })
    }
}

#[derive(Default)]
struct Count {
    setups: usize,
    runs: usize,
    op_kills: usize,
    abort_kills: usize,
    refusals_followed: usize,
    discarded: usize,
    kept: usize,
    replaced: usize,
}

#[test]
fn every_combination_at_a_stop_keeps_the_users_other_work() {
    let quiet = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if info.payload().downcast_ref::<&str>().copied() != Some(KILLED) {
            quiet(info);
        }
    }));
    let mut cases = Vec::new();
    for vals in tuples() {
        for ignored in [false, true] {
            for op in [Op::Pick, Op::Revert, Op::Merge] {
                cases.push(Case { vals, ignored, op });
            }
        }
    }
    let threads = std::thread::available_parallelism().map_or(2, |n| n.get().min(8));
    let next = std::sync::atomic::AtomicUsize::new(0);
    let counts: Vec<Count> = std::thread::scope(|sc| {
        let hs: Vec<_> = (0..threads)
            .map(|_| {
                sc.spawn(|| {
                    let mut n = Count::default();
                    loop {
                        let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let Some(c) = cases.get(i) else { break n };
                        one_case(*c, &mut n);
                    }
                })
            })
            .collect();
        hs.into_iter().map(|h| h.join().unwrap()).collect()
    });
    let mut n = Count::default();
    for c in counts {
        n.setups += c.setups;
        n.runs += c.runs;
        n.op_kills += c.op_kills;
        n.abort_kills += c.abort_kills;
        n.refusals_followed += c.refusals_followed;
        n.discarded += c.discarded;
        n.kept += c.kept;
        n.replaced += c.replaced;
    }
    println!(
        "abort table: {} setups, {} runs ({} with the operation killed while it wrote, {} \
         with the abort killed and run again), {} refusals followed, {} paths discarded, {} \
         kept, {} put back by a killed run and edited since",
        n.setups,
        n.runs,
        n.op_kills,
        n.abort_kills,
        n.refusals_followed,
        n.discarded,
        n.kept,
        n.replaced
    );
    assert!(n.runs > 1000 && n.op_kills > 0 && n.abort_kills > 0 && n.replaced > 0);
}

fn one_case(c: Case, n: &mut Count) {
    let w = world(c);
    n.setups += 1;
    let before = w.tmp.path().join("before");
    let init = InitArgs {
        profile: None,
        target_ref: "main".into(),
        prefixes: vec![],
        dir: Some(before.clone()),
    };
    let cache = Cache::new(w.cache.path());
    let made = capture::output(|| init::run(&init, &w.mock.url, None, false, cache, false));
    made.0.unwrap();
    let mut k = 0;
    for op_kill in [None, Some(P), Some("f.txt")] {
        for abort_kill in [None, Some(P), Some("f.txt"), Some(ABORT_WRITTEN)] {
            let betweens: &[Option<&str>] = match abort_kill {
                None => &[None],
                Some(_) => &[None, Some(P), Some("f.txt")],
            };
            for act in ACTS {
                for &between in betweens {
                    k += 1;
                    let what = format!(
                        "{c:?} op kill {op_kill:?} {act:?} abort kill {abort_kill:?} edit \
                         between {between:?}"
                    );
                    let kills = (op_kill, abort_kill, between);
                    one_run(&w, c, &before, k, kills, act, &what, n);
                }
            }
        }
    }
}

/// `kills`: where the operation is killed, where the abort is, and the
/// path edited between the killed abort and its rerun.
#[allow(clippy::too_many_arguments)]
fn one_run(
    w: &World,
    c: Case,
    before: &Path,
    k: usize,
    kills: (Option<&str>, Option<&str>, Option<&str>),
    act: Act,
    what: &str,
    n: &mut Count,
) {
    let (op_kill, abort_kill, between) = kills;
    let dir = w.tmp.path().join(format!("run{k}"));
    copy_dir(before, &dir);
    let mut r = Run {
        w,
        aside: w.tmp.path().join(format!("aside{k}")),
        ctx: open(w, &dir),
        dir,
        mine: Vec::new(),
        theirs_too: BTreeSet::new(),
        committed: None,
        untouched: BTreeSet::new(),
        moved: BTreeSet::new(),
        serial: 0,
        what: what.to_string(),
    };
    let cut = match run(&mut r.ctx, op_kill, |ctx| start_op(ctx, w, c.op)) {
        Ran::Done(5, _) if op_kill.is_some() => return, // never got there: as without
        Ran::Done(5, _) => false,
        Ran::Killed => {
            n.op_kills += 1;
            r.reopen();
            true
        }
        Ran::Done(code, d) => panic!("{what}: the operation ended {code} without a stop: {d}"),
        Ran::Refused(e) => panic!("{what}: the operation refused: {e} ({:?})", e.hint()),
    };
    let at_stop = fs::read(r.dir.join(P)).ok();
    // g.txt is never the operation's; p.txt is not when it was cut off
    // before it (it writes in path order, f.txt first) or does not change it.
    r.untouched.insert("g.txt".into());
    let st = &r.ctx.wc.state;
    let wrote = st
        .merge_in_progress
        .as_ref()
        .and_then(|m| m.wrote.clone())
        .or_else(|| st.pick_in_progress.as_ref().and_then(|p| p.wrote.clone()))
        .unwrap_or_default();
    if cut || !wrote.contains_key(P) {
        r.untouched.insert(P.into());
    }
    match act {
        Act::Nothing => {}
        Act::Edit => r.write(P, "edit"),
        Act::Delete => {
            if at_stop.is_none() {
                return;
            }
            fs::remove_file(r.dir.join(P)).unwrap();
            r.theirs_too.insert(P.to_string());
        }
        Act::TakeTheirs => {
            if at_stop.as_deref() == w.theirs.as_deref().map(str::as_bytes) {
                return;
            }
            match &w.theirs {
                Some(b) => fs::write(r.dir.join(P), b).unwrap(),
                None => fs::remove_file(r.dir.join(P)).unwrap(),
            }
            r.theirs_too.insert(P.to_string());
        }
        Act::Folder => {
            let _ = fs::remove_file(r.dir.join(P));
            r.write(&format!("{P}/inner.txt"), "folder");
        }
        Act::EditOther => r.write("g.txt", "edit of g"),
        Act::EditF => r.write("f.txt", "edit of f"),
        Act::CommitByHand => {
            let st = &r.ctx.wc.state;
            let paths: Vec<String> = st
                .conflicts
                .iter()
                .chain(&st.unresolved)
                .cloned()
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            for p in &paths {
                r.write(p, "resolution");
            }
            if !paths.is_empty() {
                let a = ResolveArgs {
                    paths,
                    force: false,
                    ours: false,
                    theirs: false,
                    discard_unkept: false,
                    into: None,
                };
                capture::output(|| resolve::run(&mut r.ctx, &a))
                    .0
                    .unwrap_or_else(|e| panic!("{what}: resolve: {e}"));
            }
            r.write(P, "commit");
            let a = CommitArgs {
                message: vec!["by hand".into()],
                ..Default::default()
            };
            let made = capture::output(|| commit::run(&mut r.ctx, &a)).0;
            match (made, cut) {
                (Ok(_), false) => {
                    // The commit ends it: nothing is left to abort, and the
                    // user's bytes are in the commit.
                    let id = r.ctx.wc.state.base.unwrap();
                    let out = run(&mut r.ctx, None, |ctx| abort_op(ctx, c.op));
                    assert!(
                        matches!(&out, Ran::Refused(e) if e.message().contains("in progress")),
                        "{what}: an abort after the commit"
                    );
                    // In the commit, or (an ignored file of the user's own,
                    // which no commit takes) still in the folder.
                    let disk = walk(&r.dir);
                    for (p, b) in &r.mine {
                        let here = disk.get(p).is_some_and(|d| d == b);
                        assert!(r.holds(id, b) || here, "{what}: {p} is not in the commit");
                    }
                    n.runs += 1;
                    return;
                }
                (Err(e), true) => {
                    // Cut off: the commit refuses and names the abort.
                    assert!(
                        e.hint().is_some_and(|h| h.contains(&format!("`leep {} --abort`", c.op.name()))),
                        "{what}: commit after a cut-off: {e} ({:?})",
                        e.hint()
                    );
                }
                (Ok(_), true) => panic!("{what}: a commit went through after a cut-off"),
                (Err(e), false) => panic!("{what}: commit by hand: {e} ({:?})", e.hint()),
            }
        }
    }
    n.runs += 1;
    match abort_kill {
        None => {}
        Some(_) => match run(&mut r.ctx, abort_kill, |ctx| abort_op(ctx, c.op)) {
            Ran::Killed => {
                n.abort_kills += 1;
                r.reopen();
                if let Some(p) = between {
                    r.edit_between(p);
                }
            }
            Ran::Done(0, _) => return, // never got there: as without
            Ran::Refused(e) => {
                assert!(
                    r.follow(&e),
                    "{what}: --abort refused with no way past: {e} ({:?})",
                    e.hint()
                );
                n.refusals_followed += 1;
                r.reopen();
            }
            Ran::Done(code, d) => panic!("{what}: --abort ended {code}: {d}"),
        },
    }
    let mut done = None;
    for _ in 0..5 {
        match run(&mut r.ctx, None, |ctx| abort_op(ctx, c.op)) {
            Ran::Done(0, d) => {
                done = Some(d);
                break;
            }
            Ran::Refused(e) => {
                assert!(
                    r.follow(&e),
                    "{what}: --abort refused with no way past: {e} ({:?})",
                    e.hint()
                );
                n.refusals_followed += 1;
                r.reopen();
            }
            Ran::Done(code, d) => panic!("{what}: --abort ended {code}: {d}"),
            Ran::Killed => unreachable!(),
        }
    }
    let d = done.unwrap_or_else(|| panic!("{what}: --abort never finished"));
    check(&r, &d, n);
}

fn strings(v: &serde_json::Value) -> Vec<String> {
    v.as_array()
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

fn check(r: &Run, d: &serde_json::Value, n: &mut Count) {
    let what = &r.what;
    let st = &r.ctx.wc.state;
    assert!(
        st.merge_in_progress.is_none() && st.pick_in_progress.is_none(),
        "{what}: still in progress"
    );
    assert!(st.overlaying.is_none() && st.conflicts.is_empty(), "{what}");
    assert!(
        st.unresolved.is_empty() && st.sides.is_empty(),
        "{what}: a conflict is still recorded"
    );
    assert_eq!(st.base, Some(r.w.base), "{what}");
    let gone = strings(&d["discarded_paths"]);
    let kept = strings(&d["kept_paths"]);
    let not_reached = strings(&d["not_reached_paths"]);
    let replaced = strings(&d["replaced_paths"]);
    assert_eq!(
        d["discarded"].as_u64(),
        Some(gone.len() as u64),
        "{what}: {d}"
    );
    assert!(
        gone.iter().all(|g| !kept.contains(g)),
        "{what}: a path both discarded and kept: {d}"
    );
    n.discarded += gone.len();
    n.kept += kept.len();
    n.replaced += replaced.len();
    // The lists agree with each other.
    for p in &gone {
        assert!(
            !not_reached.contains(p) && !replaced.contains(p),
            "{what}: {p} both discarded and kept: {d}"
        );
    }
    for p in not_reached.iter().chain(&replaced) {
        assert!(
            kept.contains(p),
            "{what}: {p} kept but not in kept_paths: {d}"
        );
    }
    // The folder: the base, and the user's own changes.
    let disk = walk(&r.dir);
    let is_mine = |b: &[u8]| r.mine.iter().any(|(_, m)| contains(b, m));
    let base = r.files_of(r.w.base);
    for (p, h) in &base {
        match disk.get(p) {
            Some(b) if Hash::of_blob(b) == *h || is_mine(b) => {}
            _ if r.theirs_too.contains(p) => {}
            None if disk.keys().any(|k| k.starts_with(&format!("{p}/"))) => {}
            other => panic!(
                "{what}: {p} is {:?}, not as the base has it ({d})",
                other.map(|b| String::from_utf8_lossy(b).into_owned())
            ),
        }
    }
    for (p, b) in &disk {
        assert!(
            base.contains_key(p) || is_mine(b) || r.theirs_too.contains(p),
            "{what}: {p} is left, neither the base's nor the user's: {:?} ({d})",
            String::from_utf8_lossy(b)
        );
    }
    // An edit where the operation never wrote stays, and is not discarded.
    for (path, bytes) in &r.mine {
        let top = path.split('/').next().unwrap_or(path);
        if r.untouched.contains(top) {
            assert!(
                disk.get(path).is_some_and(|b| b == bytes),
                "{what}: the user's {path}, which the operation never wrote, is not kept ({d})"
            );
            assert!(
                !gone.iter().any(|g| g == top),
                "{what}: {top} discarded ({d})"
            );
        }
    }
    // And with the folder: a discarded path is as the base has it, and
    // every path that differs from the base is kept (but an ignored file
    // the base lacks, which status does not list).
    let differs = |p: &str| disk.get(p).map(|b| Hash::of_blob(b)) != base.get(p).copied();
    for p in &gone {
        assert!(
            !differs(p),
            "{what}: {p} discarded but not as the base has it: {d}"
        );
    }
    let paths: BTreeSet<&String> = base.keys().chain(disk.keys()).collect();
    for p in paths {
        let under = p == P || p.starts_with(&format!("{P}/"));
        let hidden = r.w.ignored && under && !base.contains_key(p);
        if differs(p) && !hidden {
            assert!(
                kept.contains(p),
                "{what}: {p} differs from the base, not in kept: {d}"
            );
        }
    }
    for p in &kept {
        assert!(
            differs(p),
            "{what}: {p} in kept_paths, as the base has it: {d}"
        );
    }
    // Every edit no longer in the folder, and not moved out by the test,
    // is in the last run's list, whichever run threw it away.
    for (path, bytes) in &r.mine {
        let top = path.split('/').next().unwrap_or(path);
        if disk.get(path) != Some(bytes) && !r.moved.contains(top) && !r.moved.contains(path) {
            assert!(
                gone.iter().chain(&replaced).any(|g| g == top || g == path),
                "{what}: the user's {path} is gone and not named as discarded ({d})"
            );
        }
    }
    // Every byte the user wrote.
    let aside = walk(&r.aside);
    for (path, bytes) in &r.mine {
        let found = disk
            .values()
            .chain(aside.values())
            .any(|b| contains(b, bytes))
            || gone.iter().chain(&replaced).any(|g| g == path)
            || r.committed.is_some_and(|c| r.holds(c, bytes));
        assert!(
            found,
            "{what}: the user's {:?} at {path} is lost ({d})",
            String::from_utf8_lossy(bytes)
        );
    }
}
