//! Everyday working-copy workflow against the in-memory mock server: sync
//! with local changes, stash, restore, amend and reset (ADR 0017).

mod common;

use std::fs;

use common::Mock;
use leep_cli::cache::Cache;
use leep_cli::commands::amend::{self, AmendArgs};
use leep_cli::commands::branch::{self, SwitchArgs};
use leep_cli::commands::checkout::{checkout, sync, CheckoutArgs, SyncArgs};
use leep_cli::commands::commit::{self, CommitArgs};
use leep_cli::commands::init::{self, InitArgs};
use leep_cli::commands::land::{self, LandArgs};
use leep_cli::commands::reset::{self, ResetArgs};
use leep_cli::commands::resolve::{self, ResolveArgs};
use leep_cli::commands::restore::{self, RestoreArgs};
use leep_cli::commands::stash::{self, ApplyArg, IndexArg, PushArgs, StashArgs, StashCmd};
use leep_cli::commands::Ctx;
use leep_cli::error::CliError;
use leep_cli::fmt::short;
use leep_cli::state::{
    pin_fs_clock, MergeState, PickState, ResolvingLand, State, WorkCopy, RACY_MTIME_NS,
};
use leep_cli::status::{status, Change};
use leep_core::changeset::{EXTRA_AGENT_MODEL, EXTRA_REBASED_FROM, EXTRA_SNAPSHOT};
use leep_core::{ChangesetId, FileKind};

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

    fn wc(&mut self) -> Ctx {
        let dir = tempfile::tempdir().unwrap();
        let args = InitArgs {
            profile: None,
            target_ref: "main".into(),
            prefixes: vec![],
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

    /// A second look at the same server for the same files, like a new process.
    fn reopen(&self, ctx: &Ctx) -> Ctx {
        Ctx {
            wc: WorkCopy::open(&ctx.wc.root).unwrap(),
            client: leep_cli::client::Client::new(&self.mock.url),
            cache: Cache::new(self.cache.path()),
            json: false,
        }
    }

    fn main(&self) -> ChangesetId {
        self.mock.data.lock().unwrap().refs["main"]
    }
}

fn write(ctx: &Ctx, rel: &str, body: &str) {
    let p = ctx.wc.abs(rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, body).unwrap();
}

/// The state saved in `root`, with entries a save marked racily clean
/// (`RACY_MTIME_NS`: rehash next time) given `like`'s mtime back, so a
/// rollback can be compared with the state it restored.
fn saved_state(root: &std::path::Path, like: &State) -> State {
    let mut s = WorkCopy::open(root).unwrap().state;
    for (p, f) in s.files.iter_mut() {
        if f.mtime_ns == RACY_MTIME_NS {
            if let Some(o) = like.files.get(p) {
                f.mtime_ns = o.mtime_ns;
            }
        }
    }
    s
}

fn read(ctx: &Ctx, rel: &str) -> String {
    fs::read_to_string(ctx.wc.abs(rel)).unwrap()
}

fn exists(ctx: &Ctx, rel: &str) -> bool {
    ctx.wc.abs(rel).exists()
}

fn commit_args(msg: &str) -> CommitArgs {
    CommitArgs {
        message: vec![msg.into()],
        author: Some("tester".into()),
        ..Default::default()
    }
}

fn changes(ctx: &Ctx) -> Vec<(String, Change)> {
    status(&ctx.wc)
        .unwrap()
        .entries
        .into_iter()
        .map(|e| (e.path, e.change))
        .collect()
}

#[track_caller]
fn user_err(e: CliError) -> String {
    assert_eq!(e.exit_code(), 1, "{e}");
    e.to_string()
}

/// The message of an error with the given exit code (ADR 0034).
#[track_caller]
fn exits(code: i32, e: CliError) -> String {
    assert_eq!(e.exit_code(), code, "{e}");
    e.to_string()
}

/// The message of an error that reports conflicts to resolve (exit 5).
#[track_caller]
fn conflict_err(e: CliError) -> String {
    assert_eq!(e.exit_code(), 5, "{e}");
    e.to_string()
}

fn stash_cmd(ctx: &mut Ctx, cmd: StashCmd) -> Result<i32, CliError> {
    stash::run(
        ctx,
        &StashArgs {
            cmd: Some(cmd),
            push: PushArgs::default(),
        },
    )
}

fn stash_push(ctx: &mut Ctx, message: Option<&str>) -> Result<i32, CliError> {
    stash::run(
        ctx,
        &StashArgs {
            cmd: None,
            push: PushArgs {
                message: message.into_iter().map(Into::into).collect(),
            },
        },
    )
}

fn restore_args(paths: &[&str], source: Option<&str>, force: bool) -> RestoreArgs {
    RestoreArgs {
        paths: paths.iter().map(|s| s.to_string()).collect(),
        source: source.map(Into::into),
        force,
        discard_unkept: false,
    }
}

fn reset_args(rev: Option<&str>, hard: bool, force: bool) -> ResetArgs {
    ResetArgs {
        rev: rev.map(Into::into),
        hard,
        force,
    }
}

fn seed_two(env: &Env) -> ChangesetId {
    env.mock.seed(
        None,
        &[
            ("a.txt", "a\n", FileKind::Regular),
            ("b.txt", "b\n", FileKind::Regular),
        ],
        &[],
    )
}

fn snapshots(env: &Env, kind: &str) -> usize {
    let d = env.mock.data.lock().unwrap();
    d.changesets
        .values()
        .filter(|c| c.extra.get(EXTRA_SNAPSHOT).map(String::as_str) == Some(kind))
        // The server's rebased copies carry the marker too.
        .filter(|c| !c.extra.contains_key(EXTRA_REBASED_FROM))
        .count()
}

// ---- sync ----

/// The mock lists no `landed-copies` feature, as a server from before
/// ADR 0135: `sync` does not ask it (the mock would answer 404) and
/// replays every local commit as before.
#[test]
fn sync_against_a_server_without_the_lookup_replays_as_before() {
    let mut env = Env::new();
    let cs1 = seed_two(&env);
    let mut ctx = env.wc();
    write(&ctx, "b.txt", "b committed\n");
    commit::run(&mut ctx, &commit_args("local one")).unwrap();
    let head = env
        .mock
        .seed(Some(cs1), &[("c.txt", "c\n", FileKind::Regular)], &[]);
    assert_eq!(sync(&mut ctx, &SyncArgs::default()).unwrap(), 0);
    let base = ctx.wc.state.base.unwrap();
    let d = env.mock.data.lock().unwrap();
    assert_eq!(d.rebases.len(), 1);
    assert_eq!(d.changesets[&base].parents, [head]);
    assert_eq!(d.changesets[&base].message, "local one");
}

/// A local commit with no changes, made so on purpose, is replayed and
/// kept: only a commit that had changes and lost them is left out.
#[test]
fn sync_keeps_a_commit_that_was_empty_on_purpose() {
    let mut env = Env::new();
    let cs1 = seed_two(&env);
    let mut ctx = env.wc();
    let empty = env.mock.seed_as("side", "marker", Some(cs1), &[], &[]);
    assert!(env.mock.data.lock().unwrap().changesets[&empty]
        .changes
        .is_empty());
    // The same files as cs1: only the base moves.
    ctx.wc.state.base = Some(empty);
    ctx.wc.save_state().unwrap();
    let head = env
        .mock
        .seed(Some(cs1), &[("c.txt", "c\n", FileKind::Regular)], &[]);
    assert_eq!(sync(&mut ctx, &SyncArgs::default()).unwrap(), 0);
    let base = ctx.wc.state.base.unwrap();
    assert_ne!(base, head, "the empty commit was kept");
    let d = env.mock.data.lock().unwrap();
    assert_eq!(d.changesets[&base].parents, [head]);
    assert_eq!(d.changesets[&base].message, "marker");
}

#[test]
fn sync_carries_uncommitted_changes_onto_the_new_head() {
    let mut env = Env::new();
    let cs1 = seed_two(&env);
    let mut ctx = env.wc();
    write(&ctx, "b.txt", "b edited\n");
    write(&ctx, "new.txt", "brand new\n");
    fs::remove_file(ctx.wc.abs("a.txt")).unwrap();

    // Someone else lands a change to c.txt and a different file.
    let cs2 = env
        .mock
        .seed(Some(cs1), &[("c.txt", "c\n", FileKind::Regular)], &[]);
    assert_eq!(sync(&mut ctx, &SyncArgs::default()).unwrap(), 0);

    assert_eq!(ctx.wc.state.base, Some(cs2));
    assert_eq!(read(&ctx, "c.txt"), "c\n", "head's change arrives");
    assert_eq!(read(&ctx, "b.txt"), "b edited\n");
    assert_eq!(read(&ctx, "new.txt"), "brand new\n");
    assert!(!exists(&ctx, "a.txt"), "local delete kept");
    assert_eq!(
        changes(&ctx),
        [
            ("a.txt".to_string(), Change::Deleted),
            ("b.txt".to_string(), Change::Modified),
            ("new.txt".to_string(), Change::Added),
        ]
    );
    assert_eq!(snapshots(&env, "sync"), 1);
    // The state is what a later process sees, and the changes still commit.
    let mut again = env.reopen(&ctx);
    assert_eq!(again.wc.state.base, Some(cs2));
    commit::run(&mut again, &commit_args("after sync")).unwrap();
    let d = env.mock.data.lock().unwrap();
    let id = again.wc.state.base.unwrap();
    assert_eq!(d.changesets[&id].parents, [cs2]);
    assert_eq!(d.files[&id]["b.txt"].size, "b edited\n".len() as u64);
    assert!(!d.files[&id].contains_key("a.txt"));
}

#[test]
fn sync_with_conflicts_writes_markers_and_blocks_commit() {
    let mut env = Env::new();
    let cs1 = seed_two(&env);
    let mut ctx = env.wc();
    write(&ctx, "a.txt", "a mine\n");
    write(&ctx, "b.txt", "b mine\n");
    env.mock.seed(
        Some(cs1),
        &[("a.txt", "a theirs\n", FileKind::Regular)],
        &[],
    );
    assert_eq!(sync(&mut ctx, &SyncArgs::default()).unwrap(), 5);

    let text = read(&ctx, "a.txt");
    assert!(text.contains("<<<<<<<") && text.contains("a mine") && text.contains("a theirs"));
    assert_eq!(read(&ctx, "b.txt"), "b mine\n");
    assert!(changes(&ctx).contains(&("a.txt".to_string(), Change::Conflicted)));
    let e = commit::run(&mut ctx, &commit_args("no")).unwrap_err();
    assert!(conflict_err(e).contains("conflict"));
    let e = land::run(
        &mut ctx,
        &LandArgs {
            target_ref: None,
            create: false,
            check: false,
        },
    )
    .unwrap_err();
    assert!(conflict_err(e).contains("unresolved conflicts"));
    // Syncing again, or stashing, is refused until the markers are resolved.
    assert!(sync(&mut ctx, &SyncArgs::default()).is_err());
    assert!(stash_push(&mut ctx, None).is_err());

    // Editing the markers away resolves it.
    write(&ctx, "a.txt", "a resolved\n");
    assert_eq!(
        changes(&ctx),
        [
            ("a.txt".to_string(), Change::Modified),
            ("b.txt".to_string(), Change::Modified)
        ]
    );
    commit::run(&mut ctx, &commit_args("resolved")).unwrap();
}

#[test]
fn restore_clears_a_conflict_mark() {
    let mut env = Env::new();
    let cs1 = seed_two(&env);
    let mut ctx = env.wc();
    write(&ctx, "a.txt", "a mine\n");
    env.mock.seed(
        Some(cs1),
        &[("a.txt", "a theirs\n", FileKind::Regular)],
        &[],
    );
    assert_eq!(sync(&mut ctx, &SyncArgs::default()).unwrap(), 5);
    assert!(!ctx.wc.state.conflicts.is_empty());
    restore::run(&mut ctx, &restore_args(&["a.txt"], None, false)).unwrap();
    assert_eq!(read(&ctx, "a.txt"), "a theirs\n");
    assert!(ctx.wc.state.conflicts.is_empty());
    assert!(status(&ctx.wc).unwrap().is_clean());
}

#[test]
fn sync_moves_local_commits_and_keeps_edits() {
    let mut env = Env::new();
    let cs1 = seed_two(&env);
    let mut ctx = env.wc();
    write(&ctx, "b.txt", "b committed\n");
    commit::run(&mut ctx, &commit_args("local one")).unwrap();
    write(&ctx, "d.txt", "d committed\n");
    commit::run(&mut ctx, &commit_args("local two")).unwrap();
    let old_base = ctx.wc.state.base.unwrap();
    write(&ctx, "a.txt", "a uncommitted\n");

    let head = env
        .mock
        .seed(Some(cs1), &[("c.txt", "c\n", FileKind::Regular)], &[]);
    assert_eq!(sync(&mut ctx, &SyncArgs::default()).unwrap(), 0);

    let new_base = ctx.wc.state.base.unwrap();
    assert_ne!(new_base, old_base);
    {
        let d = env.mock.data.lock().unwrap();
        // Two commits plus the snapshot were rebased.
        assert_eq!(d.rebases.len(), 3);
        let mid = d.changesets[&new_base].parents[0];
        assert_eq!(d.changesets[&mid].parents, [head]);
        assert_eq!(d.changesets[&new_base].message, "local two");
        assert_eq!(d.refs["main"], head, "refs never move");
    }
    for (f, body) in [
        ("a.txt", "a uncommitted\n"),
        ("b.txt", "b committed\n"),
        ("c.txt", "c\n"),
        ("d.txt", "d committed\n"),
    ] {
        assert_eq!(read(&ctx, f), body);
    }
    assert_eq!(changes(&ctx), [("a.txt".to_string(), Change::Modified)]);
    // The moved stack lands as a fast-forward.
    commit::run(&mut ctx, &commit_args("three")).unwrap();
    assert_eq!(
        land::run(
            &mut ctx,
            &LandArgs {
                target_ref: None,
                create: false,
                check: false,
            }
        )
        .unwrap(),
        0
    );
    assert_eq!(env.main(), ctx.wc.state.base.unwrap());
}

#[test]
fn clean_sync_moves_unlanded_commits_too() {
    let mut env = Env::new();
    let cs1 = seed_two(&env);
    let mut ctx = env.wc();
    write(&ctx, "b.txt", "b committed\n");
    commit::run(&mut ctx, &commit_args("local")).unwrap();
    let head = env
        .mock
        .seed(Some(cs1), &[("c.txt", "c\n", FileKind::Regular)], &[]);
    assert_eq!(sync(&mut ctx, &SyncArgs::default()).unwrap(), 0);
    let base = ctx.wc.state.base.unwrap();
    assert_eq!(
        env.mock.data.lock().unwrap().changesets[&base].parents,
        [head]
    );
    assert_eq!(read(&ctx, "b.txt"), "b committed\n");
    assert_eq!(read(&ctx, "c.txt"), "c\n");
    assert_eq!(snapshots(&env, "sync"), 0, "nothing to snapshot");
    assert!(status(&ctx.wc).unwrap().is_clean());
}

#[test]
fn sync_stops_when_a_local_commit_conflicts() {
    let mut env = Env::new();
    let cs1 = seed_two(&env);
    let mut ctx = env.wc();
    write(&ctx, "a.txt", "a local\n");
    commit::run(&mut ctx, &commit_args("local")).unwrap();
    let base = ctx.wc.state.base;
    write(&ctx, "b.txt", "b edit\n");
    env.mock
        .seed(Some(cs1), &[("a.txt", "a head\n", FileKind::Regular)], &[]);
    let e = sync(&mut ctx, &SyncArgs::default()).unwrap_err();
    let m = conflict_err(e);
    assert!(
        m.contains("conflicts") && m.contains("nothing changed"),
        "{m}"
    );
    assert_eq!(ctx.wc.state.base, base);
    assert_eq!(read(&ctx, "b.txt"), "b edit\n");
    assert_eq!(read(&ctx, "a.txt"), "a local\n");
}

#[test]
fn a_failed_sync_loses_nothing() {
    let mut env = Env::new();
    let cs1 = seed_two(&env);
    let mut ctx = env.wc();
    write(&ctx, "a.txt", "a edited\n");
    write(&ctx, "new.txt", "new\n");
    fs::remove_file(ctx.wc.abs("b.txt")).unwrap();
    let before_state = ctx.wc.state.clone();
    let before = changes(&ctx);
    env.mock
        .seed(Some(cs1), &[("c.txt", "c\n", FileKind::Regular)], &[]);

    // The server fails the rebase.
    env.mock.data.lock().unwrap().fail_rebase = true;
    let e = sync(&mut ctx, &SyncArgs::default()).unwrap_err();
    assert_eq!(e.exit_code(), 3);
    let m = e.to_string();
    assert!(
        m.contains("snapshot") && m.contains("nothing changed locally"),
        "{m}"
    );
    assert_eq!(snapshots(&env, "sync"), 1, "the snapshot id is reported");
    assert_eq!(read(&ctx, "a.txt"), "a edited\n");
    assert_eq!(read(&ctx, "new.txt"), "new\n");
    assert!(!exists(&ctx, "b.txt") && !exists(&ctx, "c.txt"));
    assert_eq!(ctx.wc.state, before_state);
    assert_eq!(saved_state(&ctx.wc.root, &before_state), before_state);
    assert_eq!(changes(&ctx), before);
}

#[test]
fn sync_refuses_to_clobber_an_ignored_local_file_and_changes_nothing() {
    let mut env = Env::new();
    let cs1 = seed_two(&env);
    let mut ctx = env.wc();
    write(&ctx, ".leepignore", "secret.txt\n");
    write(&ctx, "secret.txt", "my secret\n");
    write(&ctx, "a.txt", "a edited\n");
    // Head adds a file at the ignored path, and changes b.txt.
    env.mock.seed(
        Some(cs1),
        &[
            ("secret.txt", "tracked now\n", FileKind::Regular),
            ("b.txt", "b head\n", FileKind::Regular),
        ],
        &[],
    );
    let before_state = ctx.wc.state.clone();
    let e = sync(&mut ctx, &SyncArgs::default()).unwrap_err();
    assert!(user_err(e).contains("secret.txt"));
    assert_eq!(read(&ctx, "secret.txt"), "my secret\n");
    assert_eq!(read(&ctx, "a.txt"), "a edited\n");
    assert_eq!(read(&ctx, "b.txt"), "b\n", "no partial update");
    assert_eq!(ctx.wc.state, before_state);
}

#[test]
fn sync_no_rebase_keeps_the_old_rule_and_head_sync_is_a_no_op() {
    let mut env = Env::new();
    seed_two(&env);
    let mut ctx = env.wc();
    write(&ctx, "a.txt", "edited\n");
    // At head, a dirty sync has nothing to move and creates no snapshot.
    assert_eq!(sync(&mut ctx, &SyncArgs::default()).unwrap(), 0);
    assert_eq!(snapshots(&env, "sync"), 0);
    assert_eq!(read(&ctx, "a.txt"), "edited\n");
    let strict = SyncArgs {
        no_rebase: true,
        ..Default::default()
    };
    let e = sync(&mut ctx, &strict).unwrap_err();
    assert!(user_err(e).contains("uncommitted"));
    assert_eq!(read(&ctx, "a.txt"), "edited\n");
}

// ---- stash ----

#[test]
fn stash_push_list_show_pop_round_trip() {
    let mut env = Env::new();
    let cs1 = seed_two(&env);
    let mut ctx = env.wc();
    let e = stash_push(&mut ctx, None).unwrap_err();
    assert!(exits(6, e).contains("no local changes"));

    write(&ctx, "a.txt", "a edited\n");
    write(&ctx, "new.txt", "brand new\n");
    fs::remove_file(ctx.wc.abs("b.txt")).unwrap();
    assert_eq!(stash_push(&mut ctx, Some("my work")).unwrap(), 0);

    // Back to the base, new file included in the stash and removed.
    assert!(status(&ctx.wc).unwrap().is_clean());
    assert_eq!(read(&ctx, "a.txt"), "a\n");
    assert_eq!(read(&ctx, "b.txt"), "b\n");
    assert!(!exists(&ctx, "new.txt"));
    assert_eq!(ctx.wc.state.stashes.len(), 1);
    let s = ctx.wc.state.stashes[0].clone();
    assert_eq!(s.message, "my work");
    assert_eq!(s.base, Some(cs1));
    {
        let d = env.mock.data.lock().unwrap();
        let cs = &d.changesets[&s.id];
        assert_eq!(cs.parents, [cs1]);
        assert_eq!(cs.extra[EXTRA_SNAPSHOT], "stash");
        assert_eq!(cs.changes.len(), 3);
        assert_eq!(d.refs.len(), 1, "no ref for a stash");
    }
    // Survives a restart, and `show` reads the diff from the server.
    let mut again = env.reopen(&ctx);
    assert_eq!(again.wc.state.stashes, ctx.wc.state.stashes);
    stash_cmd(&mut again, StashCmd::List).unwrap();
    stash_cmd(&mut again, StashCmd::Show(IndexArg { index: None })).unwrap();
    assert!(stash_cmd(&mut again, StashCmd::Show(IndexArg { index: Some(3) })).is_err());

    // The world moves on before the stash comes back.
    env.mock
        .seed(Some(cs1), &[("c.txt", "c\n", FileKind::Regular)], &[]);
    sync(&mut again, &SyncArgs::default()).unwrap();
    assert_eq!(
        stash_cmd(&mut again, StashCmd::Pop(IndexArg { index: None })).unwrap(),
        0
    );
    assert!(again.wc.state.stashes.is_empty());
    assert_eq!(read(&again, "a.txt"), "a edited\n");
    assert_eq!(read(&again, "new.txt"), "brand new\n");
    assert_eq!(read(&again, "c.txt"), "c\n");
    assert!(!exists(&again, "b.txt"));
    assert_eq!(
        changes(&again),
        [
            ("a.txt".to_string(), Change::Modified),
            ("b.txt".to_string(), Change::Deleted),
            ("new.txt".to_string(), Change::Added),
        ]
    );
}

#[test]
fn stash_apply_keeps_the_entry_and_needs_a_clean_tree() {
    let mut env = Env::new();
    seed_two(&env);
    let mut ctx = env.wc();
    write(&ctx, "a.txt", "one\n");
    stash_push(&mut ctx, None).unwrap();
    write(&ctx, "b.txt", "other work\n");
    let e = stash_cmd(&mut ctx, StashCmd::Apply(ApplyArg { target: None })).unwrap_err();
    assert!(user_err(e).contains("uncommitted"));
    assert_eq!(read(&ctx, "b.txt"), "other work\n");
    stash_push(&mut ctx, Some("second")).unwrap();
    assert_eq!(ctx.wc.state.stashes[0].message, "second", "newest first");

    stash_cmd(
        &mut ctx,
        StashCmd::Apply(ApplyArg {
            target: Some("1".into()),
        }),
    )
    .unwrap();
    assert_eq!(read(&ctx, "a.txt"), "one\n");
    assert_eq!(ctx.wc.state.stashes.len(), 2, "apply keeps it");
    stash_cmd(&mut ctx, StashCmd::Drop(IndexArg { index: Some(1) })).unwrap();
    assert_eq!(ctx.wc.state.stashes.len(), 1);
    assert!(stash_cmd(&mut ctx, StashCmd::Drop(IndexArg { index: Some(1) })).is_err());
    // An id works for apply (what a failed sync prints).
    restore::run(&mut ctx, &restore_args(&["."], None, false)).unwrap();
    let id = ctx.wc.state.stashes[0].id.to_string();
    stash_cmd(&mut ctx, StashCmd::Apply(ApplyArg { target: Some(id) })).unwrap();
    assert_eq!(read(&ctx, "b.txt"), "other work\n");
}

#[test]
fn stash_pop_with_conflicts_keeps_the_stash() {
    let mut env = Env::new();
    let cs1 = seed_two(&env);
    let mut ctx = env.wc();
    write(&ctx, "a.txt", "mine\n");
    stash_push(&mut ctx, None).unwrap();
    env.mock
        .seed(Some(cs1), &[("a.txt", "theirs\n", FileKind::Regular)], &[]);
    sync(&mut ctx, &SyncArgs::default()).unwrap();
    assert_eq!(
        stash_cmd(&mut ctx, StashCmd::Pop(IndexArg { index: None })).unwrap(),
        5
    );
    assert_eq!(ctx.wc.state.stashes.len(), 1, "kept for another try");
    assert!(read(&ctx, "a.txt").contains("<<<<<<<"));
    assert!(changes(&ctx).contains(&("a.txt".to_string(), Change::Conflicted)));
    assert!(commit::run(&mut ctx, &commit_args("x")).is_err());
}

#[test]
fn stash_needs_a_base() {
    let mut env = Env::new();
    let mut ctx = env.wc();
    write(&ctx, "a.txt", "x\n");
    let e = stash_push(&mut ctx, None).unwrap_err();
    assert!(user_err(e).contains("no base"));
    assert_eq!(read(&ctx, "a.txt"), "x\n");
}

// ---- restore ----

#[test]
fn restore_discards_changes_and_leaves_new_files() {
    let mut env = Env::new();
    env.mock.seed(
        None,
        &[
            ("a.txt", "a\n", FileKind::Regular),
            ("dir/x.txt", "x\n", FileKind::Regular),
            ("dir/y.txt", "y\n", FileKind::Regular),
            ("keep.txt", "keep\n", FileKind::Regular),
        ],
        &[],
    );
    let mut ctx = env.wc();
    write(&ctx, "a.txt", "a edited\n");
    write(&ctx, "dir/x.txt", "x edited\n");
    fs::remove_file(ctx.wc.abs("dir/y.txt")).unwrap();
    write(&ctx, "dir/new.txt", "new\n");
    write(&ctx, "keep.txt", "keep edited\n");

    restore::run(&mut ctx, &restore_args(&["a.txt"], None, false)).unwrap();
    assert_eq!(read(&ctx, "a.txt"), "a\n");
    assert_eq!(
        read(&ctx, "keep.txt"),
        "keep edited\n",
        "only what was named"
    );

    // A directory restores everything under it except the new file.
    restore::run(&mut ctx, &restore_args(&["dir"], None, false)).unwrap();
    assert_eq!(read(&ctx, "dir/x.txt"), "x\n");
    assert_eq!(read(&ctx, "dir/y.txt"), "y\n", "deleted file is recreated");
    assert_eq!(read(&ctx, "dir/new.txt"), "new\n");
    assert_eq!(
        changes(&ctx),
        [
            ("dir/new.txt".to_string(), Change::Added),
            ("keep.txt".to_string(), Change::Modified)
        ]
    );
    restore::run(&mut ctx, &restore_args(&["dir"], None, true)).unwrap();
    assert!(!exists(&ctx, "dir/new.txt"), "--force removes new files");
    assert_eq!(read(&ctx, "keep.txt"), "keep edited\n");

    let e = restore::run(&mut ctx, &restore_args(&["nope.txt"], None, false)).unwrap_err();
    assert!(exits(4, e).contains("does not match"));
    // A clean path is fine and does nothing.
    restore::run(&mut ctx, &restore_args(&["a.txt"], None, false)).unwrap();
    assert_eq!(changes(&ctx), [("keep.txt".to_string(), Change::Modified)]);
}

#[test]
fn restore_source_brings_content_from_another_revision() {
    let mut env = Env::new();
    let cs1 = env.mock.seed(
        None,
        &[
            ("a.txt", "a v1\n", FileKind::Regular),
            ("old.txt", "old\n", FileKind::Regular),
        ],
        &[],
    );
    env.mock.seed(
        Some(cs1),
        &[
            ("a.txt", "a v2\n", FileKind::Regular),
            ("n.txt", "n\n", FileKind::Regular),
        ],
        &["old.txt"],
    );
    let mut ctx = env.wc();
    assert_eq!(read(&ctx, "a.txt"), "a v2\n");
    restore::run(
        &mut ctx,
        &restore_args(
            &["a.txt", "old.txt", "n.txt"],
            Some(&cs1.to_string()),
            false,
        ),
    )
    .unwrap();
    assert_eq!(read(&ctx, "a.txt"), "a v1\n");
    assert_eq!(read(&ctx, "old.txt"), "old\n");
    assert!(!exists(&ctx, "n.txt"), "absent in the source: removed");
    assert_eq!(
        changes(&ctx),
        [
            ("a.txt".to_string(), Change::Modified),
            ("n.txt".to_string(), Change::Deleted),
            ("old.txt".to_string(), Change::Added),
        ]
    );
    // The result commits like any edit.
    commit::run(&mut ctx, &commit_args("revert a bit")).unwrap();
}

#[test]
fn restore_source_will_not_overwrite_a_new_file_without_force() {
    let mut env = Env::new();
    let cs1 = env
        .mock
        .seed(None, &[("a.txt", "a\n", FileKind::Regular)], &[]);
    let head = env.mock.seed(
        Some(cs1),
        &[("late.txt", "from head\n", FileKind::Regular)],
        &[],
    );
    let mut ctx = env.wc();
    fs::remove_file(ctx.wc.abs("late.txt")).unwrap();
    fs::write(ctx.wc.abs("late.txt"), "mine\n").unwrap();
    // Make late.txt untracked by pretending the base is cs1.
    ctx.wc.state.files.remove("late.txt");
    let src = head.to_string();
    let e = restore::run(&mut ctx, &restore_args(&["late.txt"], Some(&src), false)).unwrap_err();
    assert!(user_err(e).contains("--force"));
    assert_eq!(read(&ctx, "late.txt"), "mine\n");
    restore::run(&mut ctx, &restore_args(&["late.txt"], Some(&src), true)).unwrap();
    assert_eq!(read(&ctx, "late.txt"), "from head\n");
}

/// A folder where a file goes, or a file where a folder is needed, holding
/// what the restore does not remove: it stops before the first write and
/// names the path, even with --force, and nothing is written.
#[test]
fn restore_stops_before_writing_when_something_stands_in_the_way() {
    let mut env = Env::new();
    env.mock.seed(
        None,
        &[
            ("a.txt", "a\n", FileKind::Regular),
            ("q/y.txt", "y\n", FileKind::Regular),
            ("z.txt", "z\n", FileKind::Regular),
        ],
        &[],
    );
    let mut ctx = env.wc();
    fs::remove_file(ctx.wc.abs("a.txt")).unwrap();
    fs::remove_file(ctx.wc.abs("z.txt")).unwrap();
    write(&ctx, "a.txt/new", "mine\n");
    // Without --force a new file stays, so it stands in the way.
    let e = restore::run(&mut ctx, &restore_args(&["a.txt", "z.txt"], None, false)).unwrap_err();
    let msg = user_err(e);
    assert!(msg.contains("a.txt is a folder where a file goes"), "{msg}");
    assert!(msg.contains("a.txt/new"), "{msg}");
    assert!(!exists(&ctx, "z.txt"), "nothing is written");
    assert_eq!(read(&ctx, "a.txt/new"), "mine\n");

    // Emptied (an empty folder below it too), it goes, and all is restored.
    fs::remove_file(ctx.wc.abs("a.txt/new")).unwrap();
    fs::create_dir_all(ctx.wc.abs("a.txt/empty")).unwrap();
    restore::run(&mut ctx, &restore_args(&["a.txt", "z.txt"], None, false)).unwrap();
    assert_eq!(read(&ctx, "a.txt"), "a\n");
    assert_eq!(read(&ctx, "z.txt"), "z\n");

    // A file where a folder is needed.
    fs::remove_dir_all(ctx.wc.abs("q")).unwrap();
    fs::remove_file(ctx.wc.abs("a.txt")).unwrap();
    write(&ctx, "q", "mine\n");
    let e = restore::run(&mut ctx, &restore_args(&["a.txt", "q/y.txt"], None, true)).unwrap_err();
    let msg = user_err(e);
    assert!(
        msg.contains("q is a file where q/y.txt needs a folder"),
        "{msg}"
    );
    assert!(!exists(&ctx, "a.txt"), "nothing is written");
    assert_eq!(read(&ctx, "q"), "mine\n");
}

/// With --force the new files the paths cover go first, so a file turned
/// into a folder, or a folder into a file, is restored either way round.
#[test]
fn restore_force_removes_new_files_in_the_way_first() {
    let mut env = Env::new();
    env.mock.seed(
        None,
        &[
            ("a.txt", "a\n", FileKind::Regular),
            ("q/y.txt", "y\n", FileKind::Regular),
        ],
        &[],
    );
    let mut ctx = env.wc();
    // A new file q where q/y.txt was.
    fs::remove_dir_all(ctx.wc.abs("q")).unwrap();
    write(&ctx, "q", "mine\n");
    restore::run(&mut ctx, &restore_args(&["q", "q/y.txt"], None, true)).unwrap();
    assert_eq!(read(&ctx, "q/y.txt"), "y\n");
    assert!(status(&ctx.wc).unwrap().is_clean());
    // New files below a.txt where the file a.txt was.
    fs::remove_file(ctx.wc.abs("a.txt")).unwrap();
    write(&ctx, "a.txt/new", "mine\n");
    write(&ctx, "a.txt/deep/er", "mine\n");
    restore::run(&mut ctx, &restore_args(&["."], None, true)).unwrap();
    assert_eq!(read(&ctx, "a.txt"), "a\n");
    assert!(status(&ctx.wc).unwrap().is_clean());
}

/// `leep stash` takes the new files in the way with it, and `stash pop`
/// puts them back, both ways round.
#[test]
fn stash_and_pop_a_file_turned_into_a_folder_and_back() {
    let mut env = Env::new();
    env.mock.seed(
        None,
        &[
            ("a.txt", "a\n", FileKind::Regular),
            ("q/y.txt", "y\n", FileKind::Regular),
        ],
        &[],
    );
    let mut ctx = env.wc();
    fs::remove_dir_all(ctx.wc.abs("q")).unwrap();
    write(&ctx, "q", "mine\n");
    stash_push(&mut ctx, None).unwrap();
    assert_eq!(read(&ctx, "q/y.txt"), "y\n");
    assert!(status(&ctx.wc).unwrap().is_clean());
    stash_cmd(&mut ctx, StashCmd::Pop(IndexArg { index: None })).unwrap();
    assert_eq!(read(&ctx, "q"), "mine\n");
    assert_eq!(
        changes(&ctx),
        [
            ("q".to_string(), Change::Added),
            ("q/y.txt".to_string(), Change::Deleted),
        ]
    );
    restore::run(&mut ctx, &restore_args(&["."], None, true)).unwrap();

    fs::remove_file(ctx.wc.abs("a.txt")).unwrap();
    write(&ctx, "a.txt/new", "mine\n");
    stash_push(&mut ctx, None).unwrap();
    assert_eq!(read(&ctx, "a.txt"), "a\n");
    assert!(status(&ctx.wc).unwrap().is_clean());
    stash_cmd(&mut ctx, StashCmd::Pop(IndexArg { index: None })).unwrap();
    assert_eq!(read(&ctx, "a.txt/new"), "mine\n");
    assert_eq!(
        changes(&ctx),
        [
            ("a.txt".to_string(), Change::Deleted),
            ("a.txt/new".to_string(), Change::Added),
        ]
    );
    assert!(ctx.wc.state.stashes.is_empty());
}

/// An ignored file in the folder stash must turn back into a file is not
/// stashed and never removed: the stash refuses before it removes anything,
/// keeps the entry it saved, and says how to go on.
#[test]
fn stash_refuses_when_an_ignored_file_stands_in_the_way() {
    let mut env = Env::new();
    env.mock.seed(
        None,
        &[
            (".leepignore", "*.log\n", FileKind::Regular),
            ("a.txt", "a\n", FileKind::Regular),
        ],
        &[],
    );
    let mut ctx = env.wc();
    fs::remove_file(ctx.wc.abs("a.txt")).unwrap();
    write(&ctx, "a.txt/new", "mine\n");
    write(&ctx, "a.txt/run.log", "kept\n");
    let e = stash_push(&mut ctx, None).unwrap_err();
    let hint = e.hint().unwrap_or_default().to_string();
    let msg = user_err(e);
    assert!(msg.contains("a.txt is a folder where a file goes"), "{msg}");
    assert!(msg.contains("a.txt/run.log"), "{msg}");
    assert!(!msg.contains("a.txt/new"), "{msg}");
    assert!(msg.contains("your changes are safe in stash 0"), "{msg}");
    assert!(
        hint.contains("move them out of a.txt, then `leep stash drop` and `leep stash` again"),
        "{hint}"
    );
    assert_eq!(read(&ctx, "a.txt/new"), "mine\n", "nothing is removed");
    assert_eq!(read(&ctx, "a.txt/run.log"), "kept\n");
    assert_eq!(ctx.wc.state.stashes.len(), 1);

    // As the hint says.
    fs::remove_file(ctx.wc.abs("a.txt/run.log")).unwrap();
    stash_cmd(&mut ctx, StashCmd::Drop(IndexArg { index: None })).unwrap();
    stash_push(&mut ctx, None).unwrap();
    assert_eq!(read(&ctx, "a.txt"), "a\n");
    assert_eq!(ctx.wc.state.stashes.len(), 1);
    stash_cmd(&mut ctx, StashCmd::Pop(IndexArg { index: None })).unwrap();
    assert_eq!(read(&ctx, "a.txt/new"), "mine\n");
}

/// `checkout --add-prefix` that refuses before its first write keeps the
/// prefixes it had, in memory and on disk; once it gets there it saves
/// the new ones.
#[test]
fn checkout_add_prefix_keeps_the_old_prefixes_when_it_refuses() {
    let mut env = Env::new();
    env.mock.seed(
        None,
        &[
            ("a/x", "x\n", FileKind::Regular),
            ("b/y", "y\n", FileKind::Regular),
        ],
        &[],
    );
    let mut ctx = env.wc();
    let args = |prefixes: Vec<String>, add: Vec<String>| CheckoutArgs {
        rev: "@".into(),
        prefixes,
        add_prefixes: add,
        profile: None,
        full: false,
        force: false,
    };
    checkout(&mut ctx, &args(vec!["a".into()], vec![])).unwrap();
    assert!(!exists(&ctx, "b/y"));
    write(&ctx, "b/y", "mine\n");
    let e = checkout(&mut ctx, &args(vec![], vec!["b".into()])).unwrap_err();
    assert!(user_err(e).contains("untracked file b/y would be overwritten"));
    assert_eq!(ctx.wc.config.prefixes, ["a"]);
    assert_eq!(env.reopen(&ctx).wc.config.prefixes, ["a"]);
    assert_eq!(read(&ctx, "b/y"), "mine\n");

    fs::remove_file(ctx.wc.abs("b/y")).unwrap();
    checkout(&mut ctx, &args(vec![], vec!["b".into()])).unwrap();
    assert_eq!(env.reopen(&ctx).wc.config.prefixes, ["a", "b"]);
    assert_eq!(read(&ctx, "b/y"), "y\n");
}

/// A link where a folder is needed is never followed: it refuses with
/// nothing written unless --force names it, and then the link itself goes.
#[cfg(unix)]
#[test]
fn restore_never_writes_through_a_link_in_the_way() {
    let mut env = Env::new();
    env.mock.seed(
        None,
        &[
            ("a.txt", "a\n", FileKind::Regular),
            ("q/y.txt", "y\n", FileKind::Regular),
        ],
        &[],
    );
    let mut ctx = env.wc();
    let outside = tempfile::tempdir().unwrap();
    fs::remove_file(ctx.wc.abs("a.txt")).unwrap();
    fs::remove_dir_all(ctx.wc.abs("q")).unwrap();
    std::os::unix::fs::symlink(outside.path(), ctx.wc.abs("q")).unwrap();
    // Kept without --force, and not covered by the paths with it.
    for (paths, force) in [(["a.txt", "q"], false), (["a.txt", "q/y.txt"], true)] {
        let e = restore::run(&mut ctx, &restore_args(&paths, None, force)).unwrap_err();
        let msg = user_err(e);
        assert!(
            msg.contains("q is a symbolic link where q/y.txt needs a folder"),
            "{msg}"
        );
        assert!(!exists(&ctx, "a.txt"), "nothing is written");
        assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0);
    }
    // Named with --force, the link itself goes, and a folder takes its place.
    restore::run(&mut ctx, &restore_args(&["a.txt", "q"], None, true)).unwrap();
    assert!(fs::symlink_metadata(ctx.wc.abs("q")).unwrap().is_dir());
    assert_eq!(read(&ctx, "q/y.txt"), "y\n");
    assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0);
}

