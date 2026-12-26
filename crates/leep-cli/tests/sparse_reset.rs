//! `leep reset REV` without `--hard` keeps the files and moves the base. In
//! a sparse working copy the paths outside the prefixes are on no disk, so
//! what differs there between the old base and REV would never be seen by
//! the next commit, which a full copy would commit: such a reset is
//! refused. Sparse and full copies of the same history are compared.

mod common;

use std::fs;

use common::Mock;
use leep_cli::cache::Cache;
use leep_cli::commands::checkout::{checkout, CheckoutArgs};
use leep_cli::commands::commit::{self, CommitArgs};
use leep_cli::commands::init::{self, InitArgs};
use leep_cli::commands::reset::{self, ResetArgs};
use leep_cli::commands::Ctx;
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

    /// A working copy of `topic`, sparse on `in` when `sparse`.
    fn wc(&mut self, sparse: bool) -> Ctx {
        let dir = tempfile::tempdir().unwrap();
        let args = InitArgs {
            target_ref: "topic".into(),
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
}

/// `base` on main; two commits on `topic`, each changing a file inside
/// `in` and one outside it.
struct Repo {
    base: ChangesetId,
    one: ChangesetId,
    two: ChangesetId,
}

fn repo(env: &Env) -> Repo {
    let base = env.mock.seed(
        None,
        &[
            ("in/a.txt", "a\n", REG),
            ("out/b.txt", "b\n", REG),
            ("out/c.txt", "c\n", REG),
        ],
        &[],
    );
    let one = env.mock.seed_on(
        "topic",
        Some(base),
        &[("in/a.txt", "a one\n", REG), ("out/b.txt", "b one\n", REG)],
        &[],
    );
    let two = env.mock.seed_on(
        "topic",
        Some(one),
        &[("in/a.txt", "a two\n", REG), ("out/new.txt", "new\n", REG)],
        &["out/c.txt"],
    );
    Repo { base, one, two }
}

fn reset_to(id: ChangesetId) -> ResetArgs {
    ResetArgs {
        rev: Some(id.to_string()),
        hard: false,
        force: false,
    }
}

fn commit_all() -> CommitArgs {
    CommitArgs {
        message: vec!["squash".into()],
        author: Some("tester".into()),
        ..Default::default()
    }
}

/// Every file of `id` with its content.
fn tree(ctx: &Ctx, id: ChangesetId) -> Vec<(String, String)> {
    let mut v: Vec<_> = ctx
        .client
        .diff(None, &id, None)
        .unwrap()
        .entries
        .into_iter()
        .map(|e| (e.path.to_string(), e.new.unwrap().content.to_string()))
        .collect();
    v.sort();
    v
}

fn reset_hard(id: ChangesetId) -> ResetArgs {
    ResetArgs {
        rev: Some(id.to_string()),
        hard: true,
        force: false,
    }
}

fn state_of(ctx: &Ctx) -> String {
    fs::read_to_string(ctx.wc.root.join(".leep/state.json")).unwrap()
}

/// Squash by hand (reset to the stack's base, commit) in a sparse copy is
/// refused, naming every path outside that differs and the ways on, with
/// nothing changed; a full copy squashes to the tip's tree as before.
#[test]
fn a_squash_by_hand_in_a_sparse_copy_is_refused_naming_the_paths() {
    let mut env = Env::new();
    let r = repo(&env);
    let mut ctx = env.wc(true);
    assert_eq!(ctx.wc.state.base, Some(r.two));
    let before = state_of(&ctx);
    let e = reset::run(&mut ctx, &reset_to(r.base)).unwrap_err();
    assert_eq!(e.exit_code(), 1, "{e}");
    let said = format!("{e} {}", e.hint().unwrap_or(""));
    for want in [
        "out/b.txt, out/c.txt, out/new.txt",
        "nothing was changed",
        "`leep checkout @ --add-prefix PATH`",
        "`leep land --squash --ref REF`",
    ] {
        assert!(said.contains(want), "{want}: {said}");
    }
    assert!(!said.contains("in/a.txt"), "{said}");
    assert_eq!(ctx.wc.state.base, Some(r.two));
    assert_eq!(state_of(&ctx), before);

    let mut full = env.wc(false);
    reset::run(&mut full, &reset_to(r.base)).unwrap();
    commit::run(&mut full, &commit_all()).unwrap();
    let squash = full.wc.state.base.unwrap();
    assert_eq!(tree(&full, squash), tree(&full, r.two));
}

/// Forward too: a full copy that resets to a later commit and commits
/// undoes that commit's changes; a sparse one could not, so it refuses.
#[test]
fn a_sparse_reset_forward_is_refused_too() {
    let mut env = Env::new();
    let r = repo(&env);
    let mut ctx = env.wc(true);
    reset::run(&mut ctx, &reset_hard(r.one)).unwrap();
    let e = reset::run(&mut ctx, &reset_to(r.two)).unwrap_err();
    assert!(e.to_string().contains("(out/c.txt, out/new.txt)"), "{e}");
    assert_eq!(ctx.wc.state.base, Some(r.one));

    let mut full = env.wc(false);
    reset::run(&mut full, &reset_hard(r.one)).unwrap();
    reset::run(&mut full, &reset_to(r.two)).unwrap();
    assert!(!status(&full.wc).unwrap().is_clean());
}

/// Undoing a commit that changed only paths inside, the common case, goes
/// on as before, and the next commit makes that commit again.
#[test]
fn a_sparse_reset_with_nothing_outside_goes_on() {
    let mut env = Env::new();
    let r = repo(&env);
    let three = env
        .mock
        .seed_on("topic", Some(r.two), &[("in/a.txt", "a three\n", REG)], &[]);
    let mut ctx = env.wc(true);
    assert_eq!(ctx.wc.state.base, Some(three));
    let undo = ResetArgs {
        rev: None,
        hard: false,
        force: false,
    };
    reset::run(&mut ctx, &undo).unwrap();
    assert_eq!(ctx.wc.state.base, Some(r.two));
    commit::run(&mut ctx, &commit_all()).unwrap();
    let again = ctx.wc.state.base.unwrap();
    assert_eq!(tree(&ctx, again), tree(&ctx, three));
}

/// The first way on: widened over the paths, the copy squashes by hand to
/// the tip's tree, as a full one does.
#[test]
fn a_widened_copy_squashes_by_hand() {
    let mut env = Env::new();
    let r = repo(&env);
    let mut ctx = env.wc(true);
    let widen = CheckoutArgs {
        rev: "@".into(),
        prefixes: vec![],
        add_prefixes: vec!["out".into()],
        profile: None,
        full: false,
        force: false,
    };
    checkout(&mut ctx, &widen).unwrap();
    reset::run(&mut ctx, &reset_to(r.base)).unwrap();
    commit::run(&mut ctx, &commit_all()).unwrap();
    let squash = ctx.wc.state.base.unwrap();
    assert_eq!(tree(&ctx, squash), tree(&ctx, r.two));
}
