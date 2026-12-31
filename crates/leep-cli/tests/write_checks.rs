//! A file changed after a checkout began writing files is kept: through the
//! library, with the test hook that runs before each write.

mod common;

use std::fs;
use std::path::Path;

use common::Mock;
use leep_cli::cache::Cache;
use leep_cli::commands::apply::{self as patch_apply, ApplyArgs, DEFAULT_MAX_PATCH_MIB};
use leep_cli::commands::checkout::{checkout, sync, CheckoutArgs, SyncArgs};
use leep_cli::commands::init::{self, InitArgs};
use leep_cli::commands::land::{self, LandArgs};
use leep_cli::commands::pick::{self, CherryPickArgs};
use leep_cli::commands::resolve::{self, ResolveArgs};
use leep_cli::commands::restore::{self, RestoreArgs};
use leep_cli::commands::Ctx;
use leep_cli::materialize::test_hook;
use leep_core::FileKind;

fn init_wc(mock: &Mock, dir: &Path, cache: &Path) -> Ctx {
    let args = InitArgs {
        profile: None,
        target_ref: "main".into(),
        prefixes: Vec::new(),
        dir: Some(dir.to_path_buf()),
    };
    init::run(&args, &mock.url, None, false, Cache::new(cache), false)
        .unwrap()
        .0
}

