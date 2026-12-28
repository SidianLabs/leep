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
use leep_cli::commands::restore::{self, RestoreArgs};
use leep_cli::commands::stash::{self, IndexArg, PushArgs, StashArgs, StashCmd};
use leep_cli::commands::Ctx;
use leep_cli::materialize::test_hook;
use leep_core::{ChangesetId, FileKind};

/// A working copy of `main`, or `None` where its folder keeps case.
fn init_wc(mock: &Mock, dir: &Path, cache: &Path) -> Option<Ctx> {
    let args = InitArgs {
        profile: None,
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
        profile: None,
        full: false,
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
        check: false,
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
        profile: None,
        full: false,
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

/// What a checkout killed after it wrote the new spelling and before it
/// saved the state leaves: the record of the part way checkout, saved
/// before its first write, the old spelling still recorded (and, with
/// `recorded`, the new one too, as a run stopped later saves it), and on
/// disk the new spelling holding `content`. Then the same checkout again.
fn resume_after_kill(
    old: &str,
    new: &str,
    recorded: bool,
    content: &str,
) -> Option<(tempfile::TempDir, Ctx, leep_cli::error::Result<i32>)> {
    resume_after_kill_with(old, new, recorded, content, None, false)
}

/// [`resume_after_kill`], with `leftover` an untracked file left in the
/// old spelling's folder, which then keeps that folder and its spelling
/// (the new file is written into it), and with `force` for the resume.
fn resume_after_kill_with(
    old: &str,
    new: &str,
    recorded: bool,
    content: &str,
    leftover: Option<&str>,
    force: bool,
) -> Option<(tempfile::TempDir, Ctx, leep_cli::error::Result<i32>)> {
    let mock = Mock::start();
    let one = mock.seed(
        None,
        &[
            (old, "one\n", FileKind::Regular),
            ("x.txt", "x\n", FileKind::Regular),
        ],
        &[],
    );
    let two = mock.seed_on("b", Some(one), &[(new, "two\n", FileKind::Regular)], &[old]);
    let (dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut ctx = init_wc(&mock, dir.path(), cache.path())?;
    ctx.wc.state.materializing = Some(two);
    if recorded {
        let h = leep_core::Hash::of_blob(b"two\n");
        let f = leep_cli::state::FileState::unverified(h, FileKind::Regular, 4);
        ctx.wc.state.files.insert(new.into(), f);
    }
    ctx.wc.save_state().unwrap();
    if let Some(l) = leftover {
        fs::write(dir.path().join(l), "mine\n").unwrap();
    }
    fs::remove_file(dir.path().join(old)).unwrap();
    // The folder of the old spelling goes when it empties, as the
    // checkout's removal prunes it.
    if let (Some((d, _)), None) = (old.rsplit_once('/'), leftover) {
        fs::remove_dir(dir.path().join(d)).unwrap();
    }
    let at = dir.path().join(new);
    fs::create_dir_all(at.parent().unwrap()).unwrap();
    fs::write(&at, content).unwrap();
    let args = CheckoutArgs {
        rev: two.to_string(),
        prefixes: Vec::new(),
        add_prefixes: Vec::new(),
        profile: None,
        full: false,
        force,
    };
    let done = checkout(&mut ctx, &args);
    Some((dir, ctx, done))
}

/// The resume finishes: the new spelling keeps the target's content, the
/// state records only it, and status is clean. So too when the new
/// spelling was recorded already and has nothing left to write, which a
/// removal of the old spelling would have deleted; and for a directory
/// renamed only in case.
#[test]
fn a_checkout_killed_after_the_new_spelling_was_written_finishes() {
    for (old, new, recorded) in [
        ("Read.txt", "read.txt", false),
        ("Read.txt", "read.txt", true),
        ("Dir/a.txt", "dir/a.txt", false),
        ("Dir/a.txt", "dir/a.txt", true),
    ] {
        let case = format!("{old} -> {new}, recorded: {recorded}");
        let Some((dir, ctx, done)) = resume_after_kill(old, new, recorded, "two\n") else {
            return;
        };
        done.unwrap_or_else(|e| panic!("{case}: {}", e.message()));
        let top = new.split('/').next().unwrap();
        let mut want = vec![top, "x.txt"];
        want.sort();
        assert_eq!(names(dir.path()), want, "{case}");
        if let Some((d, f)) = new.rsplit_once('/') {
            assert_eq!(names(&dir.path().join(d)), [f], "{case}");
        }
        assert_eq!(read(dir.path(), new), "two\n", "{case}");
        let keys: Vec<&String> = ctx.wc.state.files.keys().collect();
        assert_eq!(keys, [new, "x.txt"], "{case}");
        assert!(clean(&ctx), "{case}");
        assert_eq!(ctx.wc.state.materializing, None, "{case}");
    }
}

/// An edit made to the new spelling after the kill stops the resume, and
/// is kept. So too when the new spelling was recorded already with the
/// target's content: it is the old spelling the resume removes.
#[test]
fn an_edit_after_a_killed_checkout_stops_the_resume() {
    for (old, new, recorded) in [
        ("Read.txt", "read.txt", false),
        ("Read.txt", "read.txt", true),
        ("Dir/a.txt", "dir/a.txt", false),
        ("Dir/a.txt", "dir/a.txt", true),
    ] {
        let case = format!("{old} -> {new}, recorded: {recorded}");
        let Some((dir, ctx, done)) = resume_after_kill(old, new, recorded, "mine\n") else {
            return;
        };
        let e = done.expect_err(&case);
        // Named as status names it: where case is ignored, a file found
        // in a folder spelled otherwise is reported under its record.
        let named = e.message().contains(new) || e.message().contains(old);
        assert!(named, "{case}: {}", e.message());
        assert_eq!(read(dir.path(), new), "mine\n", "{case}");
        assert!(ctx.wc.state.materializing.is_some(), "{case}");
    }
}

/// A directory renamed only in case whose old folder still holds a file
/// leep does not track (untracked, or ignored): the folder is not emptied,
/// so it keeps its old spelling and the renamed file goes into it. The
/// leftover file is kept, and status shows nothing but it as changed.
#[test]
fn a_renamed_directory_holding_an_untracked_file_keeps_its_spelling() {
    for ignored in [false, true] {
        let mock = Mock::start();
        let mut files = vec![("Dir/a.txt", "one\n", FileKind::Regular)];
        if ignored {
            files.push((".leepignore", "*.log\n", FileKind::Regular));
        }
        let one = mock.seed(None, &files, &[]);
        let (dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let Some(mut ctx) = init_wc(&mock, dir.path(), cache.path()) else {
            return;
        };
        mock.seed(
            Some(one),
            &[("dir/a.txt", "two\n", FileKind::Regular)],
            &["Dir/a.txt"],
        );
        let left = if ignored { "keep.log" } else { "keep.txt" };
        fs::write(dir.path().join("Dir").join(left), "mine\n").unwrap();
        sync(&mut ctx, &SyncArgs::default()).unwrap();
        let top: Vec<String> = names(dir.path())
            .into_iter()
            .filter(|n| n != ".leepignore")
            .collect();
        assert_eq!(top, ["Dir"], "ignored: {ignored}");
        let mut inside = vec!["a.txt", left];
        inside.sort();
        assert_eq!(names(&dir.path().join("Dir")), inside);
        assert_eq!(read(dir.path(), "dir/a.txt"), "two\n");
        assert_eq!(read(&dir.path().join("Dir"), left), "mine\n");
        let st = leep_cli::status::status(&ctx.wc).unwrap();
        let changed: Vec<(&str, _)> = st
            .entries
            .iter()
            .map(|e| (e.path.as_str(), e.change))
            .collect();
        if ignored {
            assert!(changed.is_empty(), "{changed:?}");
        } else {
            assert_eq!(changed.len(), 1, "{changed:?}");
            assert!(
                changed[0].0.eq_ignore_ascii_case("dir/keep.txt"),
                "{changed:?}"
            );
            assert_eq!(changed[0].1, leep_cli::status::Change::Added);
        }
    }
}

/// A directory renamed only in case whose old folder keeps an untracked
/// file, so the new file was written into `Dir`, killed before the state
/// was saved: the folder still lists `Dir`, not `dir`. The resume finishes
/// without calling the target's content an edit or deleting it, whether or
/// not `dir/a.txt` was recorded; the leftover file is kept.
#[test]
fn a_killed_rename_into_a_folder_that_kept_its_spelling_finishes() {
    for recorded in [false, true] {
        let case = format!("recorded: {recorded}");
        let Some((dir, ctx, done)) = resume_after_kill_with(
            "Dir/a.txt",
            "dir/a.txt",
            recorded,
            "two\n",
            Some("Dir/keep.txt"),
            false,
        ) else {
            return;
        };
        done.unwrap_or_else(|e| panic!("{case}: {}", e.message()));
        assert_eq!(names(dir.path()), ["Dir", "x.txt"], "{case}");
        assert_eq!(
            names(&dir.path().join("Dir")),
            ["a.txt", "keep.txt"],
            "{case}"
        );
        assert_eq!(read(dir.path(), "dir/a.txt"), "two\n", "{case}");
        assert_eq!(read(dir.path(), "Dir/keep.txt"), "mine\n", "{case}");
        let keys: Vec<&String> = ctx.wc.state.files.keys().collect();
        assert_eq!(keys, ["dir/a.txt", "x.txt"], "{case}");
        assert_eq!(ctx.wc.state.materializing, None, "{case}");
        let st = leep_cli::status::status(&ctx.wc).unwrap();
        let changed: Vec<&str> = st.entries.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(changed.len(), 1, "{case}: {changed:?}");
        assert!(
            changed[0].eq_ignore_ascii_case("dir/keep.txt"),
            "{case}: {changed:?}"
        );
    }
}

/// The same layout with a real edit made after the kill stops the resume
/// and keeps the edit.
#[test]
fn an_edit_in_a_folder_that_kept_its_spelling_stops_the_resume() {
    for recorded in [false, true] {
        let case = format!("recorded: {recorded}");
        let Some((dir, ctx, done)) = resume_after_kill_with(
            "Dir/a.txt",
            "dir/a.txt",
            recorded,
            "mine\n",
            Some("Dir/keep.txt"),
            false,
        ) else {
            return;
        };
        let e = done.expect_err(&case);
        assert!(
            e.message().to_lowercase().contains("dir/a.txt"),
            "{case}: {}",
            e.message()
        );
        assert_eq!(read(dir.path(), "dir/a.txt"), "mine\n", "{case}");
        assert!(ctx.wc.state.materializing.is_some(), "{case}");
    }
}

/// `checkout --force` after the kill: a paired old spelling is only
/// dropped from the record, never removed, so the target's file stays,
/// in both layouts.
#[test]
fn a_forced_resume_never_removes_the_new_spelling() {
    for (leftover, recorded) in [
        (None, false),
        (None, true),
        (Some("Dir/keep.txt"), false),
        (Some("Dir/keep.txt"), true),
    ] {
        let case = format!("leftover: {leftover:?}, recorded: {recorded}");
        let Some((dir, ctx, done)) =
            resume_after_kill_with("Dir/a.txt", "dir/a.txt", recorded, "two\n", leftover, true)
        else {
            return;
        };
        done.unwrap_or_else(|e| panic!("{case}: {}", e.message()));
        assert_eq!(read(dir.path(), "dir/a.txt"), "two\n", "{case}");
        let keys: Vec<&String> = ctx.wc.state.files.keys().collect();
        assert_eq!(keys, ["dir/a.txt", "x.txt"], "{case}");
        assert_eq!(ctx.wc.state.materializing, None, "{case}");
    }
}

/// A working copy whose `Read.txt` the user renamed by hand to `read.txt`
/// and changed, while a checkout to a commit making the same rename was
/// part way: the resume refuses and keeps their file.
#[test]
fn a_hand_rename_with_other_content_stops_the_resume() {
    let Some((dir, ctx, done)) =
        resume_after_kill_with("Read.txt", "read.txt", false, "mine\n", None, false)
    else {
        return;
    };
    let e = done.expect_err("refused");
    assert!(e.message().contains("read.txt"), "{}", e.message());
    assert_eq!(names(dir.path()), ["read.txt", "x.txt"]);
    assert_eq!(read(dir.path(), "read.txt"), "mine\n");
    assert!(ctx.wc.state.materializing.is_some());
}

/// [`init_wc`], saying so where the test is skipped.
fn folding_wc(mock: &Mock, dir: &Path, cache: &Path, test: &str) -> Option<Ctx> {
    let ctx = init_wc(mock, dir, cache);
    if ctx.is_none() {
        eprintln!("{test}: skipped, {} tells case apart", dir.display());
    }
    ctx
}

/// Rename `from` to `to` where only case differs, through a third name, as
/// a folding disk keeps the old spelling otherwise.
fn respell(dir: &Path, from: &str, to: &str) {
    let via = dir.join(format!("{to}.respell"));
    fs::rename(dir.join(from), &via).unwrap();
    fs::rename(&via, dir.join(to)).unwrap();
}

/// A tracked file `Foo` the target replaces by `foo/bar`: `Foo` goes first,
/// though `foo` finds it, and back again; and a tracked `foo/Sub/a` in a
/// folder the disk spells `Foo/sub` makes way for a file `foo`.
#[test]
fn a_checkout_takes_a_tracked_file_or_folder_spelled_otherwise_for_going() {
    let mock = Mock::start();
    let one = mock.seed(
        None,
        &[
            ("Foo", "f\n", FileKind::Regular),
            ("x.txt", "x\n", FileKind::Regular),
        ],
        &[],
    );
    let two = mock.seed_on(
        "b",
        Some(one),
        &[("foo/bar", "bar\n", FileKind::Regular)],
        &["Foo"],
    );
    let (dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let test = "a_checkout_takes_a_tracked_file_or_folder_spelled_otherwise_for_going";
    let Some(mut ctx) = folding_wc(&mock, dir.path(), cache.path(), test) else {
        return;
    };
    rev(&mut ctx, two);
    assert_eq!(names(dir.path()), ["foo", "x.txt"]);
    assert_eq!(read(dir.path(), "foo/bar"), "bar\n");
    assert!(clean(&ctx));
    rev(&mut ctx, one);
    assert_eq!(names(dir.path()), ["Foo", "x.txt"]);
    assert!(clean(&ctx));

    let three = mock.seed_on(
        "c",
        Some(one),
        &[("foo/Sub/a", "a\n", FileKind::Regular)],
        &["Foo"],
    );
    let four = mock.seed_on(
        "c",
        Some(three),
        &[("foo", "file\n", FileKind::Regular)],
        &["foo/Sub/a"],
    );
    rev(&mut ctx, three);
    respell(&dir.path().join("foo"), "Sub", "sub");
    respell(dir.path(), "foo", "Foo");
    assert!(clean(&ctx));
    rev(&mut ctx, four);
    assert_eq!(names(dir.path()), ["foo", "x.txt"]);
    assert_eq!(read(dir.path(), "foo"), "file\n");
    assert!(clean(&ctx));
}

fn restore_args(paths: &[&str], source: Option<&str>, force: bool) -> RestoreArgs {
    RestoreArgs {
        paths: paths.iter().map(|s| s.to_string()).collect(),
        source: source.map(Into::into),
        force,
        discard_unkept: false,
    }
}

/// Restore and stash take a file spelled otherwise for one they remove,
/// either way round: a tracked `Foo` where `foo/bar` goes (`--source`), a
/// new `foo/bar` in a folder `foo` where `Foo` goes (`--force`), a new
/// `Foo` where the tracked `foo/bar` was deleted (a stash), and `stash pop`
/// putting it back over the folder.
#[test]
fn restore_and_stash_take_a_file_spelled_otherwise_for_going() {
    let mock = Mock::start();
    let one = mock.seed(
        None,
        &[
            ("Foo", "f\n", FileKind::Regular),
            ("x.txt", "x\n", FileKind::Regular),
        ],
        &[],
    );
    let two = mock.seed_on(
        "b",
        Some(one),
        &[("foo/bar", "bar\n", FileKind::Regular)],
        &["Foo"],
    );
    let (dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let test = "restore_and_stash_take_a_file_spelled_otherwise_for_going";
    let Some(mut ctx) = folding_wc(&mock, dir.path(), cache.path(), test) else {
        return;
    };
    let source = two.to_string();
    restore::run(&mut ctx, &restore_args(&["."], Some(&source), false)).unwrap();
    assert_eq!(names(dir.path()), ["foo", "x.txt"]);
    assert_eq!(read(dir.path(), "foo/bar"), "bar\n");
    restore::run(&mut ctx, &restore_args(&["."], None, true)).unwrap();
    assert_eq!(names(dir.path()), ["Foo", "x.txt"]);
    assert!(clean(&ctx));

    rev(&mut ctx, two);
    fs::remove_dir_all(dir.path().join("foo")).unwrap();
    fs::write(dir.path().join("Foo"), "mine\n").unwrap();
    let push = StashArgs {
        cmd: None,
        push: PushArgs::default(),
    };
    stash::run(&mut ctx, &push).unwrap();
    assert_eq!(names(dir.path()), ["foo", "x.txt"]);
    assert_eq!(read(dir.path(), "foo/bar"), "bar\n");
    assert!(clean(&ctx));
    let pop = StashArgs {
        cmd: Some(StashCmd::Pop(IndexArg { index: None })),
        push: PushArgs::default(),
    };
    stash::run(&mut ctx, &pop).unwrap();
    assert_eq!(names(dir.path()), ["Foo", "x.txt"]);
    assert_eq!(read(dir.path(), "Foo"), "mine\n");
}

/// `checkout --force` over an edit to `Read.txt`: the write of `read.txt`
/// replaces it, and the checkout stops after that (a folder is made
/// where `z.txt` goes). The error names `Read.txt` as discarded, as success would.
#[test]
fn a_forced_checkout_that_fails_after_a_respelled_write_names_the_old_spelling() {
    let mock = Mock::start();
    let one = mock.seed(
        None,
        &[
            ("Read.txt", "one\n", FileKind::Regular),
            ("z.txt", "z\n", FileKind::Regular),
        ],
        &[],
    );
    let two = mock.seed_on(
        "b",
        Some(one),
        &[
            ("read.txt", "two\n", FileKind::Regular),
            ("z.txt", "z two\n", FileKind::Regular),
        ],
        &["Read.txt"],
    );
    let (dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let Some(mut ctx) = init_wc(&mock, dir.path(), cache.path()) else {
        return;
    };
    fs::write(dir.path().join("Read.txt"), "mine\n").unwrap();
    // A folder with a file in it where z.txt goes stops the run there.
    let z = dir.path().join("z.txt");
    let _hook = test_hook::set(move |path| {
        if path == "z.txt" {
            fs::remove_file(&z).unwrap();
            fs::create_dir(&z).unwrap();
            fs::write(z.join("kept.txt"), "kept\n").unwrap();
        }
    });
    let args = CheckoutArgs {
        rev: two.to_string(),
        prefixes: Vec::new(),
        add_prefixes: Vec::new(),
        profile: None,
        full: false,
        force: true,
    };
    let e = checkout(&mut ctx, &args).unwrap_err();
    assert_eq!(read(dir.path(), "read.txt"), "two\n", "{}", e.message());
    assert_eq!(e.discarded(), ["Read.txt"], "{}", e.message());
}

/// A forced checkout over `Read.txt` respelled as `read.txt`: an edit to
/// it is named once, under the old spelling, and an unedited one, whose
/// committed content the write replaces, is not named at all.
#[test]
fn a_respelled_file_is_named_once_and_only_when_edited() {
    for edited in [true, false] {
        let mock = Mock::start();
        let (_, two) = seed(&mock, "b");
        let (dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let Some(mut ctx) = init_wc(&mock, dir.path(), cache.path()) else {
            return;
        };
        if edited {
            fs::write(dir.path().join("Read.txt"), "mine\n").unwrap();
        }
        let stats = leep_cli::materialize::materialize(&mut ctx, two, true).unwrap();
        let want: Vec<String> = match edited {
            true => vec!["Read.txt".into()],
            false => Vec::new(),
        };
        assert_eq!(stats.discarded, want, "edited: {edited}");
        assert_eq!(read(dir.path(), "read.txt"), "two\n");
    }
}

/// A merge of a branch that renamed a file only in case, unchanged, into
/// one that changed it: the change follows the rename (ADR 0147, step 2).
/// On a disk that ignores case both spellings are one file, so the write
/// of the new spelling must not be undone by the removal of the old one.
#[test]
fn a_change_follows_a_rename_in_case() {
    let mock = Mock::start();
    mock.data.lock().unwrap().plain_delete_conflicts = true;
    let one = mock.seed(None, &[("Read.txt", "one\n", FileKind::Regular)], &[]);
    mock.seed_on(
        "b",
        Some(one),
        &[("read.txt", "one\n", FileKind::Regular)],
        &["Read.txt"],
    );
    let mine = mock.seed_on(
        "c",
        Some(one),
        &[("Read.txt", "mine\n", FileKind::Regular)],
        &[],
    );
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
    assert_eq!(merge::run(&mut ctx, &args).unwrap(), 5);
    assert_eq!(names(dir.path()), ["read.txt"]);
    assert_eq!(read(dir.path(), "read.txt"), "mine\n");
    let st = leep_cli::status::status(&ctx.wc).unwrap();
    assert!(
        st.entries
            .iter()
            .all(|e| e.change != leep_cli::status::Change::Conflicted),
        "{:?}",
        st.entries
    );
}

/// A move is not followed to a path that, on a disk that ignores case, is
/// one file with another conflict's path: the two changes would meet in it
/// unseen. Here this side moved a.txt to b.txt and deleted B.txt; the
/// merged branch changed both.
#[test]
fn a_change_does_not_follow_onto_another_conflict_spelled_otherwise() {
    let mock = Mock::start();
    mock.data.lock().unwrap().plain_delete_conflicts = true;
    let one = mock.seed(
        None,
        &[
            ("a.txt", "one\n", FileKind::Regular),
            ("B.txt", "base\n", FileKind::Regular),
        ],
        &[],
    );
    mock.seed_on(
        "b",
        Some(one),
        &[
            ("a.txt", "theirs a\n", FileKind::Regular),
            ("B.txt", "theirs B\n", FileKind::Regular),
        ],
        &[],
    );
    let mine = mock.seed_on(
        "c",
        Some(one),
        &[("b.txt", "one\n", FileKind::Regular)],
        &["a.txt", "B.txt"],
    );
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
    assert_eq!(merge::run(&mut ctx, &args).unwrap(), 5);
    // Followed, the branch's change to a.txt would be in b.txt, the file a
    // resolution of B.txt then writes.
    assert_eq!(names(dir.path()), ["b.txt"]);
    assert_eq!(read(dir.path(), "b.txt"), "one\n");
    let mut left = ctx.wc.state.unresolved.clone();
    left.sort();
    assert_eq!(left, ["B.txt", "a.txt"]);
}

/// `restore --source` where the revision spells a tracked file otherwise
/// (`Read.txt` tracked, `read.txt` in the revision): the path found on disk
/// under the new spelling is the tracked file, which the restore removes
/// first, so the new spelling is written whether the content is equal or
/// not. An edit in the tracked file is kept and named once.
#[test]
fn restore_from_a_revision_takes_another_spelling_for_the_tracked_file() {
    for (case, content, edit) in [
        ("equal", "one\n", false),
        ("different", "two\n", false),
        ("edited", "two\n", true),
    ] {
        let mock = Mock::start();
        let one = mock.seed(
            None,
            &[
                ("Read.txt", "one\n", FileKind::Regular),
                ("x.txt", "x\n", FileKind::Regular),
            ],
            &[],
        );
        mock.seed_on(
            "b",
            Some(one),
            &[("read.txt", content, FileKind::Regular)],
            &["Read.txt"],
        );
        let (dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let Some(mut ctx) = init_wc(&mock, dir.path(), cache.path()) else {
            return;
        };
        if edit {
            fs::write(dir.path().join("Read.txt"), "mine\n").unwrap();
        }
        restore::run(&mut ctx, &restore_args(&["."], Some("b"), false)).unwrap();
        assert_eq!(names(dir.path()), ["read.txt", "x.txt"], "{case}");
        assert_eq!(read(dir.path(), "read.txt"), content, "{case}");
        let l = leep_cli::saved::list(dir.path()).unwrap();
        if edit {
            assert_eq!(l.entries.len(), 1, "{case}");
            let m = l.entries[0].1.as_ref().unwrap();
            let paths: Vec<&str> = m.files.iter().map(|f| f.path.as_str()).collect();
            assert_eq!(paths, ["Read.txt"], "{case}");
        } else {
            assert!(l.entries.is_empty(), "{case}");
        }
    }
}