/// A link going first, as --force names it, is never looked through: a
/// folder of the same name where it points is not taken for one in the way.
#[cfg(unix)]
#[test]
fn restore_force_never_looks_through_a_link_that_goes_first() {
    let mut env = Env::new();
    env.mock
        .seed(None, &[("q/y.txt", "y\n", FileKind::Regular)], &[]);
    let mut ctx = env.wc();
    let outside = tempfile::tempdir().unwrap();
    fs::create_dir_all(outside.path().join("y.txt")).unwrap();
    fs::write(outside.path().join("y.txt/theirs"), "kept\n").unwrap();
    fs::remove_dir_all(ctx.wc.abs("q")).unwrap();
    std::os::unix::fs::symlink(outside.path(), ctx.wc.abs("q")).unwrap();
    restore::run(&mut ctx, &restore_args(&["q", "q/y.txt"], None, true)).unwrap();
    assert!(fs::symlink_metadata(ctx.wc.abs("q")).unwrap().is_dir());
    assert_eq!(read(&ctx, "q/y.txt"), "y\n");
    assert_eq!(
        fs::read_to_string(outside.path().join("y.txt/theirs")).unwrap(),
        "kept\n"
    );
}

/// A checkout that needs a folder where a file stands that it does not
/// remove (untracked, or ignored) refuses before its first write, naming
/// it, with --force too, and is not left part way. A tracked file the
/// target replaces with a folder goes first.
#[test]
fn checkouts_refuse_a_file_where_a_folder_is_needed() {
    let mut env = Env::new();
    let cs1 = env.mock.seed(
        None,
        &[
            (".leepignore", "q\n", FileKind::Regular),
            ("a.txt", "a\n", FileKind::Regular),
            ("t", "tracked\n", FileKind::Regular),
        ],
        &[],
    );
    let cs2 = env.mock.seed_on(
        "other",
        Some(cs1),
        &[
            ("a.txt", "a2\n", FileKind::Regular),
            ("q/x.txt", "x\n", FileKind::Regular),
            ("t/y.txt", "y\n", FileKind::Regular),
        ],
        &["t"],
    );
    let mut ctx = env.wc();
    write(&ctx, "q", "mine\n");
    let want = format!(
        "q is a file here, where {} needs a folder for q/x.txt, and this checkout does not \
         remove it; nothing was written",
        short(cs2)
    );
    let untouched = |ctx: &Ctx| {
        assert_eq!(read(ctx, "a.txt"), "a\n", "nothing is written");
        assert_eq!(read(ctx, "q"), "mine\n");
        assert_eq!(ctx.wc.state.materializing, None, "not part way");
        assert_eq!(ctx.wc.state.base, Some(cs1));
    };
    let e = reset::run(&mut ctx, &reset_args(Some(&cs2.to_string()), true, true)).unwrap_err();
    let hint = e.hint().unwrap_or_default().to_string();
    assert_eq!(user_err(e), want);
    assert_eq!(hint, "move q away, then run the command again");
    untouched(&ctx);
    let args = CheckoutArgs {
        rev: cs2.to_string(),
        prefixes: vec![],
        add_prefixes: vec![],
        profile: None,
        full: false,
        force: true,
    };
    assert_eq!(user_err(checkout(&mut ctx, &args).unwrap_err()), want);
    untouched(&ctx);
    // q is ignored, so switch, which needs no --force for it, gets there.
    let e = branch::switch(&mut ctx, &switch_args("other", false)).unwrap_err();
    assert!(user_err(e).contains(&want));
    untouched(&ctx);

    fs::remove_file(ctx.wc.abs("q")).unwrap();
    branch::switch(&mut ctx, &switch_args("other", false)).unwrap();
    assert_eq!(read(&ctx, "q/x.txt"), "x\n");
    assert_eq!(read(&ctx, "t/y.txt"), "y\n", "tracked t went first");
    assert_eq!(ctx.wc.state.base, Some(cs2));
}

