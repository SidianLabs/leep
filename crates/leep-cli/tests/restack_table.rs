//! Every combination, for one path `p.txt`, of its content on A's tip (the
//! branch's base), on the target, on B's first and on B's second commit
//! (each absent or one of up to four contents, as canonical labels), of
//! which of B's commits conflicts elsewhere (so the stop is at the first or
//! the second copy), of an ignore rule for it, of whether B makes it
//! executable, and of what the user does at the stop (making it executable,
//! or not, among them). Each is run through `--abort`, through `--abort` killed at each
//! of its points and run again, and through `--continue` the same way,
//! following each refusal's hint. The restack functions are called in this
//! process against the in-memory mock server, so the whole table stays fast.
//!
//! What must hold for every combination:
//! - `--abort` finishes, or refuses with a hint that, followed, lets it
//!   finish; the folder then holds B's tip and the user's own files;
//! - `--continue` finishes, stops again or refuses with a hint that works,
//!   and never leaves out a commit of B that it does not name;
//! - every byte the user wrote is in the folder, in a commit named or
//!   published, or in a file the output lists as discarded, and so is a
//!   mode the user set;
//! - the working copy's record is its base's files, kinds included, so no
//!   change of the user's is taken into it unseen.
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
use leep_cli::commands::resolve::{self, ResolveArgs};
use leep_cli::commands::restack::{self, test_hook, RestackArgs};
use leep_cli::commands::Ctx;
use leep_cli::error::CliError;
use leep_cli::state::WorkCopy;
use leep_core::changeset::EXTRA_REBASED_FROM;
use leep_core::stdout::capture;
use leep_core::{ChangesetId, FileKind, Hash};

const P: &str = "p.txt";
const REG: FileKind = FileKind::Regular;
const EXEC: FileKind = FileKind::Executable;

const ABORT_KILLS: &[&str] = &[
    "abort-saved",
    "abort-removed",
    "abort-materialize:p.txt",
    "abort-materialize:f.txt",
    "abort-materialized",
];

