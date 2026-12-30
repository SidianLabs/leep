//! Corruption-injection tests: damage a store in each way the fault and crash
//! tests could not catch, and check that `verify` names it exactly and
//! `repair` brings the store back (ADR 0025).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use bytes::Bytes;
use leep_core::api::{Authorship, MergeRequest, MergeResponse, RebaseResponse};
use leep_core::memory::{MemoryBlobStore, MemoryMetaStore};
use leep_core::review::{
    Review, Verdict, DELEGATED_ANCESTORS_KIND, DELEGATED_REVIEWER_KIND, REVIEW_KIND,
};
use leep_core::signature::{key_id, Signature, SIGNATURE_KIND};
use leep_core::{
    BlobStore, Changeset, ChangesetId, FileChange, FileKind, Hash, MetaStore, RepoPath, TreeEntry,
};

use super::kinds::{self, BLAME_KIND};
use super::verify::HistoryParts;
use super::*;
use crate::derived::{self, HistoryTree, LastMerge, StoredHistoryNode};
use crate::gc::BLOB_CLAIM;
use crate::signatures::REBASED_ORIGIN_KIND;
use crate::{Repo, SearchQuery};

fn rp(s: &str) -> RepoPath {
    RepoPath::new(s).unwrap()
}

struct World {
    repo: Repo,
    blobs: Arc<MemoryBlobStore>,
    meta: Arc<MemoryMetaStore>,
    /// base, left1, left2, right1, right2, merge, tip
    ids: Vec<ChangesetId>,
    /// The server-made copy of right1 rebased onto left2.
    copy: ChangesetId,
}

impl World {
    fn tip(&self) -> ChangesetId {
        self.ids[6]
    }
}

/// `Some(text)` writes a file, `None` deletes it.
async fn commit(r: &Repo, parents: &[ChangesetId], files: &[(&str, Option<&[u8]>)]) -> ChangesetId {
    let mut changes = BTreeMap::new();
    for (p, c) in files {
        let ch = match c {
            Some(t) => FileChange::Modify {
                content: r.blobs().put(Bytes::copy_from_slice(t)).await.unwrap(),
                kind: FileKind::Regular,
                size: t.len() as u64,
            },
            None => FileChange::Delete,
        };
        changes.insert(rp(p), ch);
    }
    r.create_changeset(Changeset {
        parents: parents.to_vec(),
        author: "t".into(),
        timestamp: 1,
        message: format!("commit {}", changes.len()),
        changes,
        extra: BTreeMap::new(),
    })
    .await
    .unwrap()
}

async fn world() -> World {
    world_with(false).await
}

/// [`world`], its trees left out at create when `lazy` (ADR 0069).
async fn world_with(lazy: bool) -> World {
    let blobs = Arc::new(MemoryBlobStore::new());
    let meta = Arc::new(MemoryMetaStore::new());
    let r = Repo::new(blobs.clone(), meta.clone()).with_lazy_create_trees(lazy);
    let t = |s: &'static str| Some(s.as_bytes());
    let base = commit(
        &r,
        &[],
        &[
            ("a.txt", t("a1\nshared line\n")),
            ("gone.txt", t("gone\n")),
            ("d/x.txt", t("x1\n")),
            ("d/e/y.txt", t("y1\n")),
            ("bin/data.bin", Some(&[0u8, 1, 2, 3, 255][..])),
        ],
    )
    .await;
    let left1 = commit(
        &r,
        &[base],
        &[("a.txt", t("a2\nshared line\n")), ("gone.txt", None)],
    )
    .await;
    let left2 = commit(
        &r,
        &[left1],
        &[("d/x.txt", t("x2 needle\n")), ("l.txt", t("l\n"))],
    )
    .await;
    let right1 = commit(
        &r,
        &[base],
        &[("d/e/y.txt", t("y2\n")), ("r/new.txt", t("n\n"))],
    )
    .await;
    let right2 = commit(&r, &[right1], &[("r/new.txt", None), ("r2.txt", t("r2\n"))]).await;
    let merged = match r
        .merge(MergeRequest {
            parents: [left2, right2],
            message: "merge".into(),
            authorship: Authorship {
                author: "m".into(),
                timestamp: Some(5),
            },
            extra: BTreeMap::new(),
        })
        .await
        .unwrap()
    {
        MergeResponse::Merged { id } => id,
        other => panic!("expected a clean merge: {other:?}"),
    };
    let tip = commit(
        &r,
        &[merged],
        &[("d/e/y.txt", None), ("final.txt", t("fin\n"))],
    )
    .await;
    let ids = vec![base, left1, left2, right1, right2, merged, tip];
    let copy = match r.rebase(right1, left2).await.unwrap() {
        RebaseResponse::Rebased { id } => id,
        other => panic!("expected a clean rebase: {other:?}"),
    };

    assert!(meta.cas_ref("main", None, Some(tip)).await.unwrap());
    assert!(meta.cas_ref("feature", None, Some(left2)).await.unwrap());
    assert!(meta
        .cas_ref("feature", Some(left2), Some(right2))
        .await
        .unwrap());
    assert!(meta
        .cas_ref("feature", Some(right2), Some(left2))
        .await
        .unwrap());

    // Warm every kind a server would have derived by now.
    for id in ids.iter().copied().chain([copy]) {
        derived::derive::<HistoryTree>(&r, id).await.unwrap();
        derived::derive::<LastMerge>(&r, id).await.unwrap();
        derived::derive::<derived::LogFilterIndex>(&r, id)
            .await
            .unwrap();
    }
    r.derive_search(tip).await.unwrap();
    r.derive_search(left2).await.unwrap();
    for (id, path) in [(tip, "a.txt"), (tip, "d/x.txt"), (left2, "a.txt")] {
        r.blame(id, &rp(path)).await.unwrap();
    }
    let sig = Signature {
        key_id: key_id(&[7; 32]),
        public_key: [7; 32],
        sig: [9; 64],
    };
    r.put_signature(base, &sig).await.unwrap();
    r.put_review(
        tip,
        &Review {
            reviewer: "alice".into(),
            verdict: Verdict::Approve,
            comment: "ok".into(),
            timestamp: 3,
        },
        leep_core::review_index::Posted::Listed,
    )
    .await
    .unwrap();
    let hashes: Vec<Hash> = blobs
        .list_page(None, usize::MAX)
        .await
        .unwrap()
        .into_iter()
        .map(|m| m.hash)
        .collect();
    r.missing_blobs(&hashes).await.unwrap();
    World {
        repo: r,
        blobs,
        meta,
        ids,
        copy,
    }
}

fn full() -> VerifyOptions {
    VerifyOptions {
        full: true,
        rehash: true,
        ..VerifyOptions::default()
    }
}

async fn run_verify(w: &World, opts: &VerifyOptions) -> VerifyReport {
    verify(&w.repo, opts, &Quiet).await.unwrap()
}

async fn assert_clean(w: &World) {
    for opts in [full(), VerifyOptions::default()] {
        let r = run_verify(w, &opts).await;
        assert!(r.ok(), "expected a clean store, found: {:#?}", r.problems);
    }
}

fn codes(r: &VerifyReport) -> Vec<&'static str> {
    r.problems.iter().map(|p| p.code).collect()
}

fn only<'a>(r: &'a VerifyReport, code: &str) -> &'a Problem {
    let found: Vec<_> = r.problems.iter().filter(|p| p.code == code).collect();
    assert_eq!(found.len(), 1, "want one {code} in {:#?}", r.problems);
    found[0]
}

/// Every derived row, ref, ref log entry and blob: what a read-only command
/// must leave exactly as it found it.
async fn snapshot(w: &World) -> String {
    let mut out = meta_snapshot(w).await;
    for m in w.blobs.list_page(None, usize::MAX).await.unwrap() {
        out.push_str(&format!("blob {} {}\n", m.hash, m.size));
    }
    out
}

/// [`snapshot`] without the blobs.
async fn meta_snapshot(w: &World) -> String {
    let mut out = String::new();
    let mut names: Vec<&str> = kinds::kinds().iter().map(|k| k.name).collect();
    names.push(BLAME_KIND);
    for kind in names {
        for (k, v) in w.meta.list_derived(kind, None, usize::MAX).await.unwrap() {
            out.push_str(&format!("{kind} {k} {v:?}\n"));
        }
    }
    for (name, id) in w.meta.list_refs().await.unwrap() {
        out.push_str(&format!("ref {name} {id}\n"));
    }
    for e in w.meta.ref_log(None, None, usize::MAX).await.unwrap() {
        out.push_str(&format!("log {e:?}\n"));
    }
    out
}

async fn row(w: &World, kind: &str, key: &Hash) -> Bytes {
    w.meta.get_derived(kind, key).await.unwrap().expect("row")
}

async fn put_row(w: &World, kind: &str, key: &Hash, v: impl Into<Bytes>) {
    w.meta.put_derived(kind, key, v.into()).await.unwrap();
}

fn flip(b: &Bytes) -> Bytes {
    let mut v = b.to_vec();
    let last = v.len() - 1;
    v[last] ^= 1;
    Bytes::from(v)
}

async fn rederive_kinds(w: &World, kinds: &[&'static str], dry_run: bool) -> RederiveReport {
    rederive(
        &w.repo,
        &RederiveOptions {
            kinds: kinds.to_vec(),
            scope: Scope::All,
            dry_run,
            max_problems: 1000,
            jobs: 4,
            missing_only: false,
        },
        &Quiet,
    )
    .await
    .unwrap()
}

// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_healthy_store_verifies_clean_and_verify_writes_nothing() {
    let w = world().await;
    let before = snapshot(&w).await;
    for opts in [full(), VerifyOptions::default()] {
        let r = run_verify(&w, &opts).await;
        assert!(r.ok(), "{:#?}", r.problems);
        assert_eq!(r.refs, ["feature", "main"]);
        assert!(r.stats.changesets_reachable >= 7);
        assert!(r.stats.tree_nodes > 5);
        assert!(r.stats.blobs_checked > 5);
        assert!(r.stats.reflog_entries >= 4);
    }
    let r = run_verify(&w, &full()).await;
    assert_eq!(
        r.stats.changesets_other, 1,
        "the rebased copy, found by --full"
    );
    assert_eq!(r.stats.blobs_rehashed, r.stats.blobs_checked);
    assert!(r.stats.bytes_rehashed > 0);
    for kind in [
        "generation",
        "skiplist",
        "last_merge-v1",
        "root_tree",
        "history-tree-v4",
    ] {
        assert!(
            r.derived[kind].checked >= 8,
            "{kind}: {:?}",
            r.derived[kind]
        );
        assert_eq!(r.derived[kind].mismatched, 0);
    }
    for kind in [
        "blob-trigrams-v2",
        "tree-trigrams-v2",
        "history-node-v4",
        "blame-v3",
        "signature-v1",
        "review-v1",
        "rebased-origin-v1",
        "blob-claim-v1",
    ] {
        assert!(r.derived[kind].checked > 0, "{kind} was not checked");
    }
    assert_eq!(snapshot(&w).await, before, "verify is read-only");
}

#[tokio::test]
async fn a_missing_blob_is_named_with_its_changeset_and_path() {
    let w = world().await;
    let victim = Hash::of_blob(b"x1\n");
    w.blobs.delete(&victim).await.unwrap();
    let r = run_verify(&w, &VerifyOptions::default()).await;
    let p = only(&r, "missing_blob");
    assert_eq!(p.key.as_deref(), Some(victim.to_hex().as_str()));
    assert_eq!(p.changeset.as_deref(), Some(w.ids[0].to_string().as_str()));
    assert_eq!(p.path.as_deref(), Some("d/x.txt"));
    assert_eq!(r.problems.len(), 1, "{:#?}", r.problems);
    // Only the refs asked for are walked; `feature` also contains the blob.
    let one = VerifyOptions {
        refs: vec!["feature".into()],
        ..VerifyOptions::default()
    };
    assert_eq!(codes(&run_verify(&w, &one).await), ["missing_blob"]);
}

#[tokio::test]
async fn a_blob_with_wrong_bytes_needs_rehash_to_be_seen() {
    let w = world().await;
    let victim = Hash::of_blob(b"y1\n");
    w.blobs.delete(&victim).await.unwrap();
    w.blobs
        .put_with_hash(victim, Bytes::from_static(b"y?\n"))
        .await
        .unwrap();
    let cheap = run_verify(&w, &VerifyOptions::default()).await;
    assert!(
        !codes(&cheap).contains(&"corrupt_blob"),
        "existence is all the default checks"
    );
    let r = run_verify(&w, &full()).await;
    let p = only(&r, "corrupt_blob");
    assert_eq!(p.key.as_deref(), Some(victim.to_hex().as_str()));
    assert_eq!(p.path.as_deref(), Some("d/e/y.txt"));

    // Right bytes for another blob but the wrong length for the entry.
    let w = world().await;
    let victim = Hash::of_blob(b"x1\n");
    w.blobs.delete(&victim).await.unwrap();
    w.blobs
        .put_with_hash(victim, Bytes::from_static(b"x1\n"))
        .await
        .unwrap();
    assert!(run_verify(&w, &full()).await.ok());
}

#[tokio::test]
async fn a_damaged_tree_node_is_named_with_its_changeset_and_directory() {
    let w = world().await;
    let root = w.repo.root_tree(w.ids[0]).await.unwrap();
    let TreeEntry::Dir { tree: d } = w.repo.read_tree(root).await.unwrap().entries["d"].clone()
    else {
        panic!("d is a directory")
    };
    // Flip one byte, keep the address.
    let bytes = w.blobs.get(&d).await.unwrap().unwrap();
    let mut bad = bytes.to_vec();
    bad[0] ^= 0x40;
    w.blobs.delete(&d).await.unwrap();
    w.blobs.put_with_hash(d, Bytes::from(bad)).await.unwrap();
    let r = run_verify(&w, &VerifyOptions::default()).await;
    let p = r
        .problems
        .iter()
        .find(|p| p.code == "corrupt_tree")
        .unwrap_or_else(|| panic!("{:#?}", r.problems));
    assert_eq!(p.key.as_deref(), Some(d.to_hex().as_str()));
    assert_eq!(p.path.as_deref(), Some("d"));
    assert_eq!(p.changeset.as_deref(), Some(w.ids[0].to_string().as_str()));

    // Gone entirely.
    let w = world().await;
    w.blobs.delete(&d).await.unwrap();
    let r = run_verify(&w, &VerifyOptions::default()).await;
    let p = r
        .problems
        .iter()
        .find(|p| p.code == "missing_tree")
        .unwrap_or_else(|| panic!("{:#?}", r.problems));
    assert_eq!(p.path.as_deref(), Some("d"));
    assert_eq!(p.changeset.as_deref(), Some(w.ids[0].to_string().as_str()));
}

#[tokio::test]
async fn a_missing_changeset_is_reported_with_the_child_that_needs_it() {
    let w = world().await;
    let (left1, left2) = (w.ids[1], w.ids[2]);
    assert!(w.meta.remove_changeset(&left1));
    let r = run_verify(&w, &full()).await;
    let p = only(&r, "missing_changeset");
    assert_eq!(p.key.as_deref(), Some(left1.0.to_hex().as_str()));
    assert_eq!(p.changeset.as_deref(), Some(left2.to_string().as_str()));
    // Rows that need the lost parent are skipped, not reported wrong. Blame
    // rows that credit the lost changeset really are wrong.
    for p in r.problems.iter().filter(|p| p.code == "derived_mismatch") {
        assert_eq!(p.kind.as_deref(), Some("blame-v3"), "{:#?}", r.problems);
    }
    assert!(r.derived["generation"].skipped >= 1);
    let p = only(&r, "stored_parent_missing");
    assert_eq!(p.changeset.as_deref(), Some(left2.to_string().as_str()));
}

/// A stored changeset no ref reaches whose parent is gone: what a
/// changeset sweep deleting parents before children would leave (ADR
/// 0059). The default sample mode finds it.
#[tokio::test]
async fn a_stored_changeset_with_a_deleted_parent_is_reported() {
    let w = world().await;
    let x = commit(&w.repo, &[w.ids[0]], &[("x.txt", Some(b"x"))]).await;
    let y = commit(&w.repo, &[x], &[("y.txt", Some(b"y"))]).await;
    assert_clean(&w).await;
    assert_eq!(w.meta.delete_changesets(&[x], &[]).await.unwrap(), 1);
    let r = run_verify(&w, &VerifyOptions::default()).await;
    let p = only(&r, "stored_parent_missing");
    assert_eq!(p.changeset.as_deref(), Some(y.to_string().as_str()));
    assert_eq!(p.key.as_deref(), Some(x.0.to_hex().as_str()));
}

#[tokio::test]
async fn every_per_changeset_kind_is_checked_by_recomputation_and_repaired() {
    for (kind, victim) in [
        ("generation", 2),
        ("skiplist", 2),
        ("last_merge-v1", 5),
        ("root_tree", 2),
        ("history-tree-v4", 2),
    ] {
        let w = world().await;
        let id = w.ids[victim];
        let good = row(&w, kind, &id.0).await;
        put_row(&w, kind, &id.0, flip(&good)).await;

        let r = run_verify(&w, &full()).await;
        let p = only(&r, "derived_mismatch");
        assert_eq!(p.kind.as_deref(), Some(kind), "{:#?}", r.problems);
        assert_eq!(p.key.as_deref(), Some(id.0.to_hex().as_str()));
        assert_eq!(p.changeset.as_deref(), Some(id.to_string().as_str()));
        // A bad pointer can also lead nowhere; nothing else may be reported,
        // and in particular nothing for rows derived from the damaged one.
        for other in &r.problems {
            assert_eq!(other.changeset.as_deref(), Some(id.to_string().as_str()));
        }
        assert!(r.problems.len() <= 2, "{kind}: {:#?}", r.problems);

        // A dry run reports and writes nothing.
        let before = snapshot(&w).await;
        let dry = rederive_kinds(&w, &[kind], true).await;
        assert!(dry.dry_run);
        assert_eq!(dry.changed(), 1, "{kind}: {:#?}", dry.kind_reports);
        assert_eq!(snapshot(&w).await, before);

        let fixed = rederive_kinds(&w, &[kind], false).await;
        assert_eq!(fixed.changed(), 1, "{kind}: {:#?}", fixed.kind_reports);
        assert_eq!(fixed.failed(), 0);
        assert_eq!(row(&w, kind, &id.0).await, good, "{kind} is back");
        assert_clean(&w).await;
        assert_eq!(rederive_kinds(&w, &[kind], false).await.changed(), 0);
    }
}