/// `--source` with a file where the working copy has a folder of tracked
/// files it removes: they go first, then the file is written. A changed or
/// new file in that folder stops it before anything is written.
#[test]
fn restore_source_puts_a_file_where_a_folder_of_tracked_files_was() {
    let mut env = Env::new();
    let cs1 = env.mock.seed(
        None,
        &[
            ("p", "a file\n", FileKind::Regular),
            ("a.txt", "a v1\n", FileKind::Regular),
        ],
        &[],
    );
    env.mock.seed(
        Some(cs1),
        &[
            ("p/x", "x\n", FileKind::Regular),
            ("p/sub/y", "y\n", FileKind::Regular),
            ("a.txt", "a v2\n", FileKind::Regular),
        ],
        &["p"],
    );
    let mut ctx = env.wc();
    let src = cs1.to_string();
    write(&ctx, "p/x", "x edited\n");
    let e = restore::run(&mut ctx, &restore_args(&["a.txt", "p"], Some(&src), false)).unwrap_err();
    let msg = user_err(e);
    assert!(msg.contains("p is a folder where a file goes"), "{msg}");
    assert!(msg.contains("p/x"), "{msg}");
    assert_eq!(read(&ctx, "a.txt"), "a v2\n", "nothing is written");
    assert_eq!(read(&ctx, "p/x"), "x edited\n");

    write(&ctx, "p/x", "x\n");
    write(&ctx, "p/new", "mine\n");
    let e = restore::run(&mut ctx, &restore_args(&["p"], Some(&src), true)).unwrap_err();
    assert!(user_err(e).contains("p/new"));
    assert_eq!(read(&ctx, "p/new"), "mine\n");

    fs::remove_file(ctx.wc.abs("p/new")).unwrap();
    restore::run(&mut ctx, &restore_args(&["a.txt", "p"], Some(&src), false)).unwrap();
    assert_eq!(read(&ctx, "p"), "a file\n");
    assert_eq!(read(&ctx, "a.txt"), "a v1\n");
}