const CONTINUE_KILLS: &[&str] = &[
    "copying",
    "copied",
    "stop-journal",
    "stop-moving:p.txt",
    "stop-moved",
    "stop-writing:p.txt",
    "stop-writing:f.txt",
    "journal",
    "created",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Act {
    Nothing,
    Edit,
    Delete,
    TakeB,
    Folder,
    CommitByHand,
    /// Flip the exec bit of what is at `p.txt`, its content as it is.
    Chmod,
}

const ACTS: [Act; 7] = [
    Act::Nothing,
    Act::Edit,
    Act::Delete,
    Act::TakeB,
    Act::Folder,
    Act::CommitByHand,
    Act::Chmod,
];

/// Each of the four positions absent or a label, labels numbered in the
/// order they first appear: every way the four can be equal or differ.
fn tuples() -> Vec<[Option<u8>; 4]> {
    fn go(at: usize, used: u8, cur: &mut [Option<u8>; 4], out: &mut Vec<[Option<u8>; 4]>) {
        if at == 4 {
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
    go(0, 0, &mut [None; 4], &mut out);
    out
}

fn body(v: Option<u8>) -> Option<String> {
    v.map(|k| format!("content {k}\n"))
}

/// `f.txt`: ten lines, with lines 2 and 5 as given.
fn f_txt(l2: &str, l5: &str) -> String {
    (1..=10)
        .map(|i| match i {
            2 => format!("{l2}\n"),
            5 => format!("{l5}\n"),
            _ => format!("l{i}\n"),
        })
        .collect()
}

#[derive(Clone, Copy, Debug)]
struct Case {
    /// `p.txt` on A's tip, the target, B1 and B2.
    vals: [Option<u8>; 4],
    /// Which of B's commits conflicts in `f.txt`: 1 or 2.
    carrier: u8,
    ignored: bool,
    /// B1 makes `p.txt` executable where it has it, and B2 keeps it so.
    b_exec: bool,
}

struct World {
    mock: Mock,
    cache: tempfile::TempDir,
    tmp: tempfile::TempDir,
    b: [ChangesetId; 2],
}

/// Seed `files` (a `None` body deletes) as a commit on `parent`, on `name`.
fn seed(
    mock: &Mock,
    name: &str,
    msg: &str,
    parent: Option<ChangesetId>,
    files: &[(&str, Option<String>)],
) -> ChangesetId {
    seed_kinds(mock, name, msg, parent, files, false)
}

/// [`seed`], with `p.txt` executable when `exec`.
fn seed_kinds(
    mock: &Mock,
    name: &str,
    msg: &str,
    parent: Option<ChangesetId>,
    files: &[(&str, Option<String>)],
    exec: bool,
) -> ChangesetId {
    let kind = |p: &str| if exec && p == P { EXEC } else { REG };
    let put: Vec<(&str, &str, FileKind)> = files
        .iter()
        .filter_map(|(p, b)| b.as_deref().map(|b| (*p, b, kind(p))))
        .collect();
    let del: Vec<&str> = files
        .iter()
        .filter(|(_, b)| b.is_none())
        .map(|(p, _)| *p)
        .collect();
    mock.seed_as(name, msg, parent, &put, &del)
}

/// A1 on O; main squashes it as S and moves on as M (line 5, `p.txt` as the
/// target has it, and the ignore rule); B1 and B2 on A1. Only paths that
/// change are written, so a deletion is only of a file that is there.
fn world(c: Case) -> World {
    let mock = Mock::start();
    mock.data.lock().unwrap().land_ids = true;
    let [a, t, b1, b2] = c.vals.map(body);
    let mut o = vec![("f.txt", Some(f_txt("l2", "l5")))];
    if a.is_some() {
        o.push((P, a.clone()));
    }
    let o = seed(&mock, "main", "O", None, &o);
    let a1 = seed(
        &mock,
        "review/a",
        "A1",
        Some(o),
        &[("f.txt", Some(f_txt("a1", "l5")))],
    );
    let s = seed(
        &mock,
        "main",
        "A squash",
        Some(o),
        &[("f.txt", Some(f_txt("a1", "l5")))],
    );
    let mut m = vec![("f.txt", Some(f_txt("a1", "m5")))];
    if t != a {
        m.push((P, t.clone()));
    }
    if c.ignored {
        m.push((".gitignore", Some(format!("{P}\n"))));
    }
    seed(&mock, "main", "M", Some(s), &m);
    let mut f1 = vec![("h.txt", Some("h1\n".to_string()))];
    if b1 != a || (c.b_exec && b1.is_some()) {
        f1.push((P, b1.clone()));
    }
    if c.carrier == 1 {
        f1.push(("f.txt", Some(f_txt("a1", "b5"))));
    }
    let b1_id = seed_kinds(&mock, "review/b", "B1", Some(a1), &f1, c.b_exec);
    let mut f2 = vec![("g.txt", Some("g2\n".to_string()))];
    if b2 != b1 {
        f2.push((P, b2.clone()));
    }
    if c.carrier == 2 {
        f2.push(("f.txt", Some(f_txt("a1", "b5"))));
    }
    let b2_id = seed_kinds(&mock, "review/b", "B2", Some(b1_id), &f2, c.b_exec);
    World {
        mock,
        cache: tempfile::tempdir().unwrap(),
        tmp: tempfile::tempdir().unwrap(),
        b: [b1_id, b2_id],
    }
}

fn args(abort: bool, go_on: bool) -> RestackArgs {
    RestackArgs {
        onto: None,
        name: None,
        after: None,
        force: false,
        dry_run: false,
        go_on,
        abort,
        discard_unkept: false,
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

/// Every file below `dir` but `.leep`, by path relative to it.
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

/// The JSON document a run printed (the last, if more).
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

/// Run restack with `a`, killed at `kill` if it gets there.
fn run(ctx: &mut Ctx, a: &RestackArgs, kill: Option<&str>) -> Ran {
    test_hook::kill_at(kill);
    let r = catch_unwind(AssertUnwindSafe(|| {
        capture::output(|| restack::run(ctx, a))
    }));
    test_hook::kill_at(None);
    match r {
        Err(p) => {
            assert_eq!(
                p.downcast_ref::<&str>().copied(),
                Some(test_hook::KILLED),
                "a panic that is not the test's kill"
            );
            Ran::Killed
        }
        Ok((Ok(code), out)) => Ran::Done(code, doc(&out)),
        // Exit 5 as an error: conflicts left to resolve (callers that need
        // a real stop check the recorded pick).
        Ok((Err(e), _)) if e.exit_code() == 5 => Ran::Done(5, serde_json::Value::Null),
        Ok((Err(e), _)) => Ran::Refused(e),
    }
}

/// One run of a case from the stop: the folder, what the user wrote, where
/// they put files the hints said to move, and the commits named.
struct Run<'a> {
    w: &'a World,
    dir: PathBuf,
    aside: PathBuf,
    ctx: Ctx,
    /// Bytes only the user wrote, and the path they wrote them at.
    mine: Vec<(String, Vec<u8>)>,
    /// Files the user wrote with B's content: theirs where they stay.
    took: Vec<(String, Vec<u8>)>,
    /// Paths whose exec bit the user set, with what they set it to.
    modes: Vec<(String, bool)>,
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
        // What the user wrote there before, they replaced themselves.
        self.mine.retain(|(p, _)| p != path);
        self.mine.push((path.to_string(), bytes));
    }

    fn commit(&mut self) -> Result<(), CliError> {
        let a = CommitArgs {
            message: vec!["by hand".into()],
            ..Default::default()
        };
        capture::output(|| commit::run(&mut self.ctx, &a))
            .0
            .map(|_| ())
    }

    /// Resolve every conflict with the user's own bytes.
    fn resolve_all(&mut self) {
        let st = &self.ctx.wc.state;
        let paths: Vec<String> = st
            .conflicts
            .iter()
            .chain(&st.unresolved)
            .cloned()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        if paths.is_empty() {
            return;
        }
        for p in &paths {
            if self.dir.join(p).is_dir() {
                self.move_out(p);
            }
            self.write(p, "resolution");
        }
        let a = ResolveArgs {
            paths,
            force: false,
            ours: false,
            theirs: false,
            discard_unkept: false,
            into: None,
        };
        let r = capture::output(|| resolve::run(&mut self.ctx, &a)).0;
        r.unwrap_or_else(|e| panic!("{}: resolve: {e}", self.what));
    }

    fn move_out(&mut self, path: &str) {
        // Moved aside, the file keeps the mode the user set.
        self.modes.retain(|(p, _)| p != path);
        self.serial += 1;
        let to = self.aside.join(self.serial.to_string()).join(path);
        let from = self.dir.join(path);
        fs::create_dir_all(to.parent().unwrap()).unwrap();
        fs::rename(&from, &to).unwrap_or_else(|e| panic!("{}: move {path}: {e}", self.what));
    }

    /// A file the hint says to move out or restore: an untracked one is
    /// moved out; a tracked one is copied aside, then put back as recorded
    /// (`leep restore`, which works from the current directory).
    fn set_aside(&mut self, p: &str) {
        let rec = self.ctx.wc.state.files.get(p).map(|f| (f.content, f.kind));
        let Some((h, kind)) = rec else {
            if self.dir.join(p).exists() {
                self.move_out(p);
            }
            return;
        };
        if self.dir.join(p).is_dir() {
            self.move_out(p);
        } else if self.dir.join(p).is_file() {
            self.serial += 1;
            let to = self.aside.join(self.serial.to_string()).join(p);
            fs::create_dir_all(to.parent().unwrap()).unwrap();
            fs::copy(self.dir.join(p), to).unwrap();
        }
        let blob = self.w.mock.data.lock().unwrap().blobs[&h].clone();
        fs::write(self.dir.join(p), blob).unwrap();
        // `leep restore` puts the mode back too: the user chose to drop it.
        set_exec(&self.dir.join(p), kind == EXEC);
        self.modes.retain(|(m, _)| m != p);
    }

    /// Move `p` out of the folder, whatever it is, if it is there.
    fn set_aside_whole(&mut self, p: &str) {
        if fs::symlink_metadata(self.dir.join(p)).is_ok() {
            self.move_out(p);
        }
    }

    /// Follow a refusal's hint. False when it names no way this test knows.
    fn follow(&mut self, e: &CliError) -> bool {
        let (msg, hint) = (e.message().to_string(), e.hint().unwrap_or("").to_string());
        let mut moved = false;
        for part in hint.split("; ") {
            if let Some(rest) = part.strip_prefix("move ") {
                if let Some((paths, _)) = rest.split_once(" out of the folder") {
                    for p in paths.split(' ') {
                        self.set_aside_whole(p);
                    }
                    moved = true;
                }
            }
        }
        if moved {
            return true;
        }
        if let Some(rest) = msg.strip_prefix("untracked file ") {
            if let Some((p, _)) = rest.split_once(" would be overwritten") {
                if hint.contains("move it out") {
                    self.move_out(p);
                    return true;
                }
            }
        }
        // Files the stop did not touch: moved out, so the mock server never
        // rebases onto a tree with a file and a folder at one path (a real
        // server stops on that). Commits by hand have their own act.
        if hint.contains("move them out of the folder") {
            if let Some((paths, _)) = msg.split_once(" changed, but neither") {
                for p in paths.split(", ") {
                    self.set_aside(p);
                }
                return true;
            }
        }
        if hint.contains("`leep commit` it") || hint.contains("`leep commit` them") {
            self.commit()
                .unwrap_or_else(|c| panic!("{}: following {hint:?}: commit: {c}", self.what));
            return true;
        }
        hint.contains("`leep restack --abort` again")
            || hint.contains("runs it again")
            || hint.contains("run it again")
    }

    fn mine_found(&self, path: &str, bytes: &[u8], named: &[ChangesetId], gone: &[String]) -> bool {
        let here = walk(&self.dir)
            .values()
            .chain(walk(&self.aside).values())
            .any(|b| contains(b, bytes));
        here || gone.iter().any(|g| g == path) || named.iter().any(|c| self.holds(*c, bytes))
    }

    /// Whether `id` or one of its parents up to main's head holds `bytes`.
    fn holds(&self, id: ChangesetId, bytes: &[u8]) -> bool {
        let d = self.w.mock.data.lock().unwrap();
        let main = d.refs["main"];
        let mut todo = vec![id];
        let mut seen = BTreeSet::new();
        while let Some(c) = todo.pop() {
            if c == main || !seen.insert(c) {
                continue;
            }
            let Some(cs) = d.changesets.get(&c) else {
                continue;
            };
            for ch in cs.changes.values() {
                if let leep_core::FileChange::Modify { content, .. } = ch {
                    if d.blobs.get(content).is_some_and(|b| contains(b, bytes)) {
                        return true;
                    }
                }
            }
            todo.extend(cs.parents.iter().copied());
        }
        false
    }

    /// The files of `id`, by path.
    fn files_of(&self, id: ChangesetId) -> BTreeMap<String, Hash> {
        self.kinds_of(id)
            .into_iter()
            .map(|(p, (h, _))| (p, h))
            .collect()
    }

    /// The files of `id`, by path, with their kinds.
    fn kinds_of(&self, id: ChangesetId) -> BTreeMap<String, (Hash, FileKind)> {
        self.ctx
            .client
            .files(&id, "")
            .unwrap()
            .files
            .into_iter()
            .map(|f| (f.path.to_string(), (f.content, f.kind)))
            .collect()
    }

    /// The folder holds `tip`'s files, and what else is there is the user's;
    /// the record is `tip`'s files, kinds included.
    fn check_folder(&self, tip: ChangesetId, may_lack: Option<&str>) {
        let disk = walk(&self.dir);
        let is_mine = |b: &[u8]| self.mine.iter().any(|(_, m)| contains(b, m));
        let rec: BTreeMap<String, (Hash, FileKind)> = self
            .ctx
            .wc
            .state
            .files
            .iter()
            .map(|(p, f)| (p.clone(), (f.content, f.kind)))
            .collect();
        assert_eq!(
            rec,
            self.kinds_of(tip),
            "{}: the record is not {tip}'s",
            self.what
        );
        for (p, (h, kind)) in self.kinds_of(tip) {
            let set = self.modes.iter().any(|(m, _)| *m == p);
            if let Some(b) = disk.get(&p) {
                if Hash::of_blob(b) == h && !set {
                    assert_eq!(
                        is_exec(&self.dir.join(&p)),
                        kind == EXEC,
                        "{}: {p} holds {tip}'s content but not its kind",
                        self.what
                    );
                }
            }
            match disk.get(&p) {
                Some(b) if Hash::of_blob(b) == h || is_mine(b) => {}
                None if may_lack == Some(p.as_str()) => {}
                None if disk.keys().any(|k| k.starts_with(&format!("{p}/"))) => {}
                other => panic!(
                    "{}: {p} is {:?}, not as {tip} has it",
                    self.what,
                    other.map(|b| String::from_utf8_lossy(b).into_owned())
                ),
            }
        }
        let theirs = self.files_of(tip);
        for (p, b) in &disk {
            let took = self.took.iter().any(|(t, tb)| t == p && tb == b);
            assert!(
                theirs.contains_key(p) || is_mine(b) || took,
                "{}: {p} is left, neither {tip}'s nor the user's: {:?}",
                self.what,
                String::from_utf8_lossy(b)
            );
        }
    }
}

#[derive(Default)]
struct Count {
    setups: usize,
    stops: usize,
    aborts: usize,
    abort_kills: usize,
    continues: usize,
    continue_kills: usize,
    refusals_followed: usize,
    finished: usize,
    stopped_again: usize,
    /// First stops blocked by a file in the way, passed as the hint says.
    blocked: usize,
    /// Runs where the user set a mode of their own on `p.txt`.
    modes: usize,
}

#[test]
fn every_combination_at_a_stop_keeps_the_users_work() {
    // The test's kills are panics; keep their noise out of the output.
    let quiet = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if info.payload().downcast_ref::<&str>().copied() != Some(test_hook::KILLED) {
            quiet(info);
        }
    }));
    let mut cases = Vec::new();
    for vals in tuples() {
        for carrier in [1, 2] {
            for ignored in [false, true] {
                // B's exec bit in a smaller set: without the ignore rule.
                for b_exec in [false, true] {
                    if b_exec && (ignored || vals[2].is_none()) {
                        continue;
                    }
                    cases.push(Case {
                        vals,
                        carrier,
                        ignored,
                        b_exec,
                    });
                }
            }
        }
    }
    // The hooks and the capture are per thread, so the cases spread over
    // threads; each has its own server.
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
        n.stops += c.stops;
        n.aborts += c.aborts;
        n.abort_kills += c.abort_kills;
        n.continues += c.continues;
        n.continue_kills += c.continue_kills;
        n.refusals_followed += c.refusals_followed;
        n.finished += c.finished;
        n.stopped_again += c.stopped_again;
        n.blocked += c.blocked;
        n.modes += c.modes;
    }
    println!(
        "restack table: {} setups, {} stopped; {} aborts ({} killed and run again), {} \
         continues ({} killed), {} refusals followed, {} finished, {} stopped again, {} \
         first stops blocked by a file in the way and passed as the hint says, {} runs \
         with a mode the user set",
        n.setups,
        n.stops,
        n.aborts,
        n.abort_kills,
        n.continues,
        n.continue_kills,
        n.refusals_followed,
        n.finished,
        n.stopped_again,
        n.blocked,
        n.modes
    );
    assert!(n.stops > 100 && n.abort_kills > 0 && n.continue_kills > 0 && n.blocked > 0);
    assert!(n.modes > 0);
}