/// A skiplist row that does not decode (short, generations not descending,
/// naming its own changeset), which reads compute past, is still reported
/// by `verify --full` and rewritten by repair: both compare the stored row
/// itself.
#[tokio::test]
async fn a_skiplist_row_that_does_not_decode_is_reported_and_repaired() {
    let entry = |b: u8, generation: u64| derived::SkipEntry {
        id: ChangesetId(Hash([b; 32])),
        generation,
    };
    for way in 0..3 {
        let w = world().await;
        let id = w.ids[2];
        let good = row(&w, "skiplist", &id.0).await;
        let bad = match way {
            0 => Bytes::from_static(b"bad"),
            1 => derived::Skiplist::encode(&[entry(1, 3), entry(2, 5)]),
            _ => {
                let mut own = good.to_vec();
                own[..32].copy_from_slice(id.0.as_bytes());
                Bytes::from(own)
            }
        };
        assert!(derived::Skiplist::decode_of(id, &bad).is_err());
        put_row(&w, "skiplist", &id.0, bad).await;

        let r = run_verify(&w, &full()).await;
        let p = only(&r, "derived_mismatch");
        assert_eq!(
            p.kind.as_deref(),
            Some("skiplist"),
            "way {way}: {:#?}",
            r.problems
        );
        assert_eq!(p.changeset.as_deref(), Some(id.to_string().as_str()));

        let fixed = rederive_kinds(&w, &["skiplist"], false).await;
        assert_eq!(fixed.changed(), 1, "way {way}: {:#?}", fixed.kind_reports);
        assert_eq!(row(&w, "skiplist", &id.0).await, good, "way {way}");
        assert_clean(&w).await;
    }
}

/// A generation row that does not decode is reported by `verify --full`
/// even after the server computed the true value past it and keeps it in
/// its cache, and repair rewrites it: both read the stored row.
#[tokio::test]
async fn a_generation_row_that_does_not_decode_is_reported_though_cached() {
    let w = world().await;
    let id = w.ids[2];
    let good = row(&w, "generation", &id.0).await;
    put_row(&w, "generation", &id.0, Bytes::from_static(b"bad")).await;
    let server = Repo::new(w.repo.blobs().clone(), w.repo.meta().clone());
    let g = server.generation(id).await.unwrap();
    assert_eq!(g.to_be_bytes().to_vec(), good.to_vec());
    assert_eq!(server.cached_generation(id), Some(g));
    let r = verify(&server, &full(), &Quiet).await.unwrap();
    let p = only(&r, "derived_mismatch");
    assert_eq!(p.kind.as_deref(), Some("generation"), "{:#?}", r.problems);
    assert_eq!(p.changeset.as_deref(), Some(id.to_string().as_str()));
    let fixed = rederive(
        &server,
        &RederiveOptions {
            kinds: vec!["generation"],
            scope: Scope::All,
            dry_run: false,
            max_problems: 1000,
            jobs: 4,
            missing_only: false,
        },
        &Quiet,
    )
    .await
    .unwrap();
    assert_eq!(fixed.changed(), 1, "{:#?}", fixed.kind_reports);
    assert_eq!(row(&w, "generation", &id.0).await, good);
    assert_clean(&w).await;
}

/// A root_tree row that does not decode is reported by `verify --full`, and
/// by nothing else, even after the server computed the true root past it
/// and keeps it in its cache; repair rewrites it. Both read the stored row.
#[tokio::test]
async fn a_root_tree_row_that_does_not_decode_is_reported_though_cached() {
    let w = world().await;
    let id = w.ids[2];
    let good = row(&w, "root_tree", &id.0).await;
    put_row(&w, "root_tree", &id.0, Bytes::from_static(b"bad")).await;
    let server = Repo::new(w.repo.blobs().clone(), w.repo.meta().clone());
    let root = server.root_tree(id).await.unwrap();
    assert_eq!(root.as_bytes().to_vec(), good.to_vec());
    assert_eq!(server.cached_root(id), Some(root));
    let r = verify(&server, &full(), &Quiet).await.unwrap();
    let p = only(&r, "derived_mismatch");
    assert_eq!(p.kind.as_deref(), Some("root_tree"), "{:#?}", r.problems);
    assert_eq!(p.changeset.as_deref(), Some(id.to_string().as_str()));
    assert_eq!(r.problems.len(), 1, "{:#?}", r.problems);
    let fixed = rederive(
        &server,
        &RederiveOptions {
            kinds: vec!["root_tree"],
            scope: Scope::All,
            dry_run: false,
            max_problems: 1000,
            jobs: 4,
            missing_only: false,
        },
        &Quiet,
    )
    .await
    .unwrap();
    assert_eq!(fixed.changed(), 1, "{:#?}", fixed.kind_reports);
    assert_eq!(row(&w, "root_tree", &id.0).await, good);
    assert_clean(&w).await;
}

#[tokio::test]
async fn a_damaged_tip_row_is_found_by_the_default_sample() {
    let w = world().await;
    let tip = w.tip();
    let good = row(&w, "generation", &tip.0).await;
    put_row(&w, "generation", &tip.0, flip(&good)).await;
    let r = run_verify(
        &w,
        &VerifyOptions {
            sample: 1,
            ..VerifyOptions::default()
        },
    )
    .await;
    assert_eq!(
        only(&r, "derived_mismatch").kind.as_deref(),
        Some("generation")
    );
}

#[tokio::test]
async fn a_damaged_generation_does_not_blame_the_rows_derived_from_it() {
    // Children recorded the parent's generation in their skiplists; with the
    // parent's row damaged they must still be judged against the true value.
    let w = world().await;
    let id = w.ids[1];
    put_row(&w, "generation", &id.0, 99u64.to_be_bytes().to_vec()).await;
    let r = run_verify(&w, &full()).await;
    assert_eq!(r.problems.len(), 1, "{:#?}", r.problems);
    assert_eq!(r.problems[0].kind.as_deref(), Some("generation"));
    assert!(r.problems[0].message.contains("stored 99, recomputed 2"));
    // Repairing only skiplist still checks generation first.
    let fixed = rederive_kinds(&w, &["skiplist"], false).await;
    assert!(fixed.kinds.contains(&"generation".to_string()));
    assert_clean(&w).await;
}

#[tokio::test]
async fn a_damaged_history_pointer_or_node_is_found_and_rewritten() {
    // A pack whose root is a node that does not exist.
    let w = world().await;
    let id = w.ids[2];
    let nowhere = derived::NodeRef {
        cs: ChangesetId(Hash([0xAB; 32])),
        part: 0,
        idx: 0,
    };
    let pack = derived::history_pack::PackBuilder::new(id).finish(nowhere);
    put_row(&w, "history-tree-v4", &id.0, pack.value).await;
    let r = run_verify(&w, &VerifyOptions::default()).await;
    assert!(codes(&r).contains(&"derived_mismatch"), "{:#?}", r.problems);
    assert!(codes(&r).contains(&"missing_history_node"));
    rederive_kinds(&w, &["history-tree-v4"], false).await;
    assert_clean(&w).await;

    // A part whose bytes no longer match its checksum.
    let (w, _) = wide_world().await;
    let rows = w
        .meta
        .list_derived("history-node-v4", None, usize::MAX)
        .await
        .unwrap();
    let (key, value) = rows.first().expect("a pack of several parts").clone();
    put_row(&w, "history-node-v4", &key, flip(&value)).await;
    for opts in [VerifyOptions::default(), full()] {
        let r = run_verify(&w, &opts).await;
        assert!(
            codes(&r).contains(&"corrupt_history_node"),
            "{:#?}",
            r.problems
        );
    }
    let fixed = rederive_kinds(&w, &["history-tree-v4"], false).await;
    assert_eq!(fixed.failed(), 0, "{:#?}", fixed.problems);
    assert_eq!(row(&w, "history-node-v4", &key).await, value);
    assert_clean(&w).await;
}

/// The world plus a directory wide enough that its history node is split,
/// and the key of a part of the pack that holds its chunks.
async fn wide_world() -> (World, Hash) {
    let mut w = world().await;
    let names: Vec<String> = (0..100).map(|i| format!("w/f{i:03}")).collect();
    let files: Vec<(&str, Option<&[u8]>)> = names
        .iter()
        .map(|n| (n.as_str(), Some(&b"w\n"[..])))
        .collect();
    let wide = commit(&w.repo, &[w.tip()], &files).await;
    let tip = commit(&w.repo, &[wide], &[("w/f050", Some(b"changed\n"))]).await;
    assert!(w
        .meta
        .cas_ref("main", Some(w.tip()), Some(tip))
        .await
        .unwrap());
    w.ids.push(wide);
    w.ids[6] = tip;
    w.repo.last_change(tip, "w/f050").await.unwrap();
    let pack = w
        .meta
        .get_derived("history-tree-v4", &wide.0)
        .await
        .unwrap()
        .unwrap();
    let decoded = derived::history_pack::decode_part(&pack, wide, 0).unwrap();
    let split = decoded
        .nodes
        .iter()
        .find_map(|(n, _)| match n {
            derived::history_pack::RawNode::Ready(StoredHistoryNode::Split(refs)) => {
                Some(refs.clone())
            }
            _ => None,
        })
        .expect("a split node");
    let chunk = split
        .iter()
        .map(|r| r.node)
        .find(|r| r.part != 0)
        .expect("a chunk outside part 0");
    (w, derived::history_pack::part_key(wide, chunk.part))
}

#[tokio::test]
async fn a_damaged_or_missing_history_chunk_is_found_and_rewritten() {
    let (w, chunk) = wide_world().await;
    assert_clean(&w).await;
    let value = row(&w, "history-node-v4", &chunk).await;

    put_row(&w, "history-node-v4", &chunk, flip(&value)).await;
    let r = run_verify(&w, &full()).await;
    assert!(
        r.problems
            .iter()
            .all(|p| p.code == "corrupt_history_node" && p.key == Some(chunk.to_hex())),
        "{:#?}",
        r.problems
    );
    assert!(!r.problems.is_empty());
    let fixed = rederive_kinds(&w, &["history-tree-v4"], false).await;
    assert_eq!(fixed.failed(), 0, "{:#?}", fixed.problems);
    assert_eq!(row(&w, "history-node-v4", &chunk).await, value);
    assert_clean(&w).await;

    // Gone altogether: only the walk from the history roots can notice.
    let rows = w
        .meta
        .list_derived("history-node-v4", None, usize::MAX)
        .await
        .unwrap();
    w.meta.delete_derived_kind("history-node-v4").await.unwrap();
    for (k, v) in rows.into_iter().filter(|(k, _)| *k != chunk) {
        put_row(&w, "history-node-v4", &k, v).await;
    }
    let r = run_verify(&w, &full()).await;
    let p = only(&r, "missing_history_node");
    assert_eq!(p.key, Some(chunk.to_hex()));
    assert_eq!(r.problems.len(), 1, "{:#?}", r.problems);
    rederive_kinds(&w, &["history-tree-v4"], false).await;
    assert_eq!(row(&w, "history-node-v4", &chunk).await, value);
    assert_clean(&w).await;
}

/// A later part of a history pack whose checksum holds, but that says
/// something else than the history does, or no longer decodes, is reported
/// once, at the changeset that wrote it, and rederiving the pack writes it
/// again.
#[tokio::test]
async fn a_sound_history_part_with_other_content_is_found_once() {
    use derived::history_pack::{canonical, decode_part, part_identity, sealed};
    let (w, _) = wide_world().await;
    let kind = "history-node-v4";
    let rows = w.meta.list_derived(kind, None, usize::MAX).await.unwrap();
    assert!(rows.len() > 1);
    // Each with one bit changed, the last with which it decodes and the last
    // with which it does not.
    let changed = |decodes: bool| -> Vec<(ChangesetId, Hash, Bytes)> {
        (rows.iter())
            .map(|(key, value)| {
                let (cs, part) = part_identity(value).unwrap();
                let rest = canonical(value).unwrap().into_owned();
                let other = (0..rest.len() * 8).rev().find_map(|bit| {
                    let mut rest = rest.clone();
                    rest[bit / 8] ^= 1 << (bit % 8);
                    let value = sealed(cs, part, &rest);
                    (decode_part(&value, cs, part).is_ok() == decodes).then_some(value)
                });
                (cs, *key, other.expect("no bit to change"))
            })
            .collect()
    };
    let same = |r: &VerifyReport, want: &[&(ChangesetId, Hash, Bytes)]| {
        let mut found: Vec<_> = (r.problems.iter())
            .map(|p| (p.code, p.kind.clone(), p.key.clone(), p.changeset.clone()))
            .collect();
        let mut want: Vec<_> = (want.iter())
            .map(|(cs, key, _)| {
                let key = Some(key.to_hex());
                let cs = Some(cs.to_string());
                ("derived_mismatch", Some(kind.to_string()), key, cs)
            })
            .collect();
        found.sort();
        want.sort();
        assert_eq!(found, want, "{:#?}", r.problems);
    };
    for other in [changed(true), changed(false)] {
        for one in &other {
            put_row(&w, kind, &one.1, one.2.clone()).await;
            same(&run_verify(&w, &full()).await, &[one]);
            let fixed = rederive_kinds(&w, &["history-tree-v4"], false).await;
            assert_eq!(fixed.failed(), 0, "{:#?}", fixed.problems);
            assert_clean(&w).await;
        }
        for (_, key, value) in &other {
            put_row(&w, kind, key, value.clone()).await;
        }
        let all: Vec<_> = other.iter().collect();
        same(&run_verify(&w, &full()).await, &all);
        rederive_kinds(&w, &["history-tree-v4"], false).await;
        let now = w.meta.list_derived(kind, None, usize::MAX).await.unwrap();
        assert_eq!(now, rows);
        assert_clean(&w).await;
    }
}

/// The history parts a verify keeps answer without another read, and never
/// for a row written since: one read again takes the kept one's place, and
/// if it is another, or damaged, the rest of what is kept goes too.
#[tokio::test]
async fn history_parts_kept_give_way_to_a_row_written_since() {
    let (w, chunk) = wide_world().await;
    let wide = w.ids[7];
    let pack = row(&w, "history-tree-v4", &wide.0).await;
    let value = row(&w, "history-node-v4", &chunk).await;
    let (cs, part) = derived::history_pack::part_identity(&value).unwrap();
    assert_eq!(cs, wide);
    let first = derived::NodeRef {
        cs,
        part: 0,
        idx: 0,
    };
    let other = derived::NodeRef { part, ..first };
    let empty: &dyn MetaStore = &MemoryMetaStore::new();
    let meta: &dyn MetaStore = &*w.meta;

    // Kept: the second time neither needs the store.
    let mut parts = HistoryParts::default();
    assert!(parts.row(empty, first).await.is_err(), "nothing kept yet");
    let read = (
        parts.row(meta, first).await.unwrap(),
        parts.row(meta, other).await.unwrap(),
    );
    assert!(parts.held_bytes() > pack.len());
    let kept = (
        parts.row(empty, first).await.unwrap(),
        parts.row(empty, other).await.unwrap(),
    );
    assert_eq!(kept, read);

    // The same row read again changes nothing.
    parts.read_again(wide, &pack);
    assert_eq!(parts.row(empty, other).await.unwrap(), read.1);

    // Another pack of the same changeset: its nodes, and none of the old.
    let mut b = derived::history_pack::PackBuilder::new(wide);
    let none = StoredHistoryNode::Flat(Default::default());
    let root = b.stage(none.clone(), None);
    parts.read_again(wide, &b.finish(root).value);
    let now = parts.row(empty, first).await.unwrap();
    assert_eq!(now, derived::history_pack::RawNode::Ready(none));
    let e = parts.row(empty, other).await.unwrap_err();
    assert!(e.to_string().contains("missing"), "{e}");

    // A damaged one: read from the store, where the damage is reported.
    parts.read_again(wide, &pack);
    parts.row(meta, other).await.unwrap();
    parts.read_again(wide, &flip(&pack));
    assert!(parts.row(empty, first).await.is_err());
    assert!(parts.row(empty, other).await.is_err());
    put_row(&w, "history-node-v4", &chunk, flip(&value)).await;
    let e = parts.row(meta, other).await.unwrap_err();
    assert!(e.to_string().contains("corrupt history node"), "{e}");
    let e = parts.row(meta, other).await.unwrap_err();
    assert!(e.to_string().contains("corrupt history node"), "{e}");

    // One whose checksum holds while a node in it does not decode: damage
    // for the sound node beside that one too.
    let mut b = derived::history_pack::PackBuilder::new(wide);
    let root = b.stage(StoredHistoryNode::Flat(Default::default()), None);
    b.stage(StoredHistoryNode::Flat(Default::default()), None);
    let two = b.finish(root).value;
    let mut rest = derived::history_pack::canonical(&two).unwrap().into_owned();
    let tag = rest.len() - 2;
    rest[tag] = 9;
    let bad = derived::history_pack::part0_from_rest(wide, &rest);
    put_row(&w, "history-tree-v4", &wide.0, bad.to_vec()).await;
    let mut parts = HistoryParts::default();
    for _ in 0..2 {
        let e = parts.row(meta, first).await.unwrap_err();
        assert!(e.to_string().contains("unknown node tag"), "{e}");
        parts.read_again(wide, &bad);
    }
    assert_eq!(parts.held_bytes(), 0);
}

