//! End-to-end CLI flows against the in-memory mock server.

mod common;

use std::collections::HashSet;
use std::fs;
use std::path::Path;

use common::Mock;
use leep_cli::cache::Cache;
use leep_cli::client::LogQuery;
use leep_cli::commands::branch::{self, BranchArgs, SwitchArgs, TagArgs};
use leep_cli::commands::checkout::{checkout, sync, CheckoutArgs, SyncArgs};
use leep_cli::commands::commit::{self, CommitArgs};
use leep_cli::commands::history::{self, BlameArgs, LastChangeArgs, LogArgs, ProvenanceArgs};
use leep_cli::commands::init::{self, InitArgs};
use leep_cli::commands::land::{self, LandArgs};
use leep_cli::commands::search::{self, SearchArgs};
use leep_cli::commands::Ctx;
use leep_cli::state::WorkCopy;
use leep_cli::status::{status, Change};
use leep_core::changeset::EXTRA_AGENT_MODEL;
use leep_core::{FileChange, FileKind, Hash};

fn init_wc(
    mock: &Mock,
    dir: &Path,
    cache: &Path,
    prefixes: &[&str],
) -> Result<Ctx, leep_cli::error::CliError> {
    let args = InitArgs {
        profile: None,
        target_ref: "main".into(),
        prefixes: prefixes.iter().map(|s| s.to_string()).collect(),
        dir: Some(dir.to_path_buf()),
    };
    init::run(&args, &mock.url, None, false, Cache::new(cache), false).map(|(c, _)| c)
}

fn write(ctx: &Ctx, rel: &str, body: &str) {
    let p = ctx.wc.abs(rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, body).unwrap();
}

fn read(ctx: &Ctx, rel: &str) -> String {
    fs::read_to_string(ctx.wc.abs(rel)).unwrap()
}

fn commit_args(msg: &str) -> CommitArgs {
    CommitArgs {
        message: vec![msg.into()],
        author: Some("tester".into()),
        ..Default::default()
    }
}

