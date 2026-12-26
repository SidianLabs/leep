//! A merge, cherry-pick, revert or land resolution in a sparse working
//! copy whose other side also changes paths outside its prefixes (ADR
//! 0145): the clean changes outside are not written, and the commit that
//! ends the operation records them, so its tree is the one a full working
//! copy makes. Each case runs in a sparse and a full copy and compares.

mod common;

use std::fs;

use common::Mock;
use leep_cli::cache::Cache;
use leep_cli::commands::branch::{self, SwitchArgs};
use leep_cli::commands::checkout::{sync, SyncArgs};
use leep_cli::commands::commit::{self, CommitArgs};
use leep_cli::commands::init::{self, InitArgs};
use leep_cli::commands::land::{self, LandArgs};
use leep_cli::commands::merge::{self, MergeArgs};
use leep_cli::commands::pick::{self, CherryPickArgs, RevertArgs};
use leep_cli::commands::reset::{self, ResetArgs};
use leep_cli::commands::stash::{self, IndexArg, PushArgs, StashArgs, StashCmd};
use leep_cli::commands::Ctx;
use leep_cli::error::CliError;
use leep_cli::fmt::short;
use leep_cli::materialize::test_hook;
use leep_cli::state::WorkCopy;
use leep_cli::status::status;
use leep_core::{ChangesetId, FileKind};

const REG: FileKind = FileKind::Regular;

struct Env {
    mock: Mock,
    cache: tempfile::TempDir,
    dirs: Vec<tempfile::TempDir>,
}

impl Env {
    fn new() -> Env {
        Env {
            mock: Mock::start(),
            cache: tempfile::tempdir().unwrap(),
            dirs: Vec::new(),
        }
    }

    /// A working copy of `target`, sparse on `in` when `sparse`.
    fn wc(&mut self, target: &str, sparse: bool) -> Ctx {
        let dir = tempfile::tempdir().unwrap();
        let args = InitArgs {
            target_ref: target.into(),
            prefixes: if sparse { vec!["in".into()] } else { vec![] },
            profile: None,
            dir: Some(dir.path().to_path_buf()),
        };
        let ctx = init::run(
            &args,
            &self.mock.url,
            None,
            false,
            Cache::new(self.cache.path()),
            false,
        )
        .map(|(c, _)| c)
        .unwrap();
        self.dirs.push(dir);
        ctx
    }

    fn reopen(&self, ctx: &Ctx) -> Ctx {
        Ctx {
            wc: WorkCopy::open(&ctx.wc.root).unwrap(),
            client: leep_cli::client::Client::new(&self.mock.url),
            cache: Cache::new(self.cache.path()),
            json: false,
        }
    }

    /// Whether two changesets hold the same tree.
    fn same_tree(&self, ctx: &Ctx, a: ChangesetId, b: ChangesetId) -> bool {
        ctx.client
            .diff(Some(&a), &b, None)
            .unwrap()
            .entries
            .is_empty()
    }
}

/// `base` on main; `topic` changes in/a.txt; `main` then changes in/a.txt
/// too (the conflict), changes, removes and adds files outside `in`, and
/// moves one file out of `in` and one into it.
struct Repo {
    base: ChangesetId,
    topic: ChangesetId,
    main: ChangesetId,
}

fn repo(env: &Env) -> Repo {
    let base = env.mock.seed(
        None,
        &[
            ("in/a.txt", "a\n", REG),
            ("in/k.txt", "k\n", REG),
            ("in/out-bound.txt", "leaving\n", REG),
            ("out/b.txt", "b\n", REG),
            ("out/c.txt", "c\n", REG),
            ("out/in-bound.txt", "coming\n", REG),
        ],
        &[],
    );
    let topic = env
        .mock
        .seed_on("topic", Some(base), &[("in/a.txt", "a topic\n", REG)], &[]);
    let main = env.mock.seed(
        Some(base),
        &[
            ("in/a.txt", "a main\n", REG),
            ("out/b.txt", "b main\n", REG),
            ("out/new.txt", "new\n", REG),
            ("out/out-bound.txt", "leaving\n", REG),
            ("in/in-bound.txt", "coming\n", REG),
        ],
        &["out/c.txt", "in/out-bound.txt", "out/in-bound.txt"],
    );
    Repo { base, topic, main }
}

fn merge_args(rev: &str) -> MergeArgs {
    MergeArgs {
        rev: Some(rev.into()),
        author: Some("tester".into()),
        ..Default::default()
    }
}

fn finish() -> CommitArgs {
    CommitArgs {
        author: Some("tester".into()),
        ..Default::default()
    }
}