fn one_case(c: Case, n: &mut Count) {
    let w = world(c);
    n.setups += 1;
    // The target has p.txt and B's tip does not: the stop writes it.
    if c.vals[1].is_some() && c.vals[3].is_none() && wanted(&format!("{c:?} blocked")) {
        blocked(&w, c, n);
    }
    let stop = w.tmp.path().join("stop");
    let init = InitArgs {
        profile: None,
        target_ref: "review/b".into(),
        prefixes: vec![],
        dir: Some(stop.clone()),
    };
    let cache = Cache::new(w.cache.path());
    let made = capture::output(|| init::run(&init, &w.mock.url, None, false, cache, false));
    let (mut ctx, _) = made.0.unwrap();
    ctx.json = true;
    match run(&mut ctx, &args(false, false), None) {
        Ran::Done(5, _) => {}
        Ran::Done(code, d) => panic!("{c:?}: restack ended {code} without a stop: {d}"),
        Ran::Refused(e) => panic!("{c:?}: restack refused: {e}"),
        Ran::Killed => unreachable!(),
    }
    n.stops += 1;
    let refs = w.mock.data.lock().unwrap().refs.clone();
    let at_stop = fs::read(stop.join(P)).ok();
    let b2 = body(c.vals[3]);
    let mut k = 0;
    for act in ACTS {
        let skip = match act {
            Act::Delete | Act::Chmod => at_stop.is_none(),
            Act::TakeB => at_stop.as_deref() == b2.as_deref().map(str::as_bytes),
            _ => false,
        };
        if skip {
            continue;
        }
        let kills = std::iter::once(None).chain(ABORT_KILLS.iter().map(|k| Some(*k)));
        for kill in kills {
            k += 1;
            let what = format!("{c:?} {act:?} abort kill {kill:?}");
            if !wanted(&what) {
                continue;
            }
            w.mock.data.lock().unwrap().refs = refs.clone();
            let mut r = start(&w, &stop, k, act, c, &what);
            n.modes += usize::from(!r.modes.is_empty());
            abort_and_check(&mut r, kill, act, &at_stop, b2.as_deref(), n);
        }
        let kills = std::iter::once(None).chain(CONTINUE_KILLS.iter().map(|k| Some(*k)));
        for kill in kills {
            k += 1;
            let what = format!("{c:?} {act:?} continue kill {kill:?}");
            if !wanted(&what) {
                continue;
            }
            w.mock.data.lock().unwrap().refs = refs.clone();
            let mut r = start(&w, &stop, k, act, c, &what);
            n.modes += usize::from(!r.modes.is_empty());
            continue_and_check(&mut r, kill, act, &at_stop, b2.as_deref(), n);
        }
    }
}