#[test]
fn commit_uploads_only_missing_blobs() {
    let mock = Mock::start();
    let (wc_dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut ctx = init_wc(&mock, wc_dir.path(), cache.path(), &[]).unwrap();
    assert!(ctx.wc.state.base.is_none());

    write(&ctx, "a.txt", "same\n");
    write(&ctx, "dir/b.txt", "same\n");
    let mut args = commit_args("first");
    args.agent_model = Some("test-model".into());
    assert_eq!(commit::run(&mut ctx, &args).unwrap(), 0);
    let first = ctx.wc.state.base.unwrap();
    {
        let d = mock.data.lock().unwrap();
        let cs = &d.changesets[&first];
        assert!(cs.parents.is_empty());
        assert_eq!(cs.changes.len(), 2);
        assert_eq!(cs.author, "tester");
        assert_eq!(cs.extra[EXTRA_AGENT_MODEL], "test-model");
        assert_eq!(
            d.puts,
            vec![Hash::of_blob(b"same\n")],
            "identical content uploaded once"
        );
    }
    assert!(status(&ctx.wc).unwrap().is_clean());

    // Nothing to commit has its own exit code (ADR 0034).
    let e = commit::run(&mut ctx, &commit_args("noop")).unwrap_err();
    assert_eq!(e.exit_code(), 6);

    // Modify, delete, and add a file whose content the server already has.
    write(&ctx, "a.txt", "changed\n");
    fs::remove_file(ctx.wc.abs("dir/b.txt")).unwrap();
    write(&ctx, "c.txt", "same\n");
    commit::run(&mut ctx, &commit_args("second")).unwrap();
    let second = ctx.wc.state.base.unwrap();
    let d = mock.data.lock().unwrap();
    let cs = &d.changesets[&second];
    assert_eq!(cs.parents, vec![first]);
    assert!(matches!(
        cs.changes[&"dir/b.txt".try_into().unwrap()],
        FileChange::Delete
    ));
    assert!(matches!(
        cs.changes[&"c.txt".try_into().unwrap()],
        FileChange::Modify { .. }
    ));
    assert_eq!(d.puts.len(), 2, "only the new 'changed' blob was uploaded");
    assert!(!ctx.wc.state.files.contains_key("dir/b.txt"));
}

#[test]
fn commit_uploads_many_blobs_in_parallel() {
    let mock = Mock::start();
    let (wc_dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut ctx = init_wc(&mock, wc_dir.path(), cache.path(), &[]).unwrap();
    for i in 0..200 {
        write(
            &ctx,
            &format!("d{}/f{i}.txt", i % 7),
            &format!("file {i}\n"),
        );
    }
    commit::run(&mut ctx, &commit_args("many")).unwrap();
    let d = mock.data.lock().unwrap();
    let cs = &d.changesets[&ctx.wc.state.base.unwrap()];
    assert_eq!(cs.changes.len(), 200);
    assert_eq!(d.puts.len(), 200, "each blob uploaded exactly once");
    for i in 0..200 {
        let body = format!("file {i}\n");
        let h = Hash::of_blob(body.as_bytes());
        assert_eq!(d.blobs[&h], body.as_bytes());
        assert!(Cache::new(cache.path()).get(&h).is_some(), "cached");
    }
    drop(d);
    assert!(status(&ctx.wc).unwrap().is_clean());
}

#[test]
fn a_failed_upload_midway_fails_the_commit() {
    let mock = Mock::start();
    let (wc_dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut ctx = init_wc(&mock, wc_dir.path(), cache.path(), &[]).unwrap();
    for i in 0..200 {
        write(&ctx, &format!("f{i}.txt"), &format!("file {i}\n"));
    }
    mock.data.lock().unwrap().fail_puts_after = Some(20);
    let e = commit::run(&mut ctx, &commit_args("fails")).unwrap_err();
    assert!(e.to_string().contains("blob store failed"), "{e}");
    assert!(ctx.wc.state.base.is_none());
    {
        let d = mock.data.lock().unwrap();
        assert!(
            d.changesets.is_empty(),
            "no changeset after a failed upload"
        );
        assert_eq!(d.puts.len(), 20);
    }
    assert!(!status(&ctx.wc).unwrap().is_clean());

    // The blobs that did arrive are not sent again.
    mock.data.lock().unwrap().fail_puts_after = None;
    commit::run(&mut ctx, &commit_args("retried")).unwrap();
    let d = mock.data.lock().unwrap();
    assert_eq!(d.puts.len(), 200);
    assert_eq!(d.changesets.len(), 1);
}

#[test]
fn checkout_materializes_prefixes_modes_and_prunes() {
    let mock = Mock::start();
    let (wc_dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let cs1 = mock.seed(
        None,
        &[
            ("a.txt", "a\n", FileKind::Regular),
            ("run.sh", "#!/bin/sh\n", FileKind::Executable),
            ("link", "a.txt", FileKind::Symlink),
            ("sub/x.txt", "x1\n", FileKind::Regular),
            ("other/y.txt", "y\n", FileKind::Regular),
        ],
        &[],
    );

    let mut ctx = init_wc(&mock, wc_dir.path(), cache.path(), &["sub", "a.txt"]).unwrap();
    assert_eq!(ctx.wc.state.base, Some(cs1));
    assert_eq!(read(&ctx, "sub/x.txt"), "x1\n");
    assert!(ctx.wc.abs("a.txt").exists());
    assert!(!ctx.wc.abs("other").exists());
    assert!(!ctx.wc.abs("run.sh").exists());
    assert!(status(&ctx.wc).unwrap().is_clean());
    let h = Hash::of_blob(b"x1\n").to_hex();
    assert!(cache.path().join(&h[..2]).join(&h[2..]).is_file());

    // Widen to the whole repo.
    let all = CheckoutArgs {
        rev: "main".into(),
        prefixes: vec![".".into()],
        add_prefixes: vec![],
        profile: None,
        full: false,
        force: false,
    };
    checkout(&mut ctx, &all).unwrap();
    assert_eq!(read(&ctx, "other/y.txt"), "y\n");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(ctx.wc.abs("run.sh"))
            .unwrap()
            .permissions()
            .mode();
        assert!(mode & 0o111 != 0);
        assert_eq!(
            fs::read_link(ctx.wc.abs("link")).unwrap().to_str(),
            Some("a.txt")
        );
    }
    // Modes and symlinks are not materialized on Windows, so status differs.
    #[cfg(unix)]
    assert!(status(&ctx.wc).unwrap().is_clean());

    // Server moves on: delete a.txt, edit sub/x.txt. Sync follows it.
    let cs2 = mock.seed(
        Some(cs1),
        &[("sub/x.txt", "x2\n", FileKind::Regular)],
        &["a.txt", "other/y.txt"],
    );
    sync(&mut ctx, &SyncArgs::default()).unwrap();
    assert_eq!(ctx.wc.state.base, Some(cs2));
    assert!(!ctx.wc.abs("a.txt").exists());
    assert!(!ctx.wc.abs("other").exists(), "emptied directory pruned");
    assert_eq!(read(&ctx, "sub/x.txt"), "x2\n");

    // `--no-rebase` keeps the old rule: a dirty working copy is refused.
    write(&ctx, "sub/x.txt", "local edit\n");
    let strict = SyncArgs {
        no_rebase: true,
        ..Default::default()
    };
    assert!(sync(&mut ctx, &strict).is_err());
    let back = CheckoutArgs {
        rev: "@".into(),
        prefixes: vec![],
        add_prefixes: vec![],
        profile: None,
        full: false,
        force: true,
    };
    checkout(&mut ctx, &back).unwrap();
    assert_eq!(read(&ctx, "sub/x.txt"), "x2\n");
}

#[test]
fn land_fast_forward_rebase_and_conflict() {
    let mock = Mock::start();
    let cache = tempfile::tempdir().unwrap();
    let dirs: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    mock.seed(
        None,
        &[
            ("a.txt", "a\n", FileKind::Regular),
            ("b.txt", "b\n", FileKind::Regular),
        ],
        &[],
    );
    let mut wcs: Vec<Ctx> = dirs
        .iter()
        .map(|d| init_wc(&mock, d.path(), cache.path(), &[]).unwrap())
        .collect();
    let land_args = LandArgs {
        target_ref: None,
        create: false,
        check: false,
    };

    // A fast-forwards.
    write(&wcs[0], "a.txt", "a from A\n");
    commit::run(&mut wcs[0], &commit_args("A")).unwrap();
    assert_eq!(land::run(&mut wcs[0], &land_args).unwrap(), 0);
    let a_id = wcs[0].wc.state.base.unwrap();
    assert_eq!(mock.data.lock().unwrap().refs["main"], a_id);

    // B touches another file, is rebased, and its working copy catches up.
    write(&wcs[1], "b.txt", "b from B\n");
    commit::run(&mut wcs[1], &commit_args("B")).unwrap();
    let b_local = wcs[1].wc.state.base.unwrap();
    assert_eq!(land::run(&mut wcs[1], &land_args).unwrap(), 0);
    let head = mock.data.lock().unwrap().refs["main"];
    assert_ne!(head, b_local, "server rebased B");
    assert_eq!(wcs[1].wc.state.base, Some(head));
    assert_eq!(read(&wcs[1], "a.txt"), "a from A\n");
    assert_eq!(read(&wcs[1], "b.txt"), "b from B\n");
    assert!(status(&wcs[1].wc).unwrap().is_clean());

    // C edits a.txt differently from A and adds c.txt: conflict, exit 5.
    write(&wcs[2], "a.txt", "a from C\n");
    write(&wcs[2], "c.txt", "c from C\n");
    commit::run(&mut wcs[2], &commit_args("C")).unwrap();
    assert_eq!(land::run(&mut wcs[2], &land_args).unwrap(), 5);
    assert_eq!(
        mock.data.lock().unwrap().refs["main"],
        head,
        "ref unchanged"
    );
    // The working copy moved to main with C's changes re-applied on top.
    assert_eq!(wcs[2].wc.state.base, Some(head));
    assert_eq!(read(&wcs[2], "b.txt"), "b from B\n");
    assert_eq!(read(&wcs[2], "c.txt"), "c from C\n");
    let text = read(&wcs[2], "a.txt");
    assert!(text.contains("<<<<<<<") && text.contains("a from A") && text.contains("a from C"));
    let st = status(&wcs[2].wc).unwrap();
    assert!(st
        .entries
        .iter()
        .any(|e| e.path == "a.txt" && e.change == Change::Conflicted));
    assert!(commit::run(&mut wcs[2], &commit_args("again")).is_err());

    // Resolve, commit once on main, and land as a fast-forward: nothing lost.
    write(&wcs[2], "a.txt", "a resolved\n");
    commit::run(&mut wcs[2], &commit_args("C resolved")).unwrap();
    let resolved = wcs[2].wc.state.base.unwrap();
    assert_eq!(land::run(&mut wcs[2], &land_args).unwrap(), 0);
    assert_eq!(mock.data.lock().unwrap().refs["main"], resolved);
    assert_eq!(read(&wcs[2], "a.txt"), "a resolved\n");
    assert_eq!(read(&wcs[2], "b.txt"), "b from B\n");
    assert_eq!(read(&wcs[2], "c.txt"), "c from C\n");
    assert!(status(&wcs[2].wc).unwrap().is_clean());
}

#[test]
fn corrupt_download_is_rejected_and_not_cached() {
    let mock = Mock::start();
    let (wc_dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    mock.seed(None, &[("a.txt", "precious\n", FileKind::Regular)], &[]);
    mock.data
        .lock()
        .unwrap()
        .corrupt
        .insert(Hash::of_blob(b"precious\n"));
    let err = init_wc(&mock, wc_dir.path(), cache.path(), &[])
        .err()
        .unwrap();
    assert_eq!(err.exit_code(), 3);
    assert!(!err.is_retryable());
    assert!(err.to_string().contains("does not match"));
    let h = Hash::of_blob(b"precious\n").to_hex();
    assert!(!cache.path().join(&h[..2]).join(&h[2..]).exists());
    assert!(!wc_dir.path().join("a.txt").exists());
}

#[test]
fn checkout_downloads_blobs_in_batches_from_a_server_that_can() {
    let mock = Mock::start();
    let files: Vec<(String, String)> = (0..7)
        .map(|i| (format!("f{i}.txt"), format!("file {i}\n")))
        .collect();
    let seed: Vec<(&str, &str, FileKind)> = files
        .iter()
        .map(|(p, b)| (p.as_str(), b.as_str(), FileKind::Regular))
        .collect();
    mock.seed(None, &seed, &[]);
    {
        let mut d = mock.data.lock().unwrap();
        d.batch = true;
        d.batch_cap = Some(2);
        // Every per-blob GET fails: the checkout can only succeed by batch.
        d.fail_blobs = d.blobs.keys().copied().collect();
    }
    let (wc_dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let ctx = init_wc(&mock, wc_dir.path(), cache.path(), &[]).unwrap();
    for (p, b) in &files {
        assert_eq!(read(&ctx, p), *b);
    }
    let d = mock.data.lock().unwrap();
    // Up to 4 lists in parallel, each asked again for what a capped answer
    // left out: 7 blobs at 2 an answer take at least 4 requests.
    assert!(d.batches.len() >= 4, "{:?}", d.batches);
    let asked: usize = d.batches.iter().map(Vec::len).sum();
    assert!(asked < 7 * 4, "no blob asked for over and over: {asked}");
}

#[test]
fn a_bad_batch_answer_falls_back_to_verified_single_downloads() {
    let mock = Mock::start();
    mock.seed(
        None,
        &[
            ("a.txt", "a\n", FileKind::Regular),
            ("b.txt", "b\n", FileKind::Regular),
        ],
        &[],
    );
    let bad = Hash::of_blob(b"a\n");
    {
        let mut d = mock.data.lock().unwrap();
        d.batch = true;
        d.corrupt.insert(bad);
    }
    let (wc_dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    // The batch's bad bytes are not kept; the single GET's are refused too.
    let err = init_wc(&mock, wc_dir.path(), cache.path(), &[])
        .err()
        .unwrap();
    assert!(err.to_string().contains("does not match"), "{err}");
    let h = bad.to_hex();
    assert!(!cache.path().join(&h[..2]).join(&h[2..]).exists());
    assert!(!wc_dir.path().join("a.txt").exists());
    // Once the server answers right, the checkout completes.
    mock.data.lock().unwrap().corrupt.clear();
    let wc2 = tempfile::tempdir().unwrap();
    let ctx = init_wc(&mock, wc2.path(), cache.path(), &[]).unwrap();
    assert_eq!(read(&ctx, "a.txt"), "a\n");
}

/// Files that pack: long enough, and repetitive.
fn packable(n: usize) -> String {
    format!("line {n} of a file that compresses well\n").repeat(40)
}

#[test]
fn zstd_records_are_asked_only_of_a_server_that_names_them() {
    let mock = Mock::start();
    let files: Vec<(String, String)> = (0..4)
        .map(|i| (format!("f{i}.txt"), packable(i)))
        .chain([("tiny.txt".to_string(), "t\n".to_string())])
        .collect();
    let seed: Vec<(&str, &str, FileKind)> = files
        .iter()
        .map(|(p, b)| (p.as_str(), b.as_str(), FileKind::Regular))
        .collect();
    mock.seed(None, &seed, &[]);
    mock.data.lock().unwrap().batch = true;
    // A server without the feature: never asked, as before.
    let (wc, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let ctx = init_wc(&mock, wc.path(), cache.path(), &[]).unwrap();
    for (p, b) in &files {
        assert_eq!(read(&ctx, p), *b);
    }
    {
        let mut d = mock.data.lock().unwrap();
        assert!(!d.batch_encodings.is_empty());
        assert!(
            d.batch_encodings.iter().all(Vec::is_empty),
            "{:?}",
            d.batch_encodings
        );
        d.batch_encodings.clear();
        d.batch_zstd = true;
    }
    // A server with it: asked, and the zstd records unpack to the files.
    let (wc, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let ctx = init_wc(&mock, wc.path(), cache.path(), &[]).unwrap();
    for (p, b) in &files {
        assert_eq!(read(&ctx, p), *b);
    }
    let d = mock.data.lock().unwrap();
    assert!(!d.batch_encodings.is_empty());
    assert!(
        d.batch_encodings.iter().all(|e| e == &["zstd".to_string()]),
        "{:?}",
        d.batch_encodings
    );
    assert!(d.blob_gets.is_empty(), "{:?}", d.blob_gets);
}

#[test]
fn a_bad_zstd_record_drops_only_its_blob_which_is_fetched_raw() {
    let mock = Mock::start();
    let files: Vec<(String, String)> = (0..4).map(|i| (format!("f{i}.txt"), packable(i))).collect();
    let seed: Vec<(&str, &str, FileKind)> = files
        .iter()
        .map(|(p, b)| (p.as_str(), b.as_str(), FileKind::Regular))
        .collect();
    mock.seed(None, &seed, &[]);
    let (damaged, long) = (
        Hash::of_blob(files[1].1.as_bytes()),
        Hash::of_blob(files[2].1.as_bytes()),
    );
    {
        let mut d = mock.data.lock().unwrap();
        d.batch = true;
        d.batch_zstd = true;
        d.zstd_damaged.insert(damaged);
        d.zstd_long.insert(long);
    }
    let (wc, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let ctx = init_wc(&mock, wc.path(), cache.path(), &[]).unwrap();
    for (p, b) in &files {
        assert_eq!(read(&ctx, p), *b);
    }
    let d = mock.data.lock().unwrap();
    let got: HashSet<Hash> = d.blob_gets.iter().copied().collect();
    assert_eq!(
        got,
        HashSet::from([damaged, long]),
        "only the bad records, raw"
    );
}

#[test]
fn blobs_already_in_the_cache_are_never_asked_for() {
    let mock = Mock::start();
    mock.seed(
        None,
        &[
            ("a/1.txt", "a1\n", FileKind::Regular),
            ("a/2.txt", "a2\n", FileKind::Regular),
            ("b/1.txt", "b1\n", FileKind::Regular),
            ("b/2.txt", "b2\n", FileKind::Regular),
        ],
        &[],
    );
    mock.data.lock().unwrap().batch = true;
    let cache = tempfile::tempdir().unwrap();
    // A sparse checkout of `a` fills the cache with its blobs only.
    let first = tempfile::tempdir().unwrap();
    init_wc(&mock, first.path(), cache.path(), &["a"]).unwrap();
    let asked = |d: &common::Data| -> HashSet<Hash> {
        let mut all: HashSet<Hash> = d.batches.iter().flatten().copied().collect();
        all.extend(d.blob_gets.iter().copied());
        all
    };
    let a: HashSet<Hash> = [b"a1\n", b"a2\n"]
        .iter()
        .map(|b| Hash::of_blob(*b))
        .collect();
    assert_eq!(asked(&mock.data.lock().unwrap()), a);
    {
        let mut d = mock.data.lock().unwrap();
        d.batches.clear();
        d.blob_gets.clear();
    }
    // A full checkout asks only for what the cache lacks.
    let full = tempfile::tempdir().unwrap();
    let ctx = init_wc(&mock, full.path(), cache.path(), &[]).unwrap();
    assert_eq!(read(&ctx, "a/1.txt"), "a1\n");
    let b: HashSet<Hash> = [b"b1\n", b"b2\n"]
        .iter()
        .map(|b| Hash::of_blob(*b))
        .collect();
    assert_eq!(asked(&mock.data.lock().unwrap()), b);
    {
        let mut d = mock.data.lock().unwrap();
        d.batches.clear();
        d.blob_gets.clear();
    }
    // With everything cached, nothing is downloaded at all.
    let warm = tempfile::tempdir().unwrap();
    let ctx = init_wc(&mock, warm.path(), cache.path(), &[]).unwrap();
    assert_eq!(read(&ctx, "b/2.txt"), "b2\n");
    let d = mock.data.lock().unwrap();
    assert!(
        d.batches.is_empty() && d.blob_gets.is_empty(),
        "{:?}",
        d.batches
    );
}

#[test]
fn the_working_copy_root_is_shown_as_typed() {
    let mock = Mock::start();
    mock.seed(None, &[("a.txt", "a\n", FileKind::Regular)], &[]);
    let (wc_dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let ctx = init_wc(&mock, wc_dir.path(), cache.path(), &[]).unwrap();
    // On Windows `canonicalize` answers `\\?\C:\...`; never shown.
    let root = ctx.wc.root.to_string_lossy().into_owned();
    assert!(!root.starts_with(r"\\?\"), "{root}");
    let again = leep_cli::state::WorkCopy::discover(wc_dir.path()).unwrap();
    assert!(!again.root.to_string_lossy().starts_with(r"\\?\"));
    assert_eq!(again.root, ctx.wc.root);
}

#[test]
fn init_lists_the_tree_once() {
    let mock = Mock::start();
    mock.seed(None, &[("a.txt", "a\n", FileKind::Regular)], &[]);
    let (wc_dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    init_wc(&mock, wc_dir.path(), cache.path(), &[]).unwrap();
    let d = mock.data.lock().unwrap();
    let lists = d.queries.iter().filter(|(p, _)| p == "files").count();
    assert_eq!(lists, 1, "{:?}", d.queries);
}

#[test]
fn an_old_server_gets_no_batch_request() {
    let mock = Mock::start();
    mock.seed(
        None,
        &[
            ("a.txt", "a\n", FileKind::Regular),
            ("b.txt", "b\n", FileKind::Regular),
        ],
        &[],
    );
    let (wc_dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let ctx = init_wc(&mock, wc_dir.path(), cache.path(), &[]).unwrap();
    assert_eq!(read(&ctx, "b.txt"), "b\n");
    assert!(mock.data.lock().unwrap().batches.is_empty());
}

mod auth {
    use super::*;
    use common::Tokens;
    use leep_cli::state::WorkCopy;

    const TOKENS: Tokens = Tokens {
        write: "write-secret",
        read: "read-secret",
    };

    fn init_with(
        mock: &Mock,
        dir: &Path,
        cache: &Path,
        token: Option<&str>,
        store: bool,
    ) -> Result<Ctx, leep_cli::error::CliError> {
        let args = InitArgs {
            profile: None,
            target_ref: "main".into(),
            prefixes: vec![],
            dir: Some(dir.to_path_buf()),
        };
        init::run(
            &args,
            &mock.url,
            token.map(String::from),
            store,
            Cache::new(cache),
            false,
        )
        .map(|(c, _)| c)
    }

    #[test]
    fn missing_or_bad_token_is_a_clean_401() {
        let mock = Mock::start_with_auth(TOKENS);
        mock.seed(None, &[("a.txt", "hi\n", FileKind::Regular)], &[]);
        let (wc, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let e = init_with(&mock, wc.path(), cache.path(), None, false)
            .err()
            .unwrap();
        assert_eq!(e.exit_code(), 1);
        assert_eq!(
            e.to_string(),
            "authentication required: no token was sent, and the server needs one"
        );
        assert!(
            !wc.path().join(".leep").exists(),
            "no half-made working copy"
        );

        let e = init_with(&mock, wc.path(), cache.path(), Some("wrong-secret"), false)
            .err()
            .unwrap();
        assert_eq!(e.exit_code(), 1);
        assert!(e.to_string().starts_with("authentication required"));
        assert!(!e.to_string().contains("wrong-secret"));
    }

    #[test]
    fn write_token_runs_the_full_flow_and_is_stored_privately() {
        let mock = Mock::start_with_auth(TOKENS);
        mock.seed(None, &[("a.txt", "hi\n", FileKind::Regular)], &[]);
        let (dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let mut ctx = init_with(&mock, dir.path(), cache.path(), Some(TOKENS.write), true).unwrap();
        assert_eq!(read(&ctx, "a.txt"), "hi\n");
        write(&ctx, "b.txt", "new\n");
        assert_eq!(commit::run(&mut ctx, &commit_args("add b")).unwrap(), 0);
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

        // Later commands pick the token up from the config alone.
        let wc = WorkCopy::open(dir.path()).unwrap();
        assert_eq!(wc.config.token.as_deref(), Some(TOKENS.write));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let m = fs::metadata(dir.path().join(".leep/config.json"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(m & 0o777, 0o600);
        }
    }

    #[test]
    fn read_token_gets_the_403_message_on_writes() {
        let mock = Mock::start_with_auth(TOKENS);
        mock.seed(None, &[("a.txt", "hi\n", FileKind::Regular)], &[]);
        let (dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let mut ctx = init_with(&mock, dir.path(), cache.path(), Some(TOKENS.read), false).unwrap();
        assert_eq!(read(&ctx, "a.txt"), "hi\n", "reads work");
        assert!(WorkCopy::open(dir.path()).unwrap().config.token.is_none());
        write(&ctx, "b.txt", "new\n");
        let e = commit::run(&mut ctx, &commit_args("add b")).unwrap_err();
        assert_eq!(e.exit_code(), 1);
        assert_eq!(e.to_string(), "token lacks write access");
    }
}

#[test]
fn provenance_queries_reach_the_server_and_decode() {
    let mock = Mock::start();
    let (wc_dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    mock.seed(None, &[("a.txt", "a\n", FileKind::Regular)], &[]);
    let mut ctx = init_wc(&mock, wc_dir.path(), cache.path(), &[]).unwrap();

    write(&ctx, "a.txt", "by agent\n");
    let mut args = commit_args("agent work");
    args.author = Some("robot".into());
    args.agent_model = Some("m1".into());
    args.agent_session = Some("42".into());
    commit::run(&mut ctx, &args).unwrap();
    let agent_cs = ctx.wc.state.base.unwrap();
    write(&ctx, "a.txt", "by human\n");
    commit::run(&mut ctx, &commit_args("human work")).unwrap();
    let tip = ctx.wc.state.base.unwrap();

    let log_args = |f: &dyn Fn(&mut LogArgs)| {
        let mut a = LogArgs {
            stale_ok: false,
            rev: None,
            path: None,
            follow: None,
            limit: 20,
            author: None,
            agent: false,
            agent_model: None,
            agent_session: None,
            extra: vec![],
            after: None,
            oneline: false,
            verbose: false,
            graph: false,
            lines: None,
        };
        f(&mut a);
        a
    };
    let r = ctx.remote();
    let last_query = |kind: &str| {
        mock.data
            .lock()
            .unwrap()
            .queries
            .iter()
            .rev()
            .find(|(k, _)| k == kind)
            .unwrap()
            .1
            .clone()
    };

    // Flags become repeated `extra` params and the filtered answer comes back.
    let a = log_args(&|a| {
        a.agent_model = Some("m1".into());
        a.agent_session = Some("42".into());
        a.extra = vec!["agent.session".into()];
    });
    assert_eq!(history::log(&r, &a).unwrap(), 0);
    let q = last_query("log");
    assert_eq!(q.matches("extra=").count(), 3, "{q}");
    let resp = ctx.client.log(&tip, &a.query().unwrap()).unwrap();
    assert_eq!(resp.entries.len(), 1);
    assert_eq!(resp.entries[0].id, agent_cs);

    let by_author = LogQuery {
        author: Some("TESTER".into()),
        ..Default::default()
    };
    let resp = ctx.client.log(&tip, &by_author).unwrap();
    assert_eq!(resp.entries.len(), 1);
    assert_eq!(resp.entries[0].id, tip);
    let none = LogQuery {
        extra: vec!["agent.model:other".into()],
        ..Default::default()
    };
    assert!(ctx.client.log(&tip, &none).unwrap().entries.is_empty());

    // `--oneline` asks for summaries, with or without `--json`; the plain
    // log for full entries. This server sends full entries whatever it is
    // asked, as one older than `fields` would; the client projects them.
    assert_eq!(
        history::log(&r, &log_args(&|a| a.oneline = true)).unwrap(),
        0
    );
    assert!(last_query("log").contains("fields=summary"));
    assert_eq!(history::log(&r, &log_args(&|_| {})).unwrap(), 0);
    assert!(!last_query("log").contains("fields="));
    let mut json = ctx.remote();
    json.json = true;
    assert_eq!(history::log(&json, &log_args(&|_| {})).unwrap(), 0);
    assert!(!last_query("log").contains("fields="));
    assert_eq!(
        history::log(&json, &log_args(&|a| a.oneline = true)).unwrap(),
        0
    );
    assert!(last_query("log").contains("fields=summary"));
    let full = ctx.client.log(&tip, &by_author).unwrap();
    let sum = ctx.client.log_summary(&tip, &by_author).unwrap();
    assert_eq!(sum, full.into());
    assert_eq!(sum.entries[0].message_first_line, "human work");
    assert_eq!(sum.entries[0].files_changed, 1);

    // Provenance and blame decode the new response shapes.
    let pa = ProvenanceArgs {
        rev: None,
        path: Some("a.txt".into()),
        limit: Some(50),
    };
    assert_eq!(history::provenance(&r, &pa).unwrap(), 0);
    let q = last_query("provenance");
    assert!(q.contains("path=a.txt") && q.contains("limit=50"), "{q}");
    let p = ctx.client.provenance(&tip, None, None).unwrap();
    assert_eq!(p.scanned, 3);
    assert!(p.humans.iter().any(|h| h.author == "robot"));
    let lc = LastChangeArgs {
        stale_ok: false,
        path: "a.txt".into(),
        rev: None,
    };
    assert_eq!(history::last_change(&r, &lc).unwrap(), 0);
    let q = last_query("last-change");
    assert!(q.contains("path=a.txt"), "{q}");
    let resp = ctx.client.last_change(&tip, "a.txt").unwrap();
    assert_eq!((resp.path.as_str(), resp.changeset.id), ("a.txt", tip));
    assert!(resp.concurrent.is_empty());
    let blame = BlameArgs {
        stale_ok: false,
        args: vec!["a.txt".into()],
        who: true,
    };
    assert_eq!(history::blame(&r, &blame).unwrap(), 0);
    let b = ctx.client.blame(&agent_cs, "a.txt").unwrap();
    assert_eq!(b.changesets[&agent_cs].agent["agent.model"], "m1");
    let rows = history::blame_lines(&b, true);
    assert!(rows[0].contains("robot m1"), "{}", rows[0]);
}

#[test]
fn search_sends_flags_and_decodes_matches() {
    let mock = Mock::start();
    let (wc_dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    mock.seed(
        None,
        &[
            (
                "src/a.rs",
                "fn main() {}\n// Needle here\n",
                FileKind::Regular,
            ),
            ("docs/b.md", "a needle\nsecond needle\n", FileKind::Regular),
        ],
        &[],
    );
    let ctx = init_wc(&mock, wc_dir.path(), cache.path(), &[]).unwrap();
    let tip = ctx.wc.state.base.unwrap();
    let last_query = || {
        mock.data
            .lock()
            .unwrap()
            .queries
            .iter()
            .rev()
            .find(|(k, _)| k == "search")
            .unwrap()
            .1
            .clone()
    };
    let args = |f: &dyn Fn(&mut SearchArgs)| {
        let mut a = SearchArgs {
            stale_ok: false,
            query: "needle".into(),
            rev: None,
            ignore_case: false,
            regex: false,
            path: None,
            glob: None,
            limit: None,
            after: None,
        };
        f(&mut a);
        a
    };
    let r = ctx.remote();

    // Matches exit 0 and the request carries only what was asked for.
    assert_eq!(search::run(&r, &args(&|_| {})).unwrap(), 0);
    assert_eq!(last_query(), "q=needle");
    let resp = ctx.client.search(&tip, &args(&|_| {}).query()).unwrap();
    assert_eq!(
        search::search_lines(&resp),
        ["docs/b.md:1:a needle", "docs/b.md:2:second needle"]
    );
    assert_eq!(resp.matches[0].ranges[0].start, 2);

    let a = args(&|a| {
        a.ignore_case = true;
        a.regex = true;
        a.path = Some("src".into());
        a.glob = Some("**/*.rs".into());
        a.limit = Some(5);
    });
    assert_eq!(search::run(&r, &a).unwrap(), 0);
    let q = last_query();
    for part in [
        "q=needle",
        "regex=true",
        "i=true",
        "path=src",
        "glob=",
        "limit=5",
    ] {
        assert!(q.contains(part), "{part} in {q}");
    }
    let resp = ctx.client.search(&tip, &a.query()).unwrap();
    assert_eq!(search::search_lines(&resp), ["src/a.rs:2:// Needle here"]);

    // Truncation is reported by the server and survives decoding.
    let one = ctx
        .client
        .search(&tip, &args(&|a| a.limit = Some(1)).query())
        .unwrap();
    assert!(one.truncated && one.matches.len() == 1);

    // No match is exit 1, like grep; an explicit revision works too.
    assert_eq!(
        search::run(&r, &args(&|a| a.query = "absent".into())).unwrap(),
        1
    );
    assert_eq!(
        search::run(&r, &args(&|a| a.rev = Some(tip.to_string()))).unwrap(),
        0
    );
}

mod signing {
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    use ed25519_dalek::{Signature, VerifyingKey};
    use leep_cli::sign::AuthorKey;
    use leep_core::api::SignaturesResponse;
    use leep_core::signature::{parse_public_key, parse_signature_hex, signing_message};

    use super::*;

    fn make_key(dir: &Path) -> (std::path::PathBuf, AuthorKey) {
        let path = dir.join("author.key");
        let key = AuthorKey::generate().unwrap();
        key.save(&path).unwrap();
        (path, key)
    }

    fn assert_valid(req: &leep_core::api::AddSignatureRequest, id: leep_core::ChangesetId) {
        let vk = VerifyingKey::from_bytes(&parse_public_key(&req.public_key).unwrap()).unwrap();
        let sig = Signature::from_bytes(&parse_signature_hex(&req.signature).unwrap());
        vk.verify_strict(&signing_message(&id), &sig)
            .expect("server-side verification of the posted signature");
    }

    #[test]
    fn commit_sign_posts_a_signature_the_server_can_verify() {
        let mock = Mock::start();
        let (wc_dir, cache, keys) = (
            tempfile::tempdir().unwrap(),
            tempfile::tempdir().unwrap(),
            tempfile::tempdir().unwrap(),
        );
        let (keyfile, key) = make_key(keys.path());
        let mut ctx = init_wc(&mock, wc_dir.path(), cache.path(), &[]).unwrap();

        write(&ctx, "a.txt", "one\n");
        let mut args = commit_args("unsigned");
        assert_eq!(commit::run(&mut ctx, &args).unwrap(), 0);
        assert!(mock.data.lock().unwrap().signatures.is_empty());

        write(&ctx, "a.txt", "two\n");
        args = commit_args("signed");
        args.sign = Some(keyfile);
        assert_eq!(commit::run(&mut ctx, &args).unwrap(), 0);
        let id = ctx.wc.state.base.unwrap();
        let d = mock.data.lock().unwrap();
        assert_eq!(d.signatures.len(), 1);
        let (signed_id, req) = &d.signatures[0];
        assert_eq!(*signed_id, id);
        assert_eq!(req.public_key, key.public_key());
        assert_valid(req, id);
    }

    #[cfg(unix)]
    #[test]
    fn unusable_key_fails_before_anything_is_uploaded() {
        let mock = Mock::start();
        let (wc_dir, cache, keys) = (
            tempfile::tempdir().unwrap(),
            tempfile::tempdir().unwrap(),
            tempfile::tempdir().unwrap(),
        );
        let (keyfile, _) = make_key(keys.path());
        std::fs::set_permissions(&keyfile, std::fs::Permissions::from_mode(0o644)).unwrap();
        let mut ctx = init_wc(&mock, wc_dir.path(), cache.path(), &[]).unwrap();
        write(&ctx, "a.txt", "one\n");
        let mut args = commit_args("x");
        args.sign = Some(keyfile);
        let e = commit::run(&mut ctx, &args).unwrap_err();
        assert!(e.to_string().contains("too open"), "{e}");
        let d = mock.data.lock().unwrap();
        assert!(d.puts.is_empty() && d.changesets.is_empty());
        assert!(ctx.wc.state.base.is_none());
    }

    #[test]
    fn land_goes_by_the_error_code_when_the_server_sends_one() {
        let mock = Mock::start();
        {
            let mut d = mock.data.lock().unwrap();
            d.require_signed.insert("main".into());
            d.codes = true;
        }
        let (wc_dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let mut ctx = init_wc(&mock, wc_dir.path(), cache.path(), &[]).unwrap();
        write(&ctx, "a.txt", "one\n");
        commit::run(&mut ctx, &commit_args("unsigned")).unwrap();
        let e = land::run(
            &mut ctx,
            &LandArgs {
                target_ref: None,
                create: false,
                check: false,
            },
        )
        .unwrap_err();
        let msg = e.to_string();
        assert!(!msg.contains("is not signed by a trusted key"), "{msg}");
        assert!(msg.contains("leep commit --sign"), "{msg}");
        assert_eq!(e.server_code(), Some("not_signed"));
        assert_eq!(e.to_json()["error"]["server_code"], "not_signed");
    }

    #[test]
    fn land_onto_a_signature_required_ref_explains_what_to_do() {
        let mock = Mock::start();
        mock.data
            .lock()
            .unwrap()
            .require_signed
            .insert("main".into());
        let (wc_dir, cache, keys) = (
            tempfile::tempdir().unwrap(),
            tempfile::tempdir().unwrap(),
            tempfile::tempdir().unwrap(),
        );
        let (keyfile, _) = make_key(keys.path());
        let mut ctx = init_wc(&mock, wc_dir.path(), cache.path(), &[]).unwrap();

        write(&ctx, "a.txt", "one\n");
        commit::run(&mut ctx, &commit_args("unsigned")).unwrap();
        let e = land::run(
            &mut ctx,
            &LandArgs {
                target_ref: None,
                create: false,
                check: false,
            },
        )
        .unwrap_err();
        // The mock sends no error code, like a server from before codes: the
        // marker text in the message is what names the reason.
        let msg = e.to_string();
        assert!(msg.contains("is not signed by a trusted key"), "{msg}");
        assert!(msg.contains("leep commit --sign"), "{msg}");
        assert_eq!(e.server_code(), None);
        assert_eq!(e.exit_code(), 1);
        assert!(!mock.data.lock().unwrap().refs.contains_key("main"));

        write(&ctx, "a.txt", "two\n");
        let mut args = commit_args("signed");
        args.sign = Some(keyfile);
        commit::run(&mut ctx, &args).unwrap();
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
        assert_eq!(
            mock.data.lock().unwrap().refs["main"],
            ctx.wc.state.base.unwrap()
        );
    }

    #[test]
    fn show_lines_name_signers_and_flag_problems() {
        use leep_core::api::SignatureInfo;
        let info = |n: &str| SignatureInfo {
            key_id: "0123456789abcdef".into(),
            name: n.into(),
            public_key: "ed25519:00".into(),
        };
        let mut r = SignaturesResponse {
            signatures: vec![],
            verified: true,
            via: None,
        };
        assert!(history::signature_lines(&r).is_empty());
        r.signatures = vec![info("alice"), info("bob")];
        assert_eq!(
            history::signature_lines(&r),
            [
                "Signed-by: alice (key 0123456789abcdef)",
                "Signed-by: bob (key 0123456789abcdef)"
            ]
        );
        let via = leep_core::ChangesetId(Hash::of_blob(b"orig"));
        r.via = Some(via);
        r.verified = false;
        let lines = history::signature_lines(&r);
        assert!(lines[2].contains(&via.to_string()), "{lines:?}");
        assert!(lines[3].contains("failed to verify"), "{lines:?}");
    }
}

fn long_text(tag: &str) -> String {
    (0..10).map(|i| format!("{tag} line {i}\n")).collect()
}

fn queries(mock: &Mock, kind: &str) -> Vec<String> {
    mock.data
        .lock()
        .unwrap()
        .queries
        .iter()
        .filter(|(k, _)| k == kind)
        .map(|(_, q)| q.clone())
        .collect()
}

#[test]
fn working_copy_status_and_diff_fold_renames() {
    use leep_cli::commands::diff::{working_diff, DiffArgs};
    use leep_cli::commands::status::{change_lines, renames};

    let mock = Mock::start();
    let (wc_dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut ctx = init_wc(&mock, wc_dir.path(), cache.path(), &[]).unwrap();
    let (a, b) = (long_text("a"), long_text("b"));
    write(&ctx, "a.txt", &a);
    write(&ctx, "b.txt", &b);
    write(&ctx, "keep.txt", "k\n");
    commit::run(&mut ctx, &commit_args("base")).unwrap();

    fs::remove_file(ctx.wc.abs("a.txt")).unwrap();
    fs::remove_file(ctx.wc.abs("b.txt")).unwrap();
    write(&ctx, "dir/a.txt", &format!("{a}extra\n"));
    write(&ctx, "c.txt", &b);
    write(&ctx, "new.txt", "unrelated\n");

    // The raw status is unchanged: renames are a display layer.
    let st = status(&ctx.wc).unwrap();
    assert_eq!(st.entries.len(), 5);
    let found = renames(&ctx, &st);
    let lines = change_lines(&st, &found);
    assert_eq!(
        lines,
        [
            "renamed: b.txt -> c.txt (100%)",
            "renamed: a.txt -> dir/a.txt (96%)",
            "A new.txt"
        ]
    );

    let (text, found) = working_diff(&ctx, DiffArgs::default().threshold()).unwrap();
    assert_eq!(found.len(), 2);
    assert!(
        text.contains(
            "diff --git a/a.txt b/dir/a.txt\nsimilarity index 96%\nrename from a.txt\n\
             rename to dir/a.txt\nindex "
        ),
        "{text}"
    );
    assert!(text.contains("--- a/a.txt\n+++ b/dir/a.txt\n") && text.contains("+extra"));
    assert!(text.contains(
        "diff --git a/b.txt b/c.txt\nsimilarity index 100%\nrename from b.txt\nrename to c.txt\n"
    ));
    assert!(
        !text.contains("--- a/b.txt"),
        "an exact rename has no content diff"
    );
    assert!(text.contains("+unrelated"));

    // With renames off the delete and add are shown in full.
    let off = DiffArgs {
        no_renames: true,
        ..Default::default()
    };
    assert_eq!(off.threshold(), None);
    let (text, found) = working_diff(&ctx, off.threshold()).unwrap();
    assert!(found.is_empty() && !text.contains("rename from"));
    assert!(text.contains("+++ /dev/null") && text.contains("--- /dev/null"));

    // A stricter threshold drops the edited one.
    let strict = DiffArgs {
        find_renames: Some(99),
        ..Default::default()
    };
    let (_, found) = working_diff(&ctx, strict.threshold()).unwrap();
    assert_eq!(found.len(), 1);
}

#[test]
fn diff_between_revisions_sends_rename_params() {
    use leep_cli::commands::diff::{diff_text, revisions_diff};

    let mock = Mock::start();
    let (wc_dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let ctx = init_wc(&mock, wc_dir.path(), cache.path(), &[]).unwrap();
    let a = long_text("a");
    let first = mock.seed(None, &[("a.txt", &a, FileKind::Regular)], &[]);
    let edited = format!("{a}tail\n");
    let second = mock.seed(
        Some(first),
        &[("b.txt", &edited, FileKind::Regular)],
        &["a.txt"],
    );
    let (f, s) = (first.to_string(), second.to_string());
    let r = ctx.remote();

    let resp = revisions_diff(&r, &f, &s, Some(50)).unwrap();
    assert_eq!(resp.renames.len(), 1);
    let text = diff_text(&r, &resp).unwrap();
    assert!(
        text.starts_with("diff --git a/a.txt b/b.txt\nsimilarity index "),
        "{text}"
    );
    assert!(text.contains("+tail"));
    let q = queries(&mock, "diff").pop().unwrap();
    assert!(
        q.contains("renames=true") && q.contains("rename_threshold=50"),
        "{q}"
    );

    let resp = revisions_diff(&r, &f, &s, Some(70)).unwrap();
    assert!(queries(&mock, "diff")
        .pop()
        .unwrap()
        .contains("rename_threshold=70"));
    assert_eq!(resp.renames.len(), 1);

    // --no-renames: the request is the old one and the output the old one.
    let resp = revisions_diff(&r, &f, &s, None).unwrap();
    assert!(resp.renames.is_empty());
    assert!(!queries(&mock, "diff").pop().unwrap().contains("renames"));
    let text = diff_text(&r, &resp).unwrap();
    assert!(!text.contains("rename from") && text.contains("+++ /dev/null"));
}

/// An exact rename and a change of mode only print no content, so the
/// diff downloads none for them; an edited file is downloaded.
#[test]
fn a_diff_downloads_no_content_it_does_not_print() {
    use leep_cli::commands::diff::{diff_text, revisions_diff};

    let mock = Mock::start();
    mock.seed(None, &[("other.txt", "x\n", FileKind::Regular)], &[]);
    let (wc_dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let ctx = init_wc(&mock, wc_dir.path(), cache.path(), &[]).unwrap();
    let a = long_text("moved");
    let first = mock.seed_on(
        "side",
        None,
        &[
            ("a.txt", &a, FileKind::Regular),
            ("run", "echo run\n", FileKind::Regular),
            ("edit.txt", "one\n", FileKind::Regular),
        ],
        &[],
    );
    let second = mock.seed_on(
        "side",
        Some(first),
        &[
            ("b.txt", &a, FileKind::Regular),
            ("run", "echo run\n", FileKind::Executable),
            ("edit.txt", "two\n", FileKind::Regular),
        ],
        &["a.txt"],
    );
    let r = ctx.remote();
    let resp = revisions_diff(&r, &first.to_string(), &second.to_string(), Some(50)).unwrap();
    let blobs = |m: &Mock| {
        m.data
            .lock()
            .unwrap()
            .requests
            .iter()
            .filter(|q| q.contains("/blob"))
            .count()
    };
    let before = blobs(&mock);
    let text = diff_text(&r, &resp).unwrap();
    assert!(
        text.contains("rename from a.txt\nrename to b.txt\n")
            && text.contains("old mode 100644\nnew mode 100755\n")
            && text.contains("+two"),
        "{text}"
    );
    assert_eq!(
        blobs(&mock) - before,
        2,
        "only edit.txt's two sides are downloaded: {text}"
    );
}

#[test]
fn diff_and_log_flags_parse() {
    use clap::Parser;
    use leep_cli::cli::{Cli, Command};

    let diff = |args: &[&str]| {
        let mut v = vec!["leep", "diff"];
        v.extend(args);
        Cli::try_parse_from(v).map(|c| match c.command {
            Command::Diff(d) => d.threshold(),
            _ => unreachable!(),
        })
    };
    assert_eq!(diff(&[]).unwrap(), Some(50));
    assert_eq!(diff(&["--no-renames"]).unwrap(), None);
    assert_eq!(diff(&["-M"]).unwrap(), Some(50));
    assert_eq!(diff(&["-M=70"]).unwrap(), Some(70));
    assert_eq!(diff(&["--find-renames=0"]).unwrap(), Some(0));
    assert_eq!(diff(&["--find-renames", "a", "b"]).unwrap(), Some(50));
    assert!(diff(&["-M=101"]).is_err());
    assert!(diff(&["-M=x"]).is_err());
    assert!(diff(&["--no-renames", "-M"]).is_err());

    let log = |args: &[&str]| {
        let mut v = vec!["leep", "log"];
        v.extend(args);
        Cli::try_parse_from(v)
    };
    assert!(log(&["--follow", "a.rs"]).is_ok());
    assert!(log(&["--follow", "a.rs", "--path", "b"]).is_err());
}

/// `-m SUBJECT -m BODY`, as git users and agent prompts write it: every
/// command with `-m` takes it repeated, and the values become paragraphs.
#[test]
fn repeated_message_flags_become_paragraphs() {
    use clap::Parser;
    use leep_cli::cli::{Cli, Command};
    use leep_cli::commands::paragraphs;
    use leep_cli::commands::review::ReviewCmd;

    let parse = |args: &[&str]| {
        let mut v = vec!["leep"];
        v.extend(args);
        Cli::try_parse_from(v).map(|c| c.command)
    };
    let msg = |c: Command| match c {
        Command::Commit(a) => paragraphs(&a.message),
        Command::Amend(a) => paragraphs(&a.message),
        Command::Merge(a) => paragraphs(&a.message),
        Command::Stash(a) => paragraphs(&a.push.message),
        Command::Review(ReviewCmd::Approve(a) | ReviewCmd::Withdraw(a)) => paragraphs(&a.message),
        Command::Review(ReviewCmd::Reject(a)) => paragraphs(&a.message),
        Command::Review(ReviewCmd::Request(a)) => paragraphs(&a.message),
        c => unreachable!("{c:?}"),
    };
    let two = Some("cli: x\n\nwhy".to_string());
    for argv in [
        &["commit", "-m", "cli: x", "-m", "why"][..],
        &["commit", "--message", "cli: x\n", "--message=why"],
        &["amend", "-m", "cli: x", "-m", "why"],
        &["merge", "main", "-m", "cli: x", "-m", "why"],
        &["stash", "-m", "cli: x", "-m", "why"],
        &["review", "approve", "@", "-m", "cli: x", "-m", "why"],
        &["review", "withdraw", "@", "-m", "cli: x", "-m", "why"],
        &["review", "reject", "@", "-m", "cli: x", "-m", "why"],
        &["review", "request", "@", "-m", "cli: x", "-m", "why"],
    ] {
        assert_eq!(msg(parse(argv).unwrap()), two, "{argv:?}");
    }
    assert_eq!(
        msg(parse(&["commit", "-m", "one"]).unwrap()),
        Some("one".into())
    );
    assert_eq!(msg(parse(&["commit"]).unwrap()), None);
    assert!(
        parse(&["review", "reject", "@"]).is_err(),
        "reject needs -m"
    );

    // The joined message is what the changeset records.
    let mock = Mock::start();
    let (wc_dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut ctx = init_wc(&mock, wc_dir.path(), cache.path(), &[]).unwrap();
    write(&ctx, "a.txt", "a\n");
    let Command::Commit(mut args) =
        parse(&["commit", "-m", "cli: x", "-m", "first line\nsecond line"]).unwrap()
    else {
        unreachable!()
    };
    args.author = Some("tester".into());
    commit::run(&mut ctx, &args).unwrap();
    let d = mock.data.lock().unwrap();
    assert_eq!(
        d.changesets[&ctx.wc.state.base.unwrap()].message,
        "cli: x\n\nfirst line\nsecond line"
    );
}

#[test]
fn log_follow_sends_the_flag_and_decodes_path_at() {
    let mock = Mock::start();
    let (wc_dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let ctx = init_wc(&mock, wc_dir.path(), cache.path(), &[]).unwrap();
    mock.seed(None, &[("a.txt", "1\n", FileKind::Regular)], &[]);
    let r = ctx.remote();
    let id = r.resolve("main").unwrap();
    let args = LogArgs {
        stale_ok: false,
        rev: None,
        path: None,
        follow: Some("a.txt".into()),
        limit: 20,
        author: None,
        agent: false,
        agent_model: None,
        agent_session: None,
        extra: vec![],
        after: None,
        oneline: false,
        verbose: false,
        graph: false,
        lines: None,
    };
    let resp = r.client.log(&id, &args.query().unwrap()).unwrap();
    let q = queries(&mock, "log").pop().unwrap();
    assert!(q.contains("path=a.txt") && q.contains("follow=true"), "{q}");
    assert_eq!(resp.entries[0].path_at.as_ref().unwrap().as_str(), "a.txt");
}

fn branch_args(name: &str, rev: Option<&str>) -> BranchArgs {
    BranchArgs {
        name: Some(name.into()),
        rev: rev.map(Into::into),
        delete: false,
        force_delete: false,
        left: false,
        forget: None,
    }
}

fn delete_args(name: &str, force: bool) -> BranchArgs {
    BranchArgs {
        name: Some(name.into()),
        rev: None,
        delete: !force,
        force_delete: force,
        left: false,
        forget: None,
    }
}

fn switch_args(name: &str, create: bool, rev: Option<&str>) -> SwitchArgs {
    SwitchArgs {
        name: name.into(),
        rev: rev.map(Into::into),
        create,
    }
}

fn tag_args(name: &str, rev: Option<&str>, delete: bool) -> TagArgs {
    TagArgs {
        name: Some(name.into()),
        rev: rev.map(Into::into),
        delete,
    }
}

fn ref_of(mock: &Mock, name: &str) -> Option<leep_core::ChangesetId> {
    mock.data.lock().unwrap().refs.get(name).copied()
}

fn msg(e: leep_cli::error::CliError) -> String {
    assert_eq!(e.exit_code(), 1, "{e}");
    e.to_string()
}

/// The message of a not-found error (exit 4, ADR 0034).
fn missing(e: leep_cli::error::CliError) -> String {
    assert_eq!(e.exit_code(), 4, "{e}");
    e.to_string()
}

#[test]
fn branch_create_switch_land_and_delete() {
    let mock = Mock::start();
    let (wc_dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let base = mock.seed(None, &[("a.txt", "a\n", FileKind::Regular)], &[]);
    let mut ctx = init_wc(&mock, wc_dir.path(), cache.path(), &[]).unwrap();
    assert_eq!(ctx.wc.state.base, Some(base));

    // Create at the base; a second create and bad names are refused.
    assert_eq!(
        branch::branch(&mut ctx, &branch_args("feature", None)).unwrap(),
        0
    );
    assert_eq!(ref_of(&mock, "feature"), Some(base));
    let e = msg(branch::branch(&mut ctx, &branch_args("feature", None)).unwrap_err());
    assert_eq!(
        e,
        format!(
            "branch feature already exists, at {}, where this would have made it",
            &base.to_string()[..12]
        )
    );
    for bad in ["a..b", "x.lock", "with space"] {
        assert!(
            branch::branch(&mut ctx, &branch_args(bad, None)).is_err(),
            "{bad}"
        );
        assert_eq!(ref_of(&mock, bad), None);
    }
    let e = msg(branch::branch(&mut ctx, &branch_args("tags/x", None)).unwrap_err());
    assert!(e.contains("leep tag"), "{e}");
    let e = missing(branch::branch(&mut ctx, &branch_args("x", Some("nope"))).unwrap_err());
    assert!(e.contains("unknown revision"), "{e}");
    assert_eq!(
        branch::branch(
            &mut ctx,
            &BranchArgs {
                name: None,
                ..branch_args("", None)
            }
        )
        .unwrap(),
        0
    );

    // Switching needs an existing branch, and keeps an uncommitted file it
    // does not write.
    write(&ctx, "dirty.txt", "x\n");
    let e = missing(branch::switch(&mut ctx, &switch_args("nope", false, None)).unwrap_err());
    assert!(e.contains("does not exist"), "{e}");
    assert_eq!(ctx.wc.config.target_ref, "main");

    branch::switch(&mut ctx, &switch_args("feature", false, None)).unwrap();
    assert_eq!(ctx.wc.config.target_ref, "feature");
    assert_eq!(fs::read_to_string(ctx.wc.abs("dirty.txt")).unwrap(), "x\n");
    fs::remove_file(ctx.wc.abs("dirty.txt")).unwrap();
    assert_eq!(
        WorkCopy::open(wc_dir.path()).unwrap().config.target_ref,
        "feature",
        "persisted"
    );

    // Commit and land go to the branch; main stays put.
    write(&ctx, "a.txt", "on feature\n");
    commit::run(&mut ctx, &commit_args("work")).unwrap();
    let work = ctx.wc.state.base.unwrap();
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
    assert_eq!(ref_of(&mock, "feature"), Some(work));
    assert_eq!(ref_of(&mock, "main"), Some(base));

    // Merged into the target: `-d` works. The target itself never deletes.
    branch::branch(&mut ctx, &branch_args("old", Some(&base.to_string()))).unwrap();
    assert_eq!(
        branch::branch(&mut ctx, &delete_args("old", false)).unwrap(),
        0
    );
    assert_eq!(ref_of(&mock, "old"), None);
    let e = msg(branch::branch(&mut ctx, &delete_args("feature", true)).unwrap_err());
    assert!(e.contains("target"), "{e}");
    let e = missing(branch::branch(&mut ctx, &delete_args("gone", false)).unwrap_err());
    assert!(e.contains("does not exist"), "{e}");

    // Back on main, `feature` holds unmerged work: `-d` refuses, `-D` deletes.
    branch::switch(&mut ctx, &switch_args("main", false, None)).unwrap();
    assert_eq!(read(&ctx, "a.txt"), "a\n");
    let e = msg(branch::branch(&mut ctx, &delete_args("feature", false)).unwrap_err());
    assert!(e.contains("not fully merged") && e.contains("-D"), "{e}");
    assert_eq!(ref_of(&mock, "feature"), Some(work));
    assert_eq!(
        branch::branch(&mut ctx, &delete_args("feature", true)).unwrap(),
        0
    );
    assert_eq!(ref_of(&mock, "feature"), None);
    let e = msg(branch::branch(&mut ctx, &delete_args("main", true)).unwrap_err());
    assert!(e.contains("target"), "{e}");
}

#[test]
fn switch_to_a_changeset_id_points_at_checkout() {
    let mock = Mock::start();
    let (wc_dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let base = mock.seed(None, &[("a.txt", "a\n", FileKind::Regular)], &[]);
    let feat = mock.seed_on(
        "feature",
        Some(base),
        &[("b.txt", "b\n", FileKind::Regular)],
        &[],
    );
    let mut ctx = init_wc(&mock, wc_dir.path(), cache.path(), &[]).unwrap();

    // The head of a branch: checkout (keeping our target) or that branch.
    let short_feat = feat.to_string()[..12].to_string();
    let e = missing(branch::switch(&mut ctx, &switch_args(&short_feat, false, None)).unwrap_err());
    assert!(e.contains(&format!("leep checkout {feat}")), "{e}");
    assert!(e.contains("keeps the target ref main"), "{e}");
    assert!(e.contains("`leep switch feature`"), "{e}");
    assert!(!e.contains("switch -c"), "{e}");
    assert_eq!(ctx.wc.config.target_ref, "main");
    assert_eq!(ctx.wc.state.base, Some(base));

    // A changeset no branch points at: checkout, or a new branch there.
    write(&ctx, "a.txt", "local\n");
    commit::run(&mut ctx, &commit_args("local")).unwrap();
    let local = ctx.wc.state.base.unwrap();
    let e = missing(
        branch::switch(&mut ctx, &switch_args(&local.to_string(), false, None)).unwrap_err(),
    );
    assert!(e.contains(&format!("leep checkout {local}")), "{e}");
    assert!(e.contains("leep switch -c <name>"), "{e}");

    // The hint comes even with uncommitted changes, which would block a switch.
    write(&ctx, "dirty.txt", "x\n");
    let e = missing(branch::switch(&mut ctx, &switch_args(&short_feat, false, None)).unwrap_err());
    assert!(e.contains("leep checkout"), "{e}");
    fs::remove_file(ctx.wc.abs("dirty.txt")).unwrap();

    // A hex name that is no changeset is still just a missing branch.
    let e = missing(branch::switch(&mut ctx, &switch_args("abcd1234", false, None)).unwrap_err());
    assert!(
        e.contains("create it with `leep switch -c abcd1234`"),
        "{e}"
    );
}

#[test]
fn switch_notes_only_a_base_nothing_reaches() {
    let mock = Mock::start();
    let (wc_dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let base = mock.seed(None, &[("a.txt", "a\n", FileKind::Regular)], &[]);
    let feat = mock.seed_on(
        "feature",
        Some(base),
        &[("b.txt", "b\n", FileKind::Regular)],
        &[],
    );
    let other = mock.seed_on(
        "other",
        Some(base),
        &[("c.txt", "c\n", FileKind::Regular)],
        &[],
    );
    let mut ctx = init_wc(&mock, wc_dir.path(), cache.path(), &[]).unwrap();

    // Leaving the head of the ref we switch away from, or of any branch,
    // loses nothing; neither does leaving an ancestor of the new head.
    assert_eq!(
        branch::left_behind_note(&ctx, feat, base, "main", "feature"),
        None
    );
    assert_eq!(
        branch::left_behind_note(&ctx, other, feat, "feature", "main"),
        None
    );
    assert_eq!(
        branch::left_behind_note(&ctx, base, feat, "feature", "main"),
        None
    );

    // A local commit that was never landed is on no branch.
    write(&ctx, "a.txt", "local\n");
    commit::run(&mut ctx, &commit_args("local")).unwrap();
    let local = ctx.wc.state.base.unwrap();
    let note = branch::left_behind_note(&ctx, local, feat, "feature", "main").unwrap();
    assert!(note.contains("on no branch"), "{note}");
    assert!(note.contains(&format!("leep checkout {local}")), "{note}");

    // Switching between two refs' heads still works.
    branch::switch(&mut ctx, &switch_args("feature", false, None)).unwrap();
    branch::switch(&mut ctx, &switch_args("other", false, None)).unwrap();
    assert_eq!(ctx.wc.state.base, Some(other));

    // Only the local commit was left on no branch, and it is remembered,
    // until it has a branch.
    let left: Vec<_> = ctx.wc.state.left_behind.iter().map(|l| l.id).collect();
    assert_eq!(left, [local]);
    let list = |json: bool| {
        let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_leep"));
        cmd.current_dir(wc_dir.path()).env("LEEP_SERVER", &mock.url);
        if json {
            cmd.arg("--json");
        }
        let out = cmd.args(["branch", "--left"]).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    let text = list(false);
    assert!(text.contains(&format!("leep checkout {local}")), "{text}");
    assert!(text.contains("local"), "{text}");
    assert!(list(true).contains(&local.to_string()));
    branch::branch(&mut ctx, &branch_args("kept", Some(&local.to_string()))).unwrap();
    assert!(!list(false).contains(&local.to_string()));
}

/// A commit left behind is recorded before the server is asked whether
/// anything still reaches it: when the server cannot say, the record stays
/// unsettled, and `leep branch --left` asks again and settles it, dropping
/// one that something reaches.
#[test]
fn a_commit_left_behind_is_recorded_when_the_server_cannot_say() {
    let mock = Mock::start();
    let (wc_dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let base = mock.seed(None, &[("a.txt", "a\n", FileKind::Regular)], &[]);
    let feat = mock.seed_on(
        "feature",
        Some(base),
        &[("b.txt", "b\n", FileKind::Regular)],
        &[],
    );
    let mut ctx = init_wc(&mock, wc_dir.path(), cache.path(), &[]).unwrap();
    write(&ctx, "a.txt", "local\n");
    commit::run(&mut ctx, &commit_args("local")).unwrap();
    let local = ctx.wc.state.base.unwrap();

    // Every question of the switch's look fails: a pause far past what a
    // client waits.
    mock.data
        .lock()
        .unwrap()
        .busy_on
        .push(("/v1/merge-base".into(), 1000, 3600));
    branch::switch(&mut ctx, &switch_args("feature", false, None)).unwrap();
    assert_eq!(ctx.wc.state.base, Some(feat));
    let ctx = Ctx {
        wc: WorkCopy::open(wc_dir.path()).unwrap(),
        ..ctx
    };
    let left: Vec<_> = ctx
        .wc
        .state
        .left_behind
        .iter()
        .map(|l| (l.id, l.target_ref.as_str(), l.unsettled))
        .collect();
    assert_eq!(left, [(local, "main", true)]);

    // One that something reaches, recorded the same way.
    let mut st = ctx.wc.state.clone();
    st.left_behind.push(leep_cli::state::LeftBehind {
        id: base,
        target_ref: "main".into(),
        timestamp: 1,
        held: false,
        unsettled: true,
    });
    let mut wc = WorkCopy::open(wc_dir.path()).unwrap();
    wc.state = st;
    wc.save_state().unwrap();

    mock.data.lock().unwrap().busy_on.clear();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_leep"))
        .current_dir(wc_dir.path())
        .env("LEEP_SERVER", &mock.url)
        .args(["branch", "--left"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.contains(&format!("leep checkout {local}")), "{text}");
    assert!(!text.contains(&base.to_string()), "{text}");
    let left: Vec<_> = WorkCopy::open(wc_dir.path())
        .unwrap()
        .state
        .left_behind
        .iter()
        .map(|l| (l.id, l.unsettled))
        .collect();
    assert_eq!(left, [(local, false)]);
}

/// With the list of commits left behind full, a switch whose old base
/// something reaches leaves the list exactly as it was, order included; one
/// that leaves a commit on no branch drops only the oldest.
#[test]
fn a_full_list_of_commits_left_behind_loses_nothing_to_a_switch() {
    let mock = Mock::start();
    let (wc_dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let base = mock.seed(None, &[("a.txt", "a\n", FileKind::Regular)], &[]);
    let feat = mock.seed_on(
        "feature",
        Some(base),
        &[("b.txt", "b\n", FileKind::Regular)],
        &[],
    );
    let mut ctx = init_wc(&mock, wc_dir.path(), cache.path(), &[]).unwrap();
    let full: Vec<leep_cli::state::LeftBehind> = (0..leep_cli::state::MAX_LEFT_BEHIND)
        .map(|i| leep_cli::state::LeftBehind {
            id: leep_core::ChangesetId(Hash::of_blob(format!("left {i}").as_bytes())),
            target_ref: "main".into(),
            timestamp: 1000 - i as i64,
            held: i % 2 == 0,
            unsettled: false,
        })
        .collect();
    ctx.wc.state.left_behind = full.clone();
    ctx.wc.save_state().unwrap();

    // main's head, which main reaches.
    branch::switch(&mut ctx, &switch_args("feature", false, None)).unwrap();
    assert_eq!(ctx.wc.state.base, Some(feat));
    assert_eq!(ctx.wc.state.left_behind, full);
    let on_disk = WorkCopy::open(wc_dir.path()).unwrap().state.left_behind;
    assert_eq!(on_disk, full);

    // A local commit on no branch: first, and only the oldest goes.
    write(&ctx, "b.txt", "local\n");
    commit::run(&mut ctx, &commit_args("local")).unwrap();
    let local = ctx.wc.state.base.unwrap();
    branch::switch(&mut ctx, &switch_args("main", false, None)).unwrap();
    let left = &ctx.wc.state.left_behind;
    assert_eq!(left.len(), leep_cli::state::MAX_LEFT_BEHIND);
    assert_eq!((left[0].id, left[0].unsettled), (local, false));
    assert_eq!(left[1..], full[..full.len() - 1]);
}

/// A commit made for a ref and left behind by a switch is named when the
/// working copy switches back to that ref, and by `status` there, with a
/// command that brings it back; not once the ref holds it, by history or
/// as a squash with its tree. With nothing left for the target, switch and
/// status ask the server nothing more.
#[test]
fn switching_back_names_a_commit_left_behind_for_the_ref() {
    let mock = Mock::start();
    let (wc_dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let base = mock.seed(None, &[("a.txt", "a\n", FileKind::Regular)], &[]);
    mock.data
        .lock()
        .unwrap()
        .set_ref("topic", Some(base), "create", None);
    init_wc(&mock, wc_dir.path(), cache.path(), &[]).unwrap();
    let run = |args: &[&str]| -> (String, String) {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_leep"))
            .current_dir(wc_dir.path())
            .env("LEEP_SERVER", &mock.url)
            .env("LEEP_AUTHOR", "tester")
            .env("LEEP_NO_VERSION_CHECK", "1")
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
        (
            String::from_utf8(out.stdout).unwrap(),
            String::from_utf8(out.stderr).unwrap(),
        )
    };
    let asked = |args: &[&str]| {
        mock.data.lock().unwrap().requests.clear();
        run(args);
        mock.data.lock().unwrap().requests.clone()
    };
    let json = |args: &[&str]| -> serde_json::Value {
        let mut all = vec!["--json"];
        all.extend_from_slice(args);
        serde_json::from_str(&run(&all).0).unwrap()
    };

    // What a switch to main and a status there ask with nothing left.
    run(&["switch", "topic"]);
    let switch_plain = asked(&["switch", "main"]);
    let status_plain = asked(&["status"]);

    // The steps that lost a merge: a commit on topic, a switch away and
    // back.
    run(&["switch", "topic"]);
    fs::write(wc_dir.path().join("x.txt"), "x\n").unwrap();
    run(&["commit", "-m", "unlanded on topic"]);
    let local: leep_core::ChangesetId =
        json(&["status"])["base"].as_str().unwrap().parse().unwrap();
    let (_, err) = run(&["switch", "main"]);
    assert!(err.contains("on no branch"), "{err}");
    assert!(
        !err.contains("made for"),
        "nothing was left for main: {err}"
    );
    assert_eq!(asked(&["status"]), status_plain);
    let (_, err) = run(&["switch", "topic"]);
    let named = format!(
        "note: {} \"unlanded on topic\", made for topic and left behind",
        &local.to_string()[..12]
    );
    assert!(err.contains(&named), "{err}");
    assert!(err.contains(&format!("`leep merge {local}`")), "{err}");
    let (out, _) = run(&["status"]);
    assert!(out.contains(&named[6..]), "{out}");
    let v = json(&["status"]);
    assert_eq!(v["left_behind"]["id"], local.to_string(), "{v}");
    assert_eq!(v["left_behind"]["more"], 0, "{v}");
    assert_eq!(asked(&["switch", "main"]), switch_plain);

    // Made again under that name after a delete: the create is said first,
    // before any file is written, and the commit left for the ref after
    // the switch; `--json` has both.
    run(&["branch", "-D", "topic"]);
    let (out, err) = run(&["switch", "-c", "topic"]);
    assert!(out.starts_with("Switched to branch topic at "), "{out}");
    let created = err.find("Created branch topic on the server");
    let left = err.find(&named);
    assert!(
        matches!((created, left), (Some(c), Some(l)) if c < l),
        "{err}"
    );
    run(&["switch", "main"]);
    run(&["branch", "-D", "topic"]);
    let v = json(&["switch", "-c", "topic"]);
    assert_eq!(v["created"], true, "{v}");
    assert_eq!(v["left_behind"]["id"], local.to_string(), "{v}");
    run(&["switch", "main"]);

    // Brought back as it says, and landed: the ref holds it.
    run(&["switch", "topic"]);
    let (out, _) = run(&["merge", &local.to_string()]);
    assert!(out.contains("Fast-forwarded"), "{out}");
    mock.data
        .lock()
        .unwrap()
        .set_ref("topic", Some(local), "land", None);
    run(&["switch", "main"]);
    let (_, err) = run(&["switch", "topic"]);
    assert!(!err.contains("made for"), "{err}");
    assert!(json(&["status"]).get("left_behind").is_none());

    // Left behind again, then landed as a squash with its tree.
    fs::write(wc_dir.path().join("y.txt"), "y\n").unwrap();
    run(&["commit", "-m", "second"]);
    run(&["switch", "main"]);
    let (_, err) = run(&["switch", "topic"]);
    assert!(err.contains("\"second\", made for topic"), "{err}");
    run(&["switch", "main"]);
    let squash = mock.seed_on(
        "topic",
        Some(local),
        &[("y.txt", "y\n", FileKind::Regular)],
        &[],
    );
    let (_, err) = run(&["switch", "topic"]);
    assert!(!err.contains("made for"), "{err}");
    assert!(json(&["status"]).get("left_behind").is_none());
    // Found held, both are marked (one by history, one by its tree), and
    // not asked about again.
    let state = || -> serde_json::Value {
        serde_json::from_slice(&fs::read(wc_dir.path().join(".leep/state.json")).unwrap()).unwrap()
    };
    let st = state();
    let held: Vec<_> = st["left_behind"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|l| l["held"] == true)
        .collect();
    assert_eq!(held.len(), 2, "{st}");

    // One left on purpose is forgotten here, and named no more.
    fs::write(wc_dir.path().join("z.txt"), "z\n").unwrap();
    run(&["commit", "-m", "on purpose"]);
    run(&["switch", "main"]);
    let (_, err) = run(&["switch", "topic"]);
    assert!(err.contains("\"on purpose\", made for topic"), "{err}");
    let listed = json(&["branch", "--left"]);
    let id = listed["left"][0]["id"].as_str().unwrap().to_string();
    let (out, _) = run(&["branch", "--left", "--forget", &id[..10]]);
    assert!(out.contains("Forgot"), "{out}");
    assert!(!state().to_string().contains(&id), "dropped from the list");
    run(&["switch", "main"]);
    let (_, err) = run(&["switch", "topic"]);
    assert!(!err.contains("made for"), "{err}");

    // With changes the line says to commit first; while a merge is open,
    // there is no line.
    fs::write(wc_dir.path().join("w.txt"), "w\n").unwrap();
    run(&["commit", "-m", "again"]);
    run(&["switch", "main"]);
    run(&["switch", "topic"]);
    fs::write(wc_dir.path().join("dirty.txt"), "d\n").unwrap();
    let (out, _) = run(&["status"]);
    assert!(out.contains("\"again\", made for topic"), "{out}");
    assert!(out.contains("after committing"), "{out}");
    fs::remove_file(wc_dir.path().join("dirty.txt")).unwrap();
    mock.seed_on(
        "other",
        Some(squash),
        &[("a.txt", "theirs\n", FileKind::Regular)],
        &[],
    );
    fs::write(wc_dir.path().join("a.txt"), "mine\n").unwrap();
    run(&["commit", "-m", "mine"]);
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_leep"))
        .current_dir(wc_dir.path())
        .env("LEEP_SERVER", &mock.url)
        .env("LEEP_NO_VERSION_CHECK", "1")
        .args(["merge", "other"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(5), "{out:?}");
    let (out, _) = run(&["status"]);
    assert!(!out.contains("made for"), "{out}");
    assert!(json(&["status"]).get("left_behind").is_none());
}

/// A left commit that undoes the ref's last change has the tree of the
/// changeset before that change, which the commit holds itself: no squash
/// of it, so switch and status still name it, and it is not marked held.
#[test]
fn a_left_revert_is_named_though_an_older_changeset_has_its_tree() {
    let mock = Mock::start();
    let (wc_dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let t0 = mock.seed(None, &[("a.txt", "a\n", FileKind::Regular)], &[]);
    mock.seed_on(
        "topic",
        Some(t0),
        &[("a.txt", "b\n", FileKind::Regular)],
        &[],
    );
    init_wc(&mock, wc_dir.path(), cache.path(), &[]).unwrap();
    let run = |args: &[&str]| -> (String, String) {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_leep"))
            .current_dir(wc_dir.path())
            .env("LEEP_SERVER", &mock.url)
            .env("LEEP_AUTHOR", "tester")
            .env("LEEP_NO_VERSION_CHECK", "1")
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
        (
            String::from_utf8(out.stdout).unwrap(),
            String::from_utf8(out.stderr).unwrap(),
        )
    };
    run(&["switch", "topic"]);
    fs::write(wc_dir.path().join("a.txt"), "a\n").unwrap();
    run(&["commit", "-m", "undo b"]);
    run(&["switch", "main"]);
    let named = "\"undo b\", made for topic and left behind";
    let (_, err) = run(&["switch", "topic"]);
    assert!(err.contains(named), "{err}");
    let (out, _) = run(&["status"]);
    assert!(out.contains(named), "{out}");
    let left = WorkCopy::open(wc_dir.path()).unwrap().state.left_behind;
    assert_eq!(left.len(), 1, "{left:?}");
    assert!(!left[0].held, "{left:?}");
}

/// The look for a commit left behind takes 1 s at most in all, against a
/// server that accepts and never answers as against one that is down, and
/// then says nothing; a 404 passes an entry over and keeps it.
#[test]
fn a_silent_server_delays_the_left_behind_look_by_a_second_at_most() {
    let mock = Mock::start();
    let (wc_dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let base = mock.seed(None, &[("a.txt", "a\n", FileKind::Regular)], &[]);
    let entries: Vec<_> = (0..5)
        .map(|i| leep_cli::state::LeftBehind {
            id: leep_core::ChangesetId(Hash::of_blob(format!("left {i}").as_bytes())),
            target_ref: "main".into(),
            timestamp: 1,
            held: false,
            unsettled: false,
        })
        .collect();
    // Accepts every connection and never answers.
    let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let silent_url = format!("http://{}", silent.local_addr().unwrap());
    std::thread::spawn(move || {
        let mut kept = Vec::new();
        for c in silent.incoming() {
            kept.push(c);
        }
    });
    let down = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        format!("http://{}", l.local_addr().unwrap())
    };
    // Commits the server answers 404 for are passed over, and kept.
    let mut ctx = init_wc(&mock, wc_dir.path(), cache.path(), &[]).unwrap();
    ctx.wc.state.left_behind = entries.clone();
    ctx.wc.save_state().unwrap();
    assert_eq!(branch::left_for(&ctx, "main", None, None, 3), None);
    let kept = WorkCopy::open(wc_dir.path()).unwrap().state.left_behind;
    assert_eq!(kept, entries);
    let second = std::time::Duration::from_millis(1_800);
    for url in [silent_url, down] {
        let mut quiet = Ctx {
            wc: WorkCopy::open(wc_dir.path()).unwrap(),
            client: leep_cli::client::Client::new(&url),
            cache: Cache::new(cache.path()),
            json: false,
        };
        quiet.wc.state.left_behind = entries.clone();
        let t = std::time::Instant::now();
        assert_eq!(branch::left_for(&quiet, "main", None, None, 3), None);
        assert!(t.elapsed() < second, "{url}: {:?}", t.elapsed());
        let t = std::time::Instant::now();
        assert_eq!(branch::left_for(&quiet, "main", Some(base), None, 3), None);
        assert!(t.elapsed() < second, "{url}: {:?}", t.elapsed());
    }
}

#[test]
fn init_refuses_a_changeset_id_as_its_ref() {
    let mock = Mock::start();
    let (wc_dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let base = mock.seed(None, &[("a.txt", "a\n", FileKind::Regular)], &[]);
    for rev in [base.to_string(), base.to_string()[..12].to_string()] {
        let args = InitArgs {
            profile: None,
            target_ref: rev.clone(),
            prefixes: vec![],
            dir: Some(wc_dir.path().to_path_buf()),
        };
        let e = init::run(
            &args,
            &mock.url,
            None,
            false,
            Cache::new(cache.path()),
            false,
        )
        .map(|_| ())
        .unwrap_err();
        let e = msg(e);
        assert!(e.contains("is a changeset, not a ref"), "{e}");
        assert!(e.contains(&format!("leep checkout {base}")), "{e}");
        assert!(!wc_dir.path().join(".leep").exists(), "nothing made");
    }

    // A new ref with a hex name that is no changeset is still fine.
    let args = InitArgs {
        profile: None,
        target_ref: "abcd1234".into(),
        prefixes: vec![],
        dir: Some(wc_dir.path().to_path_buf()),
    };
    let (ctx, code) = init::run(
        &args,
        &mock.url,
        None,
        false,
        Cache::new(cache.path()),
        false,
    )
    .unwrap();
    assert_eq!((code, ctx.wc.state.base), (0, None));
}

#[test]
fn switch_create_starts_at_the_base_or_a_given_rev() {
    let mock = Mock::start();
    let (wc_dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let first = mock.seed(None, &[("a.txt", "1\n", FileKind::Regular)], &[]);
    let mut ctx = init_wc(&mock, wc_dir.path(), cache.path(), &[]).unwrap();
    write(&ctx, "a.txt", "2\n");
    commit::run(&mut ctx, &commit_args("two")).unwrap();
    let second = ctx.wc.state.base.unwrap();

    // Default: at the current base, even though it is not landed anywhere.
    branch::switch(&mut ctx, &switch_args("topic", true, None)).unwrap();
    assert_eq!(ref_of(&mock, "topic"), Some(second));
    assert_eq!(ctx.wc.config.target_ref, "topic");
    assert_eq!(read(&ctx, "a.txt"), "2\n");

    // An explicit rev, here the head of main.
    branch::switch(&mut ctx, &switch_args("old", true, Some("main"))).unwrap();
    assert_eq!(ref_of(&mock, "old"), Some(first));
    assert_eq!(ctx.wc.state.base, Some(first));
    assert_eq!(read(&ctx, "a.txt"), "1\n");

    // Creating an existing branch fails before anything changes.
    let e = msg(branch::switch(&mut ctx, &switch_args("topic", true, None)).unwrap_err());
    assert_eq!(
        e,
        format!(
            "branch topic already exists, at {}; `leep switch topic` goes there",
            &second.to_string()[..12]
        )
    );
    // Where this run would have made it, as a run cut off after making it
    // leaves it: that is said too.
    let e = msg(branch::switch(&mut ctx, &switch_args("old", true, None)).unwrap_err());
    assert_eq!(
        e,
        format!(
            "branch old already exists, at {}, where this would have made it; \
             `leep switch old` goes there",
            &first.to_string()[..12]
        )
    );
    assert_eq!(ctx.wc.config.target_ref, "old");

    // With an uncommitted change that switch would overwrite, the switch
    // it names refuses and says why and how to go on.
    write(&ctx, "a.txt", "mine\n");
    let e = branch::switch(&mut ctx, &switch_args("topic", false, None)).unwrap_err();
    let hint = e.hint().unwrap_or_default().to_string();
    let e = msg(e);
    assert_eq!(
        e,
        "a.txt has uncommitted changes that this switch would overwrite; nothing was written"
    );
    assert!(hint.contains("`leep stash`"), "{hint}");
    assert_eq!(read(&ctx, "a.txt"), "mine\n");
    assert_eq!(ctx.wc.config.target_ref, "old");
}

#[test]
fn tags_are_created_listed_resolved_and_deleted() {
    let mock = Mock::start();
    let (wc_dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let first = mock.seed(None, &[("a.txt", "1\n", FileKind::Regular)], &[]);
    let mut ctx = init_wc(&mock, wc_dir.path(), cache.path(), &[]).unwrap();

    // The CLI adds the namespace; the default is the base.
    assert_eq!(branch::tag(&ctx, &tag_args("v1", None, false)).unwrap(), 0);
    assert_eq!(ref_of(&mock, "tags/v1"), Some(first));
    assert_eq!(ref_of(&mock, "v1"), None);
    // Made again where it stands: nothing to do, and no advice to delete it.
    let e = branch::tag(&ctx, &tag_args("v1", None, false)).unwrap_err();
    assert_eq!(e.exit_code(), 6, "{e}");
    let e = e.to_string();
    assert!(
        e.contains("already stands at") && !e.contains("tag -d"),
        "{e}"
    );
    assert!(branch::tag(&ctx, &tag_args("bad..name", None, false)).is_err());
    assert_eq!(
        branch::tag(
            &ctx,
            &TagArgs {
                name: None,
                rev: None,
                delete: false
            }
        )
        .unwrap(),
        0
    );

    // Tags show up under their full ref in `refs` but not as branches, and
    // resolve wherever a REV is accepted.
    write(&ctx, "a.txt", "2\n");
    commit::run(&mut ctx, &commit_args("two")).unwrap();
    assert_eq!(ctx.remote().resolve("tags/v1").unwrap(), first);
    branch::tag(&ctx, &tag_args("v2", Some("@"), false)).unwrap();
    assert_eq!(ref_of(&mock, "tags/v2"), ctx.wc.state.base);
    checkout(
        &mut ctx,
        &CheckoutArgs {
            rev: "tags/v1".into(),
            prefixes: vec![],
            add_prefixes: vec![],
            profile: None,
            full: false,
            force: false,
        },
    )
    .unwrap();
    assert_eq!(ctx.wc.state.base, Some(first));
    assert_eq!(read(&ctx, "a.txt"), "1\n");

    // Delete, then it can be created again somewhere else.
    assert_eq!(branch::tag(&ctx, &tag_args("v1", None, true)).unwrap(), 0);
    assert_eq!(ref_of(&mock, "tags/v1"), None);
    let e = missing(branch::tag(&ctx, &tag_args("v1", None, true)).unwrap_err());
    assert!(e.contains("does not exist"), "{e}");
    branch::tag(&ctx, &tag_args("v1", Some("tags/v2"), false)).unwrap();
    assert_eq!(ref_of(&mock, "tags/v1"), ref_of(&mock, "tags/v2"));

    // A tag is not a branch.
    let e = msg(branch::branch(&mut ctx, &delete_args("tags/v1", true)).unwrap_err());
    assert!(e.contains("leep tag -d v1"), "{e}");
    let e = msg(branch::switch(&mut ctx, &switch_args("tags/v1", false, None)).unwrap_err());
    assert!(e.contains("is a tag"), "{e}");
}

#[test]
fn branch_and_tag_need_a_base_or_a_rev() {
    let mock = Mock::start();
    let (wc_dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut ctx = init_wc(&mock, wc_dir.path(), cache.path(), &[]).unwrap();
    assert!(ctx.wc.state.base.is_none());
    let e = msg(branch::branch(&mut ctx, &branch_args("x", None)).unwrap_err());
    assert!(e.contains("no base"), "{e}");
    let e = msg(branch::tag(&ctx, &tag_args("x", None, false)).unwrap_err());
    assert!(e.contains("no base"), "{e}");
    assert!(mock.data.lock().unwrap().refs.is_empty());
}

/// A server lost after `init` read the head, before it listed the files:
/// nothing is written, and no `.leep` is left to refuse the retry.
#[test]
fn an_init_cut_off_before_its_checkout_can_be_retried() {
    let mock = Mock::start();
    let (wc_dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    mock.seed(None, &[("a.txt", "a\n", FileKind::Regular)], &[]);
    mock.data.lock().unwrap().fail_files = true;
    assert!(init_wc(&mock, wc_dir.path(), cache.path(), &[]).is_err());
    assert!(
        !wc_dir.path().join(".leep").exists(),
        "a failed init must not leave a working copy behind"
    );
    mock.data.lock().unwrap().fail_files = false;
    let ctx = init_wc(&mock, wc_dir.path(), cache.path(), &[]).unwrap();
    assert_eq!(fs::read_to_string(ctx.wc.abs("a.txt")).unwrap(), "a\n");
}

#[test]
fn a_failed_init_leaves_no_working_copy_and_can_be_retried() {
    let mock = Mock::start();
    let (wc_dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let first = mock.seed(
        None,
        &[
            ("a.txt", "a\n", FileKind::Regular),
            ("keep.txt", "k\n", FileKind::Regular),
            ("z.txt", "z\n", FileKind::Regular),
        ],
        &[],
    );
    // Already in the directory before init, with the content the ref has.
    fs::write(wc_dir.path().join("keep.txt"), "k\n").unwrap();
    // The checkout fails part way: the last blob comes back with the wrong
    // bytes, after a.txt has been written.
    let bad = Hash::of_blob(b"z\n");
    mock.data.lock().unwrap().corrupt.insert(bad);
    assert!(init_wc(&mock, wc_dir.path(), cache.path(), &[]).is_err());
    assert!(
        !wc_dir.path().join(".leep").exists(),
        "a failed init must not leave a working copy behind"
    );
    assert!(
        !wc_dir.path().join("a.txt").exists(),
        "files the failed init wrote are removed"
    );
    assert_eq!(
        fs::read_to_string(wc_dir.path().join("keep.txt")).unwrap(),
        "k\n",
        "a file that was there before init is left alone"
    );

    // Meanwhile the ref moves, changing a file the failed attempt had
    // written; the retry must still succeed.
    mock.seed(Some(first), &[("a.txt", "a2\n", FileKind::Regular)], &[]);
    mock.data.lock().unwrap().corrupt.remove(&bad);
    let ctx = init_wc(&mock, wc_dir.path(), cache.path(), &[]).unwrap();
    assert_eq!(fs::read_to_string(ctx.wc.abs("a.txt")).unwrap(), "a2\n");
    assert_eq!(fs::read_to_string(ctx.wc.abs("z.txt")).unwrap(), "z\n");
    assert!(status(&ctx.wc).unwrap().is_clean());
}

#[test]
fn log_and_search_follow_page_cursors() {
    let mock = Mock::start();
    let mut tip = mock.seed(None, &[("a.txt", "needle 0\n", FileKind::Regular)], &[]);
    for i in 1..10 {
        let body = format!("needle {i}\nneedle again\n");
        tip = mock.seed(
            Some(tip),
            &[(&format!("f{i}.txt"), &body, FileKind::Regular)],
            &[],
        );
    }
    mock.data.lock().unwrap().page_cap = Some(3);
    let (wc_dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let ctx = init_wc(&mock, wc_dir.path(), cache.path(), &[]).unwrap();
    let r = ctx.remote();

    let q = leep_cli::client::LogQuery::default();
    let all = r.client.log_all(&tip, &q, 8).unwrap();
    assert_eq!(all.entries.len(), 8);
    assert!(all.next.is_some(), "two changesets are left");
    let sent = queries(&mock, "log");
    assert_eq!(sent.len(), 3, "{sent:?}");
    assert!(
        !sent[0].contains("after=") && sent[1].contains("after=3"),
        "{sent:?}"
    );
    // Resuming from the returned cursor reaches the root.
    let rest = r
        .client
        .log_all(
            &tip,
            &leep_cli::client::LogQuery {
                after: all.next.clone(),
                ..Default::default()
            },
            100,
        )
        .unwrap();
    assert_eq!(rest.entries.len(), 2);
    assert!(rest.next.is_none());
    let mut ids: Vec<_> = all.entries.iter().map(|e| e.id).collect();
    ids.extend(rest.entries.iter().map(|e| e.id));
    let whole = r.client.log(&tip, &Default::default()).unwrap();
    assert_eq!(whole.entries.len(), 3, "one request is one capped page");
    assert_eq!(
        ids[..3],
        whole.entries.iter().map(|e| e.id).collect::<Vec<_>>()[..]
    );

    let sq = leep_cli::client::SearchQuery {
        query: "needle".into(),
        ..Default::default()
    };
    let found = r.client.search_all(&tip, &sq, 1000).unwrap();
    assert_eq!(found.matches.len(), 19);
    assert!(!found.truncated && found.next.is_none());
    assert!(queries(&mock, "search").len() >= 7);
}

/// `files` and `diff` fetch every page of a server that caps them, so
/// checkout and diff see the whole list while each request stays bounded.
#[test]
fn files_and_diff_follow_page_cursors() {
    let mock = Mock::start();
    let names: Vec<String> = (0..7).map(|i| format!("d{}/f{i}.txt", i % 3)).collect();
    let seed: Vec<(&str, &str, FileKind)> = names
        .iter()
        .map(|n| (n.as_str(), n.as_str(), FileKind::Regular))
        .collect();
    let base = mock.seed(None, &seed, &[]);
    // A rename (same bytes) and an edit, so pages carry renames too.
    let tip = mock.seed(
        Some(base),
        &[
            ("moved.txt", "d0/f0.txt", FileKind::Regular),
            ("d1/f1.txt", "edited", FileKind::Regular),
            ("new.txt", "new", FileKind::Regular),
        ],
        &["d0/f0.txt", "d2/f2.txt"],
    );
    let c = leep_cli::client::Client::new(&mock.url);
    let whole_files = c.files(&tip, "").unwrap();
    let whole_diff = c.diff_renames(Some(&base), &tip, None, None).unwrap();
    assert_eq!(whole_files.files.len(), 7);
    assert_eq!(whole_diff.entries.len(), 5);
    assert_eq!(whole_diff.renames.len(), 1);
    assert!(queries(&mock, "files")[0].contains("limit=10000"));

    mock.data.lock().unwrap().page_cap = Some(2);
    mock.data.lock().unwrap().queries.clear();
    assert_eq!(c.files(&tip, "").unwrap(), whole_files);
    let sent = queries(&mock, "files");
    assert_eq!(sent.len(), 4, "{sent:?}");
    assert!(!sent[0].contains("after=") && sent[1].contains("after=2"));
    // Renames are one request without `limit`: the server pairs the whole
    // diff for every page, so paging would repeat that work.
    assert_eq!(
        c.diff_renames(Some(&base), &tip, None, None).unwrap(),
        whole_diff
    );
    let sent = queries(&mock, "diff");
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert!(!sent[0].contains("limit=") && sent[0].contains("renames=true"));
    let plain = c.diff(Some(&base), &tip, None).unwrap();
    assert_eq!(plain.entries, whole_diff.entries);
    assert!(plain.renames.is_empty());
    assert_eq!(queries(&mock, "diff").len(), 4);
    let paged = c
        .diff_page(Some(&base), &tip, None, Some(None), Some(2), None)
        .unwrap();
    assert_eq!(paged.entries[..], whole_diff.entries[..2]);
    assert!(paged.next.is_some());
    let one = c.files_page(&tip, "", Some(2), None).unwrap();
    assert_eq!(one.files[..], whole_files.files[..2]);
    assert!(one.next.is_some());

    // A checkout lists the tree through the same pages.
    let (wc_dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let ctx = init_wc(&mock, wc_dir.path(), cache.path(), &[]).unwrap();
    for f in &whole_files.files {
        assert!(ctx.wc.abs(f.path.as_str()).is_file(), "{}", f.path);
    }
}

/// A page that would end at a path too long for a cursor is refused with
/// `cursor_unrepresentable`; `files` and `diff` then ask once without
/// `limit` and use that whole answer, so long paths never break a checkout.
#[test]
fn files_and_diff_refetch_whole_when_a_cursor_cannot_hold_the_path() {
    let mock = Mock::start();
    let names: Vec<String> = (0..5).map(|i| format!("f{i}.txt")).collect();
    let seed: Vec<(&str, &str, FileKind)> = names
        .iter()
        .map(|n| (n.as_str(), n.as_str(), FileKind::Regular))
        .collect();
    let tip = mock.seed(None, &seed, &[]);
    let c = leep_cli::client::Client::new(&mock.url);
    let whole_files = c.files(&tip, "").unwrap();
    let whole_diff = c.diff(None, &tip, None).unwrap();
    assert_eq!(whole_files.files.len(), 5);
    assert_eq!(whole_diff.entries.len(), 5);
    {
        let mut d = mock.data.lock().unwrap();
        d.page_cap = Some(2);
        d.long_path_cursor = true;
        d.queries.clear();
    }
    for list in ["files", "diff"] {
        if list == "files" {
            assert_eq!(c.files(&tip, "").unwrap(), whole_files);
        } else {
            assert_eq!(c.diff(None, &tip, None).unwrap(), whole_diff);
        }
        // First page, the refused second page, then one whole request.
        let sent = queries(&mock, list);
        assert_eq!(sent.len(), 3, "{list}: {sent:?}");
        assert!(sent[0].contains("limit=10000") && !sent[0].contains("after="));
        assert!(sent[1].contains("limit=10000") && sent[1].contains("after=2"));
        assert!(!sent[2].contains("limit=") && !sent[2].contains("after="));
    }
    // One page past the long path surfaces the code to its caller.
    let e = c
        .files_page(&tip, "", Some(2), Some("2"))
        .expect_err("the mock refuses later pages");
    assert_eq!(e.server_code(), Some("cursor_unrepresentable"));
}

#[test]
fn reflog_follows_cursors_and_falls_back_to_seq() {
    let mock = Mock::start();
    let mut tip = mock.seed(None, &[("a.txt", "0\n", FileKind::Regular)], &[]);
    for i in 1..6 {
        tip = mock.seed(
            Some(tip),
            &[("a.txt", &format!("{i}\n"), FileKind::Regular)],
            &[],
        );
        mock.data
            .lock()
            .unwrap()
            .set_ref("main", Some(tip), "cas", None);
    }
    let r = |cap| {
        mock.data.lock().unwrap().page_cap = cap;
        let c = leep_cli::client::Client::new(&mock.url);
        let mut entries = Vec::new();
        let mut after: Option<String> = None;
        loop {
            let page = c.ref_log_page(None, None, after.as_deref(), 50).unwrap();
            entries.extend(page.entries);
            match page.next {
                Some(n) => after = Some(n),
                None => break,
            }
        }
        entries
    };
    let all = r(None);
    assert_eq!(all.len(), 5);
    assert_eq!(r(Some(2)), all);
}

/// Files of changeset `id` on the mock, as path -> (content, kind).
fn tree_of(
    mock: &Mock,
    id: leep_core::ChangesetId,
) -> std::collections::BTreeMap<String, (Hash, FileKind)> {
    mock.data.lock().unwrap().files[&id]
        .iter()
        .map(|(p, f)| (p.clone(), (f.content, f.kind)))
        .collect()
}

fn five_file_move(mock: &Mock) -> (leep_core::ChangesetId, leep_core::ChangesetId) {
    let r = FileKind::Regular;
    let from = mock.seed(
        None,
        &[
            ("a.txt", "a1\n", r),
            ("b.txt", "b1\n", r),
            ("c.txt", "c1\n", r),
            ("d.txt", "d1\n", r),
            ("old.txt", "old\n", r),
        ],
        &[],
    );
    let to = mock.seed(
        Some(from),
        &[
            ("a.txt", "a2\n", r),
            ("b.txt", "b2\n", r),
            ("c.txt", "c2\n", r),
            ("d.txt", "d2\n", r),
        ],
        &["old.txt"],
    );
    (from, to)
}

/// Only a blob's own failure (no such blob, content that does not match
/// its hash) names the file it is the content of; a token that may not
/// read it, or a cache that cannot be written, names neither blob nor file.
#[test]
fn only_a_blobs_own_failure_names_its_file() {
    for case in ["404", "mismatch", "403", "gateway 404", "cache"] {
        let mock = Mock::start();
        let (wc_dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (from, to) = five_file_move(&mock);
        mock.data.lock().unwrap().refs.insert("main".into(), from);
        let mut ctx = init_wc(&mock, wc_dir.path(), cache.path(), &[]).unwrap();
        let c2 = Hash::of_blob(b"c2\n");
        match case {
            "404" => {
                mock.data.lock().unwrap().blobs.remove(&c2);
            }
            "mismatch" => {
                mock.data.lock().unwrap().corrupt.insert(c2);
            }
            "403" => {
                mock.data.lock().unwrap().forbid_blobs.insert(c2);
            }
            // A proxy's own JSON 404, not leep-server's: no blob is blamed.
            "gateway 404" => {
                mock.data.lock().unwrap().gateway = Some(common::Gateway::BlobsPage(
                    common::GatewayPage::json(404, r#"{"error":"no route"}"#),
                ));
            }
            _ => {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    // The blob's shard and the cache above it, so the write
                    // fails whether or not the shard was there already.
                    let shard = cache.path().join(&c2.to_hex()[..2]);
                    fs::create_dir_all(&shard).unwrap();
                    for d in [shard.as_path(), cache.path()] {
                        fs::set_permissions(d, fs::Permissions::from_mode(0o555)).unwrap();
                    }
                    // Root writes anyway: nothing to test.
                    if fs::write(shard.join("probe"), "x").is_ok() {
                        continue;
                    }
                }
                #[cfg(not(unix))]
                continue;
            }
        }
        let args = CheckoutArgs {
            rev: to.to_string(),
            prefixes: vec![],
            add_prefixes: vec![],
            profile: None,
            full: false,
            force: false,
        };
        let e = checkout(&mut ctx, &args).unwrap_err();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let shard = cache.path().join(&c2.to_hex()[..2]);
            for d in [cache.path(), shard.as_path()] {
                let _ = fs::set_permissions(d, fs::Permissions::from_mode(0o755));
            }
        }
        let j = e.to_json();
        match case {
            "404" | "mismatch" => {
                assert_eq!(e.failed_blob(), Some(c2), "{case}: {e}");
                assert_eq!(j["error"]["path"], "c.txt", "{case}: {j}");
                assert!(e.message().contains("the content of c.txt"), "{case}: {e}");
            }
            _ => {
                assert_eq!(e.failed_blob(), None, "{case}: {e}");
                assert!(j["error"]["blob"].is_null(), "{case}: {j}");
                assert!(j["error"]["path"].is_null(), "{case}: {j}");
                assert!(!e.message().contains("the content of"), "{case}: {e}");
            }
        }
    }
}

#[test]
fn a_checkout_whose_third_blob_fails_moves_nothing() {
    let mock = Mock::start();
    let (wc_dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (from, to) = five_file_move(&mock);
    mock.data.lock().unwrap().refs.insert("main".into(), from);
    let mut ctx = init_wc(&mock, wc_dir.path(), cache.path(), &[]).unwrap();
    assert_eq!(ctx.wc.state.base, Some(from));

    // Files are written in path order, so c.txt is the third blob fetched.
    mock.data
        .lock()
        .unwrap()
        .fail_blobs
        .insert(Hash::of_blob(b"c2\n"));
    let args = CheckoutArgs {
        rev: to.to_string(),
        prefixes: vec![],
        add_prefixes: vec![],
        profile: None,
        full: false,
        force: false,
    };
    assert!(checkout(&mut ctx, &args).is_err());
    // A 500 is tried again (four tries in all) before the checkout fails.
    let c2 = Hash::of_blob(b"c2\n");
    let tries = mock
        .data
        .lock()
        .unwrap()
        .blob_gets
        .iter()
        .filter(|h| **h == c2)
        .count();
    assert_eq!(tries, 4);

    // Nothing moved: the disk, the state and the base all still say `from`.
    let reopened = WorkCopy::open(wc_dir.path()).unwrap();
    assert_eq!(reopened.state.base, Some(from));
    assert!(status(&ctx.wc).unwrap().is_clean());
    assert_eq!(read(&ctx, "a.txt"), "a1\n");
    assert_eq!(read(&ctx, "b.txt"), "b1\n");
    assert_eq!(read(&ctx, "old.txt"), "old\n");

    // A commit now records exactly what is on disk: `from` plus the edit.
    write(&ctx, "d.txt", "edited\n");
    commit::run(&mut ctx, &commit_args("edit after failed checkout")).unwrap();
    let mut want = tree_of(&mock, from);
    want.insert(
        "d.txt".into(),
        (Hash::of_blob(b"edited\n"), FileKind::Regular),
    );
    assert_eq!(tree_of(&mock, ctx.wc.state.base.unwrap()), want);

    // Once the server recovers, the checkout goes through, and a commit on
    // top is the target plus the edit.
    mock.data.lock().unwrap().fail_blobs.clear();
    let force = CheckoutArgs {
        force: true,
        ..args
    };
    checkout(&mut ctx, &force).unwrap();
    assert_eq!(ctx.wc.state.base, Some(to));
    assert!(!ctx.wc.abs("old.txt").exists());
    write(&ctx, "a.txt", "mine\n");
    commit::run(&mut ctx, &commit_args("edit on target")).unwrap();
    let mut want = tree_of(&mock, to);
    want.insert(
        "a.txt".into(),
        (Hash::of_blob(b"mine\n"), FileKind::Regular),
    );
    assert_eq!(tree_of(&mock, ctx.wc.state.base.unwrap()), want);
}

#[test]
fn a_checkout_retries_a_blob_that_fails_once() {
    let mock = Mock::start();
    let (wc_dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (from, to) = five_file_move(&mock);
    mock.data.lock().unwrap().refs.insert("main".into(), from);
    let mut ctx = init_wc(&mock, wc_dir.path(), cache.path(), &[]).unwrap();

    let c2 = Hash::of_blob(b"c2\n");
    mock.data.lock().unwrap().flaky_blobs.insert(c2, 1);
    let args = CheckoutArgs {
        rev: to.to_string(),
        prefixes: vec![],
        add_prefixes: vec![],
        profile: None,
        full: false,
        force: false,
    };
    checkout(&mut ctx, &args).unwrap();

    assert_eq!(ctx.wc.state.base, Some(to));
    assert_eq!(read(&ctx, "c.txt"), "c2\n");
    assert!(!ctx.wc.abs("old.txt").exists());
    assert!(status(&ctx.wc).unwrap().is_clean());
    let d = mock.data.lock().unwrap();
    assert_eq!(d.blob_gets.iter().filter(|h| **h == c2).count(), 2);
}

#[test]
fn a_checkout_does_not_retry_a_missing_blob() {
    let mock = Mock::start();
    let (wc_dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (from, to) = five_file_move(&mock);
    mock.data.lock().unwrap().refs.insert("main".into(), from);
    let mut ctx = init_wc(&mock, wc_dir.path(), cache.path(), &[]).unwrap();

    // A 404 stays a 404: asked once, and the checkout fails moving nothing.
    let c2 = Hash::of_blob(b"c2\n");
    mock.data.lock().unwrap().blobs.remove(&c2);
    let args = CheckoutArgs {
        rev: to.to_string(),
        prefixes: vec![],
        add_prefixes: vec![],
        profile: None,
        full: false,
        force: false,
    };
    let err = checkout(&mut ctx, &args).err().unwrap();
    assert_eq!(err.kind(), leep_cli::error::ErrorKind::NotFound);
    assert_eq!(ctx.wc.state.base, Some(from));
    assert_eq!(read(&ctx, "a.txt"), "a1\n");
    assert!(status(&ctx.wc).unwrap().is_clean());
    let d = mock.data.lock().unwrap();
    assert_eq!(d.blob_gets.iter().filter(|h| **h == c2).count(), 1);
}

#[test]
fn a_failed_checkout_stops_retrying_other_blobs() {
    let mock = Mock::start();
    let (wc_dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (from, to) = five_file_move(&mock);
    mock.data.lock().unwrap().refs.insert("main".into(), from);
    let mut ctx = init_wc(&mock, wc_dir.path(), cache.path(), &[]).unwrap();

    // b2 fails with a 500 every time (worth retrying); d2, later in the
    // order, is gone for good. Once d2 fails, b2 stops retrying, and the
    // checkout reports d2's 404, not b2's last transient error.
    let (b2, d2) = (Hash::of_blob(b"b2\n"), Hash::of_blob(b"d2\n"));
    {
        let mut d = mock.data.lock().unwrap();
        d.fail_blobs.insert(b2);
        d.blobs.remove(&d2);
    }
    let args = CheckoutArgs {
        rev: to.to_string(),
        prefixes: vec![],
        add_prefixes: vec![],
        profile: None,
        full: false,
        force: false,
    };
    let started = std::time::Instant::now();
    let err = checkout(&mut ctx, &args).err().unwrap();
    assert_eq!(err.kind(), leep_cli::error::ErrorKind::NotFound, "{err}");
    // Four tries of b2 would pause 0.25 + 0.5 + 1 s at least.
    assert!(started.elapsed() < std::time::Duration::from_millis(1500));
    let d = mock.data.lock().unwrap();
    let b2_tries = d.blob_gets.iter().filter(|h| **h == b2).count();
    assert!(b2_tries < 4, "b2 tried {b2_tries} times");
    assert_eq!(ctx.wc.state.base, Some(from));
}

#[test]
fn a_checkout_downloads_missing_blobs_in_parallel() {
    let mock = Mock::start();
    let (wc_dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let bodies: Vec<(String, String)> = (0..40)
        .map(|i| (format!("f{i:02}.txt"), format!("file {i}\n")))
        .collect();
    let files: Vec<(&str, &str, FileKind)> = bodies
        .iter()
        .map(|(p, b)| (p.as_str(), b.as_str(), FileKind::Regular))
        .collect();
    let head = mock.seed(None, &files, &[]);
    {
        let mut d = mock.data.lock().unwrap();
        d.refs.insert("main".into(), head);
        d.blob_delay = Some(std::time::Duration::from_millis(50));
    }
    let ctx = init_wc(&mock, wc_dir.path(), cache.path(), &[]).unwrap();
    assert_eq!(ctx.wc.state.base, Some(head));
    for (p, b) in &bodies {
        assert_eq!(read(&ctx, p), *b);
    }
    let d = mock.data.lock().unwrap();
    assert!(
        (2..=32).contains(&d.max_blob_gets_in_flight),
        "downloads in flight at once: {}",
        d.max_blob_gets_in_flight
    );
}

#[test]
fn an_interrupted_checkout_blocks_commit_until_rerun() {
    let mock = Mock::start();
    let (wc_dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (from, to) = five_file_move(&mock);
    mock.data.lock().unwrap().refs.insert("main".into(), from);
    let mut ctx = init_wc(&mock, wc_dir.path(), cache.path(), &[]).unwrap();

    // What a checkout killed after two writes and the deletion leaves: the
    // marker saved before the first write, and nothing after it.
    ctx.wc.state.materializing = Some(to);
    ctx.wc.save_state().unwrap();
    write(&ctx, "a.txt", "a2\n");
    write(&ctx, "b.txt", "b2\n");
    fs::remove_file(ctx.wc.abs("old.txt")).unwrap();
    let mut ctx = Ctx {
        wc: WorkCopy::open(wc_dir.path()).unwrap(),
        ..ctx
    };
    let interrupted = |e: leep_cli::error::CliError| {
        let m = e.to_string();
        assert!(
            m.contains("interrupted") && m.contains(&format!("leep checkout {to}")),
            "{m}"
        );
    };

    // Status lists the changes, with the refusal as a note above them.
    leep_cli::commands::status::run(&ctx).unwrap();
    interrupted(ctx.refuse_interrupted().unwrap_err());
    write(&ctx, "d.txt", "edited\n");
    interrupted(commit::run(&mut ctx, &commit_args("would revert upstream")).unwrap_err());
    // A sync finishes the checkout first, and stops before writing over
    // the file edited since.
    let m = sync(&mut ctx, &SyncArgs::default())
        .unwrap_err()
        .to_string();
    assert!(
        m.contains("d.txt has local changes that finishing the interrupted checkout"),
        "{m}"
    );
    let rerun = CheckoutArgs {
        rev: to.to_string(),
        prefixes: vec![],
        add_prefixes: vec![],
        profile: None,
        full: false,
        force: false,
    };
    // A local edit made since cannot be told from the move: it needs --force.
    assert!(checkout(&mut ctx, &rerun).is_err());
    assert_eq!(ctx.wc.state.materializing, Some(to));
    write(&ctx, "d.txt", "d1\n");
    write(&ctx, "notes.txt", "untracked, not in the target\n");

    // Rerunning the same checkout finishes it.
    checkout(&mut ctx, &rerun).unwrap();
    assert_eq!(ctx.wc.state.materializing, None);
    assert_eq!(ctx.wc.state.base, Some(to));
    let st = status(&ctx.wc).unwrap();
    assert_eq!(st.entries.len(), 1, "only the untracked file");
    assert_eq!(st.entries[0].change, Change::Added);
    leep_cli::commands::status::run(&ctx).unwrap();
    assert_eq!(read(&ctx, "c.txt"), "c2\n");
    assert_eq!(read(&ctx, "d.txt"), "d2\n");
    assert!(!ctx.wc.abs("old.txt").exists());
    assert_eq!(read(&ctx, "notes.txt"), "untracked, not in the target\n");
    let saved = WorkCopy::open(wc_dir.path()).unwrap().state;
    assert_eq!(saved.materializing, None);
    assert_eq!(saved.base, Some(to));
}

#[test]
fn a_land_text_conflict_keeps_the_executable_bit() {
    let mock = Mock::start();
    let cache = tempfile::tempdir().unwrap();
    let dirs: Vec<_> = (0..2).map(|_| tempfile::tempdir().unwrap()).collect();
    mock.seed(
        None,
        &[("run.sh", "#!/bin/sh\necho 0\n", FileKind::Executable)],
        &[],
    );
    let mut wcs: Vec<Ctx> = dirs
        .iter()
        .map(|d| init_wc(&mock, d.path(), cache.path(), &[]).unwrap())
        .collect();
    let land_args = LandArgs {
        target_ref: None,
        create: false,
        check: false,
    };
    // Writing an existing file keeps its mode, so both edits stay 755.
    write(&wcs[0], "run.sh", "#!/bin/sh\necho A\n");
    commit::run(&mut wcs[0], &commit_args("A")).unwrap();
    assert_eq!(land::run(&mut wcs[0], &land_args).unwrap(), 0);
    write(&wcs[1], "run.sh", "#!/bin/sh\necho B\n");
    commit::run(&mut wcs[1], &commit_args("B")).unwrap();
    assert_eq!(land::run(&mut wcs[1], &land_args).unwrap(), 5);
    let ctx = &mut wcs[1];
    assert!(read(ctx, "run.sh").contains("<<<<<<<"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(ctx.wc.abs("run.sh"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o755, "marker file keeps the exec bit");
    }

    // Resolving changes the content only: no kind change is committed.
    write(ctx, "run.sh", "#!/bin/sh\necho AB\n");
    let st = status(&ctx.wc).unwrap();
    assert_eq!(st.entries.len(), 1);
    assert_eq!(st.entries[0].change, Change::Modified);
    assert_eq!(
        st.entries[0].now.as_ref().unwrap().kind,
        FileKind::Executable
    );
    commit::run(ctx, &commit_args("resolved")).unwrap();
    let id = ctx.wc.state.base.unwrap();
    let d = mock.data.lock().unwrap();
    assert!(matches!(
        d.changesets[&id].changes[&"run.sh".try_into().unwrap()],
        FileChange::Modify {
            kind: FileKind::Executable,
            ..
        }
    ));
}
