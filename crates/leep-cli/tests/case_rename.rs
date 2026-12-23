//! A commit that renames a file only in case, and changes it, where the
//! file system ignores case: the new spelling opens the old file until the
//! command removes it. Each test runs only where the working copy folds
//! case (macOS and Windows by default); elsewhere it returns at once.

mod common;

use std::fs;
use std::path::Path;

use common::Mock;
use leep_cli::cache::Cache;
use leep_cli::commands::branch::{self, SwitchArgs};
use leep_cli::commands::checkout::{checkout, sync, CheckoutArgs, SyncArgs};
use leep_cli::commands::init::{self, InitArgs};
use leep_cli::commands::land::{self, LandArgs};
use leep_cli::commands::merge::{self, MergeArgs};
use leep_cli::commands::Ctx;
use leep_cli::materialize::test_hook;
use leep_core::{ChangesetId, FileKind};

/// A working copy of `main`, or `None` where its folder keeps case.
fn init_wc(mock: &Mock, dir: &Path, cache: &Path) -> Option<Ctx> {
    let args = InitArgs {
        target_ref: "main".into(),
        prefixes: Vec::new(),
        dir: Some(dir.to_path_buf()),
    };
    let ctx = init::run(&args, &mock.url, None, false, Cache::new(cache), false)
        .unwrap()
        .0;
    leep_cli::status::folds_case(dir).then_some(ctx)
}

/// The names in `dir`, as spelled on disk, `.leep` left out.
fn names(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n != ".leep")
        .collect();
    v.sort();
    v
}

fn clean(ctx: &Ctx) -> bool {
    leep_cli::status::status(&ctx.wc).unwrap().is_clean()
}

fn read(dir: &Path, p: &str) -> String {
    fs::read_to_string(dir.join(p)).unwrap()
}

fn rev(ctx: &mut Ctx, rev: impl ToString) {
    let args = CheckoutArgs {
        rev: rev.to_string(),
        prefixes: Vec::new(),
        add_prefixes: Vec::new(),
        force: false,
    };
    checkout(ctx, &args).unwrap();
}

/// `main` with `Read.txt` and `x.txt`, and the commit on it that renames
/// `Read.txt` to `read.txt` with new content, on `ref_`.
fn seed(mock: &Mock, ref_: &str) -> (ChangesetId, ChangesetId) {
    let one = mock.seed(
        None,
        &[
            ("Read.txt", "one\n", FileKind::Regular),
            ("x.txt", "x\n", FileKind::Regular),
        ],
        &[],
    );
    let two = mock.seed_on(
        ref_,
        Some(one),
        &[("read.txt", "two\n", FileKind::Regular)],
        &["Read.txt"],
    );
    (one, two)
}

