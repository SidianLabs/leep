//! Backup and restore against real SQLite and filesystem stores, in process
//! so the moment between the metadata snapshot and the blob copy can be
//! controlled (ADR 0026). The e2e crate drives the real binaries.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use leep_core::{
    BlobStore, Changeset, ChangesetId, FileChange, FileKind, Hash, RefUpdateContext, RepoPath,
};
use leep_derive::gc::{self, Clock, GcOptions};
use leep_derive::integrity::Quiet;
use leep_derive::Repo;
use leep_meta::snapshot::SnapshotInfo;
use leep_meta::SchemaMode;
use leep_server::backup::{
    self, BackupOptions, Hooks, NoHooks, RestoreOptions, VerifyBackupOptions,
};

struct Ahead;

#[async_trait]
impl Clock for Ahead {
    fn now(&self) -> i64 {
        gc::SystemClock.now() + 60
    }
    async fn sleep(&self, _: Duration) {}
}

struct Site {
    dir: PathBuf,
    meta_url: String,
    blobs_url: String,
    repo: Repo,
}

impl Site {
    async fn new(root: &Path, name: &str) -> Site {
        Self::with_lazy_trees(root, name, false).await
    }

    async fn with_lazy_trees(root: &Path, name: &str, lazy: bool) -> Site {
        let dir = root.join(name);
        std::fs::create_dir_all(dir.join("blobs")).unwrap();
        let meta_url = leep_meta::snapshot::sqlite_file_url(&dir.join("meta.db"), true);
        let blobs_url = format!("file://{}", dir.join("blobs").display());
        let repo = Repo::new(
            leep_store::open_blob_store(&blobs_url).unwrap(),
            leep_meta::open_meta_store(&meta_url).await.unwrap(),
        );
        let repo = if lazy {
            repo.with_lazy_create_trees(true)
        } else {
            repo
        };
        Site {
            dir,
            meta_url,
            blobs_url,
            repo,
        }
    }

    async fn commit(
        &self,
        parents: &[ChangesetId],
        files: &[(&str, &str)],
        msg: &str,
    ) -> ChangesetId {
        let mut changes = BTreeMap::new();
        for (p, text) in files {
            let content = self
                .repo
                .put_blob(Bytes::copy_from_slice(text.as_bytes()))
                .await
                .unwrap();
            changes.insert(
                RepoPath::new(*p).unwrap(),
                FileChange::Modify {
                    content,
                    kind: FileKind::Regular,
                    size: text.len() as u64,
                },
            );
        }
        self.repo
            .create_changeset(Changeset {
                parents: parents.to_vec(),
                author: "t".into(),
                timestamp: 1,
                message: msg.into(),
                changes,
                extra: BTreeMap::new(),
            })
            .await
            .unwrap()
    }

    async fn advance(&self, name: &str, to: ChangesetId) {
        let cur = self.repo.meta().get_ref(name).await.unwrap();
        assert!(self
            .repo
            .meta()
            .cas_ref_logged(name, cur, Some(to), &RefUpdateContext::new("land"))
            .await
            .unwrap());
    }

    /// Landed history, an unreachable changeset with blobs of its own, a tag,
    /// derived rows, and orphan blobs that GC may delete.
    async fn populate(&self) -> (ChangesetId, ChangesetId, Vec<Hash>) {
        let a = self
            .commit(
                &[],
                &[("src/a.rs", "fn a() {}\n"), ("README", "hello\n")],
                "a",
            )
            .await;
        self.advance("main", a).await;
        let b = self.commit(&[a], &[("src/b.rs", "fn b() {}\n")], "b").await;
        self.advance("main", b).await;
        let side = self
            .commit(
                &[a],
                &[("only/in/side.txt", "unreachable but stored\n")],
                "side",
            )
            .await;
        self.advance("tags/v1", a).await;
        self.repo.derive_search(b).await.unwrap();
        let mut orphans = Vec::new();
        for i in 0..5 {
            orphans.push(
                self.repo
                    .put_blob(Bytes::from(format!("orphan {i}")))
                    .await
                    .unwrap(),
            );
        }
        (b, side, orphans)
    }
}

fn opts(site: &Site, out: &Path) -> BackupOptions {
    BackupOptions {
        meta_url: site.meta_url.clone(),
        source_blobs: leep_store::open_blob_store(&site.blobs_url).unwrap(),
        source_packs: leep_store::open_pack_files(&site.blobs_url).unwrap(),
        out: out.to_path_buf(),
        dest_blobs: Some(
            leep_store::open_blob_store(&format!("file://{}", out.join("blobs").display()))
                .unwrap(),
        ),
        dest_packs: leep_store::open_pack_files(&format!("file://{}", out.join("blobs").display()))
            .unwrap(),
        dest_blobs_location: out.join("blobs").display().to_string(),
        check: true,
        rehash: true,
        concurrency: 4,
        max_problems: 100,
        name: None,
    }
}

fn quiet() -> Arc<dyn leep_derive::integrity::Progress> {
    Arc::new(Quiet)
}

fn restore_opts(from: &Path, dest: &Site) -> RestoreOptions {
    RestoreOptions {
        from: from.to_path_buf(),
        snapshot: None,
        meta_url: dest.meta_url.clone(),
        meta_mode: SchemaMode::Migrate,
        target_blobs: leep_store::open_blob_store(&dest.blobs_url).unwrap(),
        target_packs: leep_store::open_pack_files(&dest.blobs_url).unwrap(),
        source_blobs: Some(
            leep_store::open_blob_store(&format!("file://{}", from.join("blobs").display()))
                .unwrap(),
        ),
        source_packs: leep_store::open_pack_files(&format!(
            "file://{}",
            from.join("blobs").display()
        ))
        .unwrap(),
        source_location: backup::POOL_LOCATION.into(),
        force: false,
        resume: false,
        accept_failed_check: false,
        check: true,
        rehash: true,
        concurrency: 4,
        max_problems: 100,
    }
}

/// What garbage collection does between the two halves of a backup: land
/// more work (new blobs, a new tip), then condemn and collect everything
/// unreferenced with no waiting.
struct GcBetween {
    site: Arc<Site>,
    tip: ChangesetId,
}