/// What a verify keeps of history parts stays within 64 MiB, and a part
/// that takes over half of that is not kept.
#[tokio::test]
async fn history_parts_kept_stay_within_their_bytes() {
    // The pack of one empty node, its table naming `ids` changesets: about
    // 64 bytes each as kept.
    let pack = |i: u64, ids: u64| {
        let cs = ChangesetId(Hash::of_blob(&i.to_le_bytes()));
        let mut b = derived::history_pack::PackBuilder::new(cs);
        let root = b.stage(StoredHistoryNode::Flat(Default::default()), None);
        let small = b.finish(root).value;
        let small = derived::history_pack::canonical(&small).unwrap();
        assert_eq!(small[0], 0, "a table of none");
        let mut rest = vec![ids as u8 | 0x80, (ids >> 7) as u8 | 0x80, (ids >> 14) as u8];
        assert!(rest[2] < 0x80);
        for id in 0..ids {
            rest.extend_from_slice(&id.to_le_bytes());
            rest.extend_from_slice(&[7; 24]);
        }
        rest.extend_from_slice(&small[1..]);
        (cs, derived::history_pack::part0_from_rest(cs, &rest))
    };
    let first = |cs| derived::NodeRef {
        cs,
        part: 0,
        idx: 0,
    };
    let meta = MemoryMetaStore::new();
    let mut parts = HistoryParts::default();

    let (cs, over) = pack(0, 600_000);
    let store = meta.put_derived("history-tree-v4", &cs.0, over.clone());
    store.await.unwrap();
    parts.row(&meta, first(cs)).await.unwrap();
    assert_eq!(parts.held_bytes(), 0, "read, not kept");
    parts.read_again(cs, &over);
    assert_eq!(parts.held_bytes(), 0, "nor when read again");

    let mut most = 0;
    for i in 1..=10 {
        let (cs, value) = pack(i, 250_000);
        let store = meta.put_derived("history-tree-v4", &cs.0, value.clone());
        store.await.unwrap();
        if i % 2 == 0 {
            parts.read_again(cs, &value);
        } else {
            parts.row(&meta, first(cs)).await.unwrap();
        }
        assert!(parts.held_bytes() <= 64 << 20, "after {i}");
        most = most.max(parts.held_bytes());
    }
    assert!(most > 32 << 20, "several are kept: {most}");
}

/// The nodes of a changeset's history are looked up in the row the verify
/// just read for it, not in another read or kept since before that: the
/// store may give another one, as when it was written again in between.
#[tokio::test]
async fn a_history_row_is_checked_with_its_own_nodes() {
    let (w, _) = wide_world().await;
    let tip = w.tip();
    let stored = row(&w, "history-tree-v4", &tip.0).await;
    let mut b = derived::history_pack::PackBuilder::new(tip);
    let gone = derived::ChunkRef {
        first: "a".into(),
        node: derived::NodeRef {
            cs: w.ids[7],
            part: 0,
            idx: 9999,
        },
    };
    let root = b.stage(StoredHistoryNode::Split(vec![gone]), None);
    let other = b.finish(root).value;
    let at = |row: &[u8]| derived::history_pack::decode_root(tip, row).unwrap();
    assert_eq!(at(&stored), at(&other), "both are asked for the same node");
    let meta = Arc::new(Estimated {
        inner: w.meta.clone(),
        scale: 1.0,
        exact: Default::default(),
        alone: Some(("history-tree-v4", tip.0, other)),
    });
    let repo = Repo::new(w.blobs.clone(), meta);
    let r = verify(&repo, &full(), &Quiet).await.unwrap();
    assert!(r.ok(), "{:#?}", r.problems);
}

#[tokio::test]
async fn dropping_the_retired_history_indexes_removes_only_their_rows() {
    let (w, _) = wide_world().await;
    let current = w
        .meta
        .list_derived("history-node-v4", None, usize::MAX)
        .await
        .unwrap();
    assert!(!current.is_empty());
    for (tree, node) in [
        ("history-tree-v1", "history-node-v1"),
        ("history-tree-v2", "history-node-v2"),
        ("history-tree-v3", "history-node-v3"),
    ] {
        put_row(&w, tree, &w.tip().0, vec![7; 32]).await;
        put_row(&w, node, &Hash([7; 32]), vec![0]).await;
        let report = drop_kinds(&w.repo, &[tree], false, &Quiet).await.unwrap();
        assert_eq!(report.rows[tree], 1);
        assert_eq!(report.rows[node], 1);
        for kind in [tree, node] {
            assert!(w.meta.list_derived(kind, None, 1).await.unwrap().is_empty());
        }
        assert_eq!(
            w.meta
                .list_derived("history-node-v4", None, usize::MAX)
                .await
                .unwrap(),
            current
        );
    }
}

#[tokio::test]
async fn rederiving_root_trees_restores_damaged_tree_nodes() {
    let w = world().await;
    let root = w.repo.root_tree(w.ids[0]).await.unwrap();
    let TreeEntry::Dir { tree: d } = w.repo.read_tree(root).await.unwrap().entries["d"].clone()
    else {
        panic!("d is a directory")
    };
    w.blobs.delete(&d).await.unwrap();
    assert!(!run_verify(&w, &VerifyOptions::default()).await.ok());
    let fixed = rederive_kinds(&w, &["root_tree"], false).await;
    assert_eq!(fixed.changed(), 0, "the rows were right; the node was not");
    assert_eq!(fixed.failed(), 0, "{:#?}", fixed.problems);
    assert_clean(&w).await;
}

/// Reads of `bad` fail the way a pack entry that does not decode does; the
/// rest passes through. `contains` only consults the index, as a pack does.
struct UndecodablePack {
    inner: Arc<MemoryBlobStore>,
    bad: Vec<Hash>,
}

#[async_trait::async_trait]
impl leep_core::BlobStore for UndecodablePack {
    async fn put_with_hash(&self, hash: Hash, data: Bytes) -> leep_core::Result<()> {
        self.inner.put_with_hash(hash, data).await
    }

    async fn get(&self, hash: &Hash) -> leep_core::Result<Option<Bytes>> {
        if self.bad.contains(hash) {
            return Err(leep_core::Error::Storage(format!(
                "corrupt packed object {hash} in pack p1: frame does not decode"
            )));
        }
        self.inner.get(hash).await
    }

    async fn contains(&self, hash: &Hash) -> leep_core::Result<bool> {
        self.inner.contains(hash).await
    }

    async fn list_page(
        &self,
        after: Option<Hash>,
        limit: usize,
    ) -> leep_core::Result<Vec<leep_core::BlobMeta>> {
        self.inner.list_page(after, limit).await
    }

    async fn delete(&self, hash: &Hash) -> leep_core::Result<()> {
        self.inner.delete(hash).await
    }
}

async fn with_undecodable(w: World, bad: Vec<Hash>) -> World {
    let blobs = Arc::new(UndecodablePack {
        inner: w.blobs.clone(),
        bad,
    });
    World {
        repo: Repo::new(blobs, w.meta.clone()),
        ..w
    }
}

async fn first_dir(w: &World) -> Hash {
    let root = w.repo.root_tree(w.ids[0]).await.unwrap();
    let TreeEntry::Dir { tree } = w.repo.read_tree(root).await.unwrap().entries["d"].clone() else {
        panic!("d is a directory")
    };
    tree
}

/// One bad pack entry must not end the run: the report lists it and every
/// other damaged object.
#[tokio::test]
async fn undecodable_pack_entries_are_findings_not_aborts() {
    let w = world().await;
    let dir = first_dir(&w).await;
    let blob = Hash::of_blob(b"a1\nshared line\n");
    let w = with_undecodable(w, vec![dir, blob]).await;
    // Plus a second, ordinary damage elsewhere.
    let gone = Hash::of_blob(b"l\n");
    w.blobs.delete(&gone).await.unwrap();

    for opts in [full(), VerifyOptions::default()] {
        let r = verify(&w.repo, &opts, &Quiet)
            .await
            .unwrap_or_else(|e| panic!("verify aborted instead of reporting: {e}"));
        let tree = only(&r, "corrupt_tree");
        assert_eq!(tree.key.as_deref(), Some(dir.to_hex().as_str()));
        assert!(codes(&r).contains(&"missing_blob"), "{:#?}", r.problems);
        if opts.rehash {
            let b = only(&r, "corrupt_blob");
            assert_eq!(b.key.as_deref(), Some(blob.to_hex().as_str()));
        }
    }
}

/// The trigram scan reads blob bytes of its own, outside the reachability
/// walk, so it needs its own coverage.
#[tokio::test]
async fn a_blob_that_cannot_be_read_does_not_stop_the_trigram_scan() {
    let w = world().await;
    let bad = Hash::of_blob(b"fin\n");
    let w = with_undecodable(w, vec![bad]).await;
    let opts = VerifyOptions {
        full: true,
        ..VerifyOptions::default()
    };
    let r = verify(&w.repo, &opts, &Quiet)
        .await
        .unwrap_or_else(|e| panic!("verify aborted instead of reporting: {e}"));
    assert!(r.derived["blob-trigrams-v2"].unverifiable >= 1);
    let p = only(&r, "corrupt_blob");
    assert_eq!(p.key.as_deref(), Some(bad.to_hex().as_str()));
}

#[tokio::test]
async fn rederive_skips_a_blob_that_cannot_be_read() {
    let w = world().await;
    let bad = Hash::of_blob(b"fin\n");
    let w = with_undecodable(w, vec![bad]).await;
    let r = rederive_kinds(&w, &["blob-trigrams-v2"], false).await;
    assert!(r.kind_reports["blob-trigrams-v2"].skipped >= 1);
}

/// A tip no one names as a parent: nothing downstream fails, so the walk's
/// own report of it must make the repair unclean.
#[tokio::test]
async fn an_unreadable_tip_makes_rederive_fail() {
    let w = world().await;
    assert!(w.meta.remove_changeset(&w.tip()));
    let r = rederive(
        &w.repo,
        &RederiveOptions {
            kinds: vec!["generation"],
            scope: Scope::Refs(vec!["main".into()]),
            dry_run: false,
            max_problems: 1000,
            jobs: 4,
            missing_only: false,
        },
        &Quiet,
    )
    .await
    .unwrap();
    assert!(
        r.problems.iter().any(|p| p.code == "rederive_failed"),
        "{:#?}",
        r.problems
    );
    assert!(r.failed() > 0, "an unreadable changeset is a failure");
}

#[tokio::test]
async fn search_rows_are_recomputed_from_blobs_and_trees() {
    let w = world().await;
    let blob = Hash::of_blob(b"x2 needle\n");
    put_row(&w, "blob-trigrams-v2", &blob, vec![0, 1]).await;
    let r = run_verify(&w, &full()).await;
    let p = only(&r, "derived_mismatch");
    assert_eq!(p.kind.as_deref(), Some("blob-trigrams-v2"));
    assert_eq!(p.key.as_deref(), Some(blob.to_hex().as_str()));
    assert!(
        r.problems.len() == 1,
        "tree rows are judged from the blobs, not from the damaged row: {:#?}",
        r.problems
    );

    let dry = rederive_kinds(&w, &["blob-trigrams-v2"], true).await;
    assert_eq!(dry.changed(), 1);
    let fixed = rederive_kinds(&w, &["blob-trigrams-v2"], false).await;
    assert_eq!(fixed.changed(), 1);
    assert_clean(&w).await;

    // A directory filter that lost its bits would hide matches from search.
    let root = w.repo.root_tree(w.tip()).await.unwrap();
    let good = row(&w, "tree-trigrams-v2", &root).await;
    put_row(&w, "tree-trigrams-v2", &root, vec![2]).await;
    let q = SearchQuery::new("needle");
    assert!(
        w.repo.search(w.tip(), &q).await.unwrap().matches.is_empty(),
        "the damaged filter really does hide the match"
    );
    let r = run_verify(&w, &full()).await;
    let p = only(&r, "derived_mismatch");
    assert_eq!(p.kind.as_deref(), Some("tree-trigrams-v2"));
    assert_eq!(p.key.as_deref(), Some(root.to_hex().as_str()));
    // Asking for tree rows alone includes the blob rows they depend on.
    let fixed = rederive_kinds(&w, &["tree-trigrams-v2"], false).await;
    assert_eq!(fixed.changed(), 1);
    // Rewritten whole, for the same filter the patch stood for.
    let repaired = row(&w, "tree-trigrams-v2", &root).await;
    assert!(w.repo.same_filter(&good, &repaired).await.unwrap());
    // The handle that searched before the repair still holds the damaged
    // filter in its cache, as a running server would until it restarts
    // (OPERATIONS.md, "Repair"); a fresh handle sees the repaired row.
    assert!(w.repo.search(w.tip(), &q).await.unwrap().matches.is_empty());
    let restarted = Repo::new(w.repo.blobs().clone(), w.repo.meta().clone());
    assert_eq!(
        restarted.search(w.tip(), &q).await.unwrap().matches.len(),
        1
    );
    assert_clean(&w).await;
}

/// Every version of a directory is checked against all of its files. Reading
/// their rows one at a time made `verify` of a 10,000-changeset soak take an
/// hour, nearly all of it round trips.
#[tokio::test]
async fn checking_a_large_directory_reads_its_files_rows_together() {
    const FILES: usize = 120;
    const VERSIONS: usize = 10;
    let budget = leep_testkit::budget::Budget::new(
        Arc::new(MemoryBlobStore::new()),
        Arc::new(MemoryMetaStore::new()),
    );
    let r = Repo::new(budget.clone(), budget.clone());
    let files: Vec<(String, String)> = (0..FILES)
        .map(|i| (format!("d/f{i}.txt"), format!("words of file {i}\n")))
        .collect();
    let all: Vec<(&str, Option<&[u8]>)> = files
        .iter()
        .map(|(p, t)| (p.as_str(), Some(t.as_bytes())))
        .collect();
    let mut tip = commit(&r, &[], &all).await;
    for v in 0..VERSIONS {
        let text = format!("version {v} of the first file\n");
        tip = commit(&r, &[tip], &[("d/f0.txt", Some(text.as_bytes()))]).await;
        r.search(tip, &SearchQuery::new("version")).await.unwrap();
    }
    r.meta().cas_ref("main", None, Some(tip)).await.unwrap();
    budget.start();
    let report = verify(&r, &full(), &Quiet).await.unwrap();
    let used = budget.stop();
    assert!(report.problems.is_empty(), "{:#?}", report.problems);
    assert!(report.derived["tree-trigrams-v2"].checked >= VERSIONS as u64);
    let calls = used.kind_calls("blob-trigrams-v2");
    assert!(
        calls < (4 * VERSIONS) as u64,
        "{calls} reads of blob rows for {VERSIONS} versions of one directory of {FILES} files"
    );
}

#[tokio::test]
async fn blame_rows_must_match_the_file() {
    let w = world().await;
    let key = crate::blame::cache_key(w.tip(), &rp("a.txt"));
    let stored: crate::blame::CachedBlame =
        postcard::from_bytes(&row(&w, BLAME_KIND, &key).await).unwrap();
    // Wrong text on a line.
    let mut bad = stored.clone();
    bad.1[0].text = "tampered".into();
    put_row(&w, BLAME_KIND, &key, postcard::to_stdvec(&bad).unwrap()).await;
    let r = run_verify(&w, &VerifyOptions::default()).await;
    let p = only(&r, "derived_mismatch");
    assert_eq!(p.kind.as_deref(), Some(BLAME_KIND));
    assert_eq!(p.path.as_deref(), Some("a.txt"));
    assert_eq!(p.changeset.as_deref(), Some(w.tip().to_string().as_str()));
    // A line credited to a changeset that is not stored.
    let mut bad = stored;
    bad.1[0].changeset = ChangesetId(Hash::of_blob(b"nobody"));
    put_row(&w, BLAME_KIND, &key, postcard::to_stdvec(&bad).unwrap()).await;
    assert_eq!(
        codes(&run_verify(&w, &VerifyOptions::default()).await),
        ["derived_mismatch"]
    );
    // Blame is dropped, not rederived.
    assert!(rederive(
        &w.repo,
        &RederiveOptions {
            kinds: vec![BLAME_KIND],
            scope: Scope::All,
            dry_run: false,
            max_problems: 10,
            jobs: 4,
            missing_only: false,
        },
        &Quiet
    )
    .await
    .is_err());
    drop_kinds(&w.repo, &[BLAME_KIND], false, &Quiet)
        .await
        .unwrap();
    assert_clean(&w).await;
}