fn resolve_a(ctx: &Ctx) {
    fs::write(ctx.wc.abs("in/a.txt"), "a resolved\n").unwrap();
}

#[track_caller]
fn user_err(e: CliError) -> String {
    assert_eq!(e.exit_code(), 1, "{e}");
    e.to_string()
}

/// Merge main into topic, resolve in/a.txt and commit: the new base.
fn merged(env: &mut Env, r: &Repo, sparse: bool) -> (Ctx, ChangesetId) {
    let mut ctx = env.wc("topic", sparse);
    assert_eq!(
        merge::run(&mut ctx, &merge_args(&r.main.to_string())).unwrap(),
        5
    );
    resolve_a(&ctx);
    commit::run(&mut ctx, &finish()).unwrap();
    let id = ctx.wc.state.base.unwrap();
    (ctx, id)
}

#[test]
fn a_sparse_merge_commits_the_tree_a_full_one_does() {
    let mut env = Env::new();
    let r = repo(&env);
    let (sparse, s) = merged(&mut env, &r, true);
    let (_, f) = merged(&mut env, &r, false);
    assert!(env.same_tree(&sparse, s, f));
    // The moves landed once each: out of `in`, and into it.
    let files = sparse
        .client
        .diff(Some(&r.topic), &s, None)
        .unwrap()
        .entries;
    let paths: Vec<String> = files.iter().map(|e| e.path.to_string()).collect();
    for p in [
        "in/a.txt",
        "in/in-bound.txt",
        "in/out-bound.txt",
        "out/b.txt",
        "out/c.txt",
        "out/in-bound.txt",
        "out/new.txt",
        "out/out-bound.txt",
    ] {
        assert_eq!(
            paths.iter().filter(|q| *q == p).count(),
            1,
            "{p}: {paths:?}"
        );
    }
    assert!(status(&sparse.wc).unwrap().is_clean());
    assert!(sparse.wc.state.sparse_open.is_none());
    let saved = fs::read_to_string(sparse.wc.root.join(".leep/state.json")).unwrap();
    assert!(!saved.contains("\"overlaying\""), "{saved}");
    let _ = r.base;
}

/// The list shown while it is open is not what is committed: with an
/// entry dropped and another added by hand, the commit still records the
/// server's answer, the tree a full copy commits.
#[test]
fn the_commit_records_the_server_answer_not_the_list() {
    let mut env = Env::new();
    let r = repo(&env);
    let mut ctx = env.wc("topic", true);
    merge::run(&mut ctx, &merge_args(&r.main.to_string())).unwrap();
    resolve_a(&ctx);
    let path = ctx.wc.root.join(".leep/state.json");
    let mut v: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let outside = v["overlaying"]["sparse"]["outside"]
        .as_object_mut()
        .unwrap();
    assert!(outside.remove("out/new.txt").is_some(), "{outside:?}");
    outside.insert("out/never.txt".into(), "M".into());
    fs::write(&path, serde_json::to_vec(&v).unwrap()).unwrap();
    let mut again = env.reopen(&ctx);
    commit::run(&mut again, &finish()).unwrap();
    let s = again.wc.state.base.unwrap();
    let (_, f) = merged(&mut env, &r, false);
    assert!(env.same_tree(&again, s, f));
}

/// While it is open, status names the changes outside, and the file holds
/// them inside `overlaying`, where an older leep stops.
#[test]
fn an_open_sparse_merge_is_recorded_where_an_older_leep_stops() {
    let mut env = Env::new();
    let r = repo(&env);
    let mut ctx = env.wc("topic", true);
    assert_eq!(
        merge::run(&mut ctx, &merge_args(&r.main.to_string())).unwrap(),
        5
    );
    let open = ctx.wc.state.sparse_open.clone().unwrap();
    assert_eq!(open.prefixes, ["in"]);
    let letters: Vec<(String, String)> = open.outside.into_iter().collect();
    assert_eq!(
        letters,
        [
            ("out/b.txt".to_string(), "M".to_string()),
            ("out/c.txt".to_string(), "D".to_string()),
            ("out/in-bound.txt".to_string(), "D".to_string()),
            ("out/new.txt".to_string(), "M".to_string()),
            ("out/out-bound.txt".to_string(), "M".to_string()),
        ]
    );
    assert!(ctx.wc.state.overlaying.is_none(), "not in memory");
    let saved: serde_json::Value =
        serde_json::from_slice(&fs::read(ctx.wc.root.join(".leep/state.json")).unwrap()).unwrap();
    assert_eq!(saved["overlaying"]["sparse"]["prefixes"][0], "in");
    let paths = saved["overlaying"]["paths"].as_array().unwrap();
    assert!(paths.iter().any(|p| p == "in/a.txt"), "{paths:?}");
    assert!(!paths
        .iter()
        .any(|p| p.as_str().unwrap().starts_with("out/")));
    // A new process reads it back as the open merge, not as a cut-off.
    let again = env.reopen(&ctx);
    assert_eq!(again.wc.state.sparse_open, ctx.wc.state.sparse_open);
    assert!(again.wc.state.overlaying.is_none());
}