// ---- amend ----

#[test]
fn amend_folds_changes_into_an_unlanded_base() {
    let mut env = Env::new();
    let cs1 = seed_two(&env);
    let mut ctx = env.wc();
    write(&ctx, "a.txt", "a v1\n");
    write(&ctx, "n.txt", "n\n");
    let mut c = commit_args("first try");
    c.agent_model = Some("model-a".into());
    commit::run(&mut ctx, &c).unwrap();
    let old = ctx.wc.state.base.unwrap();

    write(&ctx, "a.txt", "a v2\n");
    fs::remove_file(ctx.wc.abs("n.txt")).unwrap();
    write(&ctx, "m.txt", "m\n");
    assert_eq!(amend::run(&mut ctx, &AmendArgs::default()).unwrap(), 0);
    let new = ctx.wc.state.base.unwrap();
    assert_ne!(new, old);
    assert!(status(&ctx.wc).unwrap().is_clean());
    {
        let d = env.mock.data.lock().unwrap();
        let cs = &d.changesets[&new];
        assert_eq!(cs.parents, [cs1], "same parents");
        assert_eq!(cs.message, "first try", "message kept");
        assert_eq!(cs.author, "tester", "author kept");
        assert_eq!(cs.extra[EXTRA_AGENT_MODEL], "model-a");
        let paths: Vec<_> = cs.changes.keys().map(|p| p.to_string()).collect();
        assert_eq!(paths, ["a.txt", "m.txt"], "n.txt was added then deleted");
        assert!(d.changesets.contains_key(&old), "the old one stays");
    }

    // A new message and a new agent model replace the old ones; no changes needed.
    let mut args = AmendArgs {
        message: vec!["better words".into()],
        ..Default::default()
    };
    args.agent_model = Some("model-b".into());
    amend::run(&mut ctx, &args).unwrap();
    let d = env.mock.data.lock().unwrap();
    let cs = &d.changesets[&ctx.wc.state.base.unwrap()];
    assert_eq!(cs.message, "better words");
    assert_eq!(cs.extra[EXTRA_AGENT_MODEL], "model-b");
    assert_eq!(cs.changes.len(), 2);
    assert_eq!(d.refs["main"], cs1, "refs never move");
}