#[tokio::test]
async fn attestations_and_bookkeeping_rows_are_checked_for_structure() {
    let w = world().await;
    let sig_key = w.meta.list_derived(SIGNATURE_KIND, None, 10).await.unwrap()[0].0;
    let review_key = w.meta.list_derived(REVIEW_KIND, None, 10).await.unwrap()[0].0;
    let claim_key = w.meta.list_derived(BLOB_CLAIM, None, 1).await.unwrap()[0].0;
    put_row(&w, SIGNATURE_KIND, &sig_key, vec![1, 2, 3]).await;
    put_row(&w, REVIEW_KIND, &review_key, vec![0xFF]).await;
    put_row(&w, BLOB_CLAIM, &claim_key, vec![1, 2, 3]).await;
    put_row(&w, REBASED_ORIGIN_KIND, &w.copy.0, vec![5; 32]).await;
    let good = leep_core::review::DelegatedReviewer {
        name: "orch/rev".into(),
        expires: 1,
        jti: "id".into(),
    };
    let key = leep_core::review::delegated_reviewer_key(&good.name);
    put_row(&w, DELEGATED_REVIEWER_KIND, &key, good.encode()).await;
    put_row(&w, DELEGATED_REVIEWER_KIND, &review_key, good.encode()).await;
    put_row(&w, DELEGATED_ANCESTORS_KIND, &key, vec![0xFF]).await;
    // What a squash holds (ADR 0129): a good row, one that does not decode,
    // one whose list does not start with its tip, and one that lists an id
    // twice.
    use leep_core::squash_of::{SquashOf, SQUASH_OF_KIND};
    let squash = |holds: Vec<ChangesetId>| SquashOf { tip: w.copy, holds }.encode();
    put_row(&w, SQUASH_OF_KIND, &w.copy.0, squash(vec![w.copy])).await;
    put_row(&w, SQUASH_OF_KIND, &sig_key, vec![0xFF]).await;
    put_row(&w, SQUASH_OF_KIND, &claim_key, squash(vec![])).await;
    put_row(
        &w,
        SQUASH_OF_KIND,
        &review_key,
        squash(vec![w.copy, w.copy]),
    )
    .await;
    let r = run_verify(&w, &VerifyOptions::default()).await;
    let mut got: Vec<_> = r
        .problems
        .iter()
        .map(|p| (p.code, p.kind.clone().unwrap()))
        .collect();
    got.sort();
    assert_eq!(
        got,
        [
            (
                "bad_attestation",
                "delegated-reviewer-ancestors-v1".to_string()
            ),
            ("bad_attestation", "delegated-reviewer-v1".to_string()),
            ("bad_attestation", "review-v1".to_string()),
            ("bad_attestation", "signature-v1".to_string()),
            ("bad_attestation", "squash-of-v1".to_string()),
            ("bad_attestation", "squash-of-v1".to_string()),
            ("bad_attestation", "squash-of-v1".to_string()),
            ("bad_gc_row", "blob-claim-v1".to_string()),
            ("bad_rebased_origin", "rebased-origin-v1".to_string()),
        ]
    );
}

/// The mark manifest and its segments (ADR 0103): a lost or damaged
/// segment and a manifest that does not decode are reported.
#[tokio::test]
async fn gc_mark_segments_are_checked() {
    use crate::gc_segments::{read_manifest, ManifestRead, GC_MARK_SEGMENTS, MANIFEST_KEY};
    let w = world().await;
    let opts = crate::gc::GcOptions {
        grace: std::time::Duration::from_secs(3600),
        ..crate::gc::GcOptions::default()
    };
    crate::gc::condemn(&w.repo, &opts, &crate::gc::SystemClock)
        .await
        .unwrap();
    assert_clean(&w).await;
    let ManifestRead::Read(m) = read_manifest(&w.repo).await.unwrap() else {
        panic!("no manifest");
    };
    let seg = m.live[0].hash;
    let data = w.blobs.get(&seg).await.unwrap().unwrap();
    w.blobs.delete(&seg).await.unwrap();
    let r = run_verify(&w, &VerifyOptions::default()).await;
    assert!(r.problems.is_empty(), "{:?}", r.problems);
    assert!(
        r.notes.iter().any(|n| n.contains("is not stored")),
        "{:?}",
        r.notes
    );
    w.blobs
        .put_with_hash(seg, Bytes::from(data[..data.len() - 1].to_vec()))
        .await
        .unwrap();
    let r = run_verify(&w, &VerifyOptions::default()).await;
    only(&r, "bad_gc_segment");
    w.blobs.delete(&seg).await.unwrap();
    w.blobs.put_with_hash(seg, data).await.unwrap();
    assert_clean(&w).await;
    put_row(&w, GC_MARK_SEGMENTS, &MANIFEST_KEY, vec![1, 2, 3]).await;
    let r = run_verify(&w, &VerifyOptions::default()).await;
    assert_eq!(
        only(&r, "bad_gc_row").kind.as_deref(),
        Some(GC_MARK_SEGMENTS)
    );
}

/// A rebased-origin row must name what the copy's `leep.rebased_from` names,
/// even when that other changeset is stored.
#[tokio::test]
async fn a_rebased_origin_row_must_agree_with_the_copy() {
    let w = world().await;
    put_row(
        &w,
        REBASED_ORIGIN_KIND,
        &w.copy.0,
        w.ids[0].0.as_bytes().to_vec(),
    )
    .await;
    let r = run_verify(&w, &VerifyOptions::default()).await;
    let p = only(&r, "bad_rebased_origin");
    assert!(p.message.contains("leep.rebased_from"), "{p:?}");
}

/// `repair rebased-origin` rewrites a row that does not decode from its
/// copy's claim, after a dry run that writes nothing; `verify` is then
/// clean, and a row that decodes is left as it is.
#[tokio::test]
async fn a_rebased_origin_row_that_does_not_decode_is_rewritten_from_the_claim() {
    let w = world().await;
    let good = w
        .meta
        .get_derived(REBASED_ORIGIN_KIND, &w.copy.0)
        .await
        .unwrap()
        .unwrap();
    put_row(&w, REBASED_ORIGIN_KIND, &w.copy.0, &b"bad"[..]).await;
    let p = only(
        &run_verify(&w, &VerifyOptions::default()).await,
        "bad_rebased_origin",
    )
    .clone();
    assert!(p.message.contains("is 3 bytes"), "{p:?}");

    let dry = repair_rebased_origins(&w.repo, true).await.unwrap();
    assert_eq!((dry.examined, dry.decoded, dry.rewritten), (1, 0, 1));
    assert!(dry.failed.is_empty(), "{dry:?}");
    let row = w.meta.get_derived(REBASED_ORIGIN_KIND, &w.copy.0).await;
    assert_eq!(
        row.unwrap().as_deref(),
        Some(&b"bad"[..]),
        "a dry run writes nothing"
    );

    let done = repair_rebased_origins(&w.repo, false).await.unwrap();
    assert_eq!((done.decoded, done.rewritten), (0, 1));
    let row = w.meta.get_derived(REBASED_ORIGIN_KIND, &w.copy.0).await;
    assert_eq!(row.unwrap(), Some(good));
    assert_clean(&w).await;
    let again = repair_rebased_origins(&w.repo, false).await.unwrap();
    assert_eq!((again.decoded, again.rewritten), (1, 0));

    // One that decodes but disagrees is reported by verify, never rewritten:
    // its value may be what keeps an original from the sweep.
    let wrong = w.ids[0].0.as_bytes().to_vec();
    put_row(&w, REBASED_ORIGIN_KIND, &w.copy.0, wrong.clone()).await;
    let left = repair_rebased_origins(&w.repo, false).await.unwrap();
    assert_eq!((left.decoded, left.rewritten), (1, 0));
    let row = w.meta.get_derived(REBASED_ORIGIN_KIND, &w.copy.0).await;
    assert_eq!(row.unwrap().as_deref(), Some(&wrong[..]));
}

/// A row on a changeset that names no single original is left and reported.
#[tokio::test]
async fn a_damaged_rebased_origin_row_without_a_claim_is_reported() {
    let w = world().await;
    put_row(&w, REBASED_ORIGIN_KIND, &w.ids[0].0, &b"bad"[..]).await;
    let r = repair_rebased_origins(&w.repo, false).await.unwrap();
    assert_eq!(r.rewritten, 0);
    assert_eq!(r.failed.len(), 1, "{r:?}");
    assert_eq!(r.failed[0].copy, w.ids[0]);
    assert!(r.failed[0].why.contains("absent"), "{r:?}");
}

#[tokio::test]
async fn a_full_run_matches_attestations_to_changesets_and_checks_signatures() {
    let w = world().await;
    let id = w.ids[3];
    let sig = Signature {
        key_id: key_id(&[8; 32]),
        public_key: [8; 32],
        sig: [1; 64],
    };
    w.repo.put_signature(id, &sig).await.unwrap();
    let accept: SignatureCheck = Arc::new(|_, _| Ok(()));
    let reject: SignatureCheck = Arc::new(|s, _| {
        if s.public_key == [8; 32] {
            Err("bad signature".into())
        } else {
            Ok(())
        }
    });
    let mut opts = full();
    opts.signature_check = Some(accept);
    assert!(run_verify(&w, &opts).await.ok());
    opts.signature_check = Some(reject);
    let r = run_verify(&w, &opts).await;
    let p = only(&r, "invalid_signature");
    assert_eq!(p.changeset.as_deref(), Some(id.to_string().as_str()));
    assert_eq!(r.problems.len(), 1);

    // A row whose changeset does not exist can only be damage.
    let orphan = Hash::of_blob(b"no such changeset");
    put_row(&w, SIGNATURE_KIND, &orphan, sig.encode()).await;
    put_row(
        &w,
        REVIEW_KIND,
        &orphan,
        Review {
            reviewer: "alice".into(),
            verdict: Verdict::Reject,
            comment: String::new(),
            timestamp: 1,
        }
        .encode(),
    )
    .await;
    opts.signature_check = None;
    let r = run_verify(&w, &opts).await;
    // The review index, trusted in a memory store, would not see the
    // review were its changeset stored again.
    assert_eq!(
        codes(&r),
        ["bad_attestation", "bad_attestation", "bad_attestation"],
        "{:#?}",
        r.problems
    );
    assert!(r
        .problems
        .iter()
        .all(|p| p.message.contains("no stored changeset")));
    // Sampling does not look for orphans: it cannot enumerate changesets.
    assert!(run_verify(&w, &VerifyOptions::default()).await.ok());
}

#[tokio::test]
async fn the_ref_log_must_replay_to_the_refs() {
    // A ref that moved without a log entry.
    let w = world().await;
    w.meta.set_ref_unlogged("main", Some(w.ids[5]));
    let r = run_verify(&w, &VerifyOptions::default()).await;
    let p = only(&r, "reflog_divergence");
    assert_eq!(p.name.as_deref(), Some("main"));
    assert_eq!(r.problems.len(), 1);
    // Scoped to the other ref, main's log is not looked at.
    let feature = VerifyOptions {
        refs: vec!["feature".into()],
        ..VerifyOptions::default()
    };
    assert!(run_verify(&w, &feature).await.ok());

    // An entry that was lost from the middle of a ref's log.
    let w = world().await;
    let log = w.meta.ref_log(Some("feature"), None, 100).await.unwrap();
    assert_eq!(log.len(), 3);
    assert!(w.meta.remove_log_entry(log[1].seq));
    let r = run_verify(&w, &VerifyOptions::default()).await;
    let p = only(&r, "reflog_chain_break");
    assert_eq!(p.name.as_deref(), Some("feature"));

    // A ref that was deleted without a log entry.
    let w = world().await;
    w.meta.set_ref_unlogged("feature", None);
    let r = run_verify(&w, &VerifyOptions::default()).await;
    assert_eq!(
        only(&r, "reflog_divergence").name.as_deref(),
        Some("feature")
    );
}

#[tokio::test]
async fn unknown_refs_and_a_ref_to_nothing_are_reported() {
    let w = world().await;
    let opts = VerifyOptions {
        refs: vec!["nope".into()],
        ..VerifyOptions::default()
    };
    assert!(verify(&w.repo, &opts, &Quiet).await.is_err());
    let ghost = ChangesetId(Hash::of_blob(b"ghost"));
    w.meta.set_ref_unlogged("ghost", Some(ghost));
    let r = run_verify(&w, &VerifyOptions::default()).await;
    let p = r
        .problems
        .iter()
        .find(|p| p.code == "missing_changeset")
        .expect("the ref's target is missing");
    assert_eq!(p.name.as_deref(), Some("ghost"));
}

#[tokio::test]
async fn only_the_first_problems_are_kept_but_all_are_counted() {
    let w = world().await;
    for id in &w.ids {
        let good = row(&w, "generation", &id.0).await;
        put_row(&w, "generation", &id.0, flip(&good)).await;
    }
    let mut opts = full();
    opts.max_problems = 3;
    let r = run_verify(&w, &opts).await;
    assert_eq!(r.problems.len(), 3);
    assert_eq!(r.problems_total, 7);
    assert!(!r.ok());
}

#[tokio::test]
async fn missing_rows_are_not_problems_but_repair_fills_them() {
    let w = world().await;
    w.meta.delete_derived_kind("last_merge-v1").await.unwrap();
    w.meta.delete_derived_kind("history-tree-v4").await.unwrap();
    let r = run_verify(&w, &full()).await;
    assert!(r.ok(), "{:#?}", r.problems);
    assert!(r.derived["last_merge-v1"].missing >= 7);
    let fixed = rederive_kinds(&w, &["last_merge-v1", "history-tree-v4"], false).await;
    assert!(fixed.kind_reports["last_merge-v1"].filled >= 7);
    assert!(fixed.kind_reports["history-tree-v4"].filled >= 7);
    let r = run_verify(&w, &full()).await;
    assert_eq!(r.derived["last_merge-v1"].missing, 0);
}

/// `--missing` derives absent rows only: a damaged stored row is left for a
/// full rederive, and the rows it writes are the ones a full pass writes.
#[tokio::test]
async fn missing_only_fills_absent_rows_and_leaves_stored_ones() {
    let w = world().await;
    let full_rows = |w: &World| {
        let meta = w.meta.clone();
        async move {
            meta.list_derived("history-tree-v4", None, usize::MAX)
                .await
                .unwrap()
        }
    };
    let want = full_rows(&w).await;
    w.meta.delete_derived_kind("history-tree-v4").await.unwrap();
    let good = row(&w, "generation", &w.ids[3].0).await;
    put_row(&w, "generation", &w.ids[3].0, flip(&good)).await;
    let r = rederive(
        &w.repo,
        &RederiveOptions {
            kinds: vec!["history-tree-v4"],
            scope: Scope::All,
            dry_run: false,
            max_problems: 10,
            jobs: 4,
            missing_only: true,
        },
        &Quiet,
    )
    .await
    .unwrap();
    assert!(r.kind_reports["history-tree-v4"].filled >= 7, "{r:#?}");
    assert_eq!(r.kind_reports["generation"].filled, 0);
    assert_eq!(full_rows(&w).await, want);
    assert_eq!(row(&w, "generation", &w.ids[3].0).await, flip(&good));
    let fixed = rederive_kinds(&w, &["generation"], false).await;
    assert_eq!(fixed.kind_reports["generation"].overwritten, 1);
}

#[tokio::test]
async fn rederive_can_be_limited_to_the_history_of_a_ref() {
    let w = world().await;
    for id in [w.ids[2], w.ids[6]] {
        let good = row(&w, "generation", &id.0).await;
        put_row(&w, "generation", &id.0, flip(&good)).await;
    }
    // `feature` is left2, whose history does not include the tip.
    let fixed = rederive(
        &w.repo,
        &RederiveOptions {
            kinds: vec!["generation"],
            scope: Scope::Refs(vec!["feature".into()]),
            dry_run: false,
            max_problems: 10,
            jobs: 4,
            missing_only: false,
        },
        &Quiet,
    )
    .await
    .unwrap();
    assert_eq!(fixed.changed(), 1);
    let r = run_verify(&w, &full()).await;
    assert_eq!(
        only(&r, "derived_mismatch").changeset.as_deref(),
        Some(w.tip().to_string().as_str())
    );
    assert_eq!(
        rederive_kinds(&w, &["generation"], false).await.changed(),
        1
    );
    assert_clean(&w).await;
}

// ---------------------------------------------------------------------------
// Dropping

/// Everything a user can ask that derived rows feed.
async fn answers(w: &World) -> String {
    let r = &w.repo;
    let mut out = String::new();
    for rev in w.ids.iter().chain([&w.copy]) {
        out.push_str(&format!(
            "git {rev}: {}\n",
            r.git_commit_id(*rev).await.unwrap()
        ));
        let log = r.log(*rev, None, 100).await.unwrap();
        out.push_str(&format!(
            "log {rev}: {:?}\n",
            log.iter()
                .map(|i| (i.id, i.generation, i.root_tree))
                .collect::<Vec<_>>()
        ));
        for author in ["t", "m"] {
            let filter = crate::LogFilter {
                author: Some(author.into()),
                extra: vec![],
            };
            let log = r.log_by_filter_with(*rev, 100, &filter, 0).await.unwrap();
            out.push_str(&format!(
                "log {rev} author {author}: {:?}\n",
                log.iter().map(|i| i.id).collect::<Vec<_>>()
            ));
        }
        for path in ["a.txt", "d", "d/e/y.txt", "r2.txt", "gone.txt"] {
            let log = r.log(*rev, Some(path), 100).await.unwrap();
            out.push_str(&format!(
                "log {rev} {path}: {:?}\n",
                log.iter().map(|i| i.id).collect::<Vec<_>>()
            ));
            out.push_str(&format!(
                "last-change {rev} {path}: {:?}\n",
                r.last_change(*rev, path).await.ok()
            ));
        }
    }
    for a in &w.ids {
        for b in &w.ids {
            out.push_str(&format!(
                "base {a} {b}: {:?} {}\n",
                r.merge_base(*a, *b).await.unwrap(),
                r.is_ancestor(*a, *b).await.unwrap()
            ));
        }
    }
    for (id, path) in [
        (w.tip(), "a.txt"),
        (w.tip(), "d/x.txt"),
        (w.ids[2], "a.txt"),
    ] {
        out.push_str(&format!(
            "blame {id} {path}: {:?}\n",
            r.blame(id, &rp(path)).await.unwrap()
        ));
    }
    for pat in ["needle", "shared", "fin", "x"] {
        let hits = r.search(w.tip(), &SearchQuery::new(pat)).await.unwrap();
        out.push_str(&format!("search {pat}: {:?}\n", hits.matches));
    }
    out
}