fn pick_args(rev: &str) -> CherryPickArgs {
    CherryPickArgs {
        rev: Some(rev.into()),
        ..Default::default()
    }
}

fn revert_args(rev: &str) -> RevertArgs {
    RevertArgs {
        rev: Some(rev.into()),
        author: Some("tester".into()),
        ..Default::default()
    }
}

#[test]
fn a_sparse_cherry_pick_commits_the_tree_a_full_one_does() {
    let mut env = Env::new();
    let r = repo(&env);
    let mut ids = Vec::new();
    for sparse in [true, false] {
        let mut ctx = env.wc("topic", sparse);
        assert_eq!(
            pick::cherry_pick(&mut ctx, &pick_args(&r.main.to_string())).unwrap(),
            5
        );
        resolve_a(&ctx);
        commit::run(&mut ctx, &finish()).unwrap();
        ids.push((ctx.wc.state.base.unwrap(), ctx));
    }
    let (f, _) = ids.pop().unwrap();
    let (s, ctx) = ids.pop().unwrap();
    assert!(env.same_tree(&ctx, s, f));
    assert!(!env.same_tree(&ctx, s, r.topic));
}

#[test]
fn a_sparse_revert_commits_the_tree_a_full_one_does() {
    let mut env = Env::new();
    let r = repo(&env);
    // main changes in/a.txt again after the change being reverted.
    let later = env
        .mock
        .seed(Some(r.main), &[("in/a.txt", "a later\n", REG)], &[]);
    let mut ids = Vec::new();
    for sparse in [true, false] {
        let mut ctx = env.wc("main", sparse);
        assert_eq!(ctx.wc.state.base, Some(later));
        assert_eq!(
            pick::revert(&mut ctx, &revert_args(&r.main.to_string())).unwrap(),
            5
        );
        if sparse {
            assert!(ctx
                .wc
                .state
                .pick_in_progress
                .as_ref()
                .unwrap()
                .temp
                .is_some());
        }
        resolve_a(&ctx);
        commit::run(&mut ctx, &finish()).unwrap();
        ids.push((ctx.wc.state.base.unwrap(), ctx));
    }
    let (f, _) = ids.pop().unwrap();
    let (s, ctx) = ids.pop().unwrap();
    assert!(env.same_tree(&ctx, s, f));
}

/// A revert whose record lost the inverse it made (an older leep rewrote
/// the file): the commit makes an equal one and records the same tree.
#[test]
fn a_sparse_revert_without_its_inverse_makes_an_equal_one() {
    let mut env = Env::new();
    let r = repo(&env);
    env.mock
        .seed(Some(r.main), &[("in/a.txt", "a later\n", REG)], &[]);
    let mut ids = Vec::new();
    for sparse in [true, false] {
        let mut ctx = env.wc("main", sparse);
        pick::revert(&mut ctx, &revert_args(&r.main.to_string())).unwrap();
        if let Some(p) = ctx.wc.state.pick_in_progress.as_mut() {
            p.temp = None;
        }
        resolve_a(&ctx);
        commit::run(&mut ctx, &finish()).unwrap();
        ids.push((ctx.wc.state.base.unwrap(), ctx));
    }
    let (f, _) = ids.pop().unwrap();
    let (s, ctx) = ids.pop().unwrap();
    assert!(env.same_tree(&ctx, s, f));
}

fn land_args(target: &str) -> LandArgs {
    LandArgs {
        target_ref: Some(target.into()),
        create: false,
        check: false,
    }
}

/// The stack to land, on top of `base`: `deep` makes it two changesets.
/// Each changes in/a.txt (the conflict with main) and the tip also
/// changes paths outside the prefixes, so it is made in a full copy.
fn stack(env: &Env, r: &Repo, deep: bool) -> ChangesetId {
    let first = if deep {
        env.mock
            .seed_on("topic", Some(r.base), &[("in/a.txt", "a one\n", REG)], &[])
    } else {
        r.base
    };
    env.mock.seed_on(
        "topic",
        Some(first),
        &[
            ("in/a.txt", "a topic\n", REG),
            ("in/k.txt", "k topic\n", REG),
            ("out/z.txt", "z topic\n", REG),
        ],
        &["out/in-bound.txt"],
    )
}

