//! A file changed after a checkout began writing files is kept: through the
//! library, with the test hook that runs before each write.

mod common;

use std::fs;
use std::path::Path;

use common::Mock;
use leep_cli::cache::Cache;
use leep_cli::commands::checkout::{checkout, sync, CheckoutArgs, SyncArgs};
use leep_cli::commands::init::{self, InitArgs};
use leep_cli::commands::land::{self, LandArgs};
use leep_cli::commands::Ctx;
use leep_cli::materialize::test_hook;
use leep_core::FileKind;

fn init_wc(mock: &Mock, dir: &Path, cache: &Path) -> Ctx {
    let args = InitArgs {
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
    // What a.txt held before the sync is saved, at a path the error names.
    let saved = msg
        .split_whitespace()
        .map(|w| w.trim_matches(|c: char| "`'\",;:()".contains(c)))
        .map(Path::new)
        .find(|p| p.is_absolute() && p.join("a.txt").is_file())
        .unwrap_or_else(|| panic!("no folder named holding a.txt: {msg}"));
    assert_eq!(fs::read_to_string(saved.join("a.txt")).unwrap(), mine);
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