#[tokio::test]
async fn dropping_a_kind_changes_no_answer() {
    let droppable: Vec<&str> = kinds::kinds()
        .iter()
        .filter(|k| kinds::check_droppable(k.name).is_ok())
        // Check results drop for good (CI posts them again); none here.
        .filter(|k| k.name != leep_core::check::CHECK_KIND)
        .map(|k| k.name)
        .collect();
    assert!(droppable.len() >= 8, "{droppable:?}");
    let w = world().await;
    let before = answers(&w).await;
    let rows_before = snapshot(&w).await;
    for kind in &droppable {
        let report = drop_kinds(&w.repo, &[kind], false, &Quiet).await.unwrap();
        assert!(!report.rows.is_empty());
        assert!(report.rows[*kind] > 0, "{kind} had rows to drop");
        assert!(w.meta.list_derived(kind, None, 1).await.unwrap().is_empty());
        assert_eq!(
            answers(&w).await,
            before,
            "answers changed after dropping {kind}"
        );
        assert_clean(&w).await;
    }
    // Everything at once, then everything is derived again by asking.
    drop_kinds(&w.repo, &droppable, false, &Quiet)
        .await
        .unwrap();
    assert_eq!(answers(&w).await, before);
    assert_clean(&w).await;
    // The rows asked for came back identical; attestations were never touched.
    let after = snapshot(&w).await;
    for line in rows_before.lines().filter(|l| {
        l.starts_with("signature-v1")
            || l.starts_with("review-v1")
            || l.starts_with("rebased-origin")
            || l.starts_with("blob-claim")
            || l.starts_with("ref ")
            || l.starts_with("log ")
    }) {
        assert!(after.contains(line), "lost {line}");
    }
}

#[tokio::test]
async fn dropping_history_trees_takes_the_nodes_with_them() {
    let (w, _) = wide_world().await;
    let report = drop_kinds(&w.repo, &["history-tree-v4"], false, &Quiet)
        .await
        .unwrap();
    assert!(report.rows["history-tree-v4"] >= 8);
    assert!(report.rows["history-node-v4"] > 0);
    assert!(w
        .meta
        .list_derived("history-node-v4", None, 1)
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn dry_run_drop_counts_and_deletes_nothing() {
    let w = world().await;
    let before = snapshot(&w).await;
    let report = drop_kinds(&w.repo, &["generation", "blame-v3"], true, &Quiet)
        .await
        .unwrap();
    assert!(report.dry_run);
    assert!(report.rows["generation"] >= 8);
    assert!(report.rows["blame-v3"] >= 3);
    assert_eq!(snapshot(&w).await, before);
}

#[tokio::test]
async fn kinds_history_cannot_regenerate_are_refused() {
    let w = world().await;
    let before = snapshot(&w).await;
    for kind in [
        "signature-v1",
        "review-v1",
        "rebased-origin-v1",
        "blob-claim-v1",
        "blob-condemned-v1",
        "blob-rescue-v1",
        "blob-doom-v1",
        "blob-doom-seen-v1",
        "history-node-v4",
        "ref_log",
        "unheard-of",
    ] {
        let err = drop_kinds(&w.repo, &[kind], false, &Quiet)
            .await
            .expect_err(kind)
            .to_string();
        assert!(
            err.contains("refusing")
                || err.contains("cannot be dropped")
                || err.contains("unknown"),
            "{kind}: {err}"
        );
    }
    // One refusal refuses the whole command: nothing is deleted first.
    let err = drop_kinds(&w.repo, &["generation", "review-v1"], false, &Quiet)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("review-v1"));
    assert_eq!(snapshot(&w).await, before);
    for kind in ["history-node-v4", "blame-v3", "signature-v1", "bogus"] {
        let r = rederive(
            &w.repo,
            &RederiveOptions {
                kinds: vec![kind],
                scope: Scope::All,
                dry_run: false,
                max_problems: 10,
                jobs: 4,
                missing_only: false,
            },
            &Quiet,
        )
        .await;
        assert!(r.is_err(), "{kind} cannot be rederived");
    }
}

#[tokio::test]
async fn a_deep_history_verifies_without_recursing() {
    let r = Repo::new(
        Arc::new(MemoryBlobStore::new()),
        Arc::new(MemoryMetaStore::new()),
    );
    let mut parent: Vec<ChangesetId> = Vec::new();
    for i in 0..3000u32 {
        let body = format!("{i}\n");
        parent = vec![commit(&r, &parent, &[("f.txt", Some(body.as_bytes()))]).await];
    }
    r.meta()
        .cas_ref("main", None, Some(parent[0]))
        .await
        .unwrap();
    let report = verify(&r, &full(), &Quiet).await.unwrap();
    assert!(report.ok(), "{:#?}", report.problems);
    assert_eq!(report.stats.changesets_reachable, 3000);
    assert_eq!(report.derived["generation"].checked, 3000);
}

// --- upgrade-index ---------------------------------------------------------

async fn rows_of(w: &World, kind: &str) -> Vec<(Hash, Bytes)> {
    w.meta.list_derived(kind, None, usize::MAX).await.unwrap()
}

fn status(p: &UpgradePlan, kind: &str) -> CurrentKind {
    p.current
        .iter()
        .find(|k| k.kind == kind)
        .unwrap_or_else(|| panic!("{kind} not in {p:#?}"))
        .clone()
}

fn upgrade_opts(drop_retired: bool) -> UpgradeOptions {
    UpgradeOptions {
        jobs: 4,
        drop_retired,
    }
}

#[tokio::test]
async fn upgrade_plans_derives_drops_and_then_has_nothing_to_do() {
    let w = world().await;
    let index = rows_of(&w, "history-tree-v4").await;
    let nodes = rows_of(&w, "history-node-v4").await;
    let filters = rows_of(&w, "log-filter-v1").await;
    // A store from before the index: no v4 rows, the tip's log-filter row
    // missing, and retired rows an older server wrote.
    drop_kinds(&w.repo, &["history-tree-v4"], false, &Quiet)
        .await
        .unwrap();
    w.meta.delete_derived_kind("log-filter-v1").await.unwrap();
    for (k, v) in filters.iter().filter(|(k, _)| *k != w.tip().0) {
        put_row(&w, "log-filter-v1", k, v.clone()).await;
    }
    for id in &w.ids {
        put_row(&w, "history-tree-v3", &id.0, vec![3; 40]).await;
    }
    for i in 0..20u8 {
        put_row(&w, "history-node-v3", &Hash([i; 32]), vec![i; 100]).await;
    }
    put_row(&w, "history-tree-v1", &w.tip().0, vec![1; 32]).await;

    let plan = plan_upgrade(&w.repo, &Quiet).await.unwrap();
    assert_eq!(plan.refs, 2);
    assert_eq!(plan.reachable, 7, "{plan:#?}");
    assert!(!plan.nothing_to_do());
    let tree = status(&plan, "history-tree-v4");
    assert_eq!(tree.status, IndexStatus::Missing);
    assert_eq!((tree.rows, tree.missing, tree.heads_missing), (0, 7, 2));
    let filter = status(&plan, "log-filter-v1");
    assert_eq!(filter.status, IndexStatus::Partial, "{filter:#?}");
    assert_eq!(filter.heads_missing, 1);
    assert!(filter.missing >= 1);
    assert!(filter.value_bytes_per_changeset.unwrap() > 0);
    for k in ["generation", "skiplist", "last_merge-v1", "root_tree"] {
        assert_eq!(status(&plan, k).status, IndexStatus::Complete, "{k}");
    }
    assert_eq!(plan.to_derive(), ["history-tree-v4", "log-filter-v1"]);
    assert_eq!(plan.to_drop(), ["history-tree-v1", "history-tree-v3"]);
    let v3 = &plan.retired[1];
    assert_eq!(v3.rows["history-tree-v3"], 7);
    assert_eq!(v3.rows["history-node-v3"], 20);
    assert_eq!(v3.value_bytes, Some(7 * 40 + 20 * 100));

    // Planning writes nothing.
    let untouched = snapshot(&w).await;
    plan_upgrade(&w.repo, &Quiet).await.unwrap();
    assert_eq!(snapshot(&w).await, untouched);

    // Without --drop-retired the retired rows stay.
    let r = run_upgrade(&w.repo, &plan, &upgrade_opts(false), &Quiet)
        .await
        .unwrap();
    assert_eq!(r.derived["history-tree-v4"], 7, "{r:#?}");
    assert_eq!(r.derived["log-filter-v1"], 1);
    assert!(r.dropped.is_none());
    assert!(r.after.to_derive().is_empty(), "{:#?}", r.after);
    assert_eq!(r.after.to_drop(), ["history-tree-v1", "history-tree-v3"]);
    // The rows a query would have derived; the rebased copy no ref reaches
    // is not derived.
    let reachable_only = |rows: &[(Hash, Bytes)]| -> Vec<(Hash, Bytes)> {
        rows.iter()
            .filter(|(k, _)| *k != w.copy.0)
            .cloned()
            .collect()
    };
    assert_eq!(rows_of(&w, "history-tree-v4").await, reachable_only(&index));
    assert_eq!(rows_of(&w, "log-filter-v1").await, filters);
    for (k, v) in rows_of(&w, "history-node-v4").await {
        assert!(nodes.contains(&(k, v)));
    }

    // With it, only the retired kinds go.
    let before = snapshot(&w).await;
    let plan = plan_upgrade(&w.repo, &Quiet).await.unwrap();
    assert!(plan.to_derive().is_empty());
    let r = run_upgrade(&w.repo, &plan, &upgrade_opts(true), &Quiet)
        .await
        .unwrap();
    assert!(r.derived.is_empty());
    let dropped = r.dropped.expect("dropped");
    assert_eq!(dropped.rows["history-tree-v3"], 7);
    assert_eq!(dropped.rows["history-node-v3"], 20);
    assert_eq!(dropped.rows["history-tree-v1"], 1);
    assert!(r.after.nothing_to_do(), "{:#?}", r.after);
    assert_eq!(snapshot(&w).await, before);
    for k in ["history-tree-v3", "history-node-v3", "history-tree-v1"] {
        assert!(rows_of(&w, k).await.is_empty(), "{k}");
    }

    // A second run finds nothing to do and changes nothing.
    let plan = plan_upgrade(&w.repo, &Quiet).await.unwrap();
    assert!(plan.nothing_to_do(), "{plan:#?}");
    let r = run_upgrade(&w.repo, &plan, &upgrade_opts(true), &Quiet)
        .await
        .unwrap();
    assert!(r.derived.is_empty() && r.dropped.is_none());
    assert_eq!(snapshot(&w).await, before);
}

#[tokio::test]
async fn upgrade_fills_rows_deleted_behind_stored_ones() {
    let w = world().await;
    let want = rows_of(&w, "history-tree-v4").await;
    // A drop stopped part way: the heads keep their rows, older ones lost.
    w.meta.delete_derived_kind("history-tree-v4").await.unwrap();
    for (k, v) in want
        .iter()
        .filter(|(k, _)| *k != w.ids[1].0 && *k != w.ids[3].0)
    {
        put_row(&w, "history-tree-v4", k, v.clone()).await;
    }
    let plan = plan_upgrade(&w.repo, &Quiet).await.unwrap();
    let tree = status(&plan, "history-tree-v4");
    assert_eq!(tree.status, IndexStatus::Partial, "{tree:#?}");
    assert_eq!(tree.heads_missing, 0);
    let r = run_upgrade(&w.repo, &plan, &upgrade_opts(false), &Quiet)
        .await
        .unwrap();
    assert_eq!(r.derived["history-tree-v4"], 2, "{r:#?}");
    assert_eq!(rows_of(&w, "history-tree-v4").await, want);
    assert!(r.after.nothing_to_do());
}

/// A run stopped part way (here by a failing write, as a kill would) leaves
/// rows the next run builds on, and that run ends with every row a
/// derivation from scratch stores.
#[tokio::test]
async fn an_interrupted_upgrade_completes_when_run_again() {
    use leep_testkit::{Fault, FaultPlan, FaultyMetaStore, Op};

    let blobs = Arc::new(MemoryBlobStore::new());
    let meta = Arc::new(MemoryMetaStore::new());
    let r = Repo::new(blobs.clone(), meta.clone());
    let mut tip = commit(&r, &[], &[("a.txt", Some(b"0\n"))]).await;
    for i in 1..700u32 {
        let body = format!("{i}\n");
        let path = format!("d{}/f{}.txt", i % 7, i % 13);
        tip = commit(&r, &[tip], &[(path.as_str(), Some(body.as_bytes()))]).await;
    }
    assert!(meta.cas_ref("main", None, Some(tip)).await.unwrap());
    let kinds = ["history-tree-v4", "history-node-v4", "log-filter-v1"];
    let fresh = plan_upgrade(&r, &Quiet).await.unwrap();
    assert_eq!(fresh.reachable, 700);
    run_upgrade(&r, &fresh, &upgrade_opts(false), &Quiet)
        .await
        .unwrap();
    let mut want = Vec::new();
    for k in kinds {
        want.push(meta.list_derived(k, None, usize::MAX).await.unwrap());
    }
    drop_kinds(&r, &["history-tree-v4", "log-filter-v1"], false, &Quiet)
        .await
        .unwrap();

    let faults = FaultPlan::new(7);
    faults.script(Op::PutDerived, 300, Fault::Fail);
    let faulty = Repo::new(
        blobs.clone(),
        Arc::new(FaultyMetaStore::new(meta.clone(), faults.clone())),
    );
    let plan = plan_upgrade(&faulty, &Quiet).await.unwrap();
    assert_eq!(plan.to_derive(), ["history-tree-v4", "log-filter-v1"]);
    assert!(run_upgrade(&faulty, &plan, &upgrade_opts(false), &Quiet)
        .await
        .is_err());
    assert_eq!(faults.injected().total(), 1);
    let stored = meta.count_derived("history-tree-v4").await.unwrap();
    assert!(stored > 0 && stored < 700, "{stored}");

    let again = Repo::new(blobs, meta.clone());
    let plan = plan_upgrade(&again, &Quiet).await.unwrap();
    assert_eq!(
        status(&plan, "history-tree-v4").status,
        IndexStatus::Partial
    );
    let done = run_upgrade(&again, &plan, &upgrade_opts(false), &Quiet)
        .await
        .unwrap();
    assert_eq!(done.derived["history-tree-v4"], 700 - stored);
    assert!(done.after.nothing_to_do(), "{:#?}", done.after);
    for (k, rows) in kinds.iter().zip(want) {
        assert_eq!(
            meta.list_derived(k, None, usize::MAX).await.unwrap(),
            rows,
            "{k}"
        );
    }
}

/// A store whose row counts are estimates `scale` times the truth (never 0
/// when rows exist), as Postgres gives for large kinds, and that counts the
/// exact counts asked of it.
struct Estimated {
    inner: Arc<MemoryMetaStore>,
    scale: f64,
    exact: std::sync::atomic::AtomicUsize,
    /// What a read of this row alone finds instead of the row.
    alone: Option<(&'static str, Hash, Bytes)>,
}

#[async_trait::async_trait]
impl MetaStore for Estimated {
    async fn put_changeset(&self, cs: &Changeset) -> leep_core::Result<ChangesetId> {
        self.inner.put_changeset(cs).await
    }
    async fn get_changeset(&self, id: &ChangesetId) -> leep_core::Result<Option<Changeset>> {
        self.inner.get_changeset(id).await
    }
    async fn get_changesets(
        &self,
        ids: &[ChangesetId],
    ) -> leep_core::Result<Vec<Option<Changeset>>> {
        self.inner.get_changesets(ids).await
    }
    async fn list_changesets(
        &self,
        after: Option<ChangesetId>,
        limit: usize,
    ) -> leep_core::Result<Vec<ChangesetId>> {
        self.inner.list_changesets(after, limit).await
    }
    async fn get_ref(&self, name: &str) -> leep_core::Result<Option<ChangesetId>> {
        self.inner.get_ref(name).await
    }
    async fn cas_ref_logged(
        &self,
        name: &str,
        expected: Option<ChangesetId>,
        new: Option<ChangesetId>,
        ctx: &leep_core::RefUpdateContext,
    ) -> leep_core::Result<bool> {
        self.inner.cas_ref_logged(name, expected, new, ctx).await
    }
    async fn ref_log(
        &self,
        name: Option<&str>,
        before_seq: Option<u64>,
        limit: usize,
    ) -> leep_core::Result<Vec<leep_core::RefLogEntry>> {
        self.inner.ref_log(name, before_seq, limit).await
    }
    async fn list_refs(&self) -> leep_core::Result<BTreeMap<String, ChangesetId>> {
        self.inner.list_refs().await
    }
    async fn get_derived(&self, kind: &str, key: &Hash) -> leep_core::Result<Option<Bytes>> {
        match &self.alone {
            Some((k, id, row)) if *k == kind && id == key => Ok(Some(row.clone())),
            _ => self.inner.get_derived(kind, key).await,
        }
    }
    async fn get_derived_many(
        &self,
        kind: &str,
        keys: &[Hash],
    ) -> leep_core::Result<Vec<Option<Bytes>>> {
        self.inner.get_derived_many(kind, keys).await
    }
    async fn put_derived(&self, kind: &str, key: &Hash, value: Bytes) -> leep_core::Result<()> {
        self.inner.put_derived(kind, key, value).await
    }
    async fn delete_derived_kind(&self, kind: &str) -> leep_core::Result<u64> {
        self.inner.delete_derived_kind(kind).await
    }
    async fn list_derived(
        &self,
        kind: &str,
        after: Option<Hash>,
        limit: usize,
    ) -> leep_core::Result<Vec<(Hash, Bytes)>> {
        self.inner.list_derived(kind, after, limit).await
    }
    async fn count_derived(&self, kind: &str) -> leep_core::Result<u64> {
        self.exact
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.inner.count_derived(kind).await
    }
    async fn estimate_derived(&self, kind: &str) -> leep_core::Result<leep_core::RowCount> {
        let n = self.inner.count_derived(kind).await?;
        Ok(leep_core::RowCount {
            rows: if n == 0 {
                0
            } else {
                ((n as f64 * self.scale) as u64).max(1)
            },
            exact: false,
        })
    }

    async fn cas_derived(
        &self,
        kind: &str,
        key: &Hash,
        expected: Option<&[u8]>,
        new: Bytes,
    ) -> leep_core::Result<bool> {
        self.inner.cas_derived(kind, key, expected, new).await
    }
}

/// The plan estimates, but counts where a decision depends on it: an
/// estimate below the reachable changesets for a kind whose heads all have
/// rows is checked, so a lagging estimate does not invent work, while one
/// above it is taken. Whether a kind has rows at all is never estimated.
#[tokio::test]
async fn upgrade_plans_count_only_where_a_decision_needs_it() {
    use std::sync::atomic::Ordering;
    let w = world().await;
    put_row(&w, "history-tree-v1", &w.tip().0, vec![1; 32]).await;
    let plan_with = |scale: f64, exact_counts: bool| {
        let meta = Arc::new(Estimated {
            inner: w.meta.clone(),
            scale,
            exact: Default::default(),
            alone: None,
        });
        let repo = Repo::new(w.blobs.clone(), meta.clone());
        async move {
            let p = plan_upgrade_with(&repo, PlanOptions { exact_counts }, &Quiet)
                .await
                .unwrap();
            (p, meta.exact.load(Ordering::Relaxed))
        }
    };

    // Estimates above the truth: every kind complete, nothing counted.
    let (p, counted) = plan_with(3.0, false).await;
    assert_eq!(counted, 0, "{p:#?}");
    assert!(p.to_derive().is_empty(), "{p:#?}");
    assert!(p.current.iter().all(|k| k.rows_estimated));
    assert_eq!(p.to_drop(), ["history-tree-v1"]);
    assert!(p.retired[0].rows_estimated);

    // Below it: each current kind is counted once and found complete.
    let (p, counted) = plan_with(0.25, false).await;
    assert!(p.to_derive().is_empty(), "{p:#?}");
    assert_eq!(counted, p.current.len(), "{p:#?}");
    assert!(p.current.iter().all(|k| !k.rows_estimated));

    // Asked to, it counts everything.
    let (p, counted) = plan_with(3.0, true).await;
    assert!(counted > p.current.len());
    assert!(p.current.iter().all(|k| !k.rows_estimated));
    assert!(!p.retired[0].rows_estimated);

    // A kind with no rows is missing whatever the estimates; one whose tip
    // row is gone is partial without a count, and its size is estimated.
    drop_kinds(&w.repo, &["history-tree-v4"], false, &Quiet)
        .await
        .unwrap();
    let filters = rows_of(&w, "log-filter-v1").await;
    w.meta.delete_derived_kind("log-filter-v1").await.unwrap();
    for (k, v) in filters.iter().filter(|(k, _)| *k != w.tip().0) {
        put_row(&w, "log-filter-v1", k, v.clone()).await;
    }
    let (p, _) = plan_with(3.0, false).await;
    let tree = status(&p, "history-tree-v4");
    assert_eq!((tree.status, tree.rows), (IndexStatus::Missing, 0));
    let filter = status(&p, "log-filter-v1");
    assert_eq!(filter.status, IndexStatus::Partial, "{filter:#?}");
    assert!(filter.rows_estimated);
    assert_eq!(p.to_derive(), ["history-tree-v4", "log-filter-v1"]);
}

// --- tree filter rows in history order -----------------------------------

const TREE_ROW_KINDS: [&str; 2] = ["tree-trigrams-keyframe-v2", "tree-trigrams-v2"];

/// Run only the history-order pass, only the key-order scan, both, or
/// neither, in this thread.
fn tree_row_passes(history_order: bool, key_order: bool) {
    super::tree_rows::PASSES.with(|p| p.set((history_order, key_order)));
}

/// The kind of `key`'s tree filter row, which must have one.
async fn tree_row_kind(meta: &MemoryMetaStore, key: &Hash) -> &'static str {
    for kind in TREE_ROW_KINDS {
        if meta.get_derived(kind, key).await.unwrap().is_some() {
            return kind;
        }
    }
    panic!("{key} has no tree filter row")
}

async fn dir_of(r: &Repo, tree: Hash, name: &str) -> Hash {
    let node = r.read_tree(tree).await.unwrap();
    match node.entries.get(name) {
        Some(leep_core::TreeEntry::Dir { tree }) => *tree,
        other => panic!("{name} is not a directory: {other:?}"),
    }
}

fn mismatch_of<'a>(r: &'a VerifyReport, key: &Hash) -> Vec<&'a Problem> {
    let hex = key.to_hex();
    (r.problems.iter())
        .filter(|p| p.code == "derived_mismatch" && p.key.as_deref() == Some(hex.as_str()))
        .collect()
}