/// Every file of `id` with its content, for comparing two mocks.
fn tree(env: &Env, id: ChangesetId) -> Vec<(String, Option<String>)> {
    let ctx = env_ctx(env);
    let mut v: Vec<_> = ctx
        .client
        .diff(None, &id, None)
        .unwrap()
        .entries
        .into_iter()
        .map(|e| (e.path.to_string(), e.new.map(|n| n.content.to_string())))
        .collect();
    v.sort();
    v
}

/// A land of a stack that changes paths outside the prefixes (made in a
/// full copy) onto a main that conflicts with it inside: the resolution
/// lands what a full copy lands, for a stack of one changeset and of two.
#[test]
fn a_sparse_land_resolution_lands_the_tree_a_full_one_does() {
    for deep in [false, true] {
        let mut landed = Vec::new();
        for sparse in [true, false] {
            let mut env = Env::new();
            let r = repo(&env);
            let tip = stack(&env, &r, deep);
            let mut ctx = env.wc("topic", sparse);
            assert_eq!(ctx.wc.state.base, Some(tip));
            assert_eq!(land::run(&mut ctx, &land_args("main")).unwrap(), 5);
            assert!(ctx.wc.state.resolving.is_some());
            assert!(!ctx.wc.abs("out/z.txt").exists() || !sparse);
            resolve_a(&ctx);
            let done = CommitArgs {
                message: vec!["topic: land".into()],
                ..finish()
            };
            commit::run(&mut ctx, &done).unwrap();
            assert_eq!(land::run(&mut ctx, &land_args("main")).unwrap(), 0);
            let head = env.mock.data.lock().unwrap().refs["main"];
            landed.push((env, head));
        }
        let (fe, f) = landed.pop().unwrap();
        let (se, s) = landed.pop().unwrap();
        let full = tree(&fe, f);
        assert!(full.iter().any(|(p, _)| p == "out/z.txt"), "{full:?}");
        assert_eq!(tree(&se, s), full, "deep={deep}");
    }
}

/// `topic` with a merge of main in it, then a tip that changes in/a.txt
/// (and out/z.txt when `outside`); main moves on with in/a.txt so the land
/// conflicts. Returns the tip and main's new head.
fn stack_with_merge(env: &Env, r: &Repo, outside: bool) -> (ChangesetId, ChangesetId) {
    let merge_cs = {
        let mut d = env.mock.data.lock().unwrap();
        let files = d.files[&r.main].clone();
        let topic_a = d.files[&r.topic]["in/a.txt"].clone();
        let mut changes = std::collections::BTreeMap::new();
        for (p, f) in &files {
            if d.files[&r.topic].get(p).map(|t| t.content) != Some(f.content) {
                changes.insert(
                    leep_core::RepoPath::new(p.as_str()).unwrap(),
                    leep_core::FileChange::Modify {
                        content: f.content,
                        kind: f.kind,
                        size: f.size,
                    },
                );
            }
        }
        for p in d.files[&r.topic].keys() {
            if !files.contains_key(p) {
                changes.insert(
                    leep_core::RepoPath::new(p.as_str()).unwrap(),
                    leep_core::FileChange::Delete,
                );
            }
        }
        changes.insert(
            leep_core::RepoPath::new("in/a.txt").unwrap(),
            leep_core::FileChange::Modify {
                content: topic_a.content,
                kind: topic_a.kind,
                size: topic_a.size,
            },
        );
        d.insert(leep_core::Changeset {
            parents: vec![r.topic, r.main],
            author: "seed".into(),
            timestamp: 2,
            message: "merge main".into(),
            changes,
            extra: Default::default(),
        })
    };
    let mut files = vec![("in/a.txt", "a after\n", REG)];
    if outside {
        files.push(("out/z.txt", "z topic\n", REG));
    }
    let tip = env.mock.seed_on("topic", Some(merge_cs), &files, &[]);
    let main2 = env
        .mock
        .seed(Some(r.main), &[("in/a.txt", "a main 2\n", REG)], &[]);
    (tip, main2)
}