#[async_trait]
impl Hooks for GcBetween {
    async fn after_meta_snapshot(&self, _: &SnapshotInfo) {
        let c = self
            .site
            .commit(
                &[self.tip],
                &[("after/snapshot.txt", "landed after the snapshot\n")],
                "late",
            )
            .await;
        self.site.advance("main", c).await;
        let o = GcOptions {
            grace: Duration::ZERO,
            fence: Duration::ZERO,
            unsafe_no_fence: true,
            dry_run: false,
            backup_fence: None,
        };
        gc::condemn(&self.site.repo, &o, &Ahead).await.unwrap();
        let r = gc::collect(&self.site.repo, &o, &Ahead).await.unwrap();
        assert!(r.deleted >= 5, "gc should have deleted the orphans: {r:?}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn gc_between_the_halves_cannot_break_a_backup() {
    let root = tempfile::tempdir().unwrap();
    let site = Arc::new(Site::new(root.path(), "src").await);
    let (tip, side, orphans) = site.populate().await;
    let out = root.path().join("backup");

    let outcome = backup::backup(
        opts(&site, &out),
        &GcBetween {
            site: site.clone(),
            tip,
        },
        quiet(),
    )
    .await
    .unwrap();
    assert!(outcome.ok(), "{:?}", outcome.problems);
    let m = &outcome.manifest;
    assert_eq!(m.check.mode, "closure+rehash");
    assert_eq!(m.counts.changesets, 3); // a, b, side: nothing from after the snapshot
    assert_eq!(m.refs["main"], tip.0.to_hex());
    // The orphans were deleted before the copy listed the source.
    for o in &orphans {
        assert!(!out
            .join("blobs")
            .join(&o.to_hex()[..2])
            .join(&o.to_hex()[2..])
            .exists());
    }
    // The unreachable changeset's blob is in the backup.
    let side_tree = site.repo.root_tree(side).await.unwrap();
    assert!(
        leep_store::open_blob_store(&format!("file://{}", out.join("blobs").display()))
            .unwrap()
            .contains(&side_tree)
            .await
            .unwrap()
    );

    // Restore, and compare with the source as of the snapshot.
    let dest = Site::new(root.path(), "restored").await;
    let restored = backup::restore(restore_opts(&out, &dest), quiet())
        .await
        .unwrap();
    assert!(
        restored.report.as_ref().unwrap().ok(),
        "{:?}",
        restored.report.unwrap().problems
    );
    assert_eq!(restored.imported.changesets, 3);
    assert_eq!(dest.repo.meta().get_ref("main").await.unwrap(), Some(tip));
    assert!(dest.repo.meta().get_ref("tags/v1").await.unwrap().is_some());
    assert_eq!(dest.repo.list_files(tip, "").await.unwrap().len(), 3);
    assert_eq!(
        dest.repo
            .read_file(side, &RepoPath::new("only/in/side.txt").unwrap())
            .await
            .unwrap()
            .unwrap()
            .1,
        "unreachable but stored\n"
    );
    // The source moved on; the restore is the snapshot, not the source.
    assert_ne!(site.repo.meta().get_ref("main").await.unwrap(), Some(tip));
    assert!(dest.dir.join("meta.db").exists());
}

/// Lazy trees (ADR 0069) through a backup GC runs in the middle of: a
/// stack past `MAX_LAZY_DEPTH`, a merge, and an unreachable changeset, none
/// of whose trees need be stored. A cold handle on the restored stores
/// lists every file of every changeset and reads each content blob. The
/// handle is a plain one; `LEEP_TEST_FORGET_LAZY_TREES=1` with
/// `LEEP_TEST_REQUIRE_SCOPE=1` makes it empty its caches before every read
/// and refuse unscoped reads, and `LEEP_TEST_LAZY_CREATE=1` makes every
/// handle create lazily (ADR 0069 section 5).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_backup_of_lazy_trees_restores_every_file() {
    let root = tempfile::tempdir().unwrap();
    let site = Arc::new(Site::with_lazy_trees(root.path(), "src", true).await);
    let base = site
        .commit(&[], &[("src/a.rs", "fn a() {}\n"), ("README", "hi\n")], "a")
        .await;
    site.advance("main", base).await;
    let mut tip = base;
    for i in 0..(leep_derive::lazy_tree::MAX_LAZY_DEPTH as usize + 3) {
        let path = format!("deep/{}/f{i}.txt", i % 3);
        let text = format!("step {i}\n");
        tip = site.commit(&[tip], &[(&path, &text)], "step").await;
    }
    let side = site
        .commit(
            &[base],
            &[("side/s.txt", "side\n"), ("README", "side readme\n")],
            "side",
        )
        .await;
    tip = site
        .commit(&[tip, side], &[("merged.txt", "both\n")], "merge")
        .await;
    site.advance("main", tip).await;
    let lost = site
        .commit(
            &[tip],
            &[("lost/only.txt", "unreachable and lazy\n")],
            "lost",
        )
        .await;
    for i in 0..5 {
        site.repo
            .put_blob(Bytes::from(format!("orphan {i}")))
            .await
            .unwrap();
    }

    let out = root.path().join("backup");
    let outcome = backup::backup(
        opts(&site, &out),
        &GcBetween {
            site: site.clone(),
            tip,
        },
        quiet(),
    )
    .await;
    let outcome = outcome.unwrap();
    assert!(outcome.ok(), "{:?}", outcome.problems);

    let dest = Site::new(root.path(), "restored").await;
    let restored = backup::restore(restore_opts(&out, &dest), quiet())
        .await
        .unwrap();
    assert!(
        restored.report.as_ref().unwrap().ok(),
        "{:?}",
        restored.report.unwrap().problems
    );
    drop(dest);
    let cold = Site::new(root.path(), "restored").await;
    let mut ids = Vec::new();
    let mut after = None;
    loop {
        let page = cold.repo.meta().list_changesets(after, 100).await.unwrap();
        let Some(last) = page.last() else { break };
        after = Some(*last);
        ids.extend(page);
    }
    assert_eq!(ids.len(), outcome.manifest.counts.changesets as usize);
    assert!(ids.contains(&lost) && ids.contains(&side) && ids.contains(&tip));
    let mut unstored = 0;
    for id in ids {
        let root = cold.repo.root_tree(id).await.unwrap();
        if !cold.repo.blobs().contains(&root).await.unwrap() {
            unstored += 1;
        }
        let src = site.repo.list_files(id, "").await.unwrap();
        let files = cold.repo.list_files(id, "").await.unwrap();
        assert_eq!(files.len(), src.len(), "{id}");
        for f in files {
            let (_, data) = cold.repo.read_file(id, &f.path).await.unwrap().unwrap();
            assert_eq!(Hash::of_blob(&data), f.content, "{id} {}", f.path);
        }
    }
    // The restored trees are lazy too, or this tested nothing.
    assert!(unstored >= 8, "{unstored} trees unstored");
}

/// Deletes a blob a changeset in the snapshot references, as a GC bug or an
/// operator running `gc --unsafe-no-fence` under a live server could.
struct LoseReferenced {
    blobs: Arc<dyn BlobStore>,
    victim: Hash,
}

#[async_trait]
impl Hooks for LoseReferenced {
    async fn after_meta_snapshot(&self, _: &SnapshotInfo) {
        self.blobs.delete(&self.victim).await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_referenced_blob_lost_between_the_halves_fails_the_check_and_blocks_restore() {
    let root = tempfile::tempdir().unwrap();
    let site = Site::new(root.path(), "src").await;
    let (tip, _, _) = site.populate().await;
    let out = root.path().join("backup");
    let victim = Hash::of_blob(b"fn b() {}\n");
    assert!(site.repo.blobs().contains(&victim).await.unwrap());

    let outcome = backup::backup(
        opts(&site, &out),
        &LoseReferenced {
            blobs: site.repo.blobs().clone(),
            victim,
        },
        quiet(),
    )
    .await
    .unwrap();
    assert!(!outcome.ok());
    assert!(
        outcome.problems.iter().any(|p| p.code == "missing_blob"),
        "{:?}",
        outcome.problems
    );
    assert!(!outcome.manifest.check.ok);
    assert!(outcome.manifest.check.problems >= 1);
    let _ = tip;

    let dest = Site::new(root.path(), "restored").await;
    let err = backup::restore(restore_opts(&out, &dest), quiet())
        .await
        .err()
        .expect("restore must refuse")
        .to_string();
    assert!(err.contains("closure check failed"), "{err}");
    // Nothing was written.
    assert!(dest.repo.meta().list_refs().await.unwrap().is_empty());
    // Explicitly accepted, it restores and the restore's own check reports it.
    let mut o = restore_opts(&out, &dest);
    o.accept_failed_check = true;
    let r = backup::restore(o, quiet()).await.unwrap();
    assert!(!r.report.unwrap().ok());
}

async fn verify_at(out: &Path, location: &str) -> backup::VerifyBackupOutcome {
    backup::verify_backup(
        VerifyBackupOptions {
            from: out.to_path_buf(),
            snapshot: None,
            blobs: leep_store::open_blob_store(&format!("file://{}", out.join("blobs").display()))
                .unwrap(),
            blobs_location: location.into(),
            rehash: false,
            max_problems: 10,
        },
        &Quiet,
    )
    .await
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn restore_accepts_an_unchecked_snapshot_after_a_passed_backup_verify() {
    let root = tempfile::tempdir().unwrap();
    let site = Site::new(root.path(), "src").await;
    let (tip, _, _) = site.populate().await;
    let out = root.path().join("backup");
    let mut o = opts(&site, &out);
    o.name = Some("20260101T000000Z".into());
    o.check = false;
    o.rehash = false;
    backup::backup(o, &NoHooks, quiet()).await.unwrap();
    let snap = out.join("snapshots/20260101T000000Z");
    let sealed = std::fs::read(snap.join("manifest.json")).unwrap();
    let record = snap.join(backup::VERIFIED_FILE);
    let dest = Site::new(root.path(), "restored").await;
    let refusal = || async {
        backup::restore(restore_opts(&out, &dest), quiet())
            .await
            .err()
            .expect("restore must refuse")
            .to_string()
    };

    // Nothing proves it: refused, naming both ways on.
    let err = refusal().await;
    assert!(err.contains("closure check was skipped"), "{err}");
    assert!(err.contains("leep-server backup-verify"), "{err}");
    assert!(err.contains("--accept-failed-check"), "{err}");

    // Proof about other blobs is not proof about these.
    assert!(verify_at(&out, "s3://elsewhere").await.report.ok());
    let err = refusal().await;
    assert!(err.contains("s3://elsewhere, not pool"), "{err}");

    // A record of another metadata file, or one that cannot be read, is none.
    assert!(verify_at(&out, backup::POOL_LOCATION).await.report.ok());
    let good = std::fs::read_to_string(&record).unwrap();
    let mut v: backup::Verified = serde_json::from_str(&good).unwrap();
    v.meta_blake3 = "0".repeat(64);
    std::fs::write(&record, serde_json::to_vec(&v).unwrap()).unwrap();
    assert!(refusal().await.contains("was skipped"));
    std::fs::write(&record, "{").unwrap();
    assert!(refusal().await.contains("was skipped"));
    std::fs::write(&record, format!("{good}{}", " ".repeat(1 << 20))).unwrap();
    assert!(refusal().await.contains("was skipped"), "an endless record");

    // A later failure withdraws the pass; a pass against the repaired pool
    // gives it back.
    std::fs::write(&record, &good).unwrap();
    let pool =
        leep_store::open_blob_store(&format!("file://{}", out.join("blobs").display())).unwrap();
    let victim = Hash::of_blob(b"fn b() {}\n");
    pool.delete(&victim).await.unwrap();
    assert!(!verify_at(&out, backup::POOL_LOCATION).await.report.ok());
    assert!(!record.exists());
    assert!(refusal().await.contains("was skipped"));
    pool.put(Bytes::from_static(b"fn b() {}\n")).await.unwrap();
    let v = verify_at(&out, backup::POOL_LOCATION).await;
    assert!(v.report.ok() && v.not_recorded.is_none());

    let r = backup::restore(restore_opts(&out, &dest), quiet())
        .await
        .unwrap();
    assert!(r.report.unwrap().ok());
    assert_eq!(dest.repo.meta().get_ref("main").await.unwrap(), Some(tip));
    // The seal is never touched.
    assert_eq!(std::fs::read(snap.join("manifest.json")).unwrap(), sealed);
}

/// A record says what the pool held when it was written. A blob lost since is
/// found by the check of the restored stores, so a restore that only the
/// record allows cannot go without it; nor can one from a copy of the
/// snapshot beside an empty pool.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_recorded_pass_does_not_hide_a_blob_lost_since() {
    let root = tempfile::tempdir().unwrap();
    let site = Site::new(root.path(), "src").await;
    site.populate().await;
    let out = root.path().join("backup");
    let mut o = opts(&site, &out);
    o.name = Some("20260101T000000Z".into());
    o.check = false;
    o.rehash = false;
    backup::backup(o, &NoHooks, quiet()).await.unwrap();
    assert!(verify_at(&out, backup::POOL_LOCATION).await.report.ok());

    let copy = root.path().join("copy");
    let snap = "snapshots/20260101T000000Z";
    std::fs::create_dir_all(copy.join(snap)).unwrap();
    std::fs::create_dir_all(copy.join("blobs")).unwrap();
    for f in ["manifest.json", "meta.db", backup::VERIFIED_FILE] {
        std::fs::copy(out.join(snap).join(f), copy.join(snap).join(f)).unwrap();
    }
    leep_store::open_blob_store(&format!("file://{}", out.join("blobs").display()))
        .unwrap()
        .delete(&Hash::of_blob(b"fn b() {}\n"))
        .await
        .unwrap();

    for (from, name) in [(&out, "lost"), (&copy, "empty")] {
        let dest = Site::new(root.path(), &format!("{name}-unchecked")).await;
        let mut o = restore_opts(from, &dest);
        o.check = false;
        let err = backup::restore(o, quiet())
            .await
            .err()
            .expect("restore must refuse")
            .to_string();
        assert!(err.contains("without --no-check"), "{name}: {err}");
        assert!(dest.repo.meta().list_refs().await.unwrap().is_empty());
        // The pool short of what the snapshot found in it is refused before
        // the metadata is loaded, with the check run or not; an empty one
        // even when accepted, as nothing in it can be what was backed up.
        let checked = Site::new(root.path(), &format!("{name}-checked")).await;
        let mut accepted = restore_opts(from, &dest);
        accepted.check = false;
        accepted.accept_failed_check = true;
        let (why, outcome) = if name == "empty" {
            (
                "holds no blobs",
                backup::restore(accepted, quiet()).await.err(),
            )
        } else {
            // Said out loud, it is the operator's.
            assert!(backup::restore(accepted, quiet())
                .await
                .unwrap()
                .report
                .is_none());
            ("fewer than the", None)
        };
        if let Some(e) = outcome {
            assert!(e.to_string().contains(why), "{name}: {e}");
        }
        let err = backup::restore(restore_opts(from, &checked), quiet())
            .await
            .err()
            .expect("restore must refuse")
            .to_string();
        assert!(err.contains(why), "{name}: {err}");
        assert!(checked.repo.meta().list_refs().await.unwrap().is_empty());
        if name == "lost" {
            let mut o = restore_opts(from, &checked);
            o.accept_failed_check = true;
            o.resume = true;
            let r = backup::restore(o, quiet()).await.unwrap();
            assert!(!r.report.unwrap().ok(), "{name}: the check finds it");
        }
    }
}

#[test]
fn the_pool_has_one_name_wherever_the_backup_is() {
    // Built with the platform's separator, as the backup builds its own.
    let out = Path::new("/b/leep");
    let snap = out.join("snapshots").join("x");
    let pool = format!("file://{}", out.join("blobs").display());
    for url in [pool.clone(), format!("{pool}/")] {
        assert_eq!(backup::blobs_location(&snap, &url), backup::POOL_LOCATION);
    }
    assert_eq!(backup::blobs_location(&snap, "s3://b/p/"), "s3://b/p");
}

fn metric(file: &Path, name: &str) -> Option<String> {
    let text = std::fs::read_to_string(file).unwrap();
    text.lines()
        .find_map(|l| l.strip_prefix(name)?.strip_prefix(' '))
        .map(str::to_string)
}

/// `--no-check` is a choice, not a failure: the run is ok and advances the
/// last-success time, and `last_run_checked` says the check was skipped. A
/// check that finds problems is the failure, and carries last-success over.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn metrics_tell_a_skipped_check_from_a_failed_one() {
    let root = tempfile::tempdir().unwrap();
    let site = Site::new(root.path(), "src").await;
    site.populate().await;
    let prom = root.path().join("leep_backup.prom");
    let run_ok = "leep_backup_last_run_ok";
    let checked = "leep_backup_last_run_checked";
    let success = "leep_backup_last_success_timestamp_seconds";
    let checked_success = "leep_backup_last_checked_success_timestamp_seconds";

    let mut o = opts(&site, &root.path().join("b1"));
    o.name = Some("checked".into());
    let clean = backup::backup(o, &NoHooks, quiet()).await.unwrap();
    backup::write_textfile_metrics(&prom, &clean).unwrap();
    assert_eq!(metric(&prom, run_ok).as_deref(), Some("1"));
    assert_eq!(metric(&prom, checked).as_deref(), Some("1"));
    assert_eq!(
        metric(&prom, success),
        Some(clean.manifest.created_at.to_string())
    );
    let checked_at = Some(clean.manifest.created_at.to_string());
    assert_eq!(metric(&prom, checked_success), checked_at);

    let mut o = opts(&site, &root.path().join("b1"));
    o.name = Some("unchecked".into());
    o.check = false;
    o.rehash = false;
    let skipped = backup::backup(o, &NoHooks, quiet()).await.unwrap();
    assert_eq!(skipped.manifest.check.mode, "skipped");
    backup::write_textfile_metrics(&prom, &skipped).unwrap();
    assert_eq!(metric(&prom, run_ok).as_deref(), Some("1"));
    assert_eq!(metric(&prom, checked).as_deref(), Some("0"));
    assert_eq!(
        metric(&prom, "leep_backup_check_problems").as_deref(),
        Some("0")
    );
    assert_eq!(
        metric(&prom, success),
        Some(skipped.manifest.created_at.to_string())
    );
    // Restore refuses an unchecked snapshot by default, so it does not move
    // the checked-success time; it is carried over instead.
    assert_eq!(metric(&prom, checked_success), checked_at);
    let before = metric(&prom, success);

    // A fresh destination, so the lost blob was never copied and the check fails.
    let victim = Hash::of_blob(b"fn b() {}\n");
    let failed = backup::backup(
        opts(&site, &root.path().join("b2")),
        &LoseReferenced {
            blobs: site.repo.blobs().clone(),
            victim,
        },
        quiet(),
    )
    .await
    .unwrap();
    assert!(!failed.ok());
    backup::write_textfile_metrics(&prom, &failed).unwrap();
    assert_eq!(metric(&prom, run_ok).as_deref(), Some("0"));
    assert_eq!(metric(&prom, checked).as_deref(), Some("1"));
    assert_ne!(
        metric(&prom, "leep_backup_check_problems").as_deref(),
        Some("0")
    );
    assert_eq!(
        metric(&prom, success),
        before,
        "last success is carried over"
    );
    assert_eq!(metric(&prom, checked_success), checked_at);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn backups_are_incremental_and_snapshots_independent() {
    let root = tempfile::tempdir().unwrap();
    let site = Site::new(root.path(), "src").await;
    let (tip, _, _) = site.populate().await;
    let out = root.path().join("backup");

    let mut o1 = opts(&site, &out);
    o1.name = Some("20260101T000000Z".into());
    let first = backup::backup(o1, &NoHooks, quiet()).await.unwrap();
    assert!(first.ok());
    assert!(first.manifest.blobs.copied > 0);
    assert_eq!(first.manifest.blobs.already_present, 0);

    let c = site.commit(&[tip], &[("new.txt", "new\n")], "c").await;
    site.advance("main", c).await;
    let mut o2 = opts(&site, &out);
    o2.name = Some("20260102T000000Z".into());
    let second = backup::backup(o2, &NoHooks, quiet()).await.unwrap();
    assert!(second.ok());
    // Only the new blob and tree nodes crossed; everything else was skipped.
    assert!(second.manifest.blobs.copied < first.manifest.blobs.copied);
    assert_eq!(
        second.manifest.blobs.already_present + second.manifest.blobs.copied,
        second.manifest.blobs.listed
    );
    // A name that exists is refused rather than overwritten.
    let mut o3 = opts(&site, &out);
    o3.name = Some("20260102T000000Z".into());
    assert!(backup::backup(o3, &NoHooks, quiet()).await.is_err());

    // Newest by default, either by name.
    let (_, newest) = backup::find_snapshot(&out, None).unwrap();
    assert_eq!(newest.name, "20260102T000000Z");
    let (_, older) = backup::find_snapshot(&out, Some("20260101T000000Z")).unwrap();
    assert_eq!(older.refs["main"], tip.0.to_hex());
    assert!(backup::find_snapshot(&out, Some("nope")).is_err());

    // An interrupted run (no manifest) is not a snapshot.
    std::fs::create_dir_all(out.join("snapshots/20260103T000000Z")).unwrap();
    std::fs::write(out.join("snapshots/20260103T000000Z/meta.db"), b"half").unwrap();
    let (_, still) = backup::find_snapshot(&out, None).unwrap();
    assert_eq!(still.name, "20260102T000000Z");

    // The old snapshot still restores after the pool grew.
    let dest = Site::new(root.path(), "restored").await;
    let mut r = restore_opts(&out, &dest);
    r.snapshot = Some("20260101T000000Z".into());
    let r = backup::restore(r, quiet()).await.unwrap();
    assert!(r.report.unwrap().ok());
    assert_eq!(dest.repo.meta().get_ref("main").await.unwrap(), Some(tip));

    let v = backup::verify_backup(
        VerifyBackupOptions {
            from: out.clone(),
            snapshot: None,
            blobs: leep_store::open_blob_store(&format!("file://{}", out.join("blobs").display()))
                .unwrap(),
            blobs_location: backup::POOL_LOCATION.into(),
            rehash: true,
            max_problems: 10,
        },
        &Quiet,
    )
    .await
    .unwrap();
    assert!(v.report.ok());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn restore_refuses_what_it_should() {
    let root = tempfile::tempdir().unwrap();
    let site = Site::new(root.path(), "src").await;
    site.populate().await;
    let out = root.path().join("backup");
    let b = backup::backup(opts(&site, &out), &NoHooks, quiet())
        .await
        .unwrap();
    assert!(b.ok());
    let snap = b.snapshot_dir.clone();

    // A non-empty metadata store.
    let dest = Site::new(root.path(), "d1").await;
    site_commit_stray(&dest).await;
    let err = backup::restore(restore_opts(&out, &dest), quiet())
        .await
        .err()
        .unwrap()
        .to_string();
    assert!(err.contains("metadata store is not empty"), "{err}");
    // Untouched: only the stray ref is there.
    let refs: Vec<_> = dest
        .repo
        .meta()
        .list_refs()
        .await
        .unwrap()
        .into_keys()
        .collect();
    assert_eq!(refs, ["stray"]);
    // Forced, it replaces it.
    let mut o = restore_opts(&out, &dest);
    o.force = true;
    backup::restore(o, quiet()).await.unwrap();
    assert!(dest.repo.meta().get_ref("main").await.unwrap().is_some());
    assert!(dest.repo.meta().get_ref("stray").await.unwrap().is_none());

    // A non-empty blob store with empty metadata: refused, then resumable.
    let d2 = Site::new(root.path(), "d2").await;
    d2.repo
        .blobs()
        .put(Bytes::from_static(b"stray"))
        .await
        .unwrap();
    let err = backup::restore(restore_opts(&out, &d2), quiet())
        .await
        .err()
        .unwrap()
        .to_string();
    assert!(err.contains("blob store is not empty"), "{err}");
    let mut o = restore_opts(&out, &d2);
    o.resume = true;
    backup::restore(o, quiet()).await.unwrap();
    // ...but --resume does not excuse a non-empty metadata store.
    let mut o = restore_opts(&out, &d2);
    o.resume = true;
    assert!(backup::restore(o, quiet()).await.is_err());

    // A backup from a newer schema, a newer manifest format, and a damaged file.
    let manifest_path = snap.join(backup::MANIFEST_FILE);
    let original = std::fs::read_to_string(&manifest_path).unwrap();
    let edit = |find: &str, replace: &str| {
        let text = original.replace(find, replace);
        assert_ne!(text, original, "{find}");
        std::fs::write(&manifest_path, text).unwrap();
    };
    let d3 = Site::new(root.path(), "d3").await;
    let current = format!(
        "\"schema_version\": {}",
        leep_meta::snapshot::latest_schema_version()
    );
    edit(&current, "\"schema_version\": 99");
    let err = backup::restore(restore_opts(&out, &d3), quiet())
        .await
        .err()
        .unwrap()
        .to_string();
    assert!(err.contains("newer than this server"), "{err}");
    edit("\"format\": 1", "\"format\": 2");
    let err = backup::restore(restore_opts(&out, &d3), quiet())
        .await
        .err()
        .unwrap()
        .to_string();
    assert!(err.contains("manifest format 2"), "{err}");
    std::fs::write(&manifest_path, &original).unwrap();
    let meta_file = snap.join(backup::META_FILE);
    let good = std::fs::read(&meta_file).unwrap();
    let mut bad = good.clone();
    let mid = bad.len() / 2;
    bad[mid] ^= 0xff;
    std::fs::write(&meta_file, &bad).unwrap();
    let err = backup::restore(restore_opts(&out, &d3), quiet())
        .await
        .err()
        .unwrap()
        .to_string();
    assert!(err.contains("does not match its manifest"), "{err}");
    assert!(backup::verify_backup(
        VerifyBackupOptions {
            from: out.clone(),
            snapshot: None,
            blobs: leep_store::open_blob_store(&format!("file://{}", out.join("blobs").display()))
                .unwrap(),
            blobs_location: backup::POOL_LOCATION.into(),
            rehash: false,
            max_problems: 10,
        },
        &Quiet,
    )
    .await
    .is_err());
    std::fs::write(&meta_file, &good).unwrap();
    // Intact again, it restores.
    backup::restore(restore_opts(&out, &d3), quiet())
        .await
        .unwrap();
}

/// No metadata of `site` yet: what a refused restore must leave.
async fn no_metadata(site: &Site) -> bool {
    site.repo.meta().list_refs().await.unwrap().is_empty()
        && site
            .repo
            .meta()
            .list_changesets(None, 1)
            .await
            .unwrap()
            .is_empty()
}

/// A blob source that lost the backup's blobs is refused before the
/// metadata is loaded, with the check skipped too: missing, empty, or (the
/// pool, which keeps every object it was given) holding fewer objects than
/// the snapshot found in it.
#[tokio::test]
async fn restore_refuses_a_blob_source_that_lost_the_blobs() {
    let root = tempfile::tempdir().unwrap();
    let site = Site::new(root.path(), "src").await;
    site.populate().await;
    let out = root.path().join("backup");
    let b = backup::backup(opts(&site, &out), &NoHooks, quiet())
        .await
        .unwrap();
    assert!(b.ok());
    assert!(b.manifest.blobs.listed > 0);
    let unchecked = |dest: &Site| {
        let mut o = restore_opts(&out, dest);
        o.check = false;
        o
    };

    // --blobs-from naming a directory that does not exist.
    let dest = Site::new(root.path(), "d1").await;
    let nowhere = format!("file://{}", root.path().join("nowhere").display());
    let mut o = unchecked(&dest);
    o.source_blobs = Some(leep_store::open_blob_store(&nowhere).unwrap());
    o.source_packs = leep_store::open_pack_files(&nowhere).unwrap();
    o.source_location = nowhere.clone();
    let err = backup::restore(o, quiet()).await.err().unwrap().to_string();
    assert!(err.contains("holds no blobs"), "{err}");
    assert!(err.contains("nowhere"), "{err}");
    assert!(no_metadata(&dest).await);

    // The pool moved away: the default source is missing.
    let pool = out.join("blobs");
    let aside = out.join("blobs-aside");
    std::fs::rename(&pool, &aside).unwrap();
    let err = backup::restore(unchecked(&dest), quiet())
        .await
        .err()
        .unwrap()
        .to_string();
    assert!(err.contains("holds no blobs"), "{err}");
    assert!(no_metadata(&dest).await);
    // ...or there and empty.
    std::fs::create_dir_all(&pool).unwrap();
    let err = backup::restore(unchecked(&dest), quiet())
        .await
        .err()
        .unwrap()
        .to_string();
    assert!(err.contains("holds no blobs"), "{err}");
    assert!(no_metadata(&dest).await);
    std::fs::remove_dir_all(&pool).unwrap();
    std::fs::rename(&aside, &pool).unwrap();

    // The pool lost one object: refused with the check run too, unless the
    // operator accepts it.
    let pool_store = leep_store::open_blob_store(&format!("file://{}", pool.display())).unwrap();
    let lost = Bytes::from_static(b"fn b() {}\n");
    pool_store.delete(&Hash::of_blob(&lost)).await.unwrap();
    for check in [false, true] {
        let mut o = restore_opts(&out, &dest);
        o.check = check;
        o.resume = true;
        let err = backup::restore(o, quiet()).await.err().unwrap().to_string();
        assert!(err.contains("fewer than the"), "{err}");
        assert!(err.contains("--accept-failed-check"), "{err}");
        assert!(no_metadata(&dest).await);
    }

    // Whole again, the same destination restores (the blobs copied by the
    // refused tries are taken as there).
    pool_store.put(lost).await.unwrap();
    let mut o = restore_opts(&out, &dest);
    o.resume = true;
    let r = backup::restore(o, quiet()).await.unwrap();
    assert!(r.report.unwrap().ok());
    assert!(dest.repo.meta().get_ref("main").await.unwrap().is_some());
}

/// A restore into stores at `dir` that nothing has opened: metadata
/// `meta.db` (not created) and blobs `blobs/`, with `mode`.
fn restore_into(from: &Path, dir: &Path, mode: SchemaMode) -> RestoreOptions {
    std::fs::create_dir_all(dir.join("blobs")).unwrap();
    let blobs = format!("file://{}", dir.join("blobs").display());
    RestoreOptions {
        meta_url: leep_meta::snapshot::sqlite_file_url(&dir.join("meta.db"), true),
        meta_mode: mode,
        target_blobs: leep_store::open_blob_store(&blobs).unwrap(),
        target_packs: leep_store::open_pack_files(&blobs).unwrap(),
        ..restore_opts_from(from)
    }
}

/// [`restore_opts`] without a destination site: the backup's side only.
fn restore_opts_from(from: &Path) -> RestoreOptions {
    let blobs = format!("file://{}", from.join("blobs").display());
    RestoreOptions {
        from: from.to_path_buf(),
        snapshot: None,
        meta_url: String::new(),
        meta_mode: SchemaMode::Migrate,
        target_blobs: leep_store::open_blob_store("mem://").unwrap(),
        target_packs: None,
        source_blobs: Some(leep_store::open_blob_store(&blobs).unwrap()),
        source_packs: leep_store::open_pack_files(&blobs).unwrap(),
        source_location: backup::POOL_LOCATION.into(),
        force: false,
        resume: false,
        accept_failed_check: false,
        check: true,
        rehash: true,
        concurrency: 4,
        max_problems: 100,
    }
}

/// Nothing copied into the target stores at `dir` by a refused restore.
async fn target_untouched(dir: &Path) -> bool {
    let blobs = format!("file://{}", dir.join("blobs").display());
    let loose = leep_store::open_blob_store(&blobs)
        .unwrap()
        .list_page(None, 1)
        .await
        .unwrap();
    let packs = match leep_store::open_pack_files(&blobs).unwrap() {
        Some(p) => p.pack_ids().await.unwrap_or_default(),
        None => Vec::new(),
    };
    loose.is_empty() && packs.is_empty()
}

/// A destination schema that opening the store would refuse is refused
/// before anything is copied, with the error opening it gives, and is not
/// migrated: under --no-migrate one without a schema or with an older one,
/// and in every mode one newer than this binary.
#[tokio::test]
async fn restore_refuses_a_destination_schema_before_copying() {
    use leep_meta::{SqliteMetaStore, SQLITE_MIGRATIONS};
    let root = tempfile::tempdir().unwrap();
    let site = Site::new(root.path(), "src").await;
    site.populate().await;
    let out = root.path().join("backup");
    // Packed and loose objects, so both target stores would be written.
    repack_site(&site, leep_store::RepackMode::Full).await;
    site.commit(&[], &[("loose.txt", "loose\n")], "loose").await;
    let b = backup::backup(opts(&site, &out), &NoHooks, quiet())
        .await
        .unwrap();
    assert!(b.ok());
    assert!(b.manifest.blobs.packs_listed > 0, "{:?}", b.manifest.blobs);
    let version = |dir: &Path| {
        let file = dir.join("meta.db");
        async move {
            leep_meta::snapshot::snapshot_schema_version(&file)
                .await
                .ok()
        }
    };

    // --no-migrate into a store with no schema, and one with an older one.
    let fresh = root.path().join("fresh");
    let err = backup::restore(
        restore_into(&out, &fresh, SchemaMode::RequireCurrent),
        quiet(),
    )
    .await
    .err()
    .unwrap()
    .to_string();
    assert!(err.contains("schema migration(s) pending"), "{err}");
    assert!(target_untouched(&fresh).await);

    let older = root.path().join("older");
    std::fs::create_dir_all(&older).unwrap();
    let older_url = leep_meta::snapshot::sqlite_file_url(&older.join("meta.db"), true);
    SqliteMetaStore::migrate_with(&older_url, &SQLITE_MIGRATIONS[..2], false)
        .await
        .unwrap();
    for force in [false, true] {
        let mut o = restore_into(&out, &older, SchemaMode::RequireCurrent);
        o.force = force;
        let err = backup::restore(o, quiet()).await.err().unwrap().to_string();
        assert!(err.contains("database is at v2"), "{err}");
        assert!(target_untouched(&older).await);
        assert_eq!(version(&older).await, Some(2), "not migrated");
    }

    // Newer than this binary, in every mode.
    let newer = root.path().join("newer");
    std::fs::create_dir_all(&newer).unwrap();
    let newer_url = leep_meta::snapshot::sqlite_file_url(&newer.join("meta.db"), true);
    let mut future: Vec<leep_meta::Migration> = SQLITE_MIGRATIONS.to_vec();
    let next = future.len() as i64 + 1;
    future.push(leep_meta::Migration {
        version: next,
        name: "from_a_newer_server",
        sql: "CREATE TABLE from_a_newer_server (x INTEGER)",
        satisfied_by: &[],
    });
    SqliteMetaStore::migrate_with(&newer_url, &future, false)
        .await
        .unwrap();
    for (mode, force) in [
        (SchemaMode::Migrate, false),
        (SchemaMode::Migrate, true),
        (SchemaMode::RequireCurrent, false),
    ] {
        let mut o = restore_into(&out, &newer, mode);
        o.force = force;
        let err = backup::restore(o, quiet()).await.err().unwrap().to_string();
        assert!(err.contains("is newer than this server"), "{err}");
        assert!(target_untouched(&newer).await);
        assert_eq!(version(&newer).await, Some(next as u64));
    }

    // A store that fits restores, as before.
    let fits = root.path().join("fits");
    let r = backup::restore(restore_into(&out, &fits, SchemaMode::Migrate), quiet())
        .await
        .unwrap();
    assert!(r.report.unwrap().ok());
}

async fn site_commit_stray(s: &Site) {
    let c = s.commit(&[], &[("stray.txt", "stray\n")], "stray").await;
    s.advance("stray", c).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn metadata_only_backup_is_checked_against_the_blobs_you_provide() {
    let root = tempfile::tempdir().unwrap();
    let site = Site::new(root.path(), "src").await;
    let (tip, _, _) = site.populate().await;
    let out = root.path().join("backup");
    let mut o = opts(&site, &out);
    o.dest_blobs = None;
    o.rehash = false;
    let b = backup::backup(o, &NoHooks, quiet()).await.unwrap();
    assert!(b.ok(), "checked against the source blobs");
    assert!(!b.manifest.blobs.included);

    // Without blobs it cannot restore, and says why.
    let dest = Site::new(root.path(), "restored").await;
    let mut r = restore_opts(&out, &dest);
    r.source_blobs = None;
    let err = backup::restore(r, quiet()).await.err().unwrap().to_string();
    assert!(err.contains("--no-blobs"), "{err}");
    // Pointed at a copy of the blobs (what `aws s3 sync` would make), it does.
    let copy = root.path().join("synced");
    leep_store::sync::sync_blobs(
        &*site.repo.blobs().clone(),
        &*leep_store::open_blob_store(&format!("file://{}", copy.display())).unwrap(),
        &Default::default(),
    )
    .await
    .unwrap();
    let mut r = restore_opts(&out, &dest);
    r.source_blobs =
        Some(leep_store::open_blob_store(&format!("file://{}", copy.display())).unwrap());
    let r = backup::restore(r, quiet()).await.unwrap();
    assert!(r.report.unwrap().ok());
    assert_eq!(dest.repo.meta().get_ref("main").await.unwrap(), Some(tip));
}

#[tokio::test]
async fn backup_never_creates_a_missing_source() {
    let root = tempfile::tempdir().unwrap();
    let missing = format!("sqlite://{}/nope.db?mode=rwc", root.path().display());
    let err = backup::check_source_exists(&missing, &format!("file://{}", root.path().display()))
        .unwrap_err()
        .to_string();
    assert!(err.contains("does not exist"), "{err}");
    assert!(!root.path().join("nope.db").exists());
    assert!(backup::check_source_exists("mem://", "file:///tmp").is_err());
}

async fn repack_site(site: &Site, mode: leep_store::RepackMode) -> leep_store::RepackReport {
    let root = leep_store::fs_blob_root(&site.blobs_url).unwrap();
    let store = leep_store::FsBlobStore::new(root);
    let s = store.clone();
    let order = leep_derive::pack_order::pack_order_loose(&site.repo, &move |h| s.is_loose(h))
        .await
        .unwrap();
    let opts = leep_store::RepackOptions {
        mode,
        ..leep_store::RepackOptions::default()
    };
    store
        .repack_publish(order.objects, opts)
        .await
        .unwrap()
        .finish()
        .await
        .unwrap()
}

fn pack_names(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir.join("packs"))
        .map(|rd| {
            rd.flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| n.ends_with(".pack") || n.ends_with(".idx"))
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}

/// A packed source backs up as pack files plus its loose objects (ADR 0039),
/// incrementally; the pool verifies with --rehash and restores into a store
/// that gets the packs. A pool from before packs were copied (every object
/// loose) keeps restoring, and later backups into it add packs beside.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn packed_sources_back_up_packs_whole_and_old_loose_pools_still_restore() {
    let incremental = leep_store::RepackMode::Incremental {
        factor: 2,
        max_packs: 8,
    };
    let root = tempfile::tempdir().unwrap();
    let site = Site::new(root.path(), "src").await;
    let (tip, _, _) = site.populate().await;
    let out = root.path().join("backup");

    // A pool taken the old way: no pack files on either side.
    let mut old = opts(&site, &out);
    old.name = Some("20260101T000000Z".into());
    old.source_packs = None;
    old.dest_packs = None;
    let first = backup::backup(old, &NoHooks, quiet()).await.unwrap();
    assert!(first.ok());
    assert_eq!(first.manifest.blobs.packs_copied, 0);
    assert!(pack_names(&out.join("blobs")).is_empty());

    // The source is packed, and more work lands loose beside the pack.
    repack_site(&site, incremental).await;
    let c = site
        .commit(&[tip], &[("late.txt", "after the repack\n")], "c")
        .await;
    site.advance("main", c).await;
    let mut o = opts(&site, &out);
    o.name = Some("20260102T000000Z".into());
    let second = backup::backup(o, &NoHooks, quiet()).await.unwrap();
    assert!(second.ok(), "{:?}", second.manifest.check);
    let b = &second.manifest.blobs;
    assert_eq!((b.packs_listed, b.packs_copied), (1, 1), "{b:?}");
    assert!(b.pack_bytes_copied > 0);
    // Only the new loose objects crossed one by one.
    assert!(b.copied > 0 && b.copied < 5, "{b:?}");
    assert_eq!(pack_names(&out.join("blobs")).len(), 2);

    // Unchanged: nothing crosses.
    let mut o = opts(&site, &out);
    o.name = Some("20260103T000000Z".into());
    let third = backup::backup(o, &NoHooks, quiet()).await.unwrap();
    let b = &third.manifest.blobs;
    assert_eq!((b.packs_copied, b.copied), (0, 0), "{b:?}");

    // An incremental repack and a full one later: the pool follows, and
    // drops the packs the full repack replaced.
    repack_site(&site, incremental).await;
    let mut o = opts(&site, &out);
    o.name = Some("20260104T000000Z".into());
    let b = backup::backup(o, &NoHooks, quiet())
        .await
        .unwrap()
        .manifest
        .blobs;
    assert_eq!((b.packs_copied, b.copied), (1, 0), "{b:?}");
    repack_site(&site, leep_store::RepackMode::Full).await;
    let mut o = opts(&site, &out);
    o.name = Some("20260105T000000Z".into());
    let fifth = backup::backup(o, &NoHooks, quiet()).await.unwrap();
    assert!(fifth.ok());
    let b = &fifth.manifest.blobs;
    assert_eq!(
        (b.packs_copied, b.packs_pruned, b.copied),
        (1, 2, 0),
        "{b:?}"
    );

    let pool =
        || leep_store::open_blob_store(&format!("file://{}", out.join("blobs").display())).unwrap();
    for snapshot in ["20260101T000000Z", "20260105T000000Z"] {
        let v = backup::verify_backup(
            VerifyBackupOptions {
                from: out.clone(),
                snapshot: Some(snapshot.into()),
                blobs: pool(),
                blobs_location: backup::POOL_LOCATION.into(),
                rehash: true,
                max_problems: 10,
            },
            &Quiet,
        )
        .await
        .unwrap();
        assert!(v.report.ok(), "{snapshot}: {:?}", v.report.problems);
        assert!(v.report.stats.blobs_rehashed > 0);

        // Each restores, the newest with packs in the target.
        let dest = Site::new(root.path(), &format!("restored-{snapshot}")).await;
        let mut r = restore_opts(&out, &dest);
        r.snapshot = Some(snapshot.into());
        let r = backup::restore(r, quiet()).await.unwrap();
        assert!(r.report.unwrap().ok(), "{snapshot}");
        assert_eq!(r.packs.unwrap().copied, 1, "{snapshot}");
        assert_eq!(pack_names(&dest.dir.join("blobs")).len(), 2);
    }

    // The old way of restoring a pool, without pack files: every object
    // still arrives (one by one).
    let dest = Site::new(root.path(), "restored-loose").await;
    let mut r = restore_opts(&out, &dest);
    r.source_packs = None;
    r.target_packs = None;
    let r = backup::restore(r, quiet()).await.unwrap();
    assert!(r.report.unwrap().ok());
    assert!(pack_names(&dest.dir.join("blobs")).is_empty());
    assert_eq!(dest.repo.meta().get_ref("main").await.unwrap(), Some(c));
}

/// A clock that reads one fixed time, for runs that must happen far past
/// the sweep's and GC's windows.
struct At(i64);

#[async_trait]
impl Clock for At {
    fn now(&self) -> i64 {
        self.0
    }
    async fn sleep(&self, _: Duration) {}
}

/// Issue #155: the changeset sweep plus `gc --full` delete a packed tree
/// node at the source, which tombstones it in its pack. The next backup
/// must not carry that tombstone into the pool's copy of the pack, or an
/// older snapshot that names the node stops verifying and restoring.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_packed_object_deleted_at_the_source_stays_in_the_pool_for_older_snapshots() {
    use leep_derive::changeset_sweep::{self, SweepOptions};

    let root = tempfile::tempdir().unwrap();
    let site = Site::new(root.path(), "src").await;
    let (_, side, _) = site.populate().await;
    let side_tree = site.repo.root_tree(side).await.unwrap();
    repack_site(&site, leep_store::RepackMode::Full).await;
    let source_packs = leep_store::open_pack_files(&site.blobs_url)
        .unwrap()
        .unwrap();
    let out = root.path().join("backup");

    let mut o = opts(&site, &out);
    o.name = Some("20260101T000000Z".into());
    let first = backup::backup(o, &NoHooks, quiet()).await.unwrap();
    assert!(first.ok(), "{:?}", first.problems);
    assert_eq!(first.manifest.blobs.packs_copied, 1);

    // The sweep deletes the unreachable side changeset, then a full GC
    // deletes its packed trees and contents: tombstones in the source pack.
    let t = leep_core::store::unix_now() + 30 * 86_400;
    let sweep = SweepOptions {
        rate: 0,
        ..SweepOptions::default()
    };
    changeset_sweep::condemn(&site.repo, &sweep, &At(t))
        .await
        .unwrap();
    let r = changeset_sweep::collect(&site.repo, &sweep, &At(t + 3600))
        .await
        .unwrap();
    assert_eq!(r.deleted, 1, "{r:?}");
    let full = GcOptions {
        grace: Duration::ZERO,
        fence: Duration::ZERO,
        unsafe_no_fence: true,
        dry_run: false,
        backup_fence: None,
    };
    gc::condemn_with(&site.repo, &full, gc::Mark::Full, &At(t + 7200))
        .await
        .unwrap();
    gc::collect_with(&site.repo, &full, gc::Mark::Full, &At(t + 7200))
        .await
        .unwrap();
    assert!(!site.repo.blobs().contains(&side_tree).await.unwrap());
    let dead = source_packs.tombstones().await.unwrap();
    assert!(
        dead.values().any(|h| h.contains(&side_tree)),
        "the source tombstoned the packed tree: {dead:?}"
    );

    let mut o = opts(&site, &out);
    o.name = Some("20260102T000000Z".into());
    let second = backup::backup(o, &NoHooks, quiet()).await.unwrap();
    assert!(second.ok(), "{:?}", second.problems);
    assert_eq!(second.manifest.blobs.tombstones_copied, 0);

    // The older snapshot still verifies against the pool and restores.
    let pool =
        || leep_store::open_blob_store(&format!("file://{}", out.join("blobs").display())).unwrap();
    assert!(
        pool().contains(&side_tree).await.unwrap(),
        "the pool keeps it"
    );
    let v = backup::verify_backup(
        VerifyBackupOptions {
            from: out.clone(),
            snapshot: Some("20260101T000000Z".into()),
            blobs: pool(),
            blobs_location: backup::POOL_LOCATION.into(),
            rehash: true,
            max_problems: 10,
        },
        &Quiet,
    )
    .await
    .unwrap();
    assert!(v.report.ok(), "{:?}", v.report.problems);
    let dest = Site::new(root.path(), "restored").await;
    let mut r = restore_opts(&out, &dest);
    r.snapshot = Some("20260101T000000Z".into());
    let r = backup::restore(r, quiet()).await.unwrap();
    assert!(
        r.report.as_ref().unwrap().ok(),
        "{:?}",
        r.report.unwrap().problems
    );
    assert_eq!(
        dest.repo
            .read_file(side, &RepoPath::new("only/in/side.txt").unwrap())
            .await
            .unwrap()
            .unwrap()
            .1,
        "unreachable but stored\n"
    );

    // The newest snapshot restores too; the deleted objects come along as
    // unreferenced extras, as loose pool blobs always have.
    let dest = Site::new(root.path(), "restored-newest").await;
    let r = backup::restore(restore_opts(&out, &dest), quiet())
        .await
        .unwrap();
    assert!(
        r.report.as_ref().unwrap().ok(),
        "{:?}",
        r.report.unwrap().problems
    );
    assert!(dest
        .repo
        .meta()
        .get_changeset(&side)
        .await
        .unwrap()
        .is_none());
}

/// The source as a blob listing sees it while a tree is written: hashes in
/// `hidden` are left out of `list_page` (the listing walked past their
/// shard before they were written) but read as stored.
struct ListingRace {
    inner: Arc<dyn BlobStore>,
    hidden: std::sync::Mutex<std::collections::HashSet<Hash>>,
}

#[async_trait]
impl BlobStore for ListingRace {
    async fn put_with_hash(&self, hash: Hash, data: Bytes) -> leep_core::Result<()> {
        self.inner.put_with_hash(hash, data).await
    }
    async fn get(&self, hash: &Hash) -> leep_core::Result<Option<Bytes>> {
        self.inner.get(hash).await
    }
    async fn list_page(
        &self,
        after: Option<Hash>,
        limit: usize,
    ) -> leep_core::Result<Vec<leep_core::BlobMeta>> {
        let mut page = self.inner.list_page(after, limit).await?;
        let hidden = self.hidden.lock().unwrap().clone();
        page.retain(|m| !hidden.contains(&m.hash));
        Ok(page)
    }
    async fn delete(&self, hash: &Hash) -> leep_core::Result<()> {
        self.inner.delete(hash).await
    }
}

/// A fast-forward land between the two halves stores the tree of a
/// changeset created without it (ADR 0069): the nodes, then the root. The
/// blob listing is not a snapshot, so it can see the root and miss nodes
/// written moments before it.
struct FastForwardBetween {
    site: Arc<Site>,
    lazy: ChangesetId,
    source: Arc<ListingRace>,
}

#[async_trait]
impl Hooks for FastForwardBetween {
    async fn after_meta_snapshot(&self, _: &SnapshotInfo) {
        let repo = &self.site.repo;
        let root = repo.root_tree(self.lazy).await.unwrap();
        assert!(!repo.blobs().contains(&root).await.unwrap());
        // The nodes below the root that the land is about to write.
        let mut below = Vec::new();
        let mut stack = vec![root];
        while let Some(t) = stack.pop() {
            for e in repo.read_tree(t).await.unwrap().entries.values() {
                if let leep_core::TreeEntry::Dir { tree } = e {
                    if !repo.blobs().contains(tree).await.unwrap() {
                        below.push(*tree);
                        stack.push(*tree);
                    }
                }
            }
        }
        assert!(repo.materialize_tree(self.lazy).await.unwrap());
        assert!(!below.is_empty());
        self.source.hidden.lock().unwrap().extend(below);
        self.site.advance("main", self.lazy).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_tree_stored_while_the_blobs_are_listed_is_copied_whole() {
    let root = tempfile::tempdir().unwrap();
    let site = Arc::new(Site::new(root.path(), "src").await);
    let (tip, _, _) = site.populate().await;
    let lazy_repo = Repo::new(
        leep_store::open_blob_store(&site.blobs_url).unwrap(),
        leep_meta::open_meta_store(&site.meta_url).await.unwrap(),
    )
    .with_lazy_create_trees(true);
    let text = "a new directory\n";
    let content = lazy_repo
        .put_blob(Bytes::copy_from_slice(text.as_bytes()))
        .await
        .unwrap();
    let lazy = lazy_repo
        .create_changeset(Changeset {
            parents: vec![tip],
            author: "t".into(),
            timestamp: 2,
            message: "lazy".into(),
            changes: BTreeMap::from([(
                RepoPath::new("release/a00/note-0001.md").unwrap(),
                FileChange::Modify {
                    content,
                    kind: FileKind::Regular,
                    size: text.len() as u64,
                },
            )]),
            extra: BTreeMap::new(),
        })
        .await
        .unwrap();
    let out = root.path().join("backup");
    let source = Arc::new(ListingRace {
        inner: leep_store::open_blob_store(&site.blobs_url).unwrap(),
        hidden: Default::default(),
    });
    let mut o = opts(&site, &out);
    o.source_blobs = source.clone();
    let outcome = backup::backup(
        o,
        &FastForwardBetween {
            site: site.clone(),
            lazy,
            source,
        },
        quiet(),
    )
    .await
    .unwrap();
    assert!(outcome.ok(), "{:?}", outcome.problems);

    let dest = Site::new(root.path(), "restored").await;
    let restored = backup::restore(restore_opts(&out, &dest), quiet())
        .await
        .unwrap();
    assert!(
        restored.report.as_ref().unwrap().ok(),
        "{:?}",
        restored.report.unwrap().problems
    );
    let path = RepoPath::new("release/a00/note-0001.md").unwrap();
    assert_eq!(
        dest.repo.read_file(lazy, &path).await.unwrap().unwrap().1,
        text
    );
}

/// Deletes every live derived segment blob from the source, as a compactor
/// merge retiring them and a `gc` collecting them during a long blob copy
/// would; before the segments are copied, or after.
struct CollectSegments {
    blobs: Arc<dyn BlobStore>,
    segments: Vec<Hash>,
    before_copy: bool,
}

impl CollectSegments {
    async fn collect(&self) {
        for h in &self.segments {
            self.blobs.delete(h).await.unwrap();
        }
    }
}

#[async_trait]
impl Hooks for CollectSegments {
    async fn after_meta_snapshot(&self, _: &SnapshotInfo) {
        if self.before_copy {
            self.collect().await;
        }
    }
    async fn after_segments_copied(&self) {
        if !self.before_copy {
            self.collect().await;
        }
    }
}

/// The live segments a snapshot names are copied right after it, so `gc`
/// collecting them during the listing copy cannot leave the backup without
/// them; and a backup that misses one, once its family's store feature is
/// recorded, fails its check (the segment may hold the only copy of retired
/// rows).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn live_segments_are_copied_before_gc_can_collect_them() {
    use leep_derive::derived_segments::{
        compact_pass, named_segments, CompactOptions, CompactState, Features, Mode,
    };
    let root = tempfile::tempdir().unwrap();
    let site = Arc::new(Site::new(root.path(), "src").await);
    let (mut tip, _, _) = site.populate().await;
    for i in 0..12 {
        let next = site
            .commit(&[tip], &[("src/n.rs", &format!("fn n{i}() {{}}\n"))], "n")
            .await;
        site.advance("main", next).await;
        tip = next;
    }
    leep_derive::derived::derive::<leep_derive::derived::HistoryTree>(&site.repo, tip)
        .await
        .unwrap();
    let url = site.meta_url.clone();
    let features = Features {
        record: Arc::new(move |name| {
            let url = url.clone();
            Box::pin(async move {
                leep_meta::features::add_store_feature(&url, SchemaMode::RequireCurrent, name).await
            })
        }),
        recorded: Arc::new(|_| Box::pin(async { Ok(false) })),
    };
    let mut st = CompactState::default();
    for _ in 0..8 {
        compact_pass(
            &site.repo,
            &CompactOptions::small(Mode::Retire),
            &mut st,
            Some(&features),
        )
        .await
        .unwrap();
    }
    let named = named_segments(&**site.repo.row_meta()).await.unwrap();
    let segments: Vec<Hash> = named
        .derived
        .iter()
        .flat_map(|(_, _, h)| h.iter().copied())
        .collect();
    assert!(!segments.is_empty());
    let source = leep_store::open_blob_store(&site.blobs_url).unwrap();
    let mut saved = Vec::new();
    for h in &segments {
        saved.push((*h, source.get(h).await.unwrap().unwrap()));
    }

    // Collected after the segments were copied: the backup holds them.
    let out = root.path().join("backup");
    let outcome = backup::backup(
        opts(&site, &out),
        &CollectSegments {
            blobs: source.clone(),
            segments: segments.clone(),
            before_copy: false,
        },
        quiet(),
    )
    .await
    .unwrap();
    assert!(outcome.ok(), "{:?}", outcome.problems);
    assert_eq!(outcome.manifest.blobs.segments_named, named.len() as u64);
    assert_eq!(outcome.manifest.blobs.segments_copied, named.len() as u64);
    let pool =
        leep_store::open_blob_store(&format!("file://{}", out.join("blobs").display())).unwrap();
    for h in &segments {
        assert!(pool.contains(h).await.unwrap(), "{h}");
    }

    // Collected before they could be copied: the check fails.
    for (h, b) in &saved {
        source.put_with_hash(*h, b.clone()).await.unwrap();
    }
    let out = root.path().join("backup2");
    let outcome = backup::backup(
        opts(&site, &out),
        &CollectSegments {
            blobs: source.clone(),
            segments: segments.clone(),
            before_copy: true,
        },
        quiet(),
    )
    .await
    .unwrap();
    assert!(!outcome.ok());
    assert!(
        outcome
            .problems
            .iter()
            .any(|p| p.code == "missing_derived_segment"),
        "{:?}",
        outcome.problems
    );
}