/// A damaged row of a tree a changeset reaches is found by the
/// history-order pass alone, reported once with both passes, and
/// repaired by either repair pass; a dry run writes nothing.
#[tokio::test]
async fn a_damaged_tree_row_a_changeset_reaches_is_found_in_history_order() {
    let w = world().await;
    let root = w.repo.root_tree(w.tip()).await.unwrap();
    let d = dir_of(&w.repo, root, "d").await;
    let kind = tree_row_kind(&w.meta, &d).await;
    put_row(&w, kind, &d, vec![2]).await;

    tree_row_passes(false, false);
    let r = run_verify(&w, &full()).await;
    assert!(mismatch_of(&r, &d).is_empty(), "no pass, no finding");
    tree_row_passes(true, false);
    let r = run_verify(&w, &full()).await;
    assert_eq!(mismatch_of(&r, &d).len(), 1, "{:#?}", r.problems);
    assert!(r.derived[kind].in_history_order > 0);
    tree_row_passes(true, true);
    let r = run_verify(&w, &full()).await;
    assert_eq!(mismatch_of(&r, &d).len(), 1, "{:#?}", r.problems);
    assert_eq!(r.problems.len(), 1, "{:#?}", r.problems);

    for (history_order, key_order) in [(true, false), (false, true)] {
        tree_row_passes(history_order, key_order);
        let before = snapshot(&w).await;
        let dry = rederive_kinds(&w, &[kind], true).await;
        assert_eq!(dry.kind_reports[kind].overwritten, 1, "{dry:?}");
        assert_eq!(snapshot(&w).await, before, "a dry run writes nothing");
        let fixed = rederive_kinds(&w, &[kind], false).await;
        assert_eq!(fixed.kind_reports[kind].overwritten, 1, "{fixed:?}");
        tree_row_passes(true, true);
        assert_clean(&w).await;
        put_row(&w, kind, &d, vec![2]).await;
    }
}

/// A damaged row of a tree no changeset reaches (its changeset was
/// removed) is not the history-order pass's: the key-order scan finds it,
/// and repair rewrites it.
#[tokio::test]
async fn a_damaged_tree_row_no_changeset_reaches_is_found_in_key_order() {
    let w = world().await;
    let lost = commit(&w.repo, &[w.tip()], &[("u/only.txt", Some(b"unreached\n"))]).await;
    w.repo.derive_search(lost).await.unwrap();
    let u = dir_of(&w.repo, w.repo.root_tree(lost).await.unwrap(), "u").await;
    assert!(w.meta.remove_changeset(&lost));
    let kind = tree_row_kind(&w.meta, &u).await;
    put_row(&w, kind, &u, vec![2]).await;

    tree_row_passes(true, false);
    let r = run_verify(&w, &full()).await;
    assert!(mismatch_of(&r, &u).is_empty(), "{:#?}", r.problems);
    tree_row_passes(true, true);
    let r = run_verify(&w, &full()).await;
    assert_eq!(mismatch_of(&r, &u).len(), 1, "{:#?}", r.problems);

    let before = snapshot(&w).await;
    let dry = rederive_kinds(&w, &[kind], true).await;
    assert!(dry.kind_reports[kind].overwritten >= 1, "{dry:?}");
    assert_eq!(snapshot(&w).await, before, "a dry run writes nothing");
    let fixed = rederive_kinds(&w, &[kind], false).await;
    assert!(fixed.kind_reports[kind].overwritten >= 1, "{fixed:?}");
    assert_ne!(row(&w, kind, &u).await, Bytes::from(vec![2]));
}

/// A root whose recompute fails in the history-order pass (a node below
/// it is gone) leaves its rows to the key-order scan: a damaged row the
/// failed recompute had computed, and no other root compared, is still
/// reported, and the gone node is reported by the tree check.
#[tokio::test]
async fn rows_of_a_tree_whose_recompute_fails_are_left_to_the_key_order_scan() {
    let blobs = Arc::new(MemoryBlobStore::new());
    let meta = Arc::new(MemoryMetaStore::new());
    let r = Repo::new(blobs.clone(), meta.clone());
    let c1 = commit(
        &r,
        &[],
        &[("a/f.txt", Some(b"one\n")), ("z/g.txt", Some(b"zed\n"))],
    )
    .await;
    r.derive_search(c1).await.unwrap();
    let c2 = commit(&r, &[c1], &[("a/f.txt", Some(b"two\n"))]).await;
    r.derive_search(c2).await.unwrap();
    assert!(meta.cas_ref("main", None, Some(c2)).await.unwrap());
    let root1 = r.root_tree(c1).await.unwrap();
    let a1 = dir_of(&r, root1, "a").await;
    let z = dir_of(&r, root1, "z").await;
    // `a` sorts before `z`: c1's `a` is computed, then its root fails.
    blobs.delete(&z).await.unwrap();
    let kind = tree_row_kind(&meta, &a1).await;
    meta.put_derived(kind, &a1, Bytes::from(vec![2]))
        .await
        .unwrap();

    let fresh = Repo::new(blobs.clone(), meta.clone());
    tree_row_passes(true, false);
    let report = verify(&fresh, &full(), &Quiet).await.unwrap();
    assert!(
        mismatch_of(&report, &a1).is_empty(),
        "{:#?}",
        report.problems
    );
    tree_row_passes(true, true);
    let report = verify(&fresh, &full(), &Quiet).await.unwrap();
    assert_eq!(mismatch_of(&report, &a1).len(), 1, "{:#?}", report.problems);
    assert_eq!(
        report.stats.tree_roots_left_to_key_order, 2,
        "both roots reach the gone node: {:?}",
        report.stats
    );
    let z_hex = z.to_hex();
    assert!(
        (report.problems.iter())
            .any(|p| p.code == "missing_tree" && p.key.as_deref() == Some(z_hex.as_str())),
        "why the roots' rows were not checked: {:#?}",
        report.problems
    );
    let skipped: u64 = TREE_ROW_KINDS
        .iter()
        .map(|k| report.derived[*k].skipped)
        .sum();
    assert!(
        skipped >= 2,
        "both roots' rows are skipped as unrecomputable: {report:#?}"
    );
}

/// A memo small enough to drop a node partway through one root: the same
/// subtree under two directories is computed twice, and still compared
/// once, so a damaged row of it is reported once.
#[tokio::test]
async fn a_node_the_memo_drops_mid_root_is_compared_once() {
    let blobs = Arc::new(MemoryBlobStore::new());
    let meta = Arc::new(MemoryMetaStore::new());
    let r = Repo::new(blobs.clone(), meta.clone());
    let mut files: Vec<(String, Vec<u8>)> = Vec::new();
    for d in ["a", "b"] {
        files.push((format!("{d}/x/same.txt"), b"one subtree\n".to_vec()));
        // Enough rows besides between the two copies to fill a tiny memo.
        for i in 0..8 {
            files.push((format!("{d}/y{i}/f.txt"), format!("{d} {i}\n").into_bytes()));
        }
    }
    let refs: Vec<(&str, Option<&[u8]>)> = files
        .iter()
        .map(|(p, b)| (p.as_str(), Some(b.as_slice())))
        .collect();
    let c = commit(&r, &[], &refs).await;
    r.derive_search(c).await.unwrap();
    assert!(meta.cas_ref("main", None, Some(c)).await.unwrap());
    let root = r.root_tree(c).await.unwrap();
    let x = dir_of(&r, dir_of(&r, root, "a").await, "x").await;
    assert_eq!(x, dir_of(&r, dir_of(&r, root, "b").await, "x").await);
    let kind = tree_row_kind(&meta, &x).await;
    meta.put_derived(kind, &x, Bytes::from(vec![2]))
        .await
        .unwrap();

    let fresh = Repo::new(blobs.clone(), meta.clone()).with_cache_budget(1);
    tree_row_passes(true, true);
    let report = verify(&fresh, &full(), &Quiet).await.unwrap();
    assert!(report.stats.tree_row_memo_clears > 0, "{:?}", report.stats);
    assert_eq!(mismatch_of(&report, &x).len(), 1, "{:#?}", report.problems);
    for kind in TREE_ROW_KINDS {
        let rows = meta
            .list_derived_keys(kind, None, usize::MAX)
            .await
            .unwrap()
            .len() as u64;
        let s = &report.derived[kind];
        assert_eq!(s.checked, rows, "{kind}: {s:?}");
    }
}

/// The history-order pass and the key-order scan together compare every
/// tree filter row exactly once, per kind: the skip set holds exactly the
/// keys the first pass compared, keyframes and patches apart.
#[tokio::test]
async fn every_tree_row_is_compared_once_per_kind() {
    let w = world().await;
    for (history_order, key_order) in [(true, true), (false, true)] {
        tree_row_passes(history_order, key_order);
        let r = run_verify(&w, &full()).await;
        assert!(r.ok(), "{:#?}", r.problems);
        for kind in TREE_ROW_KINDS {
            let rows = rows_of(&w, kind).await.len() as u64;
            let s = &r.derived[kind];
            assert_eq!(s.checked, rows, "{kind}: {s:?}");
            if history_order {
                assert_eq!(
                    s.in_history_order, rows,
                    "every row is reachable: {kind}: {s:?}"
                );
            } else {
                assert_eq!(s.in_history_order, 0, "{kind}: {s:?}");
            }
        }
    }
}

/// Every blame row's lines and credits are checked; within the budget only
/// some rows are recomputed, from the run's offset, at least one, and the
/// report says how many of how many; `All` recomputes every row. A row
/// whose recomputation differs (consistent with the file) is a note, seen
/// only when its row is the one recomputed.
#[tokio::test]
async fn blame_rows_are_recomputed_within_a_budget_from_an_offset() {
    let w = world().await;
    let key = crate::blame::cache_key(w.tip(), &rp("a.txt"));
    let mut row_a: crate::blame::CachedBlame =
        postcard::from_bytes(&row(&w, BLAME_KIND, &key).await).unwrap();
    // Credited to another stored changeset: the lines still match the
    // file, only a recomputation sees it.
    let other = w.ids[0];
    assert_ne!(row_a.1[0].changeset, other);
    row_a.1[0].changeset = other;
    put_row(&w, BLAME_KIND, &key, postcard::to_stdvec(&row_a).unwrap()).await;
    let differs = |r: &VerifyReport| {
        (r.notes.iter()).any(|n| n.contains("blame row for a.txt") && n.contains("differs"))
    };
    let with = |recompute: BlameRecompute, offset: u64| VerifyOptions {
        blame_recompute: recompute,
        blame_offset: Some(offset),
        ..full()
    };

    let all = run_verify(&w, &with(BlameRecompute::All, 0)).await;
    assert!(
        all.ok(),
        "a differing recomputation is not a problem: {:#?}",
        all.problems
    );
    let rows = all.stats.blame_rows_to_recompute;
    assert!(rows >= 3, "{:?}", all.stats);
    assert_eq!(all.stats.blame_rows_recomputed, rows);
    assert!(differs(&all), "{:#?}", all.notes);

    let mut seen = 0;
    for offset in 0..rows {
        let r = run_verify(
            &w,
            &with(BlameRecompute::Budget(std::time::Duration::ZERO), offset),
        )
        .await;
        assert!(r.ok(), "{:#?}", r.problems);
        assert_eq!(r.stats.blame_offset, offset);
        assert_eq!(r.stats.blame_rows_to_recompute, rows);
        assert_eq!(
            r.stats.blame_rows_recomputed, 1,
            "at least one, here no more"
        );
        assert_eq!(
            r.derived[BLAME_KIND].checked, rows,
            "every row's lines are checked"
        );
        let note = format!("blame rows recomputed: 1 of {rows}, from offset {offset}");
        assert!(
            r.notes[0].starts_with(&note),
            "first, ahead of the row notes: {:#?}",
            r.notes
        );
        if differs(&r) {
            seen += 1;
            // The same offset recomputes the same row.
            let again = run_verify(
                &w,
                &with(BlameRecompute::Budget(std::time::Duration::ZERO), offset),
            )
            .await;
            assert!(differs(&again));
        }
    }
    assert_eq!(seen, 1, "each row is recomputed from exactly one offset");
    // An offset past the rows (the clock's, say) reports the row it starts at.
    let r = run_verify(
        &w,
        &with(BlameRecompute::Budget(std::time::Duration::ZERO), rows + 1),
    )
    .await;
    assert_eq!(r.stats.blame_offset, 1);
}