/// checkout and switch write the new spelling and the new content, and
/// a checkout back puts the old spelling back; status is clean each time.
#[test]
fn checkout_and_switch_write_a_case_rename_with_an_edit() {
    let mock = Mock::start();
    let (one, two) = seed(&mock, "b");
    let (dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let Some(mut ctx) = init_wc(&mock, dir.path(), cache.path()) else {
        return;
    };
    rev(&mut ctx, two);
    assert_eq!(names(dir.path()), ["read.txt", "x.txt"]);
    assert_eq!(read(dir.path(), "read.txt"), "two\n");
    assert!(clean(&ctx));

    rev(&mut ctx, one);
    assert_eq!(names(dir.path()), ["Read.txt", "x.txt"]);
    assert_eq!(read(dir.path(), "Read.txt"), "one\n");
    assert!(clean(&ctx));

    let args = SwitchArgs {
        name: "b".into(),
        rev: None,
        create: false,
    };
    branch::switch(&mut ctx, &args).unwrap();
    assert_eq!(names(dir.path()), ["read.txt", "x.txt"]);
    assert!(clean(&ctx));
}

/// `sync` with no local changes, and with an edit to another file, which
/// goes through the checked write that carries edits.
#[test]
fn sync_writes_a_case_rename_with_an_edit() {
    for edit in [false, true] {
        let mock = Mock::start();
        seed(&mock, "main");
        let (dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let Some(mut ctx) = init_wc_at_one(&mock, dir.path(), cache.path()) else {
            return;
        };
        if edit {
            fs::write(dir.path().join("x.txt"), "x edited\n").unwrap();
        }
        sync(&mut ctx, &SyncArgs::default()).unwrap();
        assert_eq!(names(dir.path()), ["read.txt", "x.txt"], "edit: {edit}");
        assert_eq!(read(dir.path(), "read.txt"), "two\n");
        let x = if edit { "x edited\n" } else { "x\n" };
        assert_eq!(read(dir.path(), "x.txt"), x);
        assert_eq!(clean(&ctx), !edit);
    }
}

/// A working copy made before `main` renames: `seed` again with the rename
/// landing on `main` after it.
fn init_wc_at_one(mock: &Mock, dir: &Path, cache: &Path) -> Option<Ctx> {
    let head = mock.data.lock().unwrap().refs["main"];
    let parent = mock.data.lock().unwrap().changesets[&head]
        .parents
        .first()
        .copied()
        .unwrap();
    mock.data.lock().unwrap().refs.insert("main".into(), parent);
    let ctx = init_wc(mock, dir, cache);
    mock.data.lock().unwrap().refs.insert("main".into(), head);
    ctx
}

/// A renamed directory: `Dir/a.txt` becomes `dir/a.txt`, edited. The
/// folder is spelled as the target has it afterwards.
#[test]
fn a_directory_renamed_in_case_is_spelled_as_the_target_has_it() {
    let mock = Mock::start();
    let one = mock.seed(None, &[("Dir/a.txt", "one\n", FileKind::Regular)], &[]);
    let (dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let Some(mut ctx) = init_wc(&mock, dir.path(), cache.path()) else {
        return;
    };
    mock.seed(
        Some(one),
        &[("dir/a.txt", "two\n", FileKind::Regular)],
        &["Dir/a.txt"],
    );
    sync(&mut ctx, &SyncArgs::default()).unwrap();
    assert_eq!(names(dir.path()), ["dir"]);
    assert_eq!(names(&dir.path().join("dir")), ["a.txt"]);
    assert_eq!(read(dir.path(), "dir/a.txt"), "two\n");
    assert!(clean(&ctx));
}

/// `land` carrying an edit over a rename that landed on `main` meanwhile.
#[test]
fn land_carries_edits_over_a_case_rename() {
    let mock = Mock::start();
    let one = mock.seed(
        None,
        &[
            ("Read.txt", "one\n", FileKind::Regular),
            ("x.txt", "x\n", FileKind::Regular),
        ],
        &[],
    );
    let stack = mock.seed_on("b", Some(one), &[("s.txt", "s\n", FileKind::Regular)], &[]);
    let (dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let Some(mut ctx) = init_wc(&mock, dir.path(), cache.path()) else {
        return;
    };
    mock.seed(
        Some(one),
        &[("read.txt", "two\n", FileKind::Regular)],
        &["Read.txt"],
    );
    rev(&mut ctx, stack);
    fs::write(dir.path().join("x.txt"), "x edited\n").unwrap();
    let args = LandArgs {
        target_ref: Some("main".into()),
        create: false,
    };
    land::test_hook::take_warnings();
    assert_eq!(land::run(&mut ctx, &args).unwrap(), 0);
    assert_eq!(land::test_hook::take_warnings(), Vec::<String>::new());
    assert_eq!(names(dir.path()), ["read.txt", "s.txt", "x.txt"]);
    assert_eq!(read(dir.path(), "read.txt"), "two\n");
    assert_eq!(read(dir.path(), "x.txt"), "x edited\n");
    assert_eq!(
        ctx.wc.state.base,
        Some(mock.data.lock().unwrap().refs["main"])
    );
}

/// `merge` of a branch that renames, into one that changed another file.
#[test]
fn merge_brings_in_a_case_rename() {
    let mock = Mock::start();
    let (one, _) = seed(&mock, "b");
    let mine = mock.seed_on("c", Some(one), &[("x.txt", "x2\n", FileKind::Regular)], &[]);
    let (dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let Some(mut ctx) = init_wc(&mock, dir.path(), cache.path()) else {
        return;
    };
    rev(&mut ctx, mine);
    let args = MergeArgs {
        rev: Some("b".into()),
        author: Some("tester".into()),
        ..Default::default()
    };
    assert_eq!(merge::run(&mut ctx, &args).unwrap(), 0);
    assert_eq!(names(dir.path()), ["read.txt", "x.txt"]);
    assert_eq!(read(dir.path(), "read.txt"), "two\n");
    assert_eq!(read(dir.path(), "x.txt"), "x2\n");
    assert!(clean(&ctx));
}

/// An edit to the old spelling made before the command stops it, and
/// one made between its checks and its writes stops it too; the edit is
/// kept and nothing else is written.
#[test]
fn an_edit_to_the_renamed_file_still_stops_the_command() {
    // Before: the carry cannot drop the edit, so the new spelling, which
    // still opens the edited file, is refused.
    let mock = Mock::start();
    seed(&mock, "main");
    let (dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let Some(mut ctx) = init_wc_at_one(&mock, dir.path(), cache.path()) else {
        return;
    };
    let base = ctx.wc.state.base;
    fs::write(dir.path().join("Read.txt"), "mine\n").unwrap();
    assert!(sync(&mut ctx, &SyncArgs::default()).is_err());
    assert_eq!(names(dir.path()), ["Read.txt", "x.txt"]);
    assert_eq!(read(dir.path(), "Read.txt"), "mine\n");
    assert_eq!(ctx.wc.state.base, base);

    // A checkout refuses the edited working copy.
    let mock = Mock::start();
    let (_, two) = seed(&mock, "b");
    let (dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut ctx = init_wc(&mock, dir.path(), cache.path()).unwrap();
    fs::write(dir.path().join("Read.txt"), "mine\n").unwrap();
    let args = CheckoutArgs {
        rev: two.to_string(),
        prefixes: Vec::new(),
        add_prefixes: Vec::new(),
        force: false,
    };
    assert!(checkout(&mut ctx, &args).is_err());
    assert_eq!(names(dir.path()), ["Read.txt", "x.txt"]);
    assert_eq!(read(dir.path(), "Read.txt"), "mine\n");

    // While it writes: the sync carrying an edit to x.txt finds Read.txt
    // edited just before it removes it.
    let mock = Mock::start();
    seed(&mock, "main");
    let (dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut ctx = init_wc_at_one(&mock, dir.path(), cache.path()).unwrap();
    let base = ctx.wc.state.base;
    fs::write(dir.path().join("x.txt"), "x edited\n").unwrap();
    let root = dir.path().to_path_buf();
    let _hook = test_hook::set(move |path| {
        if path == "Read.txt" {
            fs::write(root.join("Read.txt"), "mine\n").unwrap();
        }
    });
    let e = sync(&mut ctx, &SyncArgs::default()).unwrap_err();
    assert!(
        e.message()
            .contains("Read.txt changed while leep was writing files"),
        "{}",
        e.message()
    );
    assert_eq!(names(dir.path()), ["Read.txt", "x.txt"]);
    assert_eq!(read(dir.path(), "Read.txt"), "mine\n");
    assert_eq!(read(dir.path(), "x.txt"), "x edited\n");
    assert_eq!(ctx.wc.state.base, base);
}

/// The sync removes `Read.txt` and then cannot write `read.txt` (its blob
/// is gone from the cache): the put back writes the old content under the
/// old spelling.
#[test]
fn a_write_that_fails_after_the_old_spelling_went_puts_it_back() {
    let mock = Mock::start();
    seed(&mock, "main");
    let (dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let Some(mut ctx) = init_wc_at_one(&mock, dir.path(), cache.path()) else {
        return;
    };
    let base = ctx.wc.state.base;
    fs::write(dir.path().join("x.txt"), "x edited\n").unwrap();
    let blobs = cache.path().to_path_buf();
    let root = dir.path().to_path_buf();
    let reached = std::rc::Rc::new(std::cell::Cell::new(false));
    let at = reached.clone();
    let _hook = test_hook::set(move |path| {
        if path == "read.txt" {
            at.set(true);
            assert!(!names(&root).contains(&"Read.txt".to_string()));
            for e in fs::read_dir(&blobs).unwrap() {
                let p = e.unwrap().path();
                if p.is_dir() {
                    fs::remove_dir_all(p).unwrap();
                } else {
                    fs::remove_file(p).unwrap();
                }
            }
        }
    });
    let e = sync(&mut ctx, &SyncArgs::default()).unwrap_err();
    assert!(
        reached.get(),
        "the write of read.txt was reached: {}",
        e.message()
    );
    assert!(!e.left_partly(), "{}", e.message());
    assert_eq!(names(dir.path()), ["Read.txt", "x.txt"]);
    assert_eq!(read(dir.path(), "Read.txt"), "one\n");
    assert_eq!(read(dir.path(), "x.txt"), "x edited\n");
    assert_eq!(ctx.wc.state.base, base);
    assert!(ctx.wc.state.overlaying.is_none());
}

/// Between the removal of `Read.txt` and the write of `read.txt`, someone
/// makes the file again, under either spelling: the sync stops, and the
/// put back leaves their file as they made it.
#[test]
fn a_file_made_again_after_the_old_spelling_went_is_kept() {
    for made in ["read.txt", "Read.txt"] {
        let mock = Mock::start();
        seed(&mock, "main");
        let (dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let Some(mut ctx) = init_wc_at_one(&mock, dir.path(), cache.path()) else {
            return;
        };
        let base = ctx.wc.state.base;
        fs::write(dir.path().join("x.txt"), "x edited\n").unwrap();
        let root = dir.path().to_path_buf();
        let reached = std::rc::Rc::new(std::cell::Cell::new(false));
        let at = reached.clone();
        let _hook = test_hook::set(move |path| {
            if path == "read.txt" {
                at.set(true);
                fs::write(root.join(made), "theirs\n").unwrap();
            }
        });
        let e = sync(&mut ctx, &SyncArgs::default()).unwrap_err();
        assert!(reached.get(), "{made}: {}", e.message());
        assert!(e.left_partly(), "{made}: {}", e.message());
        assert_eq!(names(dir.path()), [made, "x.txt"], "{made}");
        assert_eq!(read(dir.path(), made), "theirs\n", "{made}");
        assert_eq!(read(dir.path(), "x.txt"), "x edited\n");
        assert_eq!(ctx.wc.state.base, base);
    }
}