/// `RESTACK_TABLE_ONLY=TEXT` runs only the runs whose description holds it,
/// and says what each step did.
fn wanted(what: &str) -> bool {
    std::env::var("RESTACK_TABLE_ONLY").map_or(true, |o| what.contains(&o))
}

fn trace(r: &Run, step: &str) {
    if std::env::var("RESTACK_TABLE_ONLY").is_ok() {
        let st = &r.ctx.wc.state;
        eprintln!(
            "{}: {step}\n  disk {:?}\n  conflicts {:?} unresolved {:?} pick {:?} restack {:?}",
            r.what,
            walk(&r.dir)
                .into_iter()
                .map(|(p, b)| (p, String::from_utf8_lossy(&b).into_owned()))
                .collect::<Vec<_>>(),
            st.conflicts,
            st.unresolved,
            st.pick_in_progress.as_ref().map(|p| p.from),
            st.restack
                .as_ref()
                .map(|j| (&j.left, &j.copied, &j.stop_paths, &j.aborting)),
        );
    }
}

/// A copy of the stopped folder, with the user's act done.
fn start<'a>(w: &'a World, stop: &Path, k: usize, act: Act, c: Case, what: &str) -> Run<'a> {
    let dir = w.tmp.path().join(format!("run{k}"));
    copy_dir(stop, &dir);
    let mut r = Run {
        w,
        aside: w.tmp.path().join(format!("aside{k}")),
        ctx: open(w, &dir),
        dir,
        mine: Vec::new(),
        took: Vec::new(),
        modes: Vec::new(),
        serial: 0,
        what: what.to_string(),
    };
    match act {
        Act::Nothing => {}
        Act::Edit => r.write(P, "edit"),
        Act::Delete => fs::remove_file(r.dir.join(P)).unwrap(),
        Act::TakeB => match body(c.vals[3]) {
            Some(b) => {
                fs::write(r.dir.join(P), &b).unwrap();
                r.took.push((P.to_string(), b.into_bytes()));
            }
            None => fs::remove_file(r.dir.join(P)).unwrap(),
        },
        Act::Folder => {
            let _ = fs::remove_file(r.dir.join(P));
            r.write(&format!("{P}/inner.txt"), "folder");
        }
        Act::Chmod => {
            let abs = r.dir.join(P);
            let exec = !is_exec(&abs);
            set_exec(&abs, exec);
            // Back to what the stop's base has there, it is not the user's
            // own any more than bytes written back as the base has them.
            let h = Hash::of_blob(&fs::read(&abs).unwrap());
            let kind = if exec { EXEC } else { REG };
            let rec = r.ctx.wc.state.files.get(P);
            if !rec.is_some_and(|f| f.content == h && f.kind == kind) {
                r.modes.push((P.to_string(), exec));
            }
        }
        Act::CommitByHand => {
            r.resolve_all();
            r.write(P, "commit");
            r.commit()
                .unwrap_or_else(|e| panic!("{what}: commit by hand: {e} ({:?})", e.hint()));
        }
    }
    r
}