/// A stack holding a merge of main does not start where main and its tip
/// part, so the sparse land resolution refuses with a way on and changes
/// nothing.
#[test]
fn a_sparse_land_of_a_stack_with_a_merge_is_refused() {
    let mut env = Env::new();
    let r = repo(&env);
    let (tip, main2) = stack_with_merge(&env, &r, true);
    let mut ctx = env.wc("topic", true);
    assert_eq!(ctx.wc.state.base, Some(tip));
    let e = land::run(&mut ctx, &land_args("main")).unwrap_err();
    let msg = format!("{e} {:?}", e.hint());
    assert!(msg.contains("does not start where"), "{msg}");
    assert!(msg.contains("--add-prefix"), "{msg}");
    assert_eq!(ctx.wc.state.base, Some(tip));
    assert!(ctx.wc.state.resolving.is_none());
    assert!(ctx.wc.state.overlaying.is_none());
    assert!(status(&ctx.wc).unwrap().is_clean());
    assert_eq!(env.mock.data.lock().unwrap().refs["main"], main2);
}

/// The same stack with every change inside the prefixes resolves and lands
/// as in a full copy: its record says nothing lies outside, and the commit
/// takes that without asking again.
#[test]
fn a_sparse_land_of_a_stack_with_a_merge_inside_lands_as_a_full_one() {
    let mut landed = Vec::new();
    for sparse in [true, false] {
        let mut env = Env::new();
        let r = repo(&env);
        let (tip, _) = stack_with_merge(&env, &r, false);
        let mut ctx = env.wc("topic", sparse);
        assert_eq!(ctx.wc.state.base, Some(tip));
        assert_eq!(land::run(&mut ctx, &land_args("main")).unwrap(), 5);
        if sparse {
            let open = ctx.wc.state.sparse_open.as_ref().unwrap();
            assert!(open.outside.is_empty(), "{open:?}");
        }
        resolve_a(&ctx);
        let done = CommitArgs {
            message: vec!["topic: land".into()],
            ..finish()
        };
        commit::run(&mut ctx, &done).unwrap();
        assert_eq!(land::run(&mut ctx, &land_args("main")).unwrap(), 0);
        let head = env.mock.data.lock().unwrap().refs["main"];
        landed.push((env, head));
    }
    let (fe, f) = landed.pop().unwrap();
    let (se, s) = landed.pop().unwrap();
    assert_eq!(tree(&se, s), tree(&fe, f));
}

/// The land records its resolution in the save that writes its last file,
/// with the record of the changes outside: no state on the way holds the
/// record without the land, and a copy stopped right after the overlay
/// commits what a full copy commits.
#[test]
fn a_sparse_land_records_its_resolution_with_its_files() {
    let mut env = Env::new();
    let r = repo(&env);
    let tip = stack(&env, &r, false);
    let mut ctx = env.wc("topic", true);
    assert_eq!(ctx.wc.state.base, Some(tip));
    let state = ctx.wc.root.join(".leep/state.json");
    let seen = std::rc::Rc::new(std::cell::RefCell::new(Vec::<serde_json::Value>::new()));
    let keep = seen.clone();
    let at = state.clone();
    let _hook = test_hook::set(move |_| {
        keep.borrow_mut()
            .push(serde_json::from_slice(&fs::read(&at).unwrap()).unwrap());
    });
    assert_eq!(land::run(&mut ctx, &land_args("main")).unwrap(), 5);
    drop(_hook);
    assert!(!seen.borrow().is_empty());
    for v in seen.borrow().iter() {
        let sparse = v["overlaying"].get("sparse").is_some();
        assert!(!sparse || v["resolving"].is_object(), "{v}");
    }
    let v: serde_json::Value = serde_json::from_slice(&fs::read(&state).unwrap()).unwrap();
    assert!(v["resolving"].is_object(), "{v}");
    assert_eq!(
        v["overlaying"]["sparse"]["outside"]["out/z.txt"], "M",
        "{v}"
    );
    // As if stopped right there: a new process from what is on disk.
    let mut again = env.reopen(&ctx);
    resolve_a(&again);
    let done = CommitArgs {
        message: vec!["topic: land".into()],
        ..finish()
    };
    commit::run(&mut again, &done).unwrap();
    let mine = again.wc.state.base.unwrap();
    let files = tree(&env, mine);
    assert!(
        files.iter().any(|(p, _)| p == "out/z.txt"),
        "the change outside is committed: {files:?}"
    );
}

/// A sparse land stopped on its conflict, resolved on disk but not
/// committed, with main moved on since: the state a sync would replay.
fn open_land(sparse: bool, outside: bool) -> (Env, Repo, Ctx, ChangesetId) {
    let mut env = Env::new();
    let r = repo(&env);
    let tip = if outside {
        stack(&env, &r, false)
    } else {
        env.mock.seed_on(
            "topic",
            Some(r.base),
            &[("in/a.txt", "a topic\n", REG)],
            &[],
        )
    };
    let mut ctx = env.wc("topic", sparse);
    // A copy that lands on its own target, so `sync` follows main.
    ctx.wc.config.target_ref = "main".into();
    ctx.wc.save_config().unwrap();
    assert_eq!(land::run(&mut ctx, &land_args("main")).unwrap(), 5);
    resolve_a(&ctx);
    let main = env.mock.data.lock().unwrap().refs["main"];
    env.mock
        .seed(Some(main), &[("in/later.txt", "later\n", REG)], &[]);
    (env, r, ctx, tip)
}