/// `f` brought into `main` by `n` merges, each of a branch that changed
/// its one line: a blame of it starts one walk below each merge.
async fn merged_many_times(n: usize) -> (Repo, ChangesetId) {
    let meta = Arc::new(MemoryMetaStore::new());
    let r = Repo::new(Arc::new(MemoryBlobStore::new()), meta);
    let mut main = commit(&r, &[], &[("f", Some(&b"0\n"[..]))]).await;
    for i in 1..=n {
        let text = format!("b{i}\n");
        let side = commit(&r, &[main], &[("f", Some(text.as_bytes()))]).await;
        main = commit(&r, &[main, side], &[("f", Some(text.as_bytes()))]).await;
    }
    r.meta().cas_ref("main", None, Some(main)).await.unwrap();
    (r, main)
}

/// A blame past [`crate::blame_follow::FOLLOW_WALKS`] walks, finished as a
/// server finishes one: a first request caches the oldest part, a second
/// goes on from there and caches the answer.
async fn blamed_in_two_requests(r: &Repo, tip: ChangesetId) -> crate::blame::CachedBlame {
    let path = rp("f");
    let first = r
        .blame_run(tip, &path, None, true, crate::blame_follow::FOLLOW_WALKS)
        .await
        .unwrap();
    assert!(!first.complete, "the first request stops at the walk limit");
    let second = r
        .blame_run(tip, &path, None, true, crate::blame_follow::FOLLOW_WALKS)
        .await
        .unwrap();
    assert!(second.complete, "the second request finishes it");
    let key = crate::blame::cache_key(tip, &path);
    let row = r.meta().get_derived(BLAME_KIND, &key).await.unwrap();
    postcard::from_bytes(&row.expect("the finished blame is cached")).unwrap()
}

fn blame_only(recompute: BlameRecompute) -> VerifyOptions {
    VerifyOptions {
        full: true,
        derived: vec![BLAME_KIND],
        blame_recompute: recompute,
        ..VerifyOptions::default()
    }
}

fn differs(r: &VerifyReport) -> bool {
    (r.notes.iter()).any(|n| n.contains("blame row for f ") && n.contains("differs"))
}

/// A sound blame of a file with more merges to follow than one request
/// walks below is recomputed to its end, as its second request finished
/// it, and checks clean.
#[tokio::test]
async fn a_blame_finished_by_a_second_request_checks_clean() {
    let (r, tip) = merged_many_times(crate::blame_follow::FOLLOW_WALKS + 6).await;
    blamed_in_two_requests(&r, tip).await;
    let report = verify(&r, &blame_only(BlameRecompute::All), &Quiet)
        .await
        .unwrap();
    assert!(report.ok(), "{:#?}", report.problems);
    assert_eq!(report.stats.blame_rows_recomputed, 1, "{:?}", report.stats);
    assert!(!differs(&report), "a sound row: {:#?}", report.notes);
    assert_eq!(report.derived[BLAME_KIND].unverifiable, 0);
}

/// On such a file a row that credits a line wrongly is still found.
#[tokio::test]
async fn a_wrong_blame_past_the_walk_limit_is_found() {
    let (r, tip) = merged_many_times(crate::blame_follow::FOLLOW_WALKS + 6).await;
    let mut row = blamed_in_two_requests(&r, tip).await;
    let base = r.query_skiplist(tip).await.unwrap();
    let other = base.last().expect("a root ancestor").id;
    assert_ne!(row.1[0].changeset, other);
    row.1[0].changeset = other;
    let key = crate::blame::cache_key(tip, &rp("f"));
    r.meta()
        .put_derived(
            BLAME_KIND,
            &key,
            Bytes::from(postcard::to_stdvec(&row).unwrap()),
        )
        .await
        .unwrap();
    let report = verify(&r, &blame_only(BlameRecompute::All), &Quiet)
        .await
        .unwrap();
    assert!(differs(&report), "{:#?}", report.notes);
}

/// When the budget ends before the recomputation does, the row is said to
/// be unchecked, never to differ.
#[tokio::test]
async fn a_blame_not_recomputed_to_its_end_is_unchecked() {
    let (r, tip) = merged_many_times(crate::blame_follow::FOLLOW_WALKS + 6).await;
    blamed_in_two_requests(&r, tip).await;
    let report = verify(
        &r,
        &blame_only(BlameRecompute::Budget(std::time::Duration::ZERO)),
        &Quiet,
    )
    .await
    .unwrap();
    assert!(report.ok(), "{:#?}", report.problems);
    assert!(!differs(&report), "{:#?}", report.notes);
    assert_eq!(report.derived[BLAME_KIND].unverifiable, 1);
    assert!(
        (report.notes.iter()).any(|n| n.contains("blame row for f ") && n.contains("not checked")),
        "{:#?}",
        report.notes
    );
}

/// Under `--full`, a blame row keyed by a changeset no ref points at is
/// counted, not checked.
#[tokio::test]
async fn blame_rows_of_no_tip_are_counted() {
    let w = world().await;
    let before = run_verify(&w, &full()).await;
    assert!(before.ok(), "{:#?}", before.problems);
    let tip_key = crate::blame::cache_key(w.tip(), &rp("a.txt"));
    let stored = row(&w, BLAME_KIND, &tip_key).await;
    let old = crate::blame::cache_key(w.ids[0], &rp("a.txt"));
    assert_ne!(old, tip_key);
    put_row(&w, BLAME_KIND, &old, stored).await;
    let after = run_verify(&w, &full()).await;
    assert!(after.ok(), "{:#?}", after.problems);
    assert_eq!(
        after.stats.blame_rows_of_no_tip,
        before.stats.blame_rows_of_no_tip + 1
    );
    assert_eq!(
        after.derived[BLAME_KIND].checked,
        before.derived[BLAME_KIND].checked
    );
}

/// Under `--full`, the per-changeset rows are read a visit window at a time:
/// across several windows every stored row is found and compared, none is
/// reported missing, history-tree-v4 included.
#[tokio::test]
async fn per_changeset_rows_are_found_across_visit_windows() {
    let meta = Arc::new(MemoryMetaStore::new());
    let r = Repo::new(Arc::new(MemoryBlobStore::new()), meta.clone());
    let n = 2 * super::verify::VISIT_WINDOW + 7;
    let mut head = commit(&r, &[], &[("a.txt", Some(&b"0\n"[..]))]).await;
    for i in 1..n {
        let path = format!("d{}/f.txt", i % 5);
        let text = format!("{i}\n");
        head = commit(&r, &[head], &[(&path, Some(text.as_bytes()))]).await;
    }
    assert!(meta.cas_ref("main", None, Some(head)).await.unwrap());
    derived::derive::<HistoryTree>(&r, head).await.unwrap();
    derived::derive::<LastMerge>(&r, head).await.unwrap();
    let rep = verify(&Repo::new(r.blobs().clone(), meta), &full(), &Quiet)
        .await
        .unwrap();
    assert!(rep.ok(), "{:#?}", rep.problems);
    for kind in ["history-tree-v4", "last_merge-v1"] {
        let s = &rep.derived[kind];
        assert_eq!(s.missing, 0, "{kind}: {s:?}");
        assert_eq!(s.checked, n as u64, "{kind}: {s:?}");
    }
}

// --- what a full verify holds (issue 167) -----------------------------------

/// A report without its times, to compare two runs.
fn timeless(r: &VerifyReport) -> String {
    let mut stats = serde_json::to_value(&r.stats).unwrap();
    stats.as_object_mut().unwrap().remove("phase_millis");
    let mut derived = serde_json::to_value(&r.derived).unwrap();
    for kind in derived.as_object_mut().unwrap().values_mut() {
        kind.as_object_mut().unwrap().remove("millis");
    }
    format!(
        "{} {:?} {stats} {derived} {:#?} {} {:?}",
        r.mode, r.refs, r.problems, r.problems_total, r.notes
    )
}

/// What a full verify of `repo` found, with its writes sunk, after checking
/// that keeping every write (as before) finds exactly the same; and the most
/// rows the shadow held after a changeset without and with the sink, and the
/// rows the sink kept, by kind.
struct Both {
    report: VerifyReport,
    rows_kept_all: usize,
    rows: usize,
    kept: BTreeMap<String, u64>,
}

async fn verify_both(repo: &Repo) -> Both {
    let run = |no_sink: bool| async move {
        super::verify::NO_SINK.with(|n| n.set(no_sink));
        let opts = VerifyOptions {
            blame_offset: Some(0),
            ..full()
        };
        let report = verify(repo, &opts, &Quiet).await;
        super::verify::NO_SINK.with(|n| n.set(false));
        let (rows, kept) = super::verify::SHADOW_ROWS.with(|r| r.borrow().clone());
        (report.unwrap(), rows, kept)
    };
    let (all, rows_kept_all, _) = run(true).await;
    let (report, rows, kept) = run(false).await;
    assert_eq!(timeless(&report), timeless(&all));
    Both {
        report,
        rows_kept_all,
        rows,
        kept,
    }
}

/// `value`, part `part` of `cs`'s history pack, with one bit of its content
/// changed under a checksum that holds, so that it still decodes: each such
/// bit, from the last.
fn sound_others(value: &Bytes, cs: ChangesetId, part: u32) -> impl Iterator<Item = Bytes> {
    use derived::history_pack::{canonical, decode_part, sealed};
    let rest = canonical(value).unwrap().into_owned();
    (0..rest.len() * 8).rev().filter_map(move |bit| {
        let mut rest = rest.clone();
        rest[bit / 8] ^= 1 << (bit % 8);
        let other = sealed(cs, part, &rest);
        decode_part(&other, cs, part).is_ok().then_some(other)
    })
}

/// A full verify keeps of what its recomputations write only the rows the
/// store does not hold, and finds the same as when it kept them all: on a
/// healthy store, where it keeps nothing, and with each per-changeset kind
/// damaged at one changeset.
#[tokio::test]
async fn a_full_verify_finds_the_same_keeping_only_what_the_store_lacks() {
    let w = world().await;
    let both = verify_both(&w.repo).await;
    assert!(both.report.ok(), "{:#?}", both.report.problems);
    assert!(both.kept.values().all(|n| *n == 0), "{:?}", both.kept);
    assert_eq!(both.rows, 0);
    assert!(both.rows_kept_all > 0);
    for (kind, victim) in [
        ("generation", 2),
        ("skiplist", 2),
        ("last_merge-v1", 5),
        ("root_tree", 2),
        ("history-tree-v4", 2),
        ("log-filter-v1", 5),
    ] {
        let w = world().await;
        let id = w.ids[victim];
        let good = row(&w, kind, &id.0).await;
        put_row(&w, kind, &id.0, flip(&good)).await;
        let both = verify_both(&w.repo).await;
        let p = only(&both.report, "derived_mismatch");
        assert_eq!(p.kind.as_deref(), Some(kind), "{:#?}", both.report.problems);
        assert_eq!(p.changeset.as_deref(), Some(id.to_string().as_str()));
    }
}

/// A damaged history part is reported once, at the changeset that wrote it,
/// whether it is a later part of an earlier changeset's pack that a later
/// pack shares, or the first part, and the changesets after it find nothing
/// though their recomputations read it: the shadow keeps the recomputed one.
#[tokio::test]
async fn damaged_history_parts_are_reported_once_at_their_writer() {
    let (w, chunk) = wide_world().await;
    let wide = w.ids[7];
    for (kind, key) in [("history-node-v4", chunk), ("history-tree-v4", wide.0)] {
        let good = row(&w, kind, &key).await;
        let part = match kind {
            "history-tree-v4" => 0,
            _ => derived::history_pack::part_identity(&good).unwrap().1,
        };
        // A bit that only changes what the part says, not which nodes it
        // points to, which would also be reported, as missing.
        let mut tried = 0;
        let both = loop {
            let other = sound_others(&good, wide, part).nth(tried).expect("a bit");
            put_row(&w, kind, &key, other).await;
            let both = verify_both(&w.repo).await;
            if both.report.problems.len() == 1 || tried == 64 {
                break both;
            }
            tried += 1;
        };
        let p = only(&both.report, "derived_mismatch");
        assert_eq!(p.kind.as_deref(), Some(kind), "{:#?}", both.report.problems);
        assert_eq!(p.key, Some(key.to_hex()));
        assert_eq!(p.changeset.as_deref(), Some(wide.to_string().as_str()));
        assert_eq!(both.report.problems.len(), 1, "{:#?}", both.report.problems);
        assert!(both.rows > 0, "{kind}: the recomputed part is held");
        put_row(&w, kind, &key, good).await;
        assert_clean(&w).await;
    }
}

/// A linear history of `n` changesets with every per-changeset kind
/// derived, `main` at its tip.
async fn long_history(n: u32) -> Repo {
    let r = Repo::new(
        Arc::new(MemoryBlobStore::new()),
        Arc::new(MemoryMetaStore::new()),
    );
    let mut parent: Vec<ChangesetId> = Vec::new();
    for i in 0..n {
        let path = format!("d{}/f{}.txt", i % 7, i % 13);
        let body = format!("{i}\n");
        parent = vec![commit(&r, &parent, &[(path.as_str(), Some(body.as_bytes()))]).await];
    }
    let tip = parent[0];
    derived::derive::<HistoryTree>(&r, tip).await.unwrap();
    derived::derive::<LastMerge>(&r, tip).await.unwrap();
    derived::derive::<derived::LogFilterIndex>(&r, tip)
        .await
        .unwrap();
    r.meta().cas_ref("main", None, Some(tip)).await.unwrap();
    r
}

/// Ancestors whose rows are missing are derived by the first recomputation
/// that reads them and kept, once each, since the store lacks them: the
/// changesets after them read them from the shadow, not deriving them again.
#[tokio::test]
async fn a_run_of_missing_ancestor_rows_is_kept_once() {
    let r = long_history(40).await;
    let mut chain = Vec::new();
    let mut at = r.meta().get_ref("main").await.unwrap();
    while let Some(id) = at {
        chain.push(id);
        at = r
            .meta()
            .get_changeset(&id)
            .await
            .unwrap()
            .unwrap()
            .parents
            .first()
            .copied();
    }
    chain.reverse();
    let gone: Vec<Hash> = chain[10..=30].iter().map(|id| id.0).collect();
    r.meta()
        .delete_derived_keys(&["generation"], &gone)
        .await
        .unwrap();
    let both = verify_both(&r).await;
    assert!(both.report.ok(), "{:#?}", both.report.problems);
    assert_eq!(both.report.derived["generation"].missing, 21);
    assert_eq!(both.kept.get("generation"), Some(&21), "{:?}", both.kept);
}

/// Over a long history the shadow of a full verify holds a few changesets'
/// writes at most, where it held every write before; with a kind missing
/// from the store altogether it holds that kind's rows, as derived, and no
/// more than it held before.
#[tokio::test]
async fn the_shadow_of_a_full_verify_stays_bounded() {
    let r = long_history(2000).await;
    let both = verify_both(&r).await;
    assert!(both.report.ok(), "{:#?}", both.report.problems);
    assert!(both.rows_kept_all > 1000, "{}", both.rows_kept_all);
    assert!(both.rows <= 16, "{} rows held", both.rows);
    r.meta().delete_derived_kind("root_tree").await.unwrap();
    let both = verify_both(&r).await;
    assert!(both.report.ok(), "{:#?}", both.report.problems);
    assert!(
        both.rows <= both.rows_kept_all,
        "{} > {}",
        both.rows,
        both.rows_kept_all
    );
}