/// The killed run first, if any, then `--abort` until it finishes,
/// following each refusal's hint; then the checks.
fn abort_and_check(
    r: &mut Run,
    kill: Option<&str>,
    act: Act,
    at_stop: &Option<Vec<u8>>,
    b2: Option<&str>,
    n: &mut Count,
) {
    n.aborts += 1;
    if kill.is_some() {
        match run(&mut r.ctx, &args(true, false), kill) {
            Ran::Killed => n.abort_kills += 1,
            Ran::Refused(e) => {
                assert!(
                    r.follow(&e),
                    "{}: refused with no way past: {e} ({:?})",
                    r.what,
                    e.hint()
                );
                n.refusals_followed += 1;
            }
            Ran::Done(..) => return,
        }
        r.reopen();
    }
    let d = finish_abort(r, n);
    let w = r.w;
    let tip = w.b[1];
    // A deletion of a file the stop and B have alike may stay.
    let may_lack = (act == Act::Delete && at_stop.as_deref() == b2.map(str::as_bytes)).then_some(P);
    r.check_folder(tip, may_lack);
    check_mine(r, &d, &[]);
}

/// `--abort` until it finishes, following hints. Its document.
fn finish_abort(r: &mut Run, n: &mut Count) -> serde_json::Value {
    for _ in 0..6 {
        match run(&mut r.ctx, &args(true, false), None) {
            Ran::Done(0, d) => {
                assert!(r.ctx.wc.state.restack.is_none(), "{}", r.what);
                assert_eq!(r.ctx.wc.config.target_ref, "review/b", "{}", r.what);
                assert_eq!(r.ctx.wc.state.base, Some(r.w.b[1]), "{}", r.what);
                return d;
            }
            Ran::Done(code, d) => panic!("{}: --abort ended {code}: {d}", r.what),
            Ran::Refused(e) => {
                assert!(
                    r.follow(&e),
                    "{}: --abort refused with no way past: {e} ({:?})",
                    r.what,
                    e.hint()
                );
                n.refusals_followed += 1;
                r.reopen();
            }
            Ran::Killed => unreachable!(),
        }
    }
    panic!("{}: --abort never finished", r.what);
}