/// What says a land is open here: its record, the base on onto, the files.
fn snapshot(ctx: &Ctx) -> String {
    fs::read_to_string(ctx.wc.root.join(".leep/state.json")).unwrap()
}

/// While a sparse land resolution with changes outside is open, commands
/// that would replay, set aside or leave its files refuse, naming the land
/// and the ways on, and change nothing; after a reopen too.
#[test]
fn an_open_sparse_land_with_changes_outside_refuses_to_move() {
    let (_env, _r, mut ctx, tip) = open_land(true, true);
    let before = snapshot(&ctx);
    let check = |e: CliError, what: &str| {
        let said = format!("{e} {}", e.hint().unwrap_or(""));
        for want in [
            "land on main",
            "outside this sparse checkout",
            "`leep commit`",
            &format!("`leep reset --hard --force {}`", short(tip)),
        ] {
            assert!(said.contains(want), "{what}: {said}");
        }
    };
    check(sync(&mut ctx, &SyncArgs::default()).unwrap_err(), "sync");
    let push = StashArgs {
        cmd: None,
        push: PushArgs::default(),
    };
    check(stash::run(&mut ctx, &push).unwrap_err(), "stash");
    check(
        merge::run(&mut ctx, &merge_args("main")).unwrap_err(),
        "merge",
    );
    let sw = SwitchArgs {
        name: "main".into(),
        rev: None,
        create: false,
    };
    check(branch::switch(&mut ctx, &sw).unwrap_err(), "switch");
    check(
        reset::run(
            &mut ctx,
            &ResetArgs {
                rev: Some(tip.to_string()),
                hard: false,
                force: false,
            },
        )
        .unwrap_err(),
        "soft reset",
    );
    assert_eq!(snapshot(&ctx), before, "nothing changed");
    let mut again = env_reopen(&_env, &ctx);
    check(
        sync(&mut again, &SyncArgs::default()).unwrap_err(),
        "sync after a reopen",
    );
    // The way back: the stack's old tip, clean, nothing open.
    let back = ResetArgs {
        rev: Some(tip.to_string()),
        hard: true,
        force: true,
    };
    reset::run(&mut again, &back).unwrap();
    assert_eq!(again.wc.state.base, Some(tip));
    assert!(again.wc.state.resolving.is_none() && again.wc.state.sparse_open.is_none());
    assert!(status(&again.wc).unwrap().is_clean());
    // From there the land runs again.
    assert_eq!(land::run(&mut again, &land_args("main")).unwrap(), 5);
    assert!(again.wc.state.resolving.is_some());
}

/// The other way on: the commit records the land's changes outside, and
/// the land goes on from there.
#[test]
fn an_open_sparse_land_ends_with_its_commit() {
    let (env, _r, mut ctx, _) = open_land(true, true);
    let done = CommitArgs {
        message: vec!["topic: land".into()],
        ..finish()
    };
    commit::run(&mut ctx, &done).unwrap();
    let mine = ctx.wc.state.base.unwrap();
    assert!(tree(&env, mine).iter().any(|(p, _)| p == "out/z.txt"));
    assert_eq!(sync(&mut ctx, &SyncArgs::default()).unwrap(), 0);
}

/// A full copy, or a sparse land with nothing outside, syncs there as
/// before.
#[test]
fn an_open_land_with_nothing_outside_syncs_as_before() {
    for (sparse, outside) in [(false, true), (true, false)] {
        let (_env, _r, mut ctx, _) = open_land(sparse, outside);
        assert_eq!(
            sync(&mut ctx, &SyncArgs::default()).unwrap(),
            0,
            "sparse={sparse} outside={outside}"
        );
    }
}

fn env_reopen(env: &Env, ctx: &Ctx) -> Ctx {
    env.reopen(ctx)
}

/// A context on the env's first working copy, for reads.
fn env_ctx(env: &Env) -> Ctx {
    Ctx {
        wc: WorkCopy::open(env.dirs[0].path()).unwrap(),
        client: leep_cli::client::Client::new(&env.mock.url),
        cache: Cache::new(env.cache.path()),
        json: false,
    }
}

