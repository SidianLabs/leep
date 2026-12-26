//! `GET /v1/review-refs`: the open review refs that change a path (ADR
//! 0140).

use std::collections::BTreeMap;

use leep_core::api::ReviewRefsResponse;
use leep_core::{Changeset, ChangesetId, Error, FileChange};

use crate::review_overlaps_tests::{base, put_ref, review, roomy, settle};
use crate::tests::commit;
use crate::Repo;

/// The answer for `path` once every ref is worked out: asked once to
/// start the background, then again.
async fn warm(r: &Repo, path: &str) -> ReviewRefsResponse {
    r.review_refs_for(path, None, None).await.unwrap();
    settle(r).await;
    let out = r.review_refs_for(path, None, None).await.unwrap();
    assert!(!out.pending, "{out:?}");
    out
}

fn named(out: &ReviewRefsResponse) -> Vec<(&str, Vec<&str>, u64)> {
    out.refs
        .iter()
        .map(|e| {
            let paths = e.paths.iter().map(String::as_str).collect();
            (e.name.as_str(), paths, e.count)
        })
        .collect()
}

/// What `leep land --squash` stores: `tip`'s tree on `parent`, claimed as
/// its squash.
async fn squash(r: &Repo, parent: ChangesetId, tip: ChangesetId) -> ChangesetId {
    let (from, to) = (
        r.root_tree(parent).await.unwrap(),
        r.root_tree(tip).await.unwrap(),
    );
    let ids = [parent, tip];
    let diff = Repo::under(&ids, r.diff_trees(from, to, "")).await.unwrap();
    let mut changes = BTreeMap::new();
    for e in diff {
        let ch = match e.new {
            Some(f) => FileChange::Modify {
                content: f.content,
                kind: f.kind,
                size: f.size,
            },
            None => FileChange::Delete,
        };
        changes.insert(e.path, ch);
    }
    let cs = Changeset {
        parents: vec![parent],
        author: "squasher".into(),
        timestamp: 1,
        message: "squash".into(),
        changes,
        extra: BTreeMap::new(),
    };
    let (id, row) = r.create_squash(cs, tip, None).await.unwrap();
    assert!(row.is_some());
    id
}

/// A cold cache answers nothing yet and says so; once worked out, the
/// refs that change the path are named with who moved them, and a ref on
/// other files is not.
#[tokio::test]
async fn a_path_names_the_open_refs_that_change_it() {
    let r = roomy();
    let m = base(&r).await;
    review(&r, "review/one", m, &["a", "b"], "bea").await;
    review(&r, "review/two", m, &["a"], "dan").await;
    review(&r, "review/far", m, &["c"], "cy").await;
    let cold = r.review_refs_for("a", None, None).await.unwrap();
    assert!(cold.pending && cold.refs.is_empty(), "{cold:?}");
    let out = warm(&r, "a").await;
    let mut got = named(&out);
    got.sort();
    assert_eq!(
        got,
        vec![("review/one", vec!["a"], 1), ("review/two", vec!["a"], 1)]
    );
    let one = out.refs.iter().find(|e| e.name == "review/one").unwrap();
    assert_eq!(one.actor.as_deref(), Some("bea"));
    assert_eq!((out.cut, out.more), (0, 0));
    assert!(warm(&r, "zzz").await.refs.is_empty());
}

/// A directory names the files below it, never a neighbour that only
/// starts with its name; a trailing `/` is the same directory.
#[tokio::test]
async fn a_directory_names_only_what_is_below_it() {
    let r = roomy();
    let m = base(&r).await;
    review(
        &r,
        "review/d",
        m,
        &["d/x", "d/y", "d.txt", "dz", "d-e/f"],
        "bea",
    )
    .await;
    assert_eq!(
        named(&warm(&r, "d").await),
        vec![("review/d", vec!["d/x", "d/y"], 2)]
    );
    assert_eq!(
        named(&warm(&r, "d/").await),
        vec![("review/d", vec!["d/x", "d/y"], 2)]
    );
    assert_eq!(
        named(&warm(&r, "d/x").await),
        vec![("review/d", vec!["d/x"], 1)]
    );
    assert_eq!(
        named(&warm(&r, "dz").await),
        vec![("review/d", vec!["dz"], 1)]
    );
    for bad in ["", "/", "a/../b"] {
        let err = r.review_refs_for(bad, None, None).await.unwrap_err();
        assert!(
            matches!(err, Error::Invalid(_) | Error::InvalidPath(..)),
            "{bad:?}: {err:?}"
        );
    }
}