/// Every byte the user wrote is in the folder, set aside as a hint said, in
/// a commit named or published, or at a path listed as discarded.
fn check_mine(r: &Run, d: &serde_json::Value, published: &[ChangesetId]) {
    let ids = |v: &serde_json::Value| -> Vec<ChangesetId> {
        match v {
            serde_json::Value::Array(a) => {
                a.iter().filter_map(|x| x.as_str()?.parse().ok()).collect()
            }
            serde_json::Value::String(s) => s.parse().ok().into_iter().collect(),
            _ => Vec::new(),
        }
    };
    let mut named = ids(&d["kept"]);
    named.extend(ids(&d["kept_tip"]));
    named.extend_from_slice(published);
    let gone: Vec<String> = d["discarded_paths"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    for (path, bytes) in &r.mine {
        assert!(
            r.mine_found(path, bytes, &named, &gone),
            "{}: the user's {:?} at {path} is lost (named {named:?}, discarded {gone:?})",
            r.what,
            String::from_utf8_lossy(bytes)
        );
    }
    // A mode the user set stays on the file, goes into a commit published,
    // or is named as discarded.
    for (path, exec) in &r.modes {
        let abs = r.dir.join(path);
        let here = abs.is_file() && is_exec(&abs) == *exec;
        let kind = if *exec { EXEC } else { REG };
        let published = published
            .iter()
            .any(|t| r.kinds_of(*t).get(path).is_some_and(|(_, k)| *k == kind));
        assert!(
            here || published || gone.iter().any(|g| g == path),
            "{}: the mode the user set on {path} is lost (discarded {gone:?})",
            r.what
        );
    }
}

fn is_exec(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(p).unwrap().permissions().mode() & 0o111 != 0
}

fn set_exec(p: &Path, on: bool) {
    use std::os::unix::fs::PermissionsExt;
    let mode = if on { 0o755 } else { 0o644 };
    fs::set_permissions(p, fs::Permissions::from_mode(mode)).unwrap();
}

/// The killed run first, if any, then `--continue` until it finishes,
/// resolving each new stop with the user's bytes and following each
/// refusal's hint (an abort it names is run and checked as above).
fn continue_and_check(
    r: &mut Run,
    kill: Option<&str>,
    act: Act,
    at_stop: &Option<Vec<u8>>,
    b2: Option<&str>,
    n: &mut Count,
) {
    n.continues += 1;
    let mut kill = kill;
    for _ in 0..10 {
        trace(r, "before --continue");
        let ran = run(&mut r.ctx, &args(false, true), kill.take());
        if let Ran::Refused(e) = &ran {
            trace(r, &format!("refused: {e} ({:?})", e.hint()));
        }
        match ran {
            Ran::Killed => {
                n.continue_kills += 1;
                r.reopen();
            }
            Ran::Done(0, d) => {
                n.finished += 1;
                check_published(r, &d);
                return;
            }
            Ran::Done(5, _) => {
                n.stopped_again += 1;
                r.reopen();
                r.resolve_all();
            }
            Ran::Done(code, d) => panic!("{}: --continue ended {code}: {d}", r.what),
            Ran::Refused(e) => {
                let hint = e.hint().unwrap_or("").to_string();
                let go_on = hint.contains("then `leep restack --continue`");
                if hint.contains("`leep restack --abort`")
                    && !hint.contains("`leep commit`")
                    && !go_on
                {
                    // A cut-off abort, or a stop it cannot go on from: the
                    // abort it names, checked as above.
                    let d = finish_abort(r, n);
                    let lack = act == Act::Delete && at_stop.as_deref() == b2.map(str::as_bytes);
                    r.check_folder(r.w.b[1], lack.then_some(P));
                    check_mine(r, &d, &[]);
                    return;
                }
                assert!(
                    r.follow(&e),
                    "{}: --continue refused with no way past: {e} ({hint:?})",
                    r.what
                );
                n.refusals_followed += 1;
                r.reopen();
            }
        }
    }
    panic!("{}: --continue never finished", r.what);
}

/// A finished restack: the new ref is the folder's base, each of B's
/// commits is copied or named, and the user's bytes are kept.
fn check_published(r: &Run, d: &serde_json::Value) {
    let name = d["name"]
        .as_str()
        .unwrap_or_else(|| panic!("{}: no name in {d}", r.what));
    let tip = r.w.mock.data.lock().unwrap().refs.get(name).copied();
    let tip = tip.unwrap_or_else(|| panic!("{}: {name} was not made: {d}", r.what));
    assert_eq!(r.ctx.wc.state.base, Some(tip), "{}", r.what);
    assert!(r.ctx.wc.state.restack.is_none(), "{}", r.what);
    let from: BTreeSet<String> = {
        let data = r.w.mock.data.lock().unwrap();
        let mut out = BTreeSet::new();
        let mut c = Some(tip);
        while let Some(id) = c {
            if Some(&id) == data.refs.get("main") {
                break;
            }
            let Some(cs) = data.changesets.get(&id) else {
                break;
            };
            if let Some(f) = cs.extra.get(EXTRA_REBASED_FROM) {
                out.insert(f.clone());
            }
            c = cs.parents.first().copied();
        }
        out
    };
    let notes = d["left_out"].to_string();
    for b in r.w.b {
        let short = &b.to_string()[..12];
        assert!(
            from.contains(&b.to_string()) || notes.contains(short),
            "{}: {b} is neither copied nor named: {d}",
            r.what
        );
    }
    r.check_folder(tip, None);
    check_mine(r, d, &[tip]);
}

/// A stop cut off after it recorded its pick and before its first write:
/// every command that refuses names `leep restack --abort` (not the pick's
/// own abort, which, like merge's and revert's, refuses during a restack);
/// `--continue` cannot go on; and `--abort` keeps an edit made since at a
/// path the stop had not reached, offering to move or delete it (restore
/// and commit refuse there), then goes back to B's tip.
/// A sparse copy's restack stops on a conflict and goes on as a full
/// copy's does: its picks carry nothing outside the prefixes, so the commit
/// that `--continue` makes asks for nothing (ADR 0145). The stop is at the
/// lower commit once and at the tip once; the other commit changes a path
/// outside the prefixes, which the server copies.
#[test]
fn a_sparse_restack_stops_and_goes_on_as_a_full_one() {
    for carrier in [1u8, 2] {
        let mut trees = Vec::new();
        for sparse in [true, false] {
            let c = Case {
                vals: [None; 4],
                carrier,
                ignored: false,
                b_exec: false,
            };
            let w = world(c);
            let dir = w.tmp.path().join("wc");
            let inside = if carrier == 1 { "h.txt" } else { "g.txt" };
            let init = InitArgs {
                target_ref: "review/b".into(),
                prefixes: if sparse {
                    vec!["f.txt".into(), inside.into()]
                } else {
                    vec![]
                },
                profile: None,
                dir: Some(dir.clone()),
            };
            let cache = Cache::new(w.cache.path());
            let (mut ctx, _) =
                capture::output(|| init::run(&init, &w.mock.url, None, false, cache, false))
                    .0
                    .unwrap();
            ctx.json = true;
            match run(&mut ctx, &args(false, false), None) {
                Ran::Done(5, _) => {}
                Ran::Done(code, d) => panic!("carrier {carrier}: restack ended {code}: {d}"),
                Ran::Refused(e) => panic!("carrier {carrier}: {e} ({:?})", e.hint()),
                Ran::Killed => unreachable!(),
            }
            assert!(ctx.wc.state.pick_in_progress.is_some());
            assert!(ctx.wc.state.sparse_open.is_none());
            fs::write(dir.join("f.txt"), f_txt("a1", "both")).unwrap();
            match run(&mut ctx, &args(false, true), None) {
                Ran::Done(0, _) => {}
                Ran::Done(code, d) => panic!("carrier {carrier}: --continue ended {code}: {d}"),
                Ran::Refused(e) => panic!("carrier {carrier}: {e} ({:?})", e.hint()),
                Ran::Killed => unreachable!(),
            }
            let tip = ctx.wc.state.base.unwrap();
            let mut files: Vec<(String, String)> = ctx
                .client
                .diff(None, &tip, None)
                .unwrap()
                .entries
                .into_iter()
                .map(|e| (e.path.to_string(), e.new.unwrap().content.to_string()))
                .collect();
            files.sort();
            trees.push(files);
        }
        let full = trees.pop().unwrap();
        assert!(
            full.iter().any(|(p, _)| p == "g.txt") && full.iter().any(|(p, _)| p == "h.txt"),
            "{full:?}"
        );
        assert_eq!(trees.pop().unwrap(), full, "carrier {carrier}");
    }
}

#[test]
fn a_stop_cut_off_before_its_first_write_names_only_the_restack_abort() {
    use leep_cli::commands::merge::{self, MergeArgs};
    use leep_cli::commands::pick::{self, CherryPickArgs, RevertArgs};
    use leep_cli::commands::restore::{self, RestoreArgs};
    for edit in [false, true] {
        let c = Case {
            vals: [Some(0), Some(1), Some(2), Some(2)],
            carrier: 1,
            ignored: false,
            b_exec: false,
        };
        let w = world(c);
        let dir = w.tmp.path().join("wc");
        let init = InitArgs {
            profile: None,
            target_ref: "review/b".into(),
            prefixes: vec![],
            dir: Some(dir.clone()),
        };
        let cache = Cache::new(w.cache.path());
        let (mut ctx, _) =
            capture::output(|| init::run(&init, &w.mock.url, None, false, cache, false))
                .0
                .unwrap();
        ctx.json = true;
        // The stop writes f.txt first.
        assert!(matches!(
            run(&mut ctx, &args(false, false), Some("stop-writing:f.txt")),
            Ran::Killed
        ));
        let mut ctx = open(&w, &dir);
        let st = &ctx.wc.state;
        assert!(st.restack.is_some() && st.pick_in_progress.is_some() && st.overlaying.is_some());
        let names_restack = |e: &CliError, what: &str| {
            let said = format!("{} {}", e.message(), e.hint().unwrap_or(""));
            assert!(said.contains("`leep restack --abort`"), "{what}: {said}");
            assert!(!said.contains("cherry-pick"), "{what}: {said}");
        };
        names_restack(&ctx.refuse_interrupted().unwrap_err(), "status");
        names_restack(&ctx.refuse_in_progress().unwrap_err(), "in progress");
        let e = capture::output(|| commit::run(&mut ctx, &CommitArgs::default()))
            .0
            .unwrap_err();
        names_restack(&e, "commit");
        let a = CherryPickArgs {
            abort: true,
            ..Default::default()
        };
        names_restack(
            &pick::cherry_pick(&mut ctx, &a).unwrap_err(),
            "cherry-pick --abort",
        );
        let a = RevertArgs {
            abort: true,
            ..Default::default()
        };
        names_restack(&pick::revert(&mut ctx, &a).unwrap_err(), "revert --abort");
        let a = MergeArgs {
            abort: true,
            ..Default::default()
        };
        names_restack(&merge::run(&mut ctx, &a).unwrap_err(), "merge --abort");
        let a = RestoreArgs {
            paths: vec![P.into()],
            source: None,
            force: false,
            discard_unkept: false,
        };
        names_restack(&restore::run(&mut ctx, &a).unwrap_err(), "restore");
        if edit {
            fs::write(dir.join(P), "the user's edit\n").unwrap();
        }
        match run(&mut ctx, &args(false, true), None) {
            Ran::Refused(e) => {
                let hint = e.hint().unwrap_or("");
                assert!(
                    hint.contains("`leep restack --abort`") && !hint.contains("`leep commit`"),
                    "--continue: {e} ({hint})"
                );
            }
            _ => panic!("--continue went on from a cut-off stop"),
        }
        let mut ctx = open(&w, &dir);
        if edit {
            match run(&mut ctx, &args(true, false), None) {
                Ran::Refused(e) => {
                    let hint = e.hint().unwrap_or("");
                    assert!(
                        hint.contains("move p.txt out of the folder to keep it, or delete it"),
                        "{e} ({hint})"
                    );
                    assert!(!hint.contains("leep restore") && !hint.contains("leep commit"));
                }
                _ => panic!("--abort wrote over the user's edit"),
            }
            assert_eq!(
                fs::read_to_string(dir.join(P)).unwrap(),
                "the user's edit\n"
            );
            fs::remove_file(dir.join(P)).unwrap();
            ctx = open(&w, &dir);
        }
        let d = match run(&mut ctx, &args(true, false), None) {
            Ran::Done(0, d) => d,
            Ran::Refused(e) => panic!("--abort: {e} ({:?})", e.hint()),
            _ => panic!("--abort did not finish"),
        };
        let st = &ctx.wc.state;
        assert!(st.restack.is_none() && st.pick_in_progress.is_none() && st.overlaying.is_none());
        assert_eq!(st.base, Some(w.b[1]), "{d}");
        let disk = walk(&dir);
        assert_eq!(
            disk.get(P).map(Vec::as_slice),
            Some(&b"content 2\n"[..]),
            "{d}"
        );
        assert_eq!(
            disk.get("f.txt").map(Vec::as_slice),
            Some(f_txt("a1", "b5").as_bytes()),
            "{d}"
        );
    }
}

/// The command a hint says to run once the file is moved: `--continue`
/// where it names it, else the command that was refused.
fn named_go_on(hint: &str, refused: RestackArgs) -> RestackArgs {
    if hint.contains("then `leep restack --continue`") {
        args(false, true)
    } else {
        assert!(hint.contains("run the command again"), "{hint}");
        refused
    }
}

/// The first stop writes `p.txt`, where the user has an empty folder
/// (status lists no change for it, so restack starts): the stop refuses,
/// and the command its hint names, run once the folder is moved out,
/// stops as without it; `--abort` then goes back.
fn blocked(w: &World, c: Case, n: &mut Count) {
    let what = format!("{c:?} blocked");
    let dir = w.tmp.path().join("blocked");
    let init = InitArgs {
        profile: None,
        target_ref: "review/b".into(),
        prefixes: vec![],
        dir: Some(dir.clone()),
    };
    let cache = Cache::new(w.cache.path());
    let made = capture::output(|| init::run(&init, &w.mock.url, None, false, cache, false));
    made.0.unwrap();
    let refs = w.mock.data.lock().unwrap().refs.clone();
    let mut r = Run {
        w,
        aside: w.tmp.path().join("blocked-aside"),
        ctx: open(w, &dir),
        dir,
        mine: Vec::new(),
        took: Vec::new(),
        modes: Vec::new(),
        serial: 0,
        what: what.clone(),
    };
    fs::create_dir(r.dir.join(P)).unwrap();
    let e = match run(&mut r.ctx, &args(false, false), None) {
        Ran::Refused(e) => e,
        // The copy the stop is on lacks p.txt: the folder is not in the way.
        Ran::Done(5, _) => {
            finish_abort(&mut r, n);
            w.mock.data.lock().unwrap().refs = refs;
            return;
        }
        Ran::Done(code, d) => panic!("{what}: restack ended {code} over the user's folder: {d}"),
        Ran::Killed => unreachable!(),
    };
    let hint = e.hint().unwrap_or("").to_string();
    assert!(
        hint.starts_with("move p.txt out of the folder"),
        "{what}: {e} ({hint})"
    );
    r.move_out(P);
    r.reopen();
    let go_on = named_go_on(&hint, args(false, false));
    match run(&mut r.ctx, &go_on, None) {
        // A stop, not a refusal (which exits 5 too): the pick is recorded.
        Ran::Done(5, _) => {
            r.reopen();
            let st = &r.ctx.wc.state;
            assert!(
                // A delete against a change has no markers: `unresolved`.
                st.pick_in_progress.is_some()
                    && !(st.conflicts.is_empty() && st.unresolved.is_empty()),
                "{what}: the command the hint names did not stop at the conflict"
            );
        }
        Ran::Done(code, d) => panic!("{what}: the command the hint names ended {code}: {d}"),
        Ran::Refused(e) => panic!(
            "{what}: the command the hint names refused: {e} ({:?})",
            e.hint()
        ),
        Ran::Killed => unreachable!(),
    }
    let d = finish_abort(&mut r, n);
    check_mine(&r, &d, &[]);
    w.mock.data.lock().unwrap().refs = refs;
    n.blocked += 1;
}