/// Each operation's abort, from a sparse copy: back on the base, clean,
/// with nothing open and no record left.
#[test]
fn aborting_a_sparse_merge_pick_or_revert_leaves_the_copy_clean() {
    let mut env = Env::new();
    let r = repo(&env);
    let later = env
        .mock
        .seed(Some(r.main), &[("in/a.txt", "a later\n", REG)], &[]);
    let check = |ctx: &Ctx, base: ChangesetId| {
        assert_eq!(ctx.wc.state.base, Some(base));
        assert!(status(&ctx.wc).unwrap().is_clean());
        assert!(ctx.wc.state.merge_in_progress.is_none());
        assert!(ctx.wc.state.pick_in_progress.is_none());
        assert!(ctx.wc.state.sparse_open.is_none());
        let saved = fs::read_to_string(ctx.wc.root.join(".leep/state.json")).unwrap();
        assert!(!saved.contains("\"overlaying\""), "{saved}");
    };
    let mut ctx = env.wc("topic", true);
    merge::run(&mut ctx, &merge_args(&r.main.to_string())).unwrap();
    let abort = MergeArgs {
        abort: true,
        ..Default::default()
    };
    merge::run(&mut ctx, &abort).unwrap();
    check(&env.reopen(&ctx), r.topic);

    pick::cherry_pick(&mut ctx, &pick_args(&r.main.to_string())).unwrap();
    let abort = CherryPickArgs {
        abort: true,
        ..Default::default()
    };
    pick::cherry_pick(&mut ctx, &abort).unwrap();
    check(&env.reopen(&ctx), r.topic);

    let mut ctx = env.wc("main", true);
    pick::revert(&mut ctx, &revert_args(&r.main.to_string())).unwrap();
    let abort = RevertArgs {
        abort: true,
        ..Default::default()
    };
    pick::revert(&mut ctx, &abort).unwrap();
    check(&env.reopen(&ctx), later);
}

/// A conflict outside the prefixes still refuses, and changes nothing.
#[test]
fn a_conflict_outside_the_prefixes_still_refuses() {
    let mut env = Env::new();
    let r = repo(&env);
    let t2 = env.mock.seed_on(
        "topic",
        Some(r.topic),
        &[("out/b.txt", "b topic\n", REG)],
        &[],
    );
    let mut ctx = env.wc("topic", true);
    let e = merge::run(&mut ctx, &merge_args(&r.main.to_string())).unwrap_err();
    assert!(user_err(e).contains("outside this sparse checkout (out/b.txt)"));
    assert_eq!(ctx.wc.state.base, Some(t2));
    assert!(ctx.wc.state.merge_in_progress.is_none());
    assert!(status(&ctx.wc).unwrap().is_clean());
    assert_eq!(
        fs::read_to_string(ctx.wc.abs("in/a.txt")).unwrap(),
        "a topic\n"
    );
}

/// The file's `sparse` mark dropped (an older leep rewrote the file): the
/// entry reads as a write cut off, so the commit refuses and the abort
/// still works. The whole entry gone: the commit refuses, as the record of
/// the prefixes is gone. Neither commits from the base.
#[test]
fn a_lost_record_never_commits_from_the_base() {
    let mut env = Env::new();
    let r = repo(&env);
    for drop_all in [false, true] {
        let mut ctx = env.wc("topic", true);
        merge::run(&mut ctx, &merge_args(&r.main.to_string())).unwrap();
        resolve_a(&ctx);
        let path = ctx.wc.root.join(".leep/state.json");
        let mut v: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        if drop_all {
            v.as_object_mut().unwrap().remove("overlaying");
        } else {
            v["overlaying"].as_object_mut().unwrap().remove("sparse");
        }
        fs::write(&path, serde_json::to_vec(&v).unwrap()).unwrap();
        let mut again = env.reopen(&ctx);
        let e = commit::run(&mut again, &finish()).unwrap_err();
        let msg = e.to_string();
        if drop_all {
            assert!(
                msg.contains("the record of the prefixes it started with is gone"),
                "{msg}"
            );
        } else {
            assert!(msg.contains("a merge was cut off while writing"), "{msg}");
        }
        assert_eq!(again.wc.state.base, Some(r.topic), "nothing committed");
        let abort = MergeArgs {
            abort: true,
            ..Default::default()
        };
        merge::run(&mut again, &abort).unwrap();
        assert_eq!(again.wc.state.base, Some(r.topic));
        // A cut-off keeps what it did not write itself: the hand edit.
        let st = status(&again.wc).unwrap();
        let left: Vec<&str> = st.entries.iter().map(|e| e.path.as_str()).collect();
        let want: &[&str] = if drop_all { &[] } else { &["in/a.txt"] };
        assert_eq!(left, want, "drop_all={drop_all}");
        assert!(again.wc.state.merge_in_progress.is_none());
    }
}