#[test]
fn amend_drops_a_change_put_back_to_the_parent_content() {
    let mut env = Env::new();
    seed_two(&env);
    let mut ctx = env.wc();
    write(&ctx, "a.txt", "changed\n");
    commit::run(&mut ctx, &commit_args("c")).unwrap();
    write(&ctx, "a.txt", "a\n");
    amend::run(
        &mut ctx,
        &AmendArgs {
            message: vec!["empty now".into()],
            ..Default::default()
        },
    )
    .unwrap();
    let d = env.mock.data.lock().unwrap();
    assert!(d.changesets[&ctx.wc.state.base.unwrap()].changes.is_empty());
}

#[test]
fn amend_refuses_a_landed_base_nothing_to_do_and_conflicts() {
    let mut env = Env::new();
    seed_two(&env);
    let mut ctx = env.wc();
    let e = amend::run(&mut ctx, &AmendArgs::default()).unwrap_err();
    assert!(
        user_err(e).contains("already landed"),
        "base is main's head"
    );

    write(&ctx, "a.txt", "x\n");
    commit::run(&mut ctx, &commit_args("c")).unwrap();
    let e = amend::run(&mut ctx, &AmendArgs::default()).unwrap_err();
    assert!(exits(6, e).contains("nothing to amend"));

    land::run(
        &mut ctx,
        &LandArgs {
            target_ref: None,
            create: false,
            check: false,
        },
    )
    .unwrap();
    write(&ctx, "a.txt", "more\n");
    let base = ctx.wc.state.base;
    let e = amend::run(&mut ctx, &AmendArgs::default()).unwrap_err();
    let m = user_err(e);
    assert!(m.contains("already landed") && m.contains("revert"), "{m}");
    assert_eq!(ctx.wc.state.base, base);
    assert_eq!(read(&ctx, "a.txt"), "more\n");
}

#[test]
fn amend_refuses_conflict_markers() {
    let mut env = Env::new();
    let cs1 = seed_two(&env);
    let mut ctx = env.wc();
    write(&ctx, "b.txt", "b local\n");
    commit::run(&mut ctx, &commit_args("local")).unwrap();
    write(&ctx, "a.txt", "a mine\n");
    env.mock.seed(
        Some(cs1),
        &[("a.txt", "a theirs\n", FileKind::Regular)],
        &[],
    );
    assert_eq!(sync(&mut ctx, &SyncArgs::default()).unwrap(), 5);
    let e = amend::run(&mut ctx, &AmendArgs::default()).unwrap_err();
    assert!(conflict_err(e).contains("conflict"));
}

// ---- reset ----

#[test]
fn reset_defaults_to_uncommitting_and_keeps_the_changes() {
    let mut env = Env::new();
    let cs1 = seed_two(&env);
    let mut ctx = env.wc();
    write(&ctx, "a.txt", "a c1\n");
    commit::run(&mut ctx, &commit_args("one")).unwrap();
    let c1 = ctx.wc.state.base.unwrap();
    write(&ctx, "b.txt", "b c2\n");
    write(&ctx, "n.txt", "n c2\n");
    commit::run(&mut ctx, &commit_args("two")).unwrap();
    let c2 = ctx.wc.state.base.unwrap();

    assert_eq!(
        reset::run(&mut ctx, &reset_args(None, false, false)).unwrap(),
        0
    );
    assert_eq!(ctx.wc.state.base, Some(c1));
    assert_eq!(read(&ctx, "b.txt"), "b c2\n", "files untouched");
    assert_eq!(
        changes(&ctx),
        [
            ("b.txt".to_string(), Change::Modified),
            ("n.txt".to_string(), Change::Added)
        ]
    );
    assert_eq!(env.main(), cs1, "refs never move");
    // The undone commit can be recommitted, or reached by id.
    commit::run(&mut ctx, &commit_args("two again")).unwrap();
    reset::run(&mut ctx, &reset_args(Some(&c2.to_string()), false, false)).unwrap();
    assert_eq!(ctx.wc.state.base, Some(c2));
    assert!(status(&ctx.wc).unwrap().is_clean());
}

#[test]
fn reset_soft_to_a_ref_with_same_size_edit_is_detected() {
    let mut env = Env::new();
    seed_two(&env);
    let mut ctx = env.wc();
    // Same length as the old content, so only a rehash can tell.
    write(&ctx, "a.txt", "A\n");
    commit::run(&mut ctx, &commit_args("caps")).unwrap();
    reset::run(&mut ctx, &reset_args(Some("main"), false, false)).unwrap();
    assert_eq!(changes(&ctx), [("a.txt".to_string(), Change::Modified)]);
}

#[test]
fn reset_errors_leave_everything_as_it_was() {
    let mut env = Env::new();
    seed_two(&env);
    let mut ctx = env.wc();
    // The base is a root changeset: no parent to default to.
    let e = reset::run(&mut ctx, &reset_args(None, false, false)).unwrap_err();
    assert!(user_err(e).contains("no parent"));
    write(&ctx, "a.txt", "mine\n");
    let state = ctx.wc.state.clone();
    let e = reset::run(&mut ctx, &reset_args(Some("nope"), false, false)).unwrap_err();
    assert_eq!(e.exit_code(), 4);
    assert_eq!(ctx.wc.state, state);
    let e = reset::run(&mut ctx, &reset_args(Some(&"ab".repeat(32)), true, true)).unwrap_err();
    assert_eq!(e.exit_code(), 4);
    assert_eq!(ctx.wc.state, state);
    assert_eq!(read(&ctx, "a.txt"), "mine\n");
}

#[test]
fn reset_hard_discards_only_with_force_and_keeps_new_files() {
    let mut env = Env::new();
    let cs1 = seed_two(&env);
    let mut ctx = env.wc();
    write(&ctx, "a.txt", "a c1\n");
    commit::run(&mut ctx, &commit_args("one")).unwrap();
    let c1 = ctx.wc.state.base.unwrap();
    write(&ctx, "b.txt", "b edited\n");
    write(&ctx, "n.txt", "untracked\n");
    fs::remove_file(ctx.wc.abs("a.txt")).unwrap();

    let e = reset::run(&mut ctx, &reset_args(Some("main"), true, false)).unwrap_err();
    assert!(
        e.hint()
            .is_some_and(|h| h.contains("`leep reset --hard --force REV`")),
        "{:?}",
        e.hint()
    );
    assert!(user_err(e).contains("--hard would discard them"));
    assert_eq!(ctx.wc.state.base, Some(c1));
    assert_eq!(read(&ctx, "b.txt"), "b edited\n");

    reset::run(&mut ctx, &reset_args(Some("main"), true, true)).unwrap();
    assert_eq!(ctx.wc.state.base, Some(cs1));
    assert_eq!(read(&ctx, "a.txt"), "a\n");
    assert_eq!(read(&ctx, "b.txt"), "b\n");
    assert_eq!(read(&ctx, "n.txt"), "untracked\n", "new files stay");
    assert_eq!(changes(&ctx), [("n.txt".to_string(), Change::Added)]);

    // Clean: --hard needs no force.
    fs::remove_file(ctx.wc.abs("n.txt")).unwrap();
    write(&ctx, "a.txt", "a c3\n");
    commit::run(&mut ctx, &commit_args("three")).unwrap();
    reset::run(&mut ctx, &reset_args(Some(&cs1.to_string()), true, false)).unwrap();
    assert_eq!(ctx.wc.state.base, Some(cs1));
    assert_eq!(read(&ctx, "a.txt"), "a\n");
}

/// Unlike git's, `reset --hard` with no REV would drop the last commit, so
/// it refuses, changes nothing, and names both targets the caller may mean.
#[test]
fn reset_hard_without_a_rev_refuses_and_names_both_targets() {
    let mut env = Env::new();
    let cs1 = seed_two(&env);
    let mut ctx = env.wc();
    // On a root changeset there is no commit to undo: only the first line.
    let msg = user_err(reset::run(&mut ctx, &reset_args(None, true, false)).unwrap_err());
    assert!(
        msg.contains(&format!("\n  leep reset --hard {}    discard", short(cs1))),
        "{msg}"
    );
    assert!(!msg.contains("undo the last commit"), "{msg}");
    assert!(!msg.contains("--force"), "{msg}");

    write(&ctx, "a.txt", "a c1\n");
    commit::run(&mut ctx, &commit_args("one")).unwrap();
    let c1 = ctx.wc.state.base.unwrap();
    // A clean tree: the commands as they are, no --force.
    let msg = user_err(reset::run(&mut ctx, &reset_args(None, true, false)).unwrap_err());
    assert!(
        msg.contains(&format!("\n  leep reset --hard {}    discard", short(c1))),
        "{msg}"
    );
    assert!(
        msg.contains(&format!("\n  leep reset --hard {}    undo", short(cs1))),
        "{msg}"
    );
    assert!(!msg.contains("--force"), "{msg}");

    // Uncommitted changes: both commands carry --force, and the bare command
    // is refused with --force too, changing nothing.
    write(&ctx, "b.txt", "b edited\n");
    let state = ctx.wc.state.clone();
    for force in [false, true] {
        let e = reset::run(&mut ctx, &reset_args(None, true, force)).unwrap_err();
        let msg = user_err(e);
        assert!(
            msg.contains(&format!(
                "\n  leep reset --hard --force {}    discard",
                short(c1)
            )),
            "{msg}"
        );
        assert!(
            msg.contains(&format!(
                "\n  leep reset --hard --force {}    undo",
                short(cs1)
            )),
            "{msg}"
        );
        assert_eq!(ctx.wc.state, state);
        assert_eq!(read(&ctx, "a.txt"), "a c1\n");
        assert_eq!(read(&ctx, "b.txt"), "b edited\n");
    }
    // Without --hard the default stays: undo the last commit, keep the files.
    reset::run(&mut ctx, &reset_args(None, false, false)).unwrap();
    assert_eq!(ctx.wc.state.base, Some(cs1));
    assert_eq!(read(&ctx, "a.txt"), "a c1\n");
}

#[test]
fn a_write_failing_midway_is_rolled_back() {
    let mut env = Env::new();
    let cs1 = seed_two(&env);
    let mut ctx = env.wc();
    // An ignored file named `sub` blocks `sub/f.txt`, which sorts after a.txt.
    write(&ctx, ".leepignore", "sub\n");
    write(&ctx, "sub", "in the way\n");
    write(&ctx, "b.txt", "b edited\n");
    env.mock.seed(
        Some(cs1),
        &[
            ("a.txt", "a head\n", FileKind::Regular),
            ("sub/f.txt", "f\n", FileKind::Regular),
        ],
        &[],
    );
    let before = ctx.wc.state.clone();
    let e = sync(&mut ctx, &SyncArgs::default()).unwrap_err();
    assert!(e.to_string().contains("snapshot"), "{e}");
    assert_eq!(read(&ctx, "a.txt"), "a\n", "the early write was undone");
    assert_eq!(read(&ctx, "b.txt"), "b edited\n");
    assert_eq!(read(&ctx, "sub"), "in the way\n");
    assert_eq!(ctx.wc.state, before);
    assert_eq!(saved_state(&ctx.wc.root, &before), before);
}

// ---- conflicts without a text merge ----

fn resolve_args(paths: &[&str], force: bool) -> ResolveArgs {
    ResolveArgs {
        paths: paths.iter().map(|s| s.to_string()).collect(),
        force,
        ours: false,
        theirs: false,
        discard_unkept: false,
        into: None,
    }
}

fn side_args(paths: &[&str], ours: bool) -> ResolveArgs {
    ResolveArgs {
        paths: paths.iter().map(|s| s.to_string()).collect(),
        force: false,
        ours,
        theirs: !ours,
        discard_unkept: false,
        into: None,
    }
}