/// A checkout writes a.txt, b.txt, c.txt in turn; c.txt is edited after
/// a.txt is written. The checkout stops there, c.txt keeps the edit, the
/// working copy is recorded as part way, and the error says how to finish.
#[test]
fn a_checkout_stops_at_a_file_edited_while_it_writes_and_keeps_the_edit() {
    let mock = Mock::start();
    let main = mock.seed(
        None,
        &[
            ("a.txt", "a\n", FileKind::Regular),
            ("b.txt", "b\n", FileKind::Regular),
            ("c.txt", "c\n", FileKind::Regular),
        ],
        &[],
    );
    let other = mock.seed_on(
        "b",
        Some(main),
        &[
            ("a.txt", "a2\n", FileKind::Regular),
            ("b.txt", "b2\n", FileKind::Regular),
            ("c.txt", "c2\n", FileKind::Regular),
        ],
        &[],
    );
    let (dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut ctx = init_wc(&mock, dir.path(), cache.path());
    let c = dir.path().join("c.txt");
    let edit = c.clone();
    let _hook = test_hook::set(move |path| {
        if path == "b.txt" {
            fs::write(&edit, "my edit\n").unwrap();
        }
    });
    let args = CheckoutArgs {
        rev: other.to_string(),
        prefixes: Vec::new(),
        add_prefixes: Vec::new(),
        profile: None,
        full: false,
        force: false,
    };
    let e = checkout(&mut ctx, &args).unwrap_err();
    let msg = format!("{} {}", e.message(), e.hint().unwrap_or(""));
    assert!(
        msg.contains("c.txt changed while leep was writing files"),
        "{msg}"
    );
    assert!(msg.contains("after 2 of 3 files"), "{msg}");
    assert!(
        msg.contains(&format!("leep checkout --force {other}")),
        "{msg}"
    );
    assert_eq!(fs::read_to_string(&c).unwrap(), "my edit\n");
    assert_eq!(
        fs::read_to_string(dir.path().join("a.txt")).unwrap(),
        "a2\n"
    );
    assert_eq!(
        fs::read_to_string(dir.path().join("b.txt")).unwrap(),
        "b2\n"
    );
    assert_eq!(ctx.wc.state.materializing, Some(other));
    // Commands refuse until the checkout is finished.
    assert!(ctx.refuse_interrupted().is_err());
    // A rerun without --force refuses too, naming the edited file.
    drop(_hook);
    let e = checkout(&mut ctx, &args).unwrap_err();
    assert!(e.message().contains("c.txt"), "{}", e.message());
    assert_eq!(fs::read_to_string(&c).unwrap(), "my edit\n");
}

/// `sync` carrying a local edit writes a.txt, then finds c.txt (which the
/// target adds) created by someone meanwhile: it puts a.txt back, leaves
/// c.txt as they made it, and the base and the local edit are unchanged.
#[test]
fn a_sync_puts_back_what_it_wrote_when_a_file_changes_while_it_writes() {
    let mock = Mock::start();
    let main = mock.seed(
        None,
        &[
            ("a.txt", "a\n", FileKind::Regular),
            ("x.txt", "x\n", FileKind::Regular),
        ],
        &[],
    );
    let (dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut ctx = init_wc(&mock, dir.path(), cache.path());
    mock.seed(
        Some(main),
        &[
            ("a.txt", "a2\n", FileKind::Regular),
            ("c.txt", "c\n", FileKind::Regular),
        ],
        &[],
    );
    fs::write(dir.path().join("x.txt"), "x edited\n").unwrap();
    let c = dir.path().join("c.txt");
    let made = c.clone();
    let _hook = test_hook::set(move |path| {
        if path == "c.txt" {
            fs::write(&made, "someone else's c\n").unwrap();
        }
    });
    let e = sync(&mut ctx, &SyncArgs::default()).unwrap_err();
    let msg = e.message().to_string();
    assert!(
        msg.contains("c.txt changed while leep was writing files"),
        "{msg}"
    );
    assert_eq!(fs::read_to_string(&c).unwrap(), "someone else's c\n");
    assert_eq!(fs::read_to_string(dir.path().join("a.txt")).unwrap(), "a\n");
    assert_eq!(
        fs::read_to_string(dir.path().join("x.txt")).unwrap(),
        "x edited\n"
    );
    assert_eq!(ctx.wc.state.base, Some(main));
    assert!(ctx.wc.state.overlaying.is_none(), "everything was put back");
}

/// What the error says, message and hint together.
fn said(e: &leep_cli::error::CliError) -> String {
    format!("{} {}", e.message(), e.hint().unwrap_or(""))
}

/// A checkout stopped part way names every file that holds neither what it
/// held before nor what the checkout writes, since `--force` would rewrite
/// them all: the file it stopped at, a file it had written and which was
/// edited after, and a file it never touches.
#[test]
fn a_checkout_stopped_part_way_names_every_edited_file() {
    let mock = Mock::start();
    let main = mock.seed(
        None,
        &[
            ("a.txt", "a\n", FileKind::Regular),
            ("c.txt", "c\n", FileKind::Regular),
            ("d.txt", "d\n", FileKind::Regular),
        ],
        &[],
    );
    let other = mock.seed_on(
        "b",
        Some(main),
        &[
            ("a.txt", "a2\n", FileKind::Regular),
            ("c.txt", "c2\n", FileKind::Regular),
        ],
        &[],
    );
    let (dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut ctx = init_wc(&mock, dir.path(), cache.path());
    let root = dir.path().to_path_buf();
    let _hook = test_hook::set(move |path| {
        if path == "c.txt" {
            for f in ["a.txt", "c.txt", "d.txt"] {
                fs::write(root.join(f), format!("my edit of {f}\n")).unwrap();
            }
        }
    });
    let args = CheckoutArgs {
        rev: other.to_string(),
        prefixes: Vec::new(),
        add_prefixes: Vec::new(),
        profile: None,
        full: false,
        force: false,
    };
    let e = checkout(&mut ctx, &args).unwrap_err();
    let msg = said(&e);
    for f in ["a.txt", "c.txt", "d.txt"] {
        assert!(msg.contains(f), "{f} is named: {msg}");
        assert_eq!(
            fs::read_to_string(dir.path().join(f)).unwrap(),
            format!("my edit of {f}\n")
        );
    }
    assert!(msg.contains("--force"), "{msg}");
}

/// `sync` carrying a local edit writes a.txt (a clean merge) and n.txt
/// (new on the target), then finds z.txt changed and puts back what it
/// wrote. a.txt and n.txt were edited after it wrote them: they are left
/// as they are and named, and what a.txt held before the sync, the user's
/// own uncommitted edit, is saved where the error says.
#[test]
fn a_put_back_leaves_files_edited_after_they_were_written() {
    let mock = Mock::start();
    let main = mock.seed(
        None,
        &[
            ("a.txt", "1\n2\n3\n4\n5\n", FileKind::Regular),
            ("z.txt", "z\n", FileKind::Regular),
        ],
        &[],
    );
    let (dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut ctx = init_wc(&mock, dir.path(), cache.path());
    mock.seed(
        Some(main),
        &[
            ("a.txt", "1\n2\n3\n4\nfive\n", FileKind::Regular),
            ("n.txt", "n\n", FileKind::Regular),
            ("z.txt", "z2\n", FileKind::Regular),
        ],
        &[],
    );
    let mine = "one\n2\n3\n4\n5\n";
    fs::write(dir.path().join("a.txt"), mine).unwrap();
    let root = dir.path().to_path_buf();
    let _hook = test_hook::set(move |path| {
        if path == "z.txt" {
            fs::write(root.join("a.txt"), "a after\n").unwrap();
            fs::write(root.join("n.txt"), "n after\n").unwrap();
            fs::write(root.join("z.txt"), "z after\n").unwrap();
        }
    });
    let e = sync(&mut ctx, &SyncArgs::default()).unwrap_err();
    let msg = said(&e);
    assert!(
        msg.contains("z.txt changed while leep was writing files"),
        "{msg}"
    );
    for (f, now) in [
        ("a.txt", "a after\n"),
        ("n.txt", "n after\n"),
        ("z.txt", "z after\n"),
    ] {
        assert_eq!(fs::read_to_string(dir.path().join(f)).unwrap(), now, "{f}");
    }
    assert!(msg.contains("a.txt") && msg.contains("n.txt"), "{msg}");
    // What a.txt held before the sync is saved, at a path the error names;
    // n.txt did not exist, so nothing is said to hold its earlier content.
    let saved = copy_named(&msg, "a.txt");
    assert_eq!(fs::read_to_string(saved).unwrap(), mine);
    assert!(!msg.contains("n.txt held"), "{msg}");
    assert!(msg.contains("except for a.txt, n.txt, z.txt"), "{msg}");
    assert_eq!(ctx.wc.state.base, Some(main));
    assert!(ctx.wc.state.overlaying.is_none());
}

/// A stack that conflicts on main is rebased into the working copy as one
/// checked write. A file of the stack edited while that runs keeps the edit
/// (before, the stack's version was written over it after the checkout of
/// main's head).
#[test]
fn a_land_rebased_here_keeps_an_edit_made_while_it_writes() {
    let mock = Mock::start();
    let base = mock.seed(
        None,
        &[
            ("a.txt", "a\n", FileKind::Regular),
            ("k.txt", "k\n", FileKind::Regular),
            ("z.txt", "z\n", FileKind::Regular),
        ],
        &[],
    );
    let stack = mock.seed_on(
        "b",
        Some(base),
        &[
            ("a.txt", "a from the stack\n", FileKind::Regular),
            ("k.txt", "k from the stack\n", FileKind::Regular),
        ],
        &[],
    );
    mock.seed(
        Some(base),
        &[
            ("a.txt", "a from main\n", FileKind::Regular),
            ("z.txt", "z from main\n", FileKind::Regular),
        ],
        &[],
    );
    let (dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut ctx = init_wc(&mock, dir.path(), cache.path());
    checkout(
        &mut ctx,
        &CheckoutArgs {
            rev: stack.to_string(),
            prefixes: Vec::new(),
            add_prefixes: Vec::new(),
            profile: None,
            full: false,
            force: false,
        },
    )
    .unwrap();
    let k = dir.path().join("k.txt");
    let edit = k.clone();
    let _hook = test_hook::set(move |path| {
        if path == "z.txt" {
            fs::write(&edit, "my edit\n").unwrap();
        }
    });
    let args = LandArgs {
        target_ref: Some("main".into()),
        create: false,
        check: false,
    };
    let code = land::run(&mut ctx, &args).unwrap();
    assert_eq!(code, 5, "conflicts");
    assert_eq!(fs::read_to_string(&k).unwrap(), "my edit\n");
    let a = fs::read_to_string(dir.path().join("a.txt")).unwrap();
    assert!(a.contains("<<<<<<<"), "{a}");
}

/// The same rebase stopped by a file changed before it is written puts
/// back what it wrote: the working copy is on the stack again, with the
/// edit, and the error says nothing landed.
#[test]
fn a_land_rebased_here_and_stopped_puts_the_stack_back() {
    let mock = Mock::start();
    let base = mock.seed(
        None,
        &[
            ("a.txt", "a\n", FileKind::Regular),
            ("z.txt", "z\n", FileKind::Regular),
        ],
        &[],
    );
    let stack = mock.seed_on(
        "b",
        Some(base),
        &[("a.txt", "a from the stack\n", FileKind::Regular)],
        &[],
    );
    mock.seed(
        Some(base),
        &[
            ("a.txt", "a from main\n", FileKind::Regular),
            ("z.txt", "z from main\n", FileKind::Regular),
        ],
        &[],
    );
    let (dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut ctx = init_wc(&mock, dir.path(), cache.path());
    checkout(
        &mut ctx,
        &CheckoutArgs {
            rev: stack.to_string(),
            prefixes: Vec::new(),
            add_prefixes: Vec::new(),
            profile: None,
            full: false,
            force: false,
        },
    )
    .unwrap();
    let z = dir.path().join("z.txt");
    let edit = z.clone();
    let _hook = test_hook::set(move |path| {
        if path == "z.txt" {
            fs::write(&edit, "my edit\n").unwrap();
        }
    });
    let args = LandArgs {
        target_ref: Some("main".into()),
        create: false,
        check: false,
    };
    let e = land::run(&mut ctx, &args).unwrap_err();
    let msg = said(&e);
    assert!(msg.contains("nothing landed"), "{msg}");
    assert!(
        msg.contains(&stack.to_string()[..12]),
        "names the stack: {msg}"
    );
    assert_eq!(fs::read_to_string(&z).unwrap(), "my edit\n");
    assert_eq!(
        fs::read_to_string(dir.path().join("a.txt")).unwrap(),
        "a from the stack\n"
    );
    assert_eq!(ctx.wc.state.base, Some(stack));
    assert!(ctx.wc.state.materializing.is_none() && ctx.wc.state.overlaying.is_none());
}

/// Where the file system ignores case, writing `A.txt` makes `a.txt` exist:
/// that is the command's own write, not an edit, so `init` and a `sync`
/// carrying edits (through `overlay::apply`) finish, with the warning. A
/// real edit is still caught. Skipped where case matters (most Linux);
/// macOS and Windows defaults, or TMPDIR on such a file system, run it.
#[test]
fn names_differing_only_in_case_are_written_where_case_is_ignored() {
    let probe = tempfile::tempdir().unwrap();
    fs::create_dir(probe.path().join(".leep")).unwrap();
    if !leep_cli::status::folds_case(probe.path()) {
        eprintln!("skipped: {} keeps case", probe.path().display());
        return;
    }
    let files = [
        ("A.txt", "upper\n", FileKind::Regular),
        ("a.txt", "lower\n", FileKind::Regular),
    ];
    // init
    let mock = Mock::start();
    mock.seed(None, &files, &[]);
    let (dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let ctx = init_wc(&mock, dir.path(), cache.path());
    assert!(ctx.wc.state.materializing.is_none());

    // sync carrying an edit, through overlay::apply
    let mock = Mock::start();
    let main = mock.seed(None, &[("x.txt", "x\n", FileKind::Regular)], &[]);
    let (dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut ctx = init_wc(&mock, dir.path(), cache.path());
    let head = mock.seed(Some(main), &files, &[]);
    fs::write(dir.path().join("x.txt"), "x edited\n").unwrap();
    sync(&mut ctx, &SyncArgs::default()).unwrap();
    assert!(ctx.wc.state.overlaying.is_none());
    assert_eq!(
        fs::read_to_string(dir.path().join("x.txt")).unwrap(),
        "x edited\n"
    );

    // A real edit of the folded file is still caught.
    let mock = Mock::start();
    mock.seed(None, &[("x.txt", "x\n", FileKind::Regular)], &[]);
    let (dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut ctx = init_wc(&mock, dir.path(), cache.path());
    let _ = head;
    let head = mock.seed(Some(ctx.wc.state.base.unwrap()), &files, &[]);
    let root = dir.path().to_path_buf();
    let _hook = test_hook::set(move |path| {
        if path == "a.txt" {
            fs::write(root.join("a.txt"), "my edit\n").unwrap();
        }
    });
    let e = checkout(
        &mut ctx,
        &CheckoutArgs {
            rev: head.to_string(),
            prefixes: Vec::new(),
            add_prefixes: Vec::new(),
            profile: None,
            full: false,
            force: false,
        },
    )
    .unwrap_err();
    assert!(
        said(&e).contains("changed while leep was writing"),
        "{}",
        said(&e)
    );
    assert_eq!(
        fs::read_to_string(dir.path().join("a.txt")).unwrap(),
        "my edit\n"
    );
}

/// `n` files, `f000.txt` on, each holding `body` and its number.
fn many(n: usize, body: &str) -> Vec<(String, String)> {
    (0..n)
        .map(|i| (format!("f{i:03}.txt"), format!("{body} {i}\n")))
        .collect()
}

fn as_files(v: &[(String, String)]) -> Vec<(&str, &str, FileKind)> {
    v.iter()
        .map(|(p, b)| (p.as_str(), b.as_str(), FileKind::Regular))
        .collect()
}

/// Blob requests the mock has answered: single GETs and batches.
fn blob_requests(mock: &Mock) -> (usize, usize) {
    let d = mock.data.lock().unwrap();
    (d.blob_gets.len(), d.batches.len())
}

/// A command that writes through `overlay::apply` downloads what it needs
/// in batches where the server can, like a checkout: a `land` rebased here
/// after main changed 300 files, and a `sync` carrying an edit over the
/// same, each take a few requests, not one per file. A server without
/// batches still works, one request per file, and a download that fails
/// leaves nothing written.
#[test]
fn commands_that_carry_edits_download_in_batches() {
    const N: usize = 300;
    let old = many(N, "old");
    let new = many(N, "new");

    // land: the stack and main both change a.txt; main changes N files.
    let mock = Mock::start();
    mock.data.lock().unwrap().batch = true;
    let mut files = as_files(&old);
    files.push(("a.txt", "a\n", FileKind::Regular));
    let base = mock.seed(None, &files, &[]);
    let stack = mock.seed_on(
        "b",
        Some(base),
        &[("a.txt", "a from the stack\n", FileKind::Regular)],
        &[],
    );
    let (dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut ctx = init_wc(&mock, dir.path(), cache.path());
    // Main moves after the working copy is made, so none of it is cached.
    let mut theirs = as_files(&new);
    theirs.push(("a.txt", "a from main\n", FileKind::Regular));
    mock.seed(Some(base), &theirs, &[]);
    checkout(
        &mut ctx,
        &CheckoutArgs {
            rev: stack.to_string(),
            prefixes: Vec::new(),
            add_prefixes: Vec::new(),
            profile: None,
            full: false,
            force: false,
        },
    )
    .unwrap();
    let before = blob_requests(&mock);
    let args = LandArgs {
        target_ref: Some("main".into()),
        create: false,
        check: false,
    };
    assert_eq!(land::run(&mut ctx, &args).unwrap(), 5, "conflicts");
    let (gets, batches) = blob_requests(&mock);
    assert!(
        gets - before.0 + batches - before.1 <= 5,
        "land: {} single and {} batch requests for {N} files",
        gets - before.0,
        batches - before.1
    );
    assert_eq!(
        fs::read_to_string(dir.path().join("f007.txt")).unwrap(),
        "new 7\n"
    );

    // sync carrying an edit, with and without batches, and with a failure.
    for case in ["batch", "no batch", "lost"] {
        let mock = Mock::start();
        mock.data.lock().unwrap().batch = case == "batch";
        let mut files = as_files(&old);
        files.push(("x.txt", "x\n", FileKind::Regular));
        let main = mock.seed(None, &files, &[]);
        let (dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let mut ctx = init_wc(&mock, dir.path(), cache.path());
        mock.seed(Some(main), &as_files(&new), &[]);
        fs::write(dir.path().join("x.txt"), "x edited\n").unwrap();
        if case == "lost" {
            let blob = leep_core::Hash::of_blob(b"new 150\n");
            mock.data.lock().unwrap().fail_blobs.insert(blob);
        }
        let before = blob_requests(&mock);
        let r = sync(&mut ctx, &SyncArgs::default());
        let (gets, batches) = blob_requests(&mock);
        let (gets, batches) = (gets - before.0, batches - before.1);
        match case {
            "batch" => {
                r.unwrap();
                assert!(
                    gets + batches <= 5,
                    "sync: {gets} single and {batches} batch requests"
                );
            }
            "no batch" => {
                r.unwrap();
                assert_eq!(batches, 0);
            }
            _ => {
                assert!(r.is_err(), "the download failed");
                assert_eq!(
                    fs::read_to_string(dir.path().join("f007.txt")).unwrap(),
                    "old 7\n",
                    "nothing written"
                );
                assert_eq!(ctx.wc.state.base, Some(main));
            }
        }
        assert_eq!(
            fs::read_to_string(dir.path().join("x.txt")).unwrap(),
            "x edited\n",
            "{case}"
        );
        if case != "lost" {
            assert_eq!(
                fs::read_to_string(dir.path().join("f299.txt")).unwrap(),
                "new 299\n",
                "{case}"
            );
        }
    }
}

/// A `sync` whose snapshot of the uncommitted changes cannot be stored
/// says that nothing changed locally, and nothing did: the files, the
/// edits and the record are as they were. The upload fails as single PUTs
/// the server refuses, as a batch the server answers short, and as a batch
/// a proxy refuses followed by refused PUTs.
#[test]
fn a_sync_whose_snapshot_upload_fails_says_nothing_changed_locally() {
    for case in ["puts refused", "batch short", "batch and puts refused"] {
        let mock = Mock::start();
        let main = mock.seed(
            None,
            &[
                ("a.txt", "a\n", FileKind::Regular),
                ("c.txt", "c\n", FileKind::Regular),
            ],
            &[],
        );
        let (dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let mut ctx = init_wc(&mock, dir.path(), cache.path());
        mock.seed(Some(main), &[("b.txt", "b\n", FileKind::Regular)], &[]);
        fs::write(dir.path().join("a.txt"), "mine\n").unwrap();
        fs::write(dir.path().join("c.txt"), "mine too\n").unwrap();
        let state = fs::read(dir.path().join(".leep/state.json")).unwrap();
        {
            let mut d = mock.data.lock().unwrap();
            match case {
                "puts refused" => d.put_refuse = Some(400),
                "batch short" => {
                    d.upload_batch = true;
                    d.upload_short = true;
                }
                _ => {
                    d.upload_batch = true;
                    d.upload_refuse = Some(400);
                    d.put_refuse = Some(400);
                }
            }
        }
        let e = sync(&mut ctx, &SyncArgs::default()).unwrap_err();
        assert!(
            e.message().contains("nothing changed locally"),
            "{case}: {}",
            e.message()
        );
        if case != "puts refused" {
            assert!(
                !mock.data.lock().unwrap().uploads.is_empty(),
                "{case}: no batch"
            );
        }
        assert_eq!(
            fs::read_to_string(dir.path().join("a.txt")).unwrap(),
            "mine\n"
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("c.txt")).unwrap(),
            "mine too\n"
        );
        assert!(!dir.path().join("b.txt").exists(), "{case}");
        assert_eq!(
            fs::read(dir.path().join(".leep/state.json")).unwrap(),
            state
        );
        assert_eq!(ctx.wc.state.base, Some(main), "{case}");
    }
}

/// The put back of a `sync` cannot save what a file it is leaving held
/// before (here `.leep/saved` is a file, so no folder can be made there):
/// the error says so, names the snapshot the sync saved the changes in, and
/// does not claim nothing changed locally.
#[test]
fn a_put_back_that_cannot_save_says_where_the_content_is() {
    let mock = Mock::start();
    let main = mock.seed(
        None,
        &[
            ("a.txt", "1\n2\n3\n4\n5\n", FileKind::Regular),
            ("z.txt", "z\n", FileKind::Regular),
        ],
        &[],
    );
    let (dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut ctx = init_wc(&mock, dir.path(), cache.path());
    mock.seed(
        Some(main),
        &[
            ("a.txt", "1\n2\n3\n4\nfive\n", FileKind::Regular),
            ("z.txt", "z2\n", FileKind::Regular),
        ],
        &[],
    );
    fs::write(dir.path().join("a.txt"), "one\n2\n3\n4\n5\n").unwrap();
    fs::write(dir.path().join(".leep/saved"), "in the way").unwrap();
    let root = dir.path().to_path_buf();
    let _hook = test_hook::set(move |path| {
        if path == "z.txt" {
            fs::write(root.join("a.txt"), "a after\n").unwrap();
            fs::write(root.join("z.txt"), "z after\n").unwrap();
        }
    });
    let e = sync(&mut ctx, &SyncArgs::default()).unwrap_err();
    let msg = said(&e);
    assert!(
        msg.contains("what a.txt held before this command could not be saved"),
        "{msg}"
    );
    assert!(
        msg.contains("the snapshot of your changes, `leep cat "),
        "{msg}"
    );
    assert!(!msg.contains("nothing changed locally"), "{msg}");
    assert!(e.left_partly());
    assert_eq!(
        fs::read_to_string(dir.path().join("a.txt")).unwrap(),
        "a after\n"
    );
}

/// `leep apply` takes no snapshot, so it copies a file holding uncommitted
/// edits before writing over it, and refuses to write over it when the
/// copy cannot be made. After a run that succeeds the copies are gone.
#[test]
fn apply_saves_uncommitted_edits_before_writing_over_them() {
    let mock = Mock::start();
    mock.seed(None, &[("a.txt", "1\n2\n3\n", FileKind::Regular)], &[]);
    let (dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut ctx = init_wc(&mock, dir.path(), cache.path());
    let mine = "1\n2\n3\nmine\n";
    fs::write(dir.path().join("a.txt"), mine).unwrap();
    let patches = tempfile::tempdir().unwrap();
    let patch = patches.path().join("p.diff");
    fs::write(
        &patch,
        "diff --git a/a.txt b/a.txt\n--- a/a.txt\n+++ b/a.txt\n@@ -1,3 +1,3 @@\n-1\n+one\n 2\n 3\n",
    )
    .unwrap();
    let args = ApplyArgs {
        file: patch.to_string_lossy().into_owned(),
        check: false,
        max_binary_mib: leep_cli::patch::DEFAULT_MAX_BINARY_MIB,
        max_patch_mib: DEFAULT_MAX_PATCH_MIB,
    };
    let saved = dir.path().join(".leep/saved");
    fs::write(&saved, "in the way").unwrap();
    let e = patch_apply::run(&mut ctx, &args).unwrap_err();
    let msg = said(&e);
    assert!(msg.contains("could not save a copy of a.txt"), "{msg}");
    assert_eq!(fs::read_to_string(dir.path().join("a.txt")).unwrap(), mine);

    fs::remove_file(&saved).unwrap();
    patch_apply::run(&mut ctx, &args).unwrap();
    let now = fs::read_to_string(dir.path().join("a.txt")).unwrap();
    assert!(now.starts_with("one\n") && now.ends_with("mine\n"), "{now}");
    let left = fs::read_dir(&saved).map(|d| d.count()).unwrap_or(0);
    assert_eq!(left, 0, "no copies are left after a run that succeeded");
}

/// A file made executable after the command wrote it was changed too: the
/// put back leaves it, where the file system keeps the bit.
#[cfg(unix)]
#[test]
fn a_put_back_leaves_a_file_whose_mode_changed_after_it_was_written() {
    use std::os::unix::fs::PermissionsExt;
    let mock = Mock::start();
    let main = mock.seed(
        None,
        &[
            ("a.txt", "1\n2\n3\n4\n5\n", FileKind::Regular),
            ("z.txt", "z\n", FileKind::Regular),
        ],
        &[],
    );
    let (dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut ctx = init_wc(&mock, dir.path(), cache.path());
    mock.seed(
        Some(main),
        &[
            ("a.txt", "1\n2\n3\n4\nfive\n", FileKind::Regular),
            ("z.txt", "z2\n", FileKind::Regular),
        ],
        &[],
    );
    fs::write(dir.path().join("a.txt"), "one\n2\n3\n4\n5\n").unwrap();
    let root = dir.path().to_path_buf();
    let _hook = test_hook::set(move |path| {
        if path == "z.txt" {
            let a = root.join("a.txt");
            fs::set_permissions(&a, fs::Permissions::from_mode(0o755)).unwrap();
            fs::write(root.join("z.txt"), "z after\n").unwrap();
        }
    });
    let e = sync(&mut ctx, &SyncArgs::default()).unwrap_err();
    let msg = said(&e);
    assert!(
        msg.contains("a.txt was changed again after leep wrote it"),
        "{msg}"
    );
    let md = fs::metadata(dir.path().join("a.txt")).unwrap();
    assert_eq!(md.permissions().mode() & 0o111, 0o111, "left executable");
    assert_ne!(
        fs::read_to_string(dir.path().join("a.txt")).unwrap(),
        "one\n2\n3\n4\n5\n",
        "what sync wrote is left, not put back"
    );
}

/// The copy of `path` the error `msg` names: an absolute path that ends in
/// it and is a file.
fn copy_named(msg: &str, path: &str) -> std::path::PathBuf {
    msg.split_whitespace()
        .map(|w| w.trim_matches(|c: char| "`'\",;:()".contains(c)))
        .map(Path::new)
        .find(|p| p.is_absolute() && p.ends_with(path) && p.is_file())
        .unwrap_or_else(|| panic!("no copy of {path} named: {msg}"))
        .to_path_buf()
}

/// Makes `dir` read-only, so nothing can be put back in it; `false` where
/// that does not stop a write (as root), and the test cannot run.
#[cfg(unix)]
fn lock(dir: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o555)).unwrap();
    let probe = dir.join(".probe");
    if fs::write(&probe, "").is_ok() {
        let _ = fs::remove_file(probe);
        return false;
    }
    true
}

#[cfg(unix)]
fn unlock(dir: &Path) {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o755)).unwrap();
}

#[cfg(unix)]
fn can_lock() -> bool {
    let d = tempfile::tempdir().unwrap();
    let ok = lock(d.path());
    unlock(d.path());
    ok
}

fn apply_args(patch: &Path) -> ApplyArgs {
    ApplyArgs {
        file: patch.to_string_lossy().into_owned(),
        check: false,
        max_binary_mib: leep_cli::patch::DEFAULT_MAX_BINARY_MIB,
        max_patch_mib: DEFAULT_MAX_PATCH_MIB,
    }
}

/// `leep apply` writes sub/a.txt (holding an uncommitted edit), sub/c.txt
/// (clean) and stops at z.txt, edited meanwhile; sub/ has become read-only,
/// so neither can be put back. The error does not say the working copy is
/// as it was: it names the copy of the edit, which `checkout --force` would
/// not bring back, and the committed version of the clean file.
#[cfg(unix)]
#[test]
fn a_put_back_that_fails_says_where_each_earlier_content_is() {
    if !can_lock() {
        return;
    }
    let mock = Mock::start();
    let main = mock.seed(
        None,
        &[
            ("sub/a.txt", "1\n2\n3\n", FileKind::Regular),
            ("sub/c.txt", "c\n", FileKind::Regular),
            ("z.txt", "z\n", FileKind::Regular),
        ],
        &[],
    );
    let (dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut ctx = init_wc(&mock, dir.path(), cache.path());
    let mine = "1\n2\n3\nmine\n";
    fs::write(dir.path().join("sub/a.txt"), mine).unwrap();
    let patches = tempfile::tempdir().unwrap();
    let patch = patches.path().join("p.diff");
    fs::write(
        &patch,
        "diff --git a/sub/a.txt b/sub/a.txt\n--- a/sub/a.txt\n+++ b/sub/a.txt\n\
         @@ -1,3 +1,3 @@\n-1\n+one\n 2\n 3\n\
         diff --git a/sub/c.txt b/sub/c.txt\n--- a/sub/c.txt\n+++ b/sub/c.txt\n\
         @@ -1 +1 @@\n-c\n+c2\n\
         diff --git a/z.txt b/z.txt\n--- a/z.txt\n+++ b/z.txt\n@@ -1 +1 @@\n-z\n+z2\n",
    )
    .unwrap();
    let root = dir.path().to_path_buf();
    let _hook = test_hook::set(move |path| {
        if path == "z.txt" {
            assert!(lock(&root.join("sub")));
            fs::write(root.join("z.txt"), "z after\n").unwrap();
        }
    });
    let e = patch_apply::run(&mut ctx, &apply_args(&patch)).unwrap_err();
    unlock(&dir.path().join("sub"));
    let msg = said(&e);
    assert!(e.left_partly());
    assert!(
        msg.contains("sub/a.txt, sub/c.txt could not be put back"),
        "{msg}"
    );
    assert!(!msg.contains("as it was before"), "{msg}");
    assert!(
        !msg.contains("what this command wrote was put back"),
        "{msg}"
    );
    assert_eq!(
        fs::read_to_string(copy_named(&msg, "sub/a.txt")).unwrap(),
        mine
    );
    assert!(
        msg.contains(&format!(
            "the committed version, `leep cat {main} sub/c.txt`"
        )),
        "{msg}"
    );
    assert!(
        !msg.contains(&format!("leep cat {main} sub/a.txt")),
        "{msg}"
    );
    assert!(
        e.hint()
            .unwrap()
            .contains("the checkout does not bring back the uncommitted edit sub/a.txt held"),
        "{msg}"
    );
    assert_eq!(
        fs::read_to_string(dir.path().join("z.txt")).unwrap(),
        "z after\n"
    );
    let left = ctx.wc.state.overlaying.as_ref().expect("still part way");
    assert_eq!(left.paths, ["sub/a.txt", "sub/c.txt"]);
}

/// `sync` writes a.txt, n.txt (new) and sub/b.txt, then stops at z.txt:
/// n.txt was made by someone meanwhile, and sub/ became read-only. The
/// error says which file was left and which could not be put back, the
/// hint names both, and nothing is said to hold n.txt's earlier content.
#[cfg(unix)]
#[test]
fn a_put_back_that_leaves_one_file_and_fails_another_names_both() {
    if !can_lock() {
        return;
    }
    let mock = Mock::start();
    let main = mock.seed(
        None,
        &[
            ("a.txt", "1\n2\n3\n4\n5\n", FileKind::Regular),
            ("sub/b.txt", "b\n", FileKind::Regular),
            ("z.txt", "z\n", FileKind::Regular),
        ],
        &[],
    );
    let (dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut ctx = init_wc(&mock, dir.path(), cache.path());
    mock.seed(
        Some(main),
        &[
            ("a.txt", "1\n2\n3\n4\nfive\n", FileKind::Regular),
            ("n.txt", "n\n", FileKind::Regular),
            ("sub/b.txt", "b2\n", FileKind::Regular),
            ("z.txt", "z2\n", FileKind::Regular),
        ],
        &[],
    );
    let mine = "one\n2\n3\n4\n5\n";
    fs::write(dir.path().join("a.txt"), mine).unwrap();
    let root = dir.path().to_path_buf();
    let _hook = test_hook::set(move |path| {
        if path == "z.txt" {
            fs::write(root.join("n.txt"), "n after\n").unwrap();
            assert!(lock(&root.join("sub")));
            fs::write(root.join("z.txt"), "z after\n").unwrap();
        }
    });
    let e = sync(&mut ctx, &SyncArgs::default()).unwrap_err();
    unlock(&dir.path().join("sub"));
    let msg = said(&e);
    assert!(e.left_partly());
    assert!(
        msg.contains("n.txt was changed again after leep wrote it"),
        "{msg}"
    );
    assert!(msg.contains("sub/b.txt could not be put back"), "{msg}");
    assert!(
        msg.contains("everything else this command wrote was put back"),
        "{msg}"
    );
    assert!(!msg.contains("n.txt held"), "{msg}");
    assert!(!msg.contains("as it was before"), "{msg}");
    assert!(
        msg.contains("in the snapshot of your changes, `leep cat ") && msg.contains(" sub/b.txt`"),
        "{msg}"
    );
    let hint = e.hint().unwrap();
    assert!(
        hint.contains(&format!(
            "`leep checkout --force {main}`, which puts sub/b.txt back as the base has it"
        )),
        "{hint}"
    );
    assert!(
        hint.contains("n.txt, z.txt hold your later edits"),
        "{hint}"
    );
    assert!(!msg.contains("nothing changed locally"), "{msg}");
    assert_eq!(fs::read_to_string(dir.path().join("a.txt")).unwrap(), mine);
}

/// A write that itself fails (sub/ is read-only when sub/b.txt is written)
/// leaves sub/b.txt as it was: nothing needs putting back there, so the
/// put back of a.txt is the whole of it and the working copy is whole.
#[cfg(unix)]
#[test]
fn a_write_that_fails_leaves_nothing_to_put_back_at_that_file() {
    if !can_lock() {
        return;
    }
    let mock = Mock::start();
    let main = mock.seed(
        None,
        &[
            ("a.txt", "1\n2\n3\n4\n5\n", FileKind::Regular),
            ("sub/b.txt", "b\n", FileKind::Regular),
        ],
        &[],
    );
    let (dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut ctx = init_wc(&mock, dir.path(), cache.path());
    mock.seed(
        Some(main),
        &[
            ("a.txt", "1\n2\n3\n4\nfive\n", FileKind::Regular),
            ("sub/b.txt", "b2\n", FileKind::Regular),
        ],
        &[],
    );
    let mine = "one\n2\n3\n4\n5\n";
    fs::write(dir.path().join("a.txt"), mine).unwrap();
    let root = dir.path().to_path_buf();
    let _hook = test_hook::set(move |path| {
        if path == "sub/b.txt" {
            assert!(lock(&root.join("sub")));
        }
    });
    let e = sync(&mut ctx, &SyncArgs::default()).unwrap_err();
    unlock(&dir.path().join("sub"));
    assert!(!e.left_partly(), "{}", said(&e));
    assert!(ctx.wc.state.overlaying.is_none());
    assert_eq!(ctx.wc.state.base, Some(main));
    assert_eq!(fs::read_to_string(dir.path().join("a.txt")).unwrap(), mine);
    assert_eq!(
        fs::read_to_string(dir.path().join("sub/b.txt")).unwrap(),
        "b\n"
    );
}

/// When `leep apply` puts back everything it wrote, the copies it made of
/// uncommitted edits are no longer needed and are removed.
#[test]
fn apply_removes_its_copies_when_everything_is_put_back() {
    let mock = Mock::start();
    mock.seed(
        None,
        &[
            ("a.txt", "1\n2\n3\n", FileKind::Regular),
            ("z.txt", "z\n", FileKind::Regular),
        ],
        &[],
    );
    let (dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut ctx = init_wc(&mock, dir.path(), cache.path());
    let mine = "1\n2\n3\nmine\n";
    fs::write(dir.path().join("a.txt"), mine).unwrap();
    let patches = tempfile::tempdir().unwrap();
    let patch = patches.path().join("p.diff");
    fs::write(
        &patch,
        "diff --git a/a.txt b/a.txt\n--- a/a.txt\n+++ b/a.txt\n@@ -1,3 +1,3 @@\n-1\n+one\n 2\n 3\n\
         diff --git a/z.txt b/z.txt\n--- a/z.txt\n+++ b/z.txt\n@@ -1 +1 @@\n-z\n+z2\n",
    )
    .unwrap();
    let root = dir.path().to_path_buf();
    let copies = std::rc::Rc::new(std::cell::Cell::new(0));
    let seen = copies.clone();
    let _hook = test_hook::set(move |path| {
        if path == "z.txt" {
            seen.set(files_under(&root.join(".leep/saved")));
            fs::write(root.join("z.txt"), "z after\n").unwrap();
        }
    });
    let e = patch_apply::run(&mut ctx, &apply_args(&patch)).unwrap_err();
    assert_eq!(copies.get(), 1, "a.txt was copied before it was written");
    let msg = said(&e);
    assert!(
        msg.contains("what this command wrote was put back"),
        "{msg}"
    );
    assert!(!e.left_partly());
    assert_eq!(fs::read_to_string(dir.path().join("a.txt")).unwrap(), mine);
    let saved = dir.path().join(".leep/saved");
    let left = fs::read_dir(&saved).map(|d| d.count()).unwrap_or(0);
    assert_eq!(left, 0, "no copies are left once everything is put back");
}

/// How many files are under `dir`, at any depth.
fn files_under(dir: &Path) -> usize {
    let Ok(rd) = fs::read_dir(dir) else {
        return 0;
    };
    rd.map(|e| e.unwrap().path())
        .map(|p| if p.is_dir() { files_under(&p) } else { 1 })
        .sum()
}

/// `sync` writes sub/n.txt (new on the target) and sub/u.txt (an
/// untracked file of the user's, which the target adds too), then stops at
/// z.txt with sub/ read-only. The base has neither file, so a checkout of
/// it would leave them as sync wrote them: the hint says to delete the new
/// one and to put back what the other held, and does not say the checkout
/// puts them back.
#[cfg(unix)]
#[test]
fn a_failed_file_the_base_does_not_have_is_said_to_stay() {
    if !can_lock() {
        return;
    }
    let mock = Mock::start();
    let main = mock.seed(
        None,
        &[
            ("sub/k.txt", "k\n", FileKind::Regular),
            ("z.txt", "z\n", FileKind::Regular),
        ],
        &[],
    );
    let (dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut ctx = init_wc(&mock, dir.path(), cache.path());
    mock.seed(
        Some(main),
        &[
            ("sub/n.txt", "n\n", FileKind::Regular),
            ("sub/u.txt", "theirs\n", FileKind::Regular),
            ("z.txt", "z2\n", FileKind::Regular),
        ],
        &[],
    );
    fs::write(dir.path().join("sub/u.txt"), "mine\n").unwrap();
    let root = dir.path().to_path_buf();
    let _hook = test_hook::set(move |path| {
        if path == "z.txt" {
            assert!(lock(&root.join("sub")));
            fs::write(root.join("z.txt"), "z after\n").unwrap();
        }
    });
    let e = sync(&mut ctx, &SyncArgs::default()).unwrap_err();
    unlock(&dir.path().join("sub"));
    let msg = said(&e);
    assert!(e.left_partly());
    assert!(
        msg.contains("sub/n.txt, sub/u.txt could not be put back"),
        "{msg}"
    );
    assert!(
        msg.contains("sub/n.txt did not exist before this command"),
        "{msg}"
    );
    assert_eq!(
        fs::read_to_string(copy_named(&msg, "sub/u.txt")).unwrap(),
        "mine\n"
    );
    let hint = e.hint().unwrap();
    assert!(
        hint.contains(&format!(
            "commands refuse until `leep checkout --force {main}`;"
        )),
        "{hint}"
    );
    assert!(
        hint.contains(
            "sub/n.txt, which the base does not have, stays holding what leep wrote: delete it"
        ),
        "{hint}"
    );
    assert!(
        hint.contains(
            "sub/u.txt, which the base does not have, stays holding what leep wrote: replace \
             it with what it held before, from where that is named above"
        ),
        "{hint}"
    );
    assert!(!hint.contains("puts sub/"), "{hint}");
}

/// A land carrying an edited file and a new untracked file cannot put
/// back sub/b.txt. The warning's steps, followed exactly as printed, end
/// with the changes on the landed changeset.
#[cfg(unix)]
#[test]
fn a_land_carry_left_part_way_gives_steps_that_work() {
    if !can_lock() {
        return;
    }
    let mock = Mock::start();
    let base = mock.seed(
        None,
        &[
            ("a.txt", "1\n2\n3\n", FileKind::Regular),
            ("sub/b.txt", "b\n", FileKind::Regular),
            ("z.txt", "z\n", FileKind::Regular),
        ],
        &[],
    );
    let stack = mock.seed_on("b", Some(base), &[("s.txt", "s\n", FileKind::Regular)], &[]);
    let (dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut ctx = init_wc(&mock, dir.path(), cache.path());
    mock.seed(
        Some(base),
        &[
            ("sub/b.txt", "b2\n", FileKind::Regular),
            ("z.txt", "z2\n", FileKind::Regular),
        ],
        &[],
    );
    checkout(
        &mut ctx,
        &CheckoutArgs {
            rev: stack.to_string(),
            prefixes: Vec::new(),
            add_prefixes: Vec::new(),
            profile: None,
            full: false,
            force: false,
        },
    )
    .unwrap();
    let mine = "1\n2\n3\nmine\n";
    fs::write(dir.path().join("a.txt"), mine).unwrap();
    fs::write(dir.path().join("new.txt"), "new\n").unwrap();
    let root = dir.path().to_path_buf();
    let hook = test_hook::set(move |path| {
        if path == "z.txt" {
            assert!(lock(&root.join("sub")));
            fs::write(root.join("z.txt"), "z during the land\n").unwrap();
        }
    });
    land::test_hook::take_warnings();
    let args = LandArgs {
        target_ref: Some("main".into()),
        create: false,
        check: false,
    };
    assert_eq!(land::run(&mut ctx, &args).unwrap(), 0, "it landed");
    drop(hook);
    unlock(&dir.path().join("sub"));
    let landed = mock.data.lock().unwrap().refs["main"];
    let warned = land::test_hook::take_warnings().join("\n");
    assert!(warned.contains("could not be moved onto"), "{warned}");
    assert!(!warned.contains("with your changes"), "{warned}");
    let (head, steps) = warned
        .split_once("to move your changes onto ")
        .unwrap_or_else(|| panic!("no steps: {warned}"));
    let snap = head
        .split("saved on the server as snapshot ")
        .nth(1)
        .and_then(|r| r.split_whitespace().next())
        .unwrap_or_else(|| panic!("no snapshot named: {warned}"))
        .to_string();
    assert!(steps.contains("overwrites every edit, including any made after the land began"));

    // The steps, as printed.
    let quoted = |after: &str| -> String {
        let rest = steps.split_once(after).unwrap().1;
        rest.split('`').nth(1).unwrap().to_string()
    };
    let one = quoted("(1) ");
    assert_eq!(one, format!("leep checkout --force {landed}"));
    checkout(
        &mut ctx,
        &CheckoutArgs {
            rev: one.rsplit(' ').next().unwrap().to_string(),
            prefixes: Vec::new(),
            add_prefixes: Vec::new(),
            profile: None,
            full: false,
            force: true,
        },
    )
    .unwrap();
    let two = steps.split_once("(2) delete ").unwrap().1;
    let names = two.split_once(", which the snapshot holds").unwrap().0;
    assert_eq!(names, "new.txt");
    for n in names.split(", ") {
        fs::remove_file(dir.path().join(n)).unwrap();
    }
    let st = leep_cli::status::status(&ctx.wc).unwrap();
    assert!(st.is_clean(), "`leep status` lists nothing more");
    let three = quoted("(3) ");
    assert_eq!(three, format!("leep stash apply {snap}"));
    let target = three.rsplit(' ').next().unwrap().to_string();
    let stash = leep_cli::commands::stash::StashArgs {
        cmd: Some(leep_cli::commands::stash::StashCmd::Apply(
            leep_cli::commands::stash::ApplyArg {
                target: Some(target),
            },
        )),
        push: Default::default(),
    };
    assert_eq!(leep_cli::commands::stash::run(&mut ctx, &stash).unwrap(), 0);

    assert_eq!(ctx.wc.state.base, Some(landed));
    for (f, want) in [
        ("a.txt", mine),
        ("new.txt", "new\n"),
        ("sub/b.txt", "b2\n"),
        ("s.txt", "s\n"),
        ("z.txt", "z2\n"),
    ] {
        assert_eq!(fs::read_to_string(dir.path().join(f)).unwrap(), want, "{f}");
    }
}

/// A cherry-pick that conflicts on x.txt writes sub/a.txt, sub/c.txt and
/// x.txt and stops at z.txt, edited meanwhile; sub/ has become read-only,
/// so neither file in it can be put back. The pick stays on record and the
/// hint names `leep cherry-pick --abort`, which then puts back what the
/// pick wrote and keeps the edit of z.txt.
#[cfg(unix)]
#[test]
fn a_pick_that_cannot_roll_back_stays_on_record_so_the_abort_finishes() {
    if !can_lock() {
        return;
    }
    let mock = Mock::start();
    let o = mock.seed(
        None,
        &[
            ("sub/a.txt", "a\n", FileKind::Regular),
            ("sub/c.txt", "c\n", FileKind::Regular),
            ("x.txt", "x\n", FileKind::Regular),
            ("z.txt", "z\n", FileKind::Regular),
        ],
        &[],
    );
    let side = mock.seed_on(
        "side",
        Some(o),
        &[
            ("sub/a.txt", "a2\n", FileKind::Regular),
            ("sub/c.txt", "c2\n", FileKind::Regular),
            ("x.txt", "x side\n", FileKind::Regular),
            ("z.txt", "z2\n", FileKind::Regular),
        ],
        &[],
    );
    let main = mock.seed(Some(o), &[("x.txt", "x main\n", FileKind::Regular)], &[]);
    let (dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut ctx = init_wc(&mock, dir.path(), cache.path());
    let root = dir.path().to_path_buf();
    let hook = test_hook::set(move |path| {
        if path == "z.txt" {
            assert!(lock(&root.join("sub")));
            fs::write(root.join("z.txt"), "z after\n").unwrap();
        }
    });
    let args = CherryPickArgs {
        rev: Some(side.to_string()),
        ..Default::default()
    };
    let e = pick::cherry_pick(&mut ctx, &args).unwrap_err();
    drop(hook);
    unlock(&dir.path().join("sub"));
    let msg = said(&e);
    assert!(e.left_partly(), "{msg}");
    assert!(
        msg.contains("sub/a.txt, sub/c.txt could not be put back"),
        "{msg}"
    );
    assert!(
        e.hint().unwrap().contains("`leep cherry-pick --abort`"),
        "{msg}"
    );
    let st = &ctx.wc.state;
    assert!(st.pick_in_progress.is_some(), "the pick is on record");
    assert!(st.overlaying.is_some());
    let abort = CherryPickArgs {
        abort: true,
        ..Default::default()
    };
    assert_eq!(pick::cherry_pick(&mut ctx, &abort).unwrap(), 0);
    let st = &ctx.wc.state;
    assert!(st.pick_in_progress.is_none() && st.overlaying.is_none());
    assert_eq!(st.base, Some(main));
    let read = |p: &str| fs::read_to_string(dir.path().join(p)).unwrap();
    assert_eq!(read("sub/a.txt"), "a\n");
    assert_eq!(read("sub/c.txt"), "c\n");
    assert_eq!(read("x.txt"), "x main\n");
    assert_eq!(read("z.txt"), "z after\n");
}

/// While a write is recorded as cut off, `leep restore` and `leep resolve`
/// refuse: either would change a file the cut-off command may still have
/// to put back, and `resolve` would also drop its conflict record.
#[test]
fn restore_and_resolve_refuse_while_a_write_is_cut_off() {
    let mock = Mock::start();
    mock.seed(None, &[("a.txt", "a\n", FileKind::Regular)], &[]);
    let (dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut ctx = init_wc(&mock, dir.path(), cache.path());
    fs::write(dir.path().join("a.txt"), "half\n").unwrap();
    ctx.wc.state.overlaying = Some(leep_cli::state::Overlaying {
        base: ctx.wc.state.base,
        paths: vec!["a.txt".into()],
        ..Default::default()
    });
    ctx.wc.save_state().unwrap();
    let e = restore::run(
        &mut ctx,
        &RestoreArgs {
            paths: vec!["a.txt".into()],
            source: None,
            force: false,
            discard_unkept: false,
        },
    )
    .unwrap_err();
    assert!(
        said(&e).contains("was cut off while writing a.txt"),
        "{}",
        said(&e)
    );
    let e = resolve::run(
        &mut ctx,
        &ResolveArgs {
            paths: vec!["a.txt".into()],
            force: false,
            ours: false,
            theirs: false,
            discard_unkept: false,
            into: None,
        },
    )
    .unwrap_err();
    assert!(
        said(&e).contains("was cut off while writing a.txt"),
        "{}",
        said(&e)
    );
    assert_eq!(
        fs::read_to_string(dir.path().join("a.txt")).unwrap(),
        "half\n"
    );
    assert!(ctx.wc.state.overlaying.is_some());
}

/// The record of what an abort put back serves only the wording of a
/// rerun: when it cannot be written (here a folder stands at its path),
/// the abort still finishes.
#[test]
fn an_abort_finishes_when_its_record_cannot_be_written() {
    let mock = Mock::start();
    let o = mock.seed(None, &[("x.txt", "x\n", FileKind::Regular)], &[]);
    let side = mock.seed_on(
        "side",
        Some(o),
        &[
            ("x.txt", "x side\n", FileKind::Regular),
            ("y.txt", "y side\n", FileKind::Regular),
        ],
        &[],
    );
    let main = mock.seed(Some(o), &[("x.txt", "x main\n", FileKind::Regular)], &[]);
    let (dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut ctx = init_wc(&mock, dir.path(), cache.path());
    let args = CherryPickArgs {
        rev: Some(side.to_string()),
        ..Default::default()
    };
    assert_eq!(pick::cherry_pick(&mut ctx, &args).unwrap(), 5);
    fs::create_dir_all(dir.path().join(".leep/abort-progress/in-the-way")).unwrap();
    let abort = CherryPickArgs {
        abort: true,
        ..Default::default()
    };
    assert_eq!(pick::cherry_pick(&mut ctx, &abort).unwrap(), 0);
    let st = &ctx.wc.state;
    assert!(st.pick_in_progress.is_none() && st.overlaying.is_none());
    assert_eq!(st.base, Some(main));
    assert_eq!(
        fs::read_to_string(dir.path().join("x.txt")).unwrap(),
        "x main\n"
    );
    assert!(!dir.path().join("y.txt").exists());
}

/// A conflicted file that holds its committed content is written over
/// without a copy kept, so a restore looks at it again just before the
/// write: changed in between, it is left as it is, with and without
/// `--source`.
#[test]
fn restore_leaves_an_uncopied_conflict_changed_before_its_write() {
    let mock = Mock::start();
    let base = mock.seed(None, &[("a.txt", "a\n", FileKind::Regular)], &[]);
    mock.seed_on(
        "other",
        Some(base),
        &[("a.txt", "a-other\n", FileKind::Regular)],
        &[],
    );
    let (dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut ctx = init_wc(&mock, dir.path(), cache.path());
    let a = dir.path().join("a.txt");
    for source in [None, Some("other")] {
        fs::write(&a, "a\n").unwrap();
        // A conflict with no text merge: the file was left as committed.
        ctx.wc.state.unresolved = vec!["a.txt".into()];
        ctx.wc.save_state().unwrap();
        let edit = a.clone();
        let _hook = test_hook::set(move |path| {
            if path == "a.txt" {
                fs::write(&edit, "edited\n").unwrap();
            }
        });
        let e = restore::run(
            &mut ctx,
            &RestoreArgs {
                paths: vec!["a.txt".into()],
                source: source.map(str::to_string),
                force: false,
                discard_unkept: false,
            },
        )
        .unwrap_err();
        assert!(
            said(&e).contains("a.txt changed since it was looked at; it was not written over"),
            "{source:?}: {}",
            said(&e)
        );
        assert_eq!(fs::read_to_string(&a).unwrap(), "edited\n", "{source:?}");
        assert!(
            !dir.path().join(".leep/saved").exists(),
            "{source:?}: no copy kept"
        );
    }
    // Left alone in between, the plain restore keeps no copy, discards
    // nothing and settles the conflict.
    fs::write(&a, "a\n").unwrap();
    let code = restore::run(
        &mut ctx,
        &RestoreArgs {
            paths: vec!["a.txt".into()],
            source: None,
            force: false,
            discard_unkept: false,
        },
    )
    .unwrap();
    assert_eq!(code, 0);
    assert!(ctx.wc.state.unresolved.is_empty());
    assert!(!dir.path().join(".leep/saved").exists(), "no copy kept");
}