/// Prefixes taken away while it is open (by hand in config.json): the
/// copy is no longer sparse, the paths outside were never written, and the
/// commit refuses on the record instead of reading the copy as full.
#[test]
fn removed_prefixes_stop_the_commit() {
    let mut env = Env::new();
    let r = repo(&env);
    let mut ctx = env.wc("topic", true);
    merge::run(&mut ctx, &merge_args(&r.main.to_string())).unwrap();
    resolve_a(&ctx);
    ctx.wc.config.prefixes.clear();
    let e = commit::run(&mut ctx, &finish()).unwrap_err();
    let msg = user_err(e);
    assert!(
        msg.contains("the sparse prefixes changed since the merge started"),
        "{msg}"
    );
    assert_eq!(ctx.wc.state.base, Some(r.topic));
}

/// Prefixes changed while it is open (here by hand): a path now inside was
/// never written, so the commit refuses.
#[test]
fn changed_prefixes_stop_the_commit() {
    let mut env = Env::new();
    let r = repo(&env);
    let mut ctx = env.wc("topic", true);
    merge::run(&mut ctx, &merge_args(&r.main.to_string())).unwrap();
    resolve_a(&ctx);
    ctx.wc.config.prefixes.push("out".into());
    let e = commit::run(&mut ctx, &finish()).unwrap_err();
    let msg = user_err(e);
    assert!(
        msg.contains("the sparse prefixes changed since the merge started"),
        "{msg}"
    );
    assert_eq!(ctx.wc.state.base, Some(r.topic));
}

/// A merge cut off while it writes its files is a cut-off, never the
/// finished record: the state saved before the last write has no `sparse`.
#[test]
fn a_merge_cut_off_while_writing_reads_as_one() {
    let mut env = Env::new();
    let r = repo(&env);
    let mut ctx = env.wc("topic", true);
    let state = ctx.wc.root.join(".leep/state.json");
    let copy = std::rc::Rc::new(std::cell::RefCell::new(None::<Vec<u8>>));
    let keep = copy.clone();
    let at = state.clone();
    let _hook = test_hook::set(move |_| {
        if keep.borrow().is_none() {
            *keep.borrow_mut() = Some(fs::read(&at).unwrap());
        }
    });
    merge::run(&mut ctx, &merge_args(&r.main.to_string())).unwrap();
    drop(_hook);
    // As if killed at the first write: that state, and that disk.
    let cut = copy.borrow().clone().unwrap();
    let v: serde_json::Value = serde_json::from_slice(&cut).unwrap();
    assert!(v["overlaying"].is_object(), "{v}");
    assert!(v["overlaying"].get("sparse").is_none(), "{v}");
    fs::write(&state, &cut).unwrap();
    let mut again = env.reopen(&ctx);
    assert!(again.wc.state.sparse_open.is_none());
    let e = commit::run(&mut again, &finish()).unwrap_err();
    assert!(e.to_string().contains("was cut off while writing"), "{e}");
    assert_eq!(again.wc.state.base, Some(r.topic));
}

/// A stash holding paths outside the prefixes (made in a full copy of the
/// same base) is refused by `stash pop`, naming them, with nothing changed.
#[test]
fn a_stash_with_paths_outside_is_refused_naming_them() {
    let mut env = Env::new();
    let r = repo(&env);
    let mut full = env.wc("topic", false);
    fs::write(full.wc.abs("out/b.txt"), "b stashed\n").unwrap();
    fs::write(full.wc.abs("in/k.txt"), "k stashed\n").unwrap();
    let push = StashArgs {
        cmd: None,
        push: PushArgs::default(),
    };
    stash::run(&mut full, &push).unwrap();
    let stashed = full.wc.state.stashes[0].clone();
    let mut ctx = env.wc("topic", true);
    ctx.wc.state.stashes.push(stashed);
    ctx.wc.save_state().unwrap();
    let pop = StashArgs {
        cmd: Some(StashCmd::Pop(IndexArg { index: None })),
        push: PushArgs::default(),
    };
    let e = stash::run(&mut ctx, &pop).unwrap_err();
    assert!(user_err(e).contains("outside this sparse checkout (out/b.txt)"));
    assert_eq!(ctx.wc.state.stashes.len(), 1);
    assert!(status(&ctx.wc).unwrap().is_clean());
    assert_eq!(ctx.wc.state.base, Some(r.topic));
}