/// A ref main holds, and a ref whose files main already has as it has
/// them, are left out; an open one is named.
#[tokio::test]
async fn landed_work_is_left_out() {
    let r = roomy();
    let m = base(&r).await;
    let one = review(&r, "review/one", m, &["a"], "bea").await;
    review(&r, "review/two", m, &["a"], "dan").await;
    review(&r, "review/three", m, &["a", "b"], "cy").await;
    warm(&r, "a").await;
    // one lands as itself, so main has `a` as two has it.
    put_ref(&r, "main", one, "ada").await;
    let out = warm(&r, "a").await;
    assert!(out.refs.is_empty(), "{out:?}");
    assert_eq!(
        named(&warm(&r, "b").await),
        vec![("review/three", vec!["b"], 1)]
    );
}

/// A ref landed as a squash: left out while main's file is the ref's.
/// Before `index-squash-holds` has run, main changing the file again
/// brings the ref back; after it, the squash holds the ref.
#[tokio::test]
async fn a_squashed_ref_is_left_out_once_squash_holds_count() {
    let r = roomy();
    let m = base(&r).await;
    let s = review(&r, "review/s", m, &["a"], "bea").await;
    warm(&r, "a").await;
    let z = squash(&r, m, s).await;
    put_ref(&r, "main", z, "ada").await;
    assert!(warm(&r, "a").await.refs.is_empty());
    let later = commit(&r, &[z], &[("a", Some("y\n"))], "later").await;
    put_ref(&r, "main", later, "ada").await;
    assert_eq!(
        named(&warm(&r, "a").await),
        vec![("review/s", vec!["a"], 1)],
        "the gap before the marker"
    );
    r.index_squash_holds().await.unwrap();
    // A new process, as after the command and a restart.
    let fresh = Repo::new(r.blobs().clone(), r.meta().clone());
    assert!(warm(&fresh, "a").await.refs.is_empty());
}

/// A ref whose kept paths stop before the asked one is counted as cut,
/// never left out silently; one whose kept paths reach past it is not.
#[tokio::test]
async fn a_ref_cut_before_the_path_is_counted() {
    let r = roomy().with_review_overlap_max_paths(3);
    let m = base(&r).await;
    let many: Vec<String> = (0..10).map(|i| format!("f{i}")).collect();
    let files: Vec<&str> = many.iter().map(String::as_str).collect();
    review(&r, "review/big", m, &files, "bea").await;
    let past = warm(&r, "f5").await;
    assert!(past.refs.is_empty());
    assert_eq!(past.cut, 1);
    let kept = warm(&r, "f1").await;
    assert_eq!(named(&kept), vec![("review/big", vec!["f1"], 1)]);
    assert_eq!(kept.cut, 0);
    assert_eq!(warm(&r, "a").await.cut, 0, "sorts before the last kept");
    assert_eq!(warm(&r, "g").await.cut, 1, "past the last kept");
}

/// Past `limit` the refs left are counted, not named.
#[tokio::test]
async fn refs_past_the_limit_are_counted() {
    let r = roomy();
    let m = base(&r).await;
    for n in ["review/p", "review/q", "review/s"] {
        review(&r, n, m, &["a"], "bea").await;
    }
    warm(&r, "a").await;
    let out = r.review_refs_for("a", Some(1), None).await.unwrap();
    assert_eq!((out.refs.len(), out.more), (1, 2), "{out:?}");
}

/// With the cache off, nothing is named or worked out.
#[tokio::test]
async fn zero_bytes_turns_it_off() {
    let r = roomy().with_review_overlap_cache(0);
    let m = base(&r).await;
    review(&r, "review/one", m, &["a"], "bea").await;
    let out = r.review_refs_for("a", None, None).await.unwrap();
    assert_eq!(out, ReviewRefsResponse::default());
    assert_eq!(r.review_overlaps.state.lock().unwrap().queue.len(), 0);
}