/// After a sync, `--ours` is the target ref's version (the `<<<<<<<` side)
/// and `--theirs` yours, for a marker file and for a binary one alike.
#[test]
fn resolve_takes_a_whole_side_after_a_sync() {
    let mut env = Env::new();
    let cs1 = seed_two(&env);
    let mut ctx = env.wc();
    write(&ctx, "a.txt", "a mine\n");
    write(&ctx, "b.txt", "b mine\n");
    env.mock.seed(
        Some(cs1),
        &[
            ("a.txt", "a theirs\n", FileKind::Regular),
            ("b.txt", "b theirs\n", FileKind::Regular),
        ],
        &[],
    );
    assert_eq!(sync(&mut ctx, &SyncArgs::default()).unwrap(), 5);
    assert!(read(&ctx, "a.txt").contains("<<<<<<< main (landed)"));
    assert_eq!(ctx.wc.state.sides["a.txt"].ours.label, "main (landed)");
    assert_eq!(ctx.wc.state.sides["a.txt"].theirs.label, "yours");

    resolve::run(&mut ctx, &side_args(&["a.txt"], true)).unwrap();
    assert_eq!(read(&ctx, "a.txt"), "a theirs\n");
    resolve::run(&mut ctx, &side_args(&["b.txt"], false)).unwrap();
    assert_eq!(read(&ctx, "b.txt"), "b mine\n");
    assert!(ctx.wc.state.conflicts.is_empty());
    assert!(ctx.wc.state.sides.is_empty(), "settled sides are dropped");
    // a.txt is now the head's version: only b.txt is a change.
    assert_eq!(changes(&ctx), [("b.txt".to_string(), Change::Modified)]);
    commit::run(&mut ctx, &commit_args("kept my b")).unwrap();

    // A binary conflict, kept without markers.
    let mut env = Env::new();
    let mut ctx = binary_conflict(&mut env);
    assert_eq!(sync(&mut ctx, &SyncArgs::default()).unwrap(), 5);
    assert_eq!(read(&ctx, "img.bin"), "mine\0");
    resolve::run(&mut ctx, &side_args(&["img.bin"], true)).unwrap();
    assert_eq!(read(&ctx, "img.bin"), "theirs\0");
    assert!(ctx.wc.state.unresolved.is_empty());
    assert_eq!(changes(&ctx), [("a.txt".to_string(), Change::Modified)]);
}

/// After a land conflict, `--theirs` keeps yours; a conflict recorded
/// without its sides (an older client) is refused and nothing is written.
#[test]
fn resolve_takes_a_whole_side_after_a_land() {
    let mut env = Env::new();
    let cs1 = env
        .mock
        .seed(None, &[("a.txt", "base\n", FileKind::Regular)], &[]);
    let mut ctx = env.wc();
    write(&ctx, "a.txt", "mine\n");
    commit::run(&mut ctx, &commit_args("mine")).unwrap();
    env.mock
        .seed(Some(cs1), &[("a.txt", "theirs\n", FileKind::Regular)], &[]);
    let land_args = LandArgs {
        target_ref: None,
        create: false,
        check: false,
    };
    assert_eq!(land::run(&mut ctx, &land_args).unwrap(), 5);
    let marked = read(&ctx, "a.txt");
    assert!(marked.contains(">>>>>>> yours"), "{marked}");

    let mut old = env.reopen(&ctx);
    old.wc.state.sides.clear();
    let m = user_err(resolve::run(&mut old, &side_args(&["a.txt"], false)).unwrap_err());
    assert!(m.contains("no record of the two sides of a.txt"), "{m}");
    assert_eq!(read(&old, "a.txt"), marked, "nothing written");

    resolve::run(&mut ctx, &side_args(&["a.txt"], false)).unwrap();
    assert_eq!(read(&ctx, "a.txt"), "mine\n");
    commit::run(&mut ctx, &commit_args("mine again")).unwrap();
    assert_eq!(land::run(&mut ctx, &land_args).unwrap(), 0);
}

/// A working copy whose edit of a binary file conflicts with the head's.
fn binary_conflict(env: &mut Env) -> Ctx {
    let cs1 = env.mock.seed(
        None,
        &[
            ("img.bin", "base\0", FileKind::Regular),
            ("a.txt", "a\n", FileKind::Regular),
        ],
        &[],
    );
    let ctx = env.wc();
    write(&ctx, "img.bin", "mine\0");
    write(&ctx, "a.txt", "a mine\n");
    env.mock.seed(
        Some(cs1),
        &[("img.bin", "theirs\0", FileKind::Regular)],
        &[],
    );
    ctx
}

#[test]
fn sync_binary_conflict_blocks_commit_until_resolved() {
    let mut env = Env::new();
    let mut ctx = binary_conflict(&mut env);
    assert_eq!(sync(&mut ctx, &SyncArgs::default()).unwrap(), 5);
    assert_eq!(read(&ctx, "img.bin"), "mine\0", "local version kept");
    assert_eq!(ctx.wc.state.unresolved, ["img.bin"]);
    assert_eq!(
        changes(&ctx),
        [
            ("a.txt".to_string(), Change::Modified),
            ("img.bin".to_string(), Change::Conflicted)
        ]
    );
    let m = conflict_err(commit::run(&mut ctx, &commit_args("no")).unwrap_err());
    assert!(m.contains("img.bin") && m.contains("leep resolve"), "{m}");
    let m = conflict_err(
        land::run(
            &mut ctx,
            &LandArgs {
                target_ref: None,
                create: false,
                check: false,
            },
        )
        .unwrap_err(),
    );
    assert!(m.contains("unresolved conflicts in img.bin"), "{m}");
    // The state survives a restart, and the JSON status reports it.
    let mut again = env.reopen(&ctx);
    again.json = true;
    leep_cli::commands::status::run(&again).unwrap();
    assert_eq!(again.wc.state.unresolved, ["img.bin"]);

    let e = resolve::run(&mut ctx, &resolve_args(&["a.txt"], false)).unwrap_err();
    assert!(user_err(e).contains("no conflicted file"));
    resolve::run(&mut ctx, &resolve_args(&["img.bin"], false)).unwrap();
    assert!(ctx.wc.state.unresolved.is_empty());
    commit::run(&mut ctx, &commit_args("keep mine on purpose")).unwrap();
    assert_eq!(
        land::run(
            &mut ctx,
            &LandArgs {
                target_ref: None,
                create: false,
                check: false,
            }
        )
        .unwrap(),
        0
    );
}

#[test]
fn restore_clears_an_unmerged_conflict() {
    let mut env = Env::new();
    let mut ctx = binary_conflict(&mut env);
    sync(&mut ctx, &SyncArgs::default()).unwrap();
    restore::run(&mut ctx, &restore_args(&["img.bin"], None, false)).unwrap();
    assert_eq!(read(&ctx, "img.bin"), "theirs\0");
    assert!(ctx.wc.state.unresolved.is_empty());
    assert_eq!(changes(&ctx), [("a.txt".to_string(), Change::Modified)]);
}

#[test]
fn land_binary_conflict_blocks_commit_until_resolved() {
    let mut env = Env::new();
    let cs1 = env
        .mock
        .seed(None, &[("img.bin", "base\0", FileKind::Regular)], &[]);
    let mut ctx = env.wc();
    write(&ctx, "img.bin", "mine\0");
    commit::run(&mut ctx, &commit_args("mine")).unwrap();
    let head = env.mock.seed(
        Some(cs1),
        &[("img.bin", "theirs\0", FileKind::Regular)],
        &[],
    );
    let land_args = LandArgs {
        target_ref: None,
        create: false,
        check: false,
    };
    assert_eq!(land::run(&mut ctx, &land_args).unwrap(), 5);
    assert_eq!(ctx.wc.state.base, Some(head));
    assert_eq!(ctx.wc.state.unresolved, ["img.bin"]);
    assert!(
        conflict_err(commit::run(&mut ctx, &commit_args("x")).unwrap_err()).contains("img.bin")
    );
    assert!(land::run(&mut ctx, &land_args).is_err());
    resolve::run(&mut ctx, &resolve_args(&["img.bin"], false)).unwrap();
    commit::run(&mut ctx, &commit_args("resolved")).unwrap();
    assert_eq!(land::run(&mut ctx, &land_args).unwrap(), 0);
}

#[test]
fn resolve_checks_markers_unless_forced() {
    let mut env = Env::new();
    let cs1 = seed_two(&env);
    let mut ctx = env.wc();
    write(&ctx, "a.txt", "mine\n");
    env.mock
        .seed(Some(cs1), &[("a.txt", "theirs\n", FileKind::Regular)], &[]);
    assert_eq!(sync(&mut ctx, &SyncArgs::default()).unwrap(), 5);
    let m = conflict_err(resolve::run(&mut ctx, &resolve_args(&["a.txt"], false)).unwrap_err());
    assert!(m.contains("markers remain"), "{m}");
    assert_eq!(ctx.wc.state.conflicts, ["a.txt"]);
    resolve::run(&mut ctx, &resolve_args(&["."], true)).unwrap();
    assert!(ctx.wc.state.conflicts.is_empty());
    assert_eq!(changes(&ctx), [("a.txt".to_string(), Change::Modified)]);
}

#[test]
fn a_land_conflict_keeps_same_size_local_changes_visible() {
    let mut env = Env::new();
    env.mock.seed(
        None,
        &[
            ("a.txt", "a\n", FileKind::Regular),
            ("c.txt", "c=000\n", FileKind::Regular),
        ],
        &[],
    );
    let land_args = LandArgs {
        target_ref: None,
        create: false,
        check: false,
    };
    let mut theirs = env.wc();
    let mut mine = env.wc();
    write(&theirs, "a.txt", "a theirs\n");
    commit::run(&mut theirs, &commit_args("theirs")).unwrap();
    assert_eq!(land::run(&mut theirs, &land_args).unwrap(), 0);
    write(&mine, "a.txt", "a mine\n");
    write(&mine, "c.txt", "c=111\n");
    commit::run(&mut mine, &commit_args("mine")).unwrap();
    assert_eq!(land::run(&mut mine, &land_args).unwrap(), 5);
    assert_eq!(read(&mine, "c.txt"), "c=111\n");

    // On a coarse clock the land's write over the file it had just
    // materialized keeps the mtime it recorded; the size is the same too.
    let mine = env.reopen(&mine);
    let recorded = mine.wc.state.files["c.txt"].mtime_ns;
    if recorded != RACY_MTIME_NS {
        fs::File::options()
            .write(true)
            .open(mine.wc.abs("c.txt"))
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_nanos(recorded as u64))
            .unwrap();
    }
    assert!(
        changes(&mine).contains(&("c.txt".to_string(), Change::Modified)),
        "{:?}",
        changes(&mine)
    );
}

// Racily clean entries after Leep's own writes. Each test runs one command
// on a clock so coarse that every file it records falls in the tick of its
// state saves, saves once more on a later tick (as `land` does after the
// checkout it runs), then edits the files the command wrote the way an edit
// in that tick would leave them: same size, same mtime. The edit must show,
// in this process and in the next. Pinning the clock and the mtimes makes
// this fail the same way on every filesystem.

/// Run `f` with every file recorded so far in the tick of each state save.
fn in_one_tick<R>(f: impl FnOnce() -> R) -> R {
    let _clock = pin_fs_clock(&[i64::MIN + 1]);
    f()
}

/// Rewrite `rel` with other bytes of the same size and put its mtime back.
fn same_tick_edit(ctx: &Ctx, rel: &str) {
    let p = ctx.wc.abs(rel);
    let mtime = fs::metadata(&p).unwrap().modified().unwrap();
    let new: Vec<u8> = fs::read(&p)
        .unwrap()
        .iter()
        .map(|b| if *b == b'#' { b'%' } else { b'#' })
        .collect();
    fs::write(&p, new).unwrap();
    fs::File::options()
        .write(true)
        .open(&p)
        .unwrap()
        .set_modified(mtime)
        .unwrap();
}

#[track_caller]
fn assert_same_tick_edits_seen(env: &Env, ctx: &mut Ctx, paths: &[&str]) {
    {
        let _later = pin_fs_clock(&[i64::MAX]);
        ctx.wc.save_state().unwrap();
    }
    for p in paths {
        same_tick_edit(ctx, p);
    }
    let reopened = env.reopen(ctx);
    for (when, c) in [("in process", &*ctx), ("after reopening", &reopened)] {
        let seen = changes(c);
        for p in paths {
            assert!(
                seen.contains(&(p.to_string(), Change::Modified)),
                "{p} {when}: {seen:?}"
            );
        }
    }
}

#[test]
fn same_tick_edits_after_a_checkout_are_seen_and_committed() {
    let mut env = Env::new();
    seed_two(&env);
    let mut ctx = in_one_tick(|| env.wc());
    assert_same_tick_edits_seen(&env, &mut ctx, &["a.txt", "b.txt"]);
    commit::run(&mut ctx, &commit_args("same size")).unwrap();
}