/// What a dry run of `kinds` on `repo` reports, its writes sunk, after
/// checking that keeping every write (as before) reports the same; with the
/// most rows its shadow held after a changeset or a batch, without and with
/// the sink, and the rows the sink kept, by kind.
async fn dry_both(
    repo: &Repo,
    kinds: &[&'static str],
) -> (RederiveReport, usize, usize, BTreeMap<String, u64>) {
    let run = |no_sink: bool| async move {
        super::verify::NO_SINK.with(|n| n.set(no_sink));
        let opts = RederiveOptions {
            kinds: kinds.to_vec(),
            scope: Scope::All,
            dry_run: true,
            max_problems: 1000,
            jobs: 4,
            missing_only: false,
        };
        let report = rederive(repo, &opts, &Quiet).await;
        super::verify::NO_SINK.with(|n| n.set(false));
        let (rows, kept) = super::verify::SHADOW_ROWS.with(|r| r.borrow().clone());
        (report.unwrap(), rows, kept)
    };
    let timeless = |r: &RederiveReport| {
        let mut v = serde_json::to_value(r).unwrap();
        v.as_object_mut().unwrap().remove("elapsed_secs");
        v
    };
    let (all, rows_all, _) = run(true).await;
    let (report, rows, kept) = run(false).await;
    assert_eq!(timeless(&report), timeless(&all));
    (report, rows_all, rows, kept)
}

const DRY_KINDS: [&str; 9] = [
    "generation",
    "skiplist",
    "last_merge-v1",
    "root_tree",
    "history-tree-v4",
    "blob-trigrams-keyframe-v2",
    "blob-trigrams-v2",
    "tree-trigrams-keyframe-v2",
    "tree-trigrams-v2",
];

/// A dry run keeps of what its recomputations write only the rows the store
/// does not hold, and reports what it did before: on a healthy store, where
/// it keeps nothing, and with each per-changeset kind damaged, where it
/// reports that row alone.
#[tokio::test]
async fn a_dry_run_reports_the_same_keeping_only_what_the_store_lacks() {
    let w = world().await;
    let (report, rows_all, _, kept) = dry_both(&w.repo, &DRY_KINDS).await;
    assert_eq!(report.changed(), 0, "{:#?}", report.kind_reports);
    assert!(kept.values().all(|n| *n == 0), "{kept:?}");
    assert!(rows_all > 0);
    for (kind, victim) in [
        ("generation", 2),
        ("skiplist", 2),
        ("last_merge-v1", 5),
        ("root_tree", 2),
        ("history-tree-v4", 2),
    ] {
        let w = world().await;
        let id = w.ids[victim];
        let good = row(&w, kind, &id.0).await;
        put_row(&w, kind, &id.0, flip(&good)).await;
        let (report, _, rows, _) = dry_both(&w.repo, &DRY_KINDS).await;
        let want = vec![(kind.to_string(), 1, 0)];
        assert_eq!(touched(&report), want, "{kind}: {:#?}", report.kind_reports);
        assert!(rows > 0, "{kind}: the recomputed row is held");
    }
}

/// Over a long history a dry run's shadow holds a few changesets' writes at
/// most, where it held every write before; with a kind missing from the
/// store altogether it holds that kind's rows, which a real run would write.
#[tokio::test]
async fn the_shadow_of_a_dry_run_stays_bounded() {
    let r = long_history(2000).await;
    let (report, rows_all, rows, kept) = dry_both(&r, &DRY_KINDS).await;
    assert_eq!(report.changed(), 0, "{:#?}", report.kind_reports);
    assert!(rows_all > 1000, "{rows_all}");
    assert!(rows <= 16, "{rows} rows held, kept {kept:?}");
    r.meta().delete_derived_kind("root_tree").await.unwrap();
    let (report, rows_all, rows, _) = dry_both(&r, &DRY_KINDS).await;
    assert_eq!(report.changed(), 2000, "{:#?}", report.kind_reports);
    assert!(rows <= rows_all, "{rows} > {rows_all}");
}

const PER_CHANGESET: [&str; 6] = [
    "generation",
    "skiplist",
    "last_merge-v1",
    "root_tree",
    "history-tree-v4",
    "log-filter-v1",
];

/// A rederive of `kinds` on a repo with nothing cached, as a new process
/// runs it.
async fn rederive_fresh(
    blobs: &Arc<MemoryBlobStore>,
    meta: &Arc<MemoryMetaStore>,
    kinds: &[&'static str],
    dry_run: bool,
) -> RederiveReport {
    rederive_fresh_jobs(blobs, meta, kinds, dry_run, 4).await
}

async fn rederive_fresh_jobs(
    blobs: &Arc<MemoryBlobStore>,
    meta: &Arc<MemoryMetaStore>,
    kinds: &[&'static str],
    dry_run: bool,
    jobs: usize,
) -> RederiveReport {
    let repo = Repo::new(blobs.clone(), meta.clone());
    let opts = RederiveOptions {
        kinds: kinds.to_vec(),
        scope: Scope::All,
        dry_run,
        max_problems: 1000,
        jobs,
        missing_only: false,
    };
    rederive(&repo, &opts, &Quiet).await.unwrap()
}

/// Every per-changeset row, by kind.
async fn per_changeset_rows(meta: &MemoryMetaStore) -> Vec<Vec<(Hash, Bytes)>> {
    let mut out = Vec::new();
    for k in PER_CHANGESET {
        out.push(meta.list_derived(k, None, usize::MAX).await.unwrap());
    }
    out
}

/// Every blob `blobs` holds.
async fn blob_set(blobs: &MemoryBlobStore) -> BTreeSet<Hash> {
    let all = blobs.list_page(None, usize::MAX).await.unwrap();
    all.into_iter().map(|m| m.hash).collect()
}

/// The tree nodes of [`world`]'s changesets that its store does not hold:
/// none unless trees are left out at create.
async fn unstored_tree_nodes() -> BTreeSet<Hash> {
    let w = world().await;
    let before = blob_set(&w.blobs).await;
    for id in w.ids.iter().copied().chain([w.copy]) {
        w.repo.materialize_tree(id).await.unwrap();
    }
    let after = blob_set(&w.blobs).await;
    after.difference(&before).copied().collect()
}

/// A real rederive put back the rows, refs and ref log of `meta`, kept every
/// blob of `blobs`, and added only tree nodes left out at create, which
/// recomputing a root tree stores.
async fn assert_repaired(w: &World, meta: &str, blobs: &BTreeSet<Hash>, case: &str) {
    assert!(meta_snapshot(w).await == meta, "{case}: the rows differ");
    let now = blob_set(&w.blobs).await;
    assert!(now.is_superset(blobs), "{case}: a blob went");
    let trees = unstored_tree_nodes().await;
    let added: Vec<_> = now.difference(blobs).collect();
    assert!(
        added.iter().all(|h| trees.contains(h)),
        "{case}: added {added:?}, of which only tree nodes {trees:?} may be"
    );
}

/// What a rederive changed or failed at, by kind.
fn touched(r: &RederiveReport) -> Vec<(String, u64, u64)> {
    (r.kind_reports.iter())
        .filter(|(_, k)| k.filled + k.overwritten + k.failed > 0)
        .map(|(n, k)| (n.clone(), k.filled + k.overwritten, k.failed))
        .collect()
}

/// A rederive in a new process reads the stored rows of a window ahead of
/// recomputing them, and later kinds and changesets read some through the
/// repo's caches. With one row damaged, every rederive that includes its
/// kind rewrites that row alone, dry or not. A dry run writes nothing; a
/// real one leaves the rows as they were before the damage, storing at most
/// trees left out at create, and a full verify finds the store clean.
#[tokio::test]
async fn a_damaged_row_read_ahead_is_not_built_on() {
    for kind in PER_CHANGESET {
        for victim in [1, 2, 4, 5] {
            let sets: Vec<Vec<&'static str>> = vec![
                vec![kind],
                PER_CHANGESET.to_vec(),
                vec!["last_merge-v1"],
                vec!["history-tree-v4"],
                vec!["log-filter-v1"],
            ];
            for set in sets {
                if !kinds::with_dependencies(&set).contains(&kind) {
                    continue;
                }
                let w = world().await;
                let (meta, blobs) = (meta_snapshot(&w).await, blob_set(&w.blobs).await);
                let id = w.ids[victim];
                let good = row(&w, kind, &id.0).await;
                put_row(&w, kind, &id.0, flip(&good)).await;
                let damaged = snapshot(&w).await;
                let want = vec![(kind.to_string(), 1, 0)];
                let case = format!("{kind} of ids[{victim}], rederiving {set:?}");
                let dry = rederive_fresh(&w.blobs, &w.meta, &set, true).await;
                assert_eq!(touched(&dry), want, "{case}, dry: {:#?}", dry.problems);
                assert!(snapshot(&w).await == damaged, "{case}: a dry run wrote");
                let r = rederive_fresh(&w.blobs, &w.meta, &set, false).await;
                assert_eq!(touched(&r), want, "{case}: {:#?}", r.problems);
                assert_repaired(&w, &meta, &blobs, &case).await;
                let fresh = Repo::new(w.blobs.clone(), w.meta.clone());
                let v = verify(&fresh, &full(), &Quiet).await.unwrap();
                assert!(v.ok(), "{case}: {:#?}", v.problems);
            }
        }
    }
}

/// A root tree row naming another changeset's tree, which exists: the
/// history derived on it would be wrong, not missing.
#[tokio::test]
async fn a_root_tree_row_naming_another_tree_is_not_built_on() {
    let w = world().await;
    let (meta, blobs) = (meta_snapshot(&w).await, blob_set(&w.blobs).await);
    let other = row(&w, "root_tree", &w.ids[1].0).await;
    put_row(&w, "root_tree", &w.ids[2].0, other).await;
    let damaged = snapshot(&w).await;
    let want = vec![("root_tree".to_string(), 1, 0)];
    let dry = rederive_fresh(&w.blobs, &w.meta, &PER_CHANGESET, true).await;
    assert_eq!(touched(&dry), want, "{:#?}", dry.problems);
    assert!(snapshot(&w).await == damaged, "a dry run wrote");
    let r = rederive_fresh(&w.blobs, &w.meta, &PER_CHANGESET, false).await;
    assert_eq!(touched(&r), want, "{:#?}", r.problems);
    assert_repaired(&w, &meta, &blobs, "ids[2] naming ids[1]").await;
}

/// The same over a history longer than the windows read ahead, the damage
/// in the middle.
#[tokio::test]
async fn a_damaged_row_read_ahead_is_not_built_on_in_a_long_history() {
    // The last: a root tree row naming its parent's tree, trees left out.
    for (kind, lazy, other) in [
        ("generation", false, false),
        ("root_tree", false, false),
        ("root_tree", true, false),
        ("root_tree", true, true),
    ] {
        let blobs = Arc::new(MemoryBlobStore::new());
        let meta = Arc::new(MemoryMetaStore::new());
        let r = Repo::new(blobs.clone(), meta.clone()).with_lazy_create_trees(lazy);
        let mut chain: Vec<ChangesetId> = Vec::new();
        for i in 0..600u32 {
            let path = format!("d{}/f{}.txt", i % 7, i % 13);
            let body = format!("{i}\n");
            let parents: Vec<ChangesetId> = chain.last().copied().into_iter().collect();
            chain.push(commit(&r, &parents, &[(path.as_str(), Some(body.as_bytes()))]).await);
        }
        let tip = *chain.last().unwrap();
        for k in PER_CHANGESET {
            super::rows::derive_kind(k, &r, tip).await.unwrap();
        }
        r.meta().cas_ref("main", None, Some(tip)).await.unwrap();
        let victim = chain[300].0;
        let good = meta.get_derived(kind, &victim).await.unwrap().unwrap();
        let mut rows_before = Vec::new();
        for k in PER_CHANGESET {
            rows_before.push(meta.list_derived(k, None, usize::MAX).await.unwrap());
        }
        let bad = match other {
            false => flip(&good),
            true => meta
                .get_derived(kind, &chain[299].0)
                .await
                .unwrap()
                .unwrap(),
        };
        meta.put_derived(kind, &victim, bad).await.unwrap();
        let want = vec![(kind.to_string(), 1, 0)];
        let dry = rederive_fresh(&blobs, &meta, &PER_CHANGESET, true).await;
        assert_eq!(touched(&dry), want, "{kind}, dry: {:#?}", dry.problems);
        let rep = rederive_fresh(&blobs, &meta, &PER_CHANGESET, false).await;
        assert_eq!(touched(&rep), want, "{kind}: {:#?}", rep.problems);
        for (k, before) in PER_CHANGESET.iter().zip(rows_before) {
            let now = meta.list_derived(k, None, usize::MAX).await.unwrap();
            assert!(now == before, "{kind}: the {k} rows differ");
        }
    }
}

/// A full verify in a new process reads no row ahead of checking it: one
/// damaged row is reported as wrong once, at its changeset, and no row
/// computed from it is reported as wrong.
#[tokio::test]
async fn a_full_verify_reports_a_damaged_row_alone() {
    for kind in PER_CHANGESET {
        for victim in [1, 2, 4, 5] {
            let w = world().await;
            let id = w.ids[victim];
            let good = row(&w, kind, &id.0).await;
            put_row(&w, kind, &id.0, flip(&good)).await;
            let fresh = Repo::new(w.blobs.clone(), w.meta.clone());
            let v = verify(&fresh, &full(), &Quiet).await.unwrap();
            let p = only(&v, "derived_mismatch");
            assert_eq!(p.kind.as_deref(), Some(kind), "{:#?}", v.problems);
            assert_eq!(
                p.changeset,
                Some(id.to_string()),
                "{kind}: {:#?}",
                v.problems
            );
        }
    }
}

/// Trees left out at create are derived when read, from the changeset a
/// root tree row names them for. A damaged root tree row, flipped or naming
/// another changeset's tree, read ahead by a rederive, must not make the
/// history built on it, or a tree derived from it, wrong: one job or four.
#[tokio::test]
async fn a_damaged_root_tree_row_is_not_built_on_when_trees_are_left_out() {
    let probe = world_with(true).await;
    let root = row(&probe, "root_tree", &probe.ids[2].0).await;
    let root = Hash(root[..].try_into().unwrap());
    assert!(
        !probe.blobs.contains(&root).await.unwrap(),
        "the trees are left out"
    );
    for jobs in [1, 4] {
        for (victim, other) in [
            (1, None),
            (2, None),
            (4, None),
            (5, None),
            (2, Some(1)),
            (5, Some(4)),
            (4, Some(3)),
        ] {
            let w = world_with(true).await;
            let before = per_changeset_rows(&w.meta).await;
            let id = w.ids[victim];
            let good = row(&w, "root_tree", &id.0).await;
            let bad = match other {
                None => flip(&good),
                Some(o) => row(&w, "root_tree", &w.ids[o].0).await,
            };
            put_row(&w, "root_tree", &id.0, bad).await;
            let want = vec![("root_tree".to_string(), 1, 0)];
            let case = format!("ids[{victim}] naming {other:?}, {jobs} jobs");
            let dry = rederive_fresh_jobs(&w.blobs, &w.meta, &PER_CHANGESET, true, jobs).await;
            assert_eq!(touched(&dry), want, "{case}, dry: {:#?}", dry.problems);
            let r = rederive_fresh_jobs(&w.blobs, &w.meta, &PER_CHANGESET, false, jobs).await;
            assert_eq!(touched(&r), want, "{case}: {:#?}", r.problems);
            assert!(
                per_changeset_rows(&w.meta).await == before,
                "{case}: the rows differ"
            );
            let fresh = Repo::new(w.blobs.clone(), w.meta.clone());
            let v = verify(&fresh, &full(), &Quiet).await.unwrap();
            assert!(v.ok(), "{case}: {:#?}", v.problems);
        }
    }
}

/// Three merges in a line, each merge's child on the next merge's first
/// parent line, every per-changeset kind derived: base, a1, a2, b1, m1, c1,
/// b2, b3, m2, c2, x1, m3, tip.
async fn three_merges() -> (Arc<MemoryBlobStore>, Arc<MemoryMetaStore>, Vec<ChangesetId>) {
    let blobs = Arc::new(MemoryBlobStore::new());
    let meta = Arc::new(MemoryMetaStore::new());
    let r = Repo::new(blobs.clone(), meta.clone());
    let t = |s: &'static str| Some(s.as_bytes());
    let merge = |a: ChangesetId, b: ChangesetId, ts: i64| {
        let r = r.clone();
        async move {
            let request = MergeRequest {
                parents: [a, b],
                message: "merge".into(),
                authorship: Authorship {
                    author: "m".into(),
                    timestamp: Some(ts),
                },
                extra: BTreeMap::new(),
            };
            match r.merge(request).await.unwrap() {
                MergeResponse::Merged { id } => id,
                other => panic!("expected a clean merge: {other:?}"),
            }
        }
    };
    let base = commit(&r, &[], &[("a.txt", t("a\n")), ("d/b.txt", t("b\n"))]).await;
    let a1 = commit(&r, &[base], &[("a1.txt", t("1\n"))]).await;
    let a2 = commit(&r, &[a1], &[("a2.txt", t("2\n"))]).await;
    let b1 = commit(&r, &[base], &[("d/b1.txt", t("b1\n"))]).await;
    let m1 = merge(a2, b1, 5).await;
    let c1 = commit(&r, &[m1], &[("c1.txt", t("c1\n"))]).await;
    let b2 = commit(&r, &[b1], &[("d/b2.txt", t("b2\n"))]).await;
    let b3 = commit(&r, &[b2], &[("d/b3.txt", t("b3\n"))]).await;
    let m2 = merge(c1, b3, 9).await;
    let c2 = commit(&r, &[m2], &[("c2.txt", t("c2\n"))]).await;
    let x1 = commit(&r, &[c1], &[("x1.txt", t("x1\n"))]).await;
    let m3 = merge(c2, x1, 12).await;
    let tip = commit(&r, &[m3], &[("tip.txt", t("t\n"))]).await;
    for k in PER_CHANGESET {
        super::rows::derive_kind(k, &r, tip).await.unwrap();
    }
    meta.cas_ref("main", None, Some(tip)).await.unwrap();
    let ids = vec![base, a1, a2, b1, m1, c1, b2, b3, m2, c2, x1, m3, tip];
    (blobs, meta, ids)
}

/// A history repair finds a merge's base through the last merges, so it
/// checks them first: with the last merge of the first merge's child wrong,
/// `--kind history-tree-v4` rewrites that row alone, dry or not, and the
/// history it computes takes the right base (the shortcut through the base
/// agrees with the full computation, which tests assert).
#[tokio::test]
async fn a_history_repair_checks_the_last_merges_it_reads() {
    let (blobs, meta, ids) = three_merges().await;
    let before = per_changeset_rows(&meta).await;
    let c1 = ids[5];
    let zero = Bytes::copy_from_slice(&0u64.to_be_bytes());
    meta.put_derived("last_merge-v1", &c1.0, zero)
        .await
        .unwrap();
    let want = vec![("last_merge-v1".to_string(), 1, 0)];
    let dry = rederive_fresh(&blobs, &meta, &["history-tree-v4"], true).await;
    assert_eq!(touched(&dry), want, "dry: {:#?}", dry.problems);
    let r = rederive_fresh(&blobs, &meta, &["history-tree-v4"], false).await;
    assert_eq!(touched(&r), want, "{:#?}", r.problems);
    assert!(per_changeset_rows(&meta).await == before, "the rows differ");
    let fresh = Repo::new(blobs.clone(), meta.clone());
    let v = verify(&fresh, &full(), &Quiet).await.unwrap();
    assert!(v.ok(), "{:#?}", v.problems);
}
