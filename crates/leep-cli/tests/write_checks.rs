//! A file changed after a checkout began writing files is kept: through the
//! library, with the test hook that runs before each write.

mod common;

use std::fs;
use std::path::Path;

use common::Mock;
use leep_cli::cache::Cache;
use leep_cli::commands::checkout::{checkout, sync, CheckoutArgs, SyncArgs};
use leep_cli::commands::init::{self, InitArgs};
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