#[test]
fn same_tick_edits_after_a_switch_are_seen() {
    let mut env = Env::new();
    let cs1 = seed_two(&env);
    env.mock
        .seed(Some(cs1), &[("a.txt", "a2\n", FileKind::Regular)], &[]);
    let mut ctx = env.wc();
    let args = SwitchArgs {
        name: "old".into(),
        rev: Some(cs1.to_string()),
        create: true,
    };
    in_one_tick(|| branch::switch(&mut ctx, &args)).unwrap();
    assert_eq!(read(&ctx, "a.txt"), "a\n");
    assert_same_tick_edits_seen(&env, &mut ctx, &["a.txt"]);
}

#[test]
fn same_tick_edits_after_a_rebased_land_are_seen() {
    let mut env = Env::new();
    let cs1 = seed_two(&env);
    let mut ctx = env.wc();
    write(&ctx, "b.txt", "b mine\n");
    commit::run(&mut ctx, &commit_args("mine")).unwrap();
    env.mock.seed(
        Some(cs1),
        &[("a.txt", "a theirs\n", FileKind::Regular)],
        &[],
    );
    let land_args = LandArgs {
        target_ref: None,
        create: false,
        check: false,
    };
    assert_eq!(in_one_tick(|| land::run(&mut ctx, &land_args)).unwrap(), 0);
    assert_eq!(read(&ctx, "a.txt"), "a theirs\n");
    assert_same_tick_edits_seen(&env, &mut ctx, &["a.txt"]);
}

#[test]
fn same_tick_edits_after_a_land_conflict_are_seen() {
    let mut env = Env::new();
    let cs1 = seed_two(&env);
    let mut ctx = env.wc();
    write(&ctx, "a.txt", "a mine\n");
    commit::run(&mut ctx, &commit_args("mine")).unwrap();
    env.mock.seed(
        Some(cs1),
        &[
            ("a.txt", "a theirs\n", FileKind::Regular),
            ("b.txt", "b theirs\n", FileKind::Regular),
        ],
        &[],
    );
    let land_args = LandArgs {
        target_ref: None,
        create: false,
        check: false,
    };
    assert_eq!(in_one_tick(|| land::run(&mut ctx, &land_args)).unwrap(), 5);
    assert_eq!(read(&ctx, "b.txt"), "b theirs\n");
    assert_same_tick_edits_seen(&env, &mut ctx, &["b.txt"]);
}

#[test]
fn same_tick_edits_after_a_sync_conflict_are_seen() {
    let mut env = Env::new();
    let cs1 = env.mock.seed(
        None,
        &[
            ("img.bin", "base\0", FileKind::Regular),
            ("a.txt", "a\n", FileKind::Regular),
            ("c.txt", "c\n", FileKind::Regular),
        ],
        &[],
    );
    let mut ctx = env.wc();
    write(&ctx, "img.bin", "mine\0");
    write(&ctx, "a.txt", "a mine\n");
    env.mock.seed(
        Some(cs1),
        &[
            ("img.bin", "theirs\0", FileKind::Regular),
            ("c.txt", "c theirs\n", FileKind::Regular),
        ],
        &[],
    );
    assert_eq!(
        in_one_tick(|| sync(&mut ctx, &SyncArgs::default())).unwrap(),
        5
    );
    assert_eq!(ctx.wc.state.unresolved, ["img.bin"]);
    assert_eq!(read(&ctx, "c.txt"), "c theirs\n");
    assert_same_tick_edits_seen(&env, &mut ctx, &["c.txt"]);
}

/// `reset --soft` keeps files that differ from REV and records REV's
/// content for them, unverified. A file can carry any mtime, the epoch
/// included (archives built with `SOURCE_DATE_EPOCH=0`), so the mark must be
/// one no file has: a recorded 0 once matched it and hid the difference.
#[test]
fn reset_soft_sees_a_same_size_difference_at_any_mtime() {
    let mut env = Env::new();
    seed_two(&env);
    let mut ctx = env.wc();
    write(&ctx, "a.txt", "A\n");
    commit::run(&mut ctx, &commit_args("caps")).unwrap();
    fs::File::options()
        .write(true)
        .open(ctx.wc.abs("a.txt"))
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH)
        .unwrap();
    reset::run(&mut ctx, &reset_args(Some("main"), false, false)).unwrap();
    assert_eq!(changes(&ctx), [("a.txt".to_string(), Change::Modified)]);
    assert_eq!(
        changes(&env.reopen(&ctx)),
        [("a.txt".to_string(), Change::Modified)]
    );
}

// ---- commit PATH... ----

fn commit_paths(ctx: &mut Ctx, paths: &[&str], msg: &str) -> Result<i32, CliError> {
    commit::run(
        ctx,
        &CommitArgs {
            paths: paths.iter().map(|p| p.to_string()).collect(),
            ..commit_args(msg)
        },
    )
}

/// The paths changeset `id` changes.
fn recorded(env: &Env, id: ChangesetId) -> Vec<String> {
    let d = env.mock.data.lock().unwrap();
    d.changesets[&id]
        .changes
        .keys()
        .map(|p| p.as_str().to_string())
        .collect()
}

#[test]
fn commit_with_paths_records_only_them_and_leaves_the_rest() {
    let mut env = Env::new();
    let cs1 = env.mock.seed(
        None,
        &[
            ("a.txt", "a\n", FileKind::Regular),
            ("b.txt", "b\n", FileKind::Regular),
            ("src/x", "x\n", FileKind::Regular),
            ("src/y", "y\n", FileKind::Regular),
            ("srcs", "not under src\n", FileKind::Regular),
        ],
        &[],
    );
    let mut ctx = env.wc();
    write(&ctx, "a.txt", "a edited\n");
    fs::remove_file(ctx.wc.abs("b.txt")).unwrap();
    write(&ctx, "src/x", "x edited\n");
    fs::remove_file(ctx.wc.abs("src/y")).unwrap();
    write(&ctx, "src/new", "new\n");
    write(&ctx, "srcs", "edited\n");

    // A directory takes the edits, adds and deletes below it, and nothing
    // that only shares its name's start.
    commit_paths(&mut ctx, &["src"], "src only").unwrap();
    let first = ctx.wc.state.base.unwrap();
    assert_eq!(recorded(&env, first), ["src/new", "src/x", "src/y"]);
    let left = [
        ("a.txt".to_string(), Change::Modified),
        ("b.txt".to_string(), Change::Deleted),
        ("srcs".to_string(), Change::Modified),
    ];
    assert_eq!(changes(&ctx), left);
    assert_eq!(read(&ctx, "a.txt"), "a edited\n");
    // What a later process sees.
    let mut ctx = env.reopen(&ctx);
    assert_eq!(changes(&ctx), left);

    // A deleted file can be named though it is gone from disk.
    commit_paths(&mut ctx, &["b.txt", "srcs"], "two files").unwrap();
    let second = ctx.wc.state.base.unwrap();
    assert_eq!(recorded(&env, second), ["b.txt", "srcs"]);
    // No paths: everything left, as before.
    commit::run(&mut ctx, &commit_args("the rest")).unwrap();
    let third = ctx.wc.state.base.unwrap();
    assert_eq!(recorded(&env, third), ["a.txt"]);
    assert!(changes(&ctx).is_empty());
    let d = env.mock.data.lock().unwrap();
    assert_eq!(d.changesets[&first].parents, [cs1]);
    assert_eq!(d.changesets[&third].parents, [second]);
}

#[test]
fn commit_refuses_a_path_with_nothing_to_commit() {
    let mut env = Env::new();
    let cs1 = seed_two(&env);
    let mut ctx = env.wc();
    write(&ctx, "a.txt", "a edited\n");
    write(&ctx, ".leepignore", "*.log\n");
    write(&ctx, "x.log", "ignored\n");

    let e = commit_paths(&mut ctx, &["a.txt", "b.txt"], "m").unwrap_err();
    assert!(exits(6, e).contains("b.txt has no changes to commit"));
    let e = commit_paths(&mut ctx, &["typo.txt"], "m").unwrap_err();
    assert!(exits(4, e).contains("typo.txt does not match"));
    let e = commit_paths(&mut ctx, &["x.log"], "m").unwrap_err();
    assert!(user_err(e).contains("ignored"));
    assert_eq!(ctx.wc.state.base, Some(cs1), "nothing was committed");
    assert_eq!(changes(&ctx).len(), 2);
}

#[test]
fn commit_takes_one_side_of_a_rename() {
    let mut env = Env::new();
    seed_two(&env);
    let mut ctx = env.wc();
    fs::rename(ctx.wc.abs("a.txt"), ctx.wc.abs("moved.txt")).unwrap();

    commit_paths(&mut ctx, &["moved.txt"], "the copy").unwrap();
    let id = ctx.wc.state.base.unwrap();
    assert_eq!(recorded(&env, id), ["moved.txt"]);
    assert_eq!(changes(&ctx), [("a.txt".to_string(), Change::Deleted)]);
    commit_paths(&mut ctx, &["a.txt"], "the delete").unwrap();
    assert!(changes(&ctx).is_empty());
}

#[test]
fn commit_refuses_half_of_a_file_turned_directory() {
    let mut env = Env::new();
    let cs1 = seed_two(&env);
    let mut ctx = env.wc();
    fs::remove_file(ctx.wc.abs("a.txt")).unwrap();
    write(&ctx, "a.txt/inner", "now a directory\n");

    let e = commit_paths(&mut ctx, &["a.txt/inner"], "m").unwrap_err();
    assert!(user_err(e).contains("without the delete of a.txt"));
    assert_eq!(ctx.wc.state.base, Some(cs1));
    commit_paths(&mut ctx, &["a.txt"], "both").unwrap();
    let id = ctx.wc.state.base.unwrap();
    assert_eq!(recorded(&env, id), ["a.txt", "a.txt/inner"]);
}

#[test]
fn commit_refuses_to_split_a_merge_pick_or_land_resolution() {
    let mut env = Env::new();
    let cs1 = seed_two(&env);
    let other = env.mock.seed(None, &[("z", "z\n", FileKind::Regular)], &[]);
    let mut ctx = env.wc();
    let base = ctx.wc.state.base.unwrap();
    assert_ne!(cs1, other);
    write(&ctx, "a.txt", "resolved\n");
    write(&ctx, "b.txt", "resolved\n");

    let merge = MergeState {
        other,
        message: "merge".into(),
        added: vec![],
        wrote: None,
        wrote_kinds: Default::default(),
        kept_aside: Vec::new(),
        resolved: Vec::new(),
    };
    ctx.wc.state.merge_in_progress = Some(merge);
    let e = commit_paths(&mut ctx, &["a.txt"], "m").unwrap_err();
    assert!(user_err(e).contains("a merge is committed whole"));
    ctx.wc.state.merge_in_progress = None;

    let pick = PickState {
        from: other,
        message: "pick".into(),
        revert: false,
        added: vec![],
        wrote: None,
        wrote_kinds: Default::default(),
        kept_aside: Vec::new(),
        temp: None,
        resolved: Vec::new(),
    };
    ctx.wc.state.pick_in_progress = Some(pick);
    let e = commit_paths(&mut ctx, &["a.txt"], "m").unwrap_err();
    assert!(user_err(e).contains("a cherry-pick is committed whole"));
    // Paths that leave nothing out split nothing.
    commit_paths(&mut ctx, &["a.txt", "b.txt"], "m").unwrap();
    assert!(ctx.wc.state.pick_in_progress.is_none());
    assert_ne!(ctx.wc.state.base, Some(base));

    write(&ctx, "a.txt", "again\n");
    write(&ctx, "b.txt", "again\n");
    ctx.wc.state.resolving = Some(ResolvingLand {
        from: vec![other],
        target_ref: "main".into(),
        onto: ctx.wc.state.base.unwrap(),
        message: None,
    });
    let e = commit_paths(&mut ctx, &["b.txt"], "m").unwrap_err();
    assert!(user_err(e).contains("a land's conflicts is committed whole"));
}

// ---- switch -c with uncommitted changes ----

#[test]
fn switch_create_at_the_base_keeps_uncommitted_changes() {
    let mut env = Env::new();
    let cs1 = seed_two(&env);
    let mut ctx = env.wc();
    write(&ctx, "a.txt", "a edited\n");
    write(&ctx, "new.txt", "new\n");
    fs::remove_file(ctx.wc.abs("b.txt")).unwrap();
    let before = changes(&ctx);
    let create = |name: &str, rev: Option<&str>| SwitchArgs {
        name: name.into(),
        rev: rev.map(Into::into),
        create: true,
    };

    branch::switch(&mut ctx, &create("topic", None)).unwrap();
    assert_eq!(ctx.wc.config.target_ref, "topic");
    assert_eq!(changes(&ctx), before);
    assert_eq!(read(&ctx, "a.txt"), "a edited\n");
    // The same when the base is named another way.
    branch::switch(&mut ctx, &create("topic2", Some("main"))).unwrap();
    assert_eq!(changes(&ctx), before);
    let mut ctx = env.reopen(&ctx);
    assert_eq!(ctx.wc.config.target_ref, "topic2");
    assert_eq!(changes(&ctx), before);

    // Elsewhere would overwrite them: refused, and no branch is made.
    env.mock
        .seed(Some(cs1), &[("a.txt", "landed\n", FileKind::Regular)], &[]);
    let e = branch::switch(&mut ctx, &create("topic3", Some("main"))).unwrap_err();
    assert!(user_err(e).contains("uncommitted changes"));
    assert!(!env.mock.data.lock().unwrap().refs.contains_key("topic3"));
    assert_eq!(ctx.wc.config.target_ref, "topic2");
    assert_eq!(read(&ctx, "a.txt"), "a edited\n");
}

// ---- a land after a switch that failed ----

fn switch_args(name: &str, create: bool) -> SwitchArgs {
    SwitchArgs {
        name: name.into(),
        rev: None,
        create,
    }
}

fn land_on(target_ref: Option<&str>) -> LandArgs {
    LandArgs {
        target_ref: target_ref.map(Into::into),
        create: false,
        check: false,
    }
}

/// A working copy on main with a landed-ready commit, made after a switch
/// to `review/x` failed.
fn after_failed_switch(env: &mut Env) -> Ctx {
    seed_two(env);
    let mut ctx = env.wc();
    branch::switch(&mut ctx, &switch_args("review/x", false)).unwrap_err();
    let mut ctx = env.reopen(&ctx);
    assert_eq!(ctx.wc.state.failed_switch.as_deref(), Some("review/x"));
    write(&ctx, "a.txt", "mine\n");
    commit::run(&mut ctx, &commit_args("m")).unwrap();
    env.reopen(&ctx)
}

#[test]
fn a_plain_land_after_a_failed_switch_is_refused() {
    let mut env = Env::new();
    let mut ctx = after_failed_switch(&mut env);
    let head = env.main();

    let e = land::run(&mut ctx, &land_on(None)).unwrap_err();
    assert_eq!(
        e.hint(),
        Some(
            "retry `leep switch review/x`, or name the ref if you mean it: `leep land --ref main`"
        )
    );
    assert_eq!(
        user_err(e),
        "the last switch, to review/x, failed, so this would land on main"
    );
    assert_eq!(env.main(), head, "nothing landed");
    // It still holds on a second try.
    let mut ctx = env.reopen(&ctx);
    assert!(land::run(&mut ctx, &land_on(None)).is_err());

    // Naming the target settles it, for later plain lands too.
    assert_eq!(land::run(&mut ctx, &land_on(Some("main"))).unwrap(), 0);
    assert_ne!(env.main(), head);
    let mut ctx = env.reopen(&ctx);
    assert_eq!(ctx.wc.state.failed_switch, None);
    write(&ctx, "a.txt", "more\n");
    commit::run(&mut ctx, &commit_args("m2")).unwrap();
    assert_eq!(land::run(&mut ctx, &land_on(None)).unwrap(), 0);
}

#[test]
fn landing_elsewhere_by_name_keeps_the_guard_for_a_plain_land() {
    let mut env = Env::new();
    let mut ctx = after_failed_switch(&mut env);
    let head = env.main();
    env.mock
        .data
        .lock()
        .unwrap()
        .refs
        .insert("review/y".into(), head);
    assert_eq!(land::run(&mut ctx, &land_on(Some("review/y"))).unwrap(), 0);
    assert!(land::run(&mut ctx, &land_on(None)).is_err());
    assert_eq!(env.main(), head);
}

#[test]
fn a_later_switch_clears_the_failed_one() {
    let mut env = Env::new();
    let mut ctx = after_failed_switch(&mut env);
    branch::switch(&mut ctx, &switch_args("review/x", true)).unwrap();
    assert_eq!(env.reopen(&ctx).wc.state.failed_switch, None);
    assert_eq!(land::run(&mut ctx, &land_on(None)).unwrap(), 0);

    // Failing to switch to the ref it is already on leaves no doubt.
    branch::switch(&mut ctx, &switch_args("gone", false)).unwrap_err();
    let at = ctx.wc.state.base;
    env.mock.seed_on(
        "review/x",
        at,
        &[("a.txt", "moved on\n", FileKind::Regular)],
        &[],
    );
    write(&ctx, "a.txt", "dirty\n");
    branch::switch(&mut ctx, &switch_args("review/x", false)).unwrap_err();
    assert_eq!(env.reopen(&ctx).wc.state.failed_switch, None);
}

#[test]
fn a_failed_switch_saves_nothing_but_the_record() {
    let mut env = Env::new();
    seed_two(&env);
    let mut ctx = env.wc();
    write(&ctx, "a.txt", "edited\n");
    let (before, changed) = (ctx.wc.state.clone(), changes(&ctx));
    // Refused for the uncommitted change on a path the switch writes; the
    // branch exists.
    let head = env.main();
    env.mock.seed_on(
        "review/x",
        Some(head),
        &[("a.txt", "on review/x\n", FileKind::Regular)],
        &[],
    );
    let e = branch::switch(&mut ctx, &switch_args("review/x", false)).unwrap_err();
    assert!(user_err(e).contains("uncommitted changes"));
    let mut saved = saved_state(&ctx.wc.root, &before);
    assert_eq!(saved.failed_switch.take().as_deref(), Some("review/x"));
    assert_eq!(saved, before);
    assert_eq!(changes(&ctx), changed);
}

// ---- land with uncommitted changes ----

fn land_main(ctx: &mut Ctx) -> Result<i32, CliError> {
    let args = LandArgs {
        target_ref: None,
        create: false,
        check: false,
    };
    land::run(ctx, &args)
}

/// A commit to b.txt, then an uncommitted edit to a.txt and a new file.
fn commit_then_edit(ctx: &mut Ctx) -> ChangesetId {
    write(ctx, "b.txt", "b committed\n");
    commit::run(ctx, &commit_args("b")).unwrap();
    write(ctx, "a.txt", "a edited\n");
    write(ctx, "new.txt", "new\n");
    ctx.wc.state.base.unwrap()
}

fn edits() -> [(String, Change); 2] {
    [
        ("a.txt".to_string(), Change::Modified),
        ("new.txt".to_string(), Change::Added),
    ]
}

#[test]
fn a_fast_forward_land_leaves_uncommitted_changes_alone() {
    let mut env = Env::new();
    seed_two(&env);
    let mut ctx = env.wc();
    let base = commit_then_edit(&mut ctx);
    assert_eq!(land_main(&mut ctx).unwrap(), 0);
    assert_eq!(env.main(), base);
    assert_eq!(changes(&ctx), edits());
    assert_eq!(read(&ctx, "a.txt"), "a edited\n");
    assert_eq!(snapshots(&env, "land"), 0, "nothing had to move");
    assert!(!env.mock.data.lock().unwrap().files[&base].contains_key("new.txt"));
}

#[test]
fn a_rebased_land_carries_uncommitted_changes_along() {
    let mut env = Env::new();
    let cs1 = seed_two(&env);
    let mut ctx = env.wc();
    let base = commit_then_edit(&mut ctx);
    env.mock
        .seed(Some(cs1), &[("c.txt", "c\n", FileKind::Regular)], &[]);
    assert_eq!(land_main(&mut ctx).unwrap(), 0);

    let landed = env.main();
    assert_ne!(landed, base);
    assert_eq!(ctx.wc.state.base, Some(landed));
    assert_eq!(read(&ctx, "c.txt"), "c\n");
    assert_eq!(read(&ctx, "a.txt"), "a edited\n");
    assert_eq!(changes(&ctx), edits());
    assert_eq!(changes(&env.reopen(&ctx)), edits());
    // The rest can be committed and landed as usual.
    commit::run(&mut ctx, &commit_args("rest")).unwrap();
    assert_eq!(land_main(&mut ctx).unwrap(), 0);
    assert_eq!(env.main(), ctx.wc.state.base.unwrap());
}

#[test]
fn a_rebased_land_marks_uncommitted_changes_that_conflict() {
    let mut env = Env::new();
    let cs1 = seed_two(&env);
    let mut ctx = env.wc();
    commit_then_edit(&mut ctx);
    env.mock.seed(
        Some(cs1),
        &[("a.txt", "a theirs\n", FileKind::Regular)],
        &[],
    );
    assert_eq!(land_main(&mut ctx).unwrap(), 0, "the land itself is done");

    assert_eq!(ctx.wc.state.base, Some(env.main()));
    let a = read(&ctx, "a.txt");
    assert!(
        a.contains("<<<<<<<") && a.contains("a edited") && a.contains("a theirs"),
        "{a}"
    );
    assert_eq!(changes(&ctx)[0], ("a.txt".to_string(), Change::Conflicted));
    assert_eq!(read(&ctx, "new.txt"), "new\n");
}

#[test]
fn a_land_whose_edits_cannot_follow_still_succeeds() {
    let mut env = Env::new();
    let cs1 = seed_two(&env);
    let mut ctx = env.wc();
    let base = commit_then_edit(&mut ctx);
    env.mock
        .seed(Some(cs1), &[("c.txt", "c\n", FileKind::Regular)], &[]);
    env.mock.data.lock().unwrap().fail_rebase = true;
    assert_eq!(land_main(&mut ctx).unwrap(), 0);
    let landed = env.main();
    assert_ne!(landed, base);
    assert_eq!(ctx.wc.state.base, Some(base));
    assert_eq!(changes(&ctx), edits());

    // The way out the warning names.
    env.mock.data.lock().unwrap().fail_rebase = false;
    stash_push(&mut ctx, None).unwrap();
    let args = CheckoutArgs {
        rev: landed.to_string(),
        prefixes: vec![],
        add_prefixes: vec![],
        profile: None,
        full: false,
        force: false,
    };
    checkout(&mut ctx, &args).unwrap();
    stash_cmd(&mut ctx, StashCmd::Pop(IndexArg { index: None })).unwrap();
    assert_eq!(ctx.wc.state.base, Some(landed));
    assert_eq!(changes(&ctx), edits());
}

#[test]
fn a_conflicted_land_with_uncommitted_changes_touches_nothing() {
    let mut env = Env::new();
    let cs1 = seed_two(&env);
    let mut ctx = env.wc();
    let base = commit_then_edit(&mut ctx);
    let head = env.mock.seed(
        Some(cs1),
        &[("b.txt", "b theirs\n", FileKind::Regular)],
        &[],
    );
    let m = conflict_err(land_main(&mut ctx).unwrap_err());
    assert!(
        m.contains("conflicts in b.txt") && m.contains("a.txt, new.txt"),
        "{m}"
    );
    assert_eq!(env.main(), head);
    assert_eq!(ctx.wc.state.base, Some(base));
    assert!(ctx.wc.state.resolving.is_none());
    assert_eq!(read(&ctx, "b.txt"), "b committed\n");
    assert_eq!(changes(&ctx), edits());

    // Set aside, the same land writes its markers.
    stash_push(&mut ctx, None).unwrap();
    assert_eq!(land_main(&mut ctx).unwrap(), 5);
    assert!(read(&ctx, "b.txt").contains("<<<<<<<"));
}

#[test]
fn a_land_with_only_uncommitted_changes_is_refused() {
    let mut env = Env::new();
    let cs1 = seed_two(&env);
    let mut ctx = env.wc();
    write(&ctx, "a.txt", "a edited\n");
    // With the base at the ref's head, and behind it.
    for _ in 0..2 {
        let m = user_err(land_main(&mut ctx).unwrap_err());
        assert!(m.contains("nothing to land"), "{m}");
        env.mock
            .seed(Some(cs1), &[("c.txt", "c\n", FileKind::Regular)], &[]);
    }
    assert_eq!(changes(&ctx), [("a.txt".to_string(), Change::Modified)]);
}
