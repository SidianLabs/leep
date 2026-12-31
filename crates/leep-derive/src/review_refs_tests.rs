//! `GET /v1/review-refs`: the open review refs that change a path (ADR
//! 0140).

use std::collections::BTreeMap;
use std::time::Duration;

use leep_core::api::ReviewRefsResponse;
use leep_core::{Changeset, ChangesetId, Error, FileChange};

use crate::review_overlaps_tests::{base, hooked, put_ref, review, roomy, settle};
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
/// starts with its name; a trailing `/`, or an empty or `.` component, names
/// the same path.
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
    // Empty and `.` components name the same path.
    for same in ["./d", "d//", "/./d/."] {
        assert_eq!(
            named(&warm(&r, same).await),
            vec![("review/d", vec!["d/x", "d/y"], 2)],
            "{same:?}"
        );
    }
    for same in ["./d/x", "d//x", "d/./x"] {
        assert_eq!(
            named(&warm(&r, same).await),
            vec![("review/d", vec!["d/x"], 1)],
            "{same:?}"
        );
    }
    for bad in ["", "/", ".", "./", "a/../b"] {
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

/// A ref whose kept paths were cut where more of its files there may
/// follow is marked and counted, named or not: also when every file kept
/// there is as on main, which leaves it unnamed.
#[tokio::test]
async fn a_cut_that_may_hide_files_below_the_path_is_counted() {
    let r = roomy().with_review_overlap_max_paths(3);
    let m = base(&r).await;
    review(&r, "review/big", m, &["d/a", "d/b", "d/c", "d/e"], "bea").await;
    let out = warm(&r, "d").await;
    assert_eq!(
        named(&out),
        vec![("review/big", vec!["d/a", "d/b", "d/c"], 3)]
    );
    assert!(out.refs[0].cut);
    assert_eq!(out.cut, 1);
    // main makes the same edits to the kept files: unnamed, still counted.
    let same = commit(
        &r,
        &[m],
        &[
            ("d/a", Some("x\n")),
            ("d/b", Some("x\n")),
            ("d/c", Some("x\n")),
        ],
        "same",
    )
    .await;
    put_ref(&r, "main", same, "ada").await;
    let out = warm(&r, "d").await;
    assert!(out.refs.is_empty(), "{out:?}");
    assert_eq!(out.cut, 1);
    // A file kept before the cut is not hidden by it.
    let out = warm(&r, "d/a").await;
    assert_eq!(out.cut, 0, "{out:?}");
}

/// The endpoint compares up to its own limit per answer; past it, a file
/// is named but said to be not compared, and such an answer is not kept.
#[tokio::test]
async fn files_past_the_compare_limit_are_said_to_be_uncompared() {
    let r = roomy().with_review_refs_compared(3);
    let m = base(&r).await;
    review(&r, "review/p", m, &["d/1", "d/2"], "bea").await;
    review(&r, "review/q", m, &["d/1", "d/2"], "dan").await;
    let out = warm(&r, "d").await;
    let mut got: Vec<(&str, u64, u64)> = out
        .refs
        .iter()
        .map(|e| (e.name.as_str(), e.count, e.uncompared))
        .collect();
    got.sort();
    assert_eq!(got, vec![("review/p", 2, 0), ("review/q", 2, 1)], "{out:?}");
    let kept = r.review_overlaps.state.lock().unwrap().named.len();
    assert_eq!(kept, 1, "only the complete answer is kept");
}

/// A complete answer with more files than one kept answer may hold is
/// worked out each time, never kept.
#[tokio::test]
async fn a_large_answer_is_not_kept() {
    let r = roomy();
    let m = base(&r).await;
    let many: Vec<String> = (0..crate::review_overlaps::MAX_NAMED_FILES + 1)
        .map(|i| format!("d/f{i:03}"))
        .collect();
    let files: Vec<&str> = many.iter().map(String::as_str).collect();
    review(&r, "review/wide", m, &files, "bea").await;
    let out = warm(&r, "d").await;
    assert_eq!(out.refs[0].count, many.len() as u64);
    assert_eq!(out.refs[0].uncompared, 0);
    assert!(r.review_overlaps.state.lock().unwrap().named.is_empty());
}

/// Past `limit` the refs are still checked: landed ones drop out, and only
/// open ones (or ones not reached) are counted in `more`.
#[tokio::test]
async fn refs_past_the_limit_are_checked_and_only_open_ones_counted() {
    let r = roomy();
    let m = base(&r).await;
    let a = review(&r, "review/a-landed", m, &["a"], "bea").await;
    let b = review(&r, "review/b-landed", a, &["a"], "bea").await;
    for (name, body) in [("review/c-open", "c\n"), ("review/d-open", "d\n")] {
        let id = commit(&r, &[m], &[("a", Some(body))], name).await;
        put_ref(&r, name, id, "dan").await;
    }
    warm(&r, "a").await;
    put_ref(&r, "main", b, "ada").await;
    let out = r.review_refs_for("a", Some(1), None).await.unwrap();
    assert_eq!(
        named(&out),
        vec![("review/c-open", vec!["a"], 1)],
        "{out:?}"
    );
    assert_eq!(out.more, 1, "{out:?}");
}

/// A ref whose check fails is counted in `more`; a ref that moves while
/// the answer is made sets `pending`.
#[tokio::test]
async fn a_failed_check_counts_and_a_moved_ref_is_pending() {
    let (r, meta) = hooked();
    let m = base(&r).await;
    review(&r, "review/failing", m, &["a"], "bea").await;
    warm(&r, "a").await;
    // main moves, so no answer is kept for the new heads, and reading the
    // ref's head fails from now on.
    let moved = commit(&r, &[m], &[("c", Some("y\n"))], "moved").await;
    put_ref(&r, "main", moved, "ada").await;
    *meta.fail_get_ref.lock().unwrap() = Some("review/failing".into());
    let out = r.review_refs_for("a", None, None).await.unwrap();
    assert!(out.refs.is_empty(), "{out:?}");
    assert_eq!(out.more, 1, "{out:?}");
    *meta.fail_get_ref.lock().unwrap() = None;

    let (r, meta) = hooked();
    let m = base(&r).await;
    let moving = review(&r, "review/moving", m, &["b"], "dan").await;
    warm(&r, "b").await;
    // Again on new heads, so the check reads the ref's head after the
    // listing; the ref moves in between.
    let moved = commit(&r, &[m], &[("c", Some("z\n"))], "moved again").await;
    put_ref(&r, "main", moved, "ada").await;
    let next = commit(&r, &[moving], &[("b", Some("y\n"))], "next").await;
    *meta.after_list.lock().unwrap() = Some(("review/moving".into(), next));
    let out = r.review_refs_for("b", None, None).await.unwrap();
    assert!(out.refs.is_empty(), "{out:?}");
    assert!(out.pending, "{out:?}");
}

/// What one caller may not read is neither named nor counted for them,
/// and the answer kept for the next caller holds every file.
#[tokio::test]
async fn files_a_caller_may_not_read_are_left_out_for_them_only() {
    let who = "refs-test-no-secrets";
    crate::reads::refuse_in_tests(who, "d/secret");
    crate::reads::refuse_in_tests(who, "s/only");
    let r = roomy();
    let m = base(&r).await;
    review(&r, "review/mixed", m, &["d/open", "d/secret"], "bea").await;
    review(&r, "review/hidden", m, &["s/only"], "bea").await;
    warm(&r, "d").await;
    let refused = r.review_refs_for("d", None, Some(who)).await.unwrap();
    assert_eq!(named(&refused), vec![("review/mixed", vec!["d/open"], 1)]);
    let all = r.review_refs_for("d", None, Some("someone")).await.unwrap();
    assert_eq!(
        named(&all),
        vec![("review/mixed", vec!["d/open", "d/secret"], 2)]
    );
    warm(&r, "s").await;
    let none = r.review_refs_for("s", None, Some(who)).await.unwrap();
    assert_eq!(none, ReviewRefsResponse::default());
}

/// `review/one`'s tip changes `a` and `b` on `main`'s base; `main` then
/// moves on (`c`) so that a land of it is a rebase.
async fn moved_on(r: &Repo) -> (ChangesetId, ChangesetId, ChangesetId) {
    let m = base(r).await;
    let one = review(r, "review/one", m, &["a", "b"], "bea").await;
    let other = commit(r, &[m], &[("c", Some("other\n"))], "other").await;
    put_ref(r, "main", other, "ada").await;
    (m, one, other)
}

/// A copy the server made of the tip and that `main` holds (a land that
/// rebased it, or a clean cherry-pick) holds the ref: it is not named in
/// `leep who` or in the notices, also once `main` changed its files again.
#[tokio::test]
async fn a_landed_copy_of_the_tip_holds_the_ref_after_main_changes_its_files() {
    let r = roomy();
    let (_, one, _) = moved_on(&r).await;
    let copy = match r.land(one, "main").await.unwrap() {
        leep_core::api::LandResponse::Landed {
            landed, rebased, ..
        } => {
            assert!(rebased);
            landed
        }
        other => panic!("{other:?}"),
    };
    assert_ne!(copy, one);
    let again = commit(&r, &[copy], &[("a", Some("later\n"))], "later").await;
    put_ref(&r, "main", again, "ada").await;
    let out = warm(&r, "a").await;
    assert!(named(&out).is_empty(), "{out:?}");
    let two = review(&r, "review/two", again, &["a"], "dan").await;
    assert!(r
        .review_overlap_notices("review/two", two, Some("dan"))
        .await
        .is_empty());
}

/// A changeset on `main` that only claims, with `leep.rebased_from`, to be
/// the tip reworked (a conflict resolved by hand, as leep_resolve_and_land
/// lands it) does not hide the ref from `leep who`, which names the copy;
/// it is left out of the notices, whose overlap is on `main` already.
#[tokio::test]
async fn a_reworked_copy_is_named_beside_the_ref_and_left_out_of_notices() {
    let r = roomy();
    let (_, one, other) = moved_on(&r).await;
    let mut cs = crate::tests::changeset(&[other], BTreeMap::new(), "resolved");
    for (p, t) in [("a", "resolved\n"), ("b", "x\n")] {
        cs.changes.insert(
            crate::tests::rp(p),
            crate::tests::modify(&r, t.as_bytes()).await,
        );
    }
    cs.extra.insert(
        leep_core::changeset::EXTRA_REBASED_FROM.into(),
        one.to_string(),
    );
    let reworked = r.create_changeset(cs).await.unwrap();
    put_ref(&r, "main", reworked, "ada").await;
    let out = warm(&r, "a").await;
    assert_eq!(named(&out), vec![("review/one", vec!["a"], 1)], "{out:?}");
    assert_eq!(out.refs[0].reworked, Some(reworked), "{out:?}");
    let two = review(&r, "review/two", reworked, &["a"], "dan").await;
    assert!(r
        .review_overlap_notices("review/two", two, Some("dan"))
        .await
        .is_empty());
    // A ref with no such copy has none named.
    let three = commit(&r, &[other], &[("a", Some("three\n"))], "three").await;
    put_ref(&r, "review/three", three, "eve").await;
    let out = warm(&r, "a").await;
    let e = out.refs.iter().find(|e| e.name == "review/three").unwrap();
    assert_eq!(e.reworked, None);
}

/// A look at main's line cut off by its caller's budget (a land waits
/// 50 ms for its notices) still finishes, for the next caller.
#[tokio::test]
async fn a_main_line_read_cut_off_still_finishes() {
    use futures_util::FutureExt;

    let r = roomy();
    let (_, one, other) = moved_on(&r).await;
    // Polled once and dropped, as a caller past its budget is.
    let cut = r.on_main_line(one, other).now_or_never();
    assert!(cut.is_none(), "{cut:?}");
    for _ in 0..1000 {
        let lines = r.review_overlaps.main_lines.lock().await;
        if lines.iter().any(|l| l.head() == Some(other)) {
            return;
        }
        drop(lines);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("the read did not finish");
}

/// `review/stack` holds three changesets on `p`, `q` and `s`, made on
/// `main`'s base; `main` then moves on (`o`).
async fn a_stack(r: &Repo) -> ([ChangesetId; 3], ChangesetId) {
    let m = base(r).await;
    let a = commit(r, &[m], &[("p", Some("p\n"))], "a").await;
    let b = commit(r, &[a], &[("q", Some("q\n"))], "b").await;
    let c = commit(r, &[b], &[("s", Some("s\n"))], "c").await;
    put_ref(r, "review/stack", c, "bea").await;
    let other = commit(r, &[m], &[("o", Some("o\n"))], "other").await;
    put_ref(r, "main", other, "ada").await;
    ([a, b, c], other)
}

/// `review/stack`'s entry, beside `review/two`'s once that is made.
fn stack_entry(out: &ReviewRefsResponse) -> Option<&leep_core::api::ReviewRefEntry> {
    out.refs.iter().find(|e| e.name == "review/stack")
}

/// Whether a notice for `review/two`, on `p`, names `review/stack`.
async fn stack_in_notices(r: &Repo, on: ChangesetId) -> bool {
    review(r, "review/two", on, &["p"], "dan").await;
    r.review_overlaps_for("review/two", None)
        .await
        .unwrap()
        .notices
        .iter()
        .any(|n| n.untrusted.title == "review/stack")
}

/// A clean cherry-pick of only the top of a stack copies one changeset:
/// the ref stays named, with the copy beside it, and stays in the notices,
/// since what its lower changesets change is not on `main`. The same once
/// `main` changed their files again.
#[tokio::test]
async fn a_stack_with_only_its_top_picked_stays_named_and_in_the_notices() {
    let r = roomy();
    let ([_, _, c], other) = a_stack(&r).await;
    let picked = match r.rebase(c, other).await.unwrap() {
        leep_core::api::RebaseResponse::Rebased { id } => id,
        conflicts => panic!("{conflicts:?}"),
    };
    put_ref(&r, "main", picked, "ada").await;
    let out = warm(&r, "p").await;
    let e = stack_entry(&out).unwrap_or_else(|| panic!("{out:?}"));
    assert_eq!((e.paths.as_slice(), e.count), (&["p".to_string()][..], 1));
    assert_eq!(e.reworked, Some(picked), "{out:?}");
    assert!(stack_in_notices(&r, picked).await);
    let later = commit(&r, &[picked], &[("p", Some("later\n"))], "later").await;
    put_ref(&r, "main", later, "ada").await;
    let out = warm(&r, "p").await;
    let e = stack_entry(&out).unwrap_or_else(|| panic!("{out:?}"));
    assert_eq!((e.paths.as_slice(), e.count), (&["p".to_string()][..], 1));
    assert_eq!(e.reworked, Some(picked), "{out:?}");
    assert!(stack_in_notices(&r, later).await);
}

/// A stack landed whole, rebased, is held: not named, not in the notices,
/// also once `main` changed its files again.
#[tokio::test]
async fn a_stack_landed_whole_is_held_after_main_changes_its_files() {
    let r = roomy();
    let ([_, _, c], _) = a_stack(&r).await;
    let landed = match r.land(c, "main").await.unwrap() {
        leep_core::api::LandResponse::Landed {
            landed, rebased, ..
        } => {
            assert!(rebased);
            landed
        }
        other => panic!("{other:?}"),
    };
    let out = warm(&r, "p").await;
    assert!(stack_entry(&out).is_none(), "{out:?}");
    assert!(!stack_in_notices(&r, landed).await);
    let later = commit(&r, &[landed], &[("p", Some("later\n"))], "later").await;
    put_ref(&r, "main", later, "ada").await;
    let out = warm(&r, "p").await;
    assert!(stack_entry(&out).is_none(), "{out:?}");
    assert!(!stack_in_notices(&r, later).await);
}

/// Around a land on `main`, requests with the old head come in beside
/// those with the new one: each head is read once and answers from its own
/// line, and the old head never replaces the new one's.
#[tokio::test]
async fn an_old_head_and_a_new_one_are_each_read_once() {
    use std::sync::atomic::Ordering::SeqCst;

    let r = roomy();
    let (_, one, old) = moved_on(&r).await;
    let new = commit(&r, &[old], &[("d", Some("d\n"))], "new").await;
    let reads = || r.review_overlaps.main_line_reads.load(SeqCst);
    r.on_main_line(one, new).await.unwrap();
    let after_new = reads();
    assert!(after_new > 0);
    r.on_main_line(one, old).await.unwrap();
    let after_old = reads();
    assert!(after_old > after_new, "the old head has its own line");
    r.on_main_line(one, new).await.unwrap();
    r.on_main_line(one, old).await.unwrap();
    assert_eq!(reads(), after_old, "both lines are kept");
}

/// Not a check: how long a land on a review ref takes with 300 other open
/// review refs on its file and 1,000 changesets on `main`, the first time
/// and after `main` moved by one. Run with `--ignored --nocapture`.
#[tokio::test]
#[ignore]
async fn measure_a_land_beside_300_review_refs() {
    let r = roomy();
    let m = base(&r).await;
    for i in 0..300 {
        review(&r, &format!("review/r{i:03}"), m, &["a"], "bea").await;
    }
    let mut head = m;
    for i in 0..1000 {
        head = commit(&r, &[head], &[(&format!("m/{i}"), Some("m\n"))], "m").await;
    }
    put_ref(&r, "main", head, "ada").await;
    // The first answer reads main's line (up to 1,024 changesets) cold.
    r.review_refs_for("a", None, None).await.unwrap();
    settle(&r).await;
    let t = std::time::Instant::now();
    let n = r.review_refs_for("a", None, None).await.unwrap().refs.len();
    println!(
        "who (first after the refs were worked out): {:?}, {n} named",
        t.elapsed()
    );
    let t = std::time::Instant::now();
    r.review_refs_for("a", None, None).await.unwrap();
    println!("who (again): {:?}", t.elapsed());
    let mut tip = review(&r, "review/x", head, &["a"], "dan").await;
    for round in ["first", "after main moved by one", "again"] {
        if round != "again" {
            head = commit(&r, &[head], &[("m/next", Some(round))], "m").await;
            put_ref(&r, "main", head, "ada").await;
        }
        tip = commit(&r, &[tip], &[("a", Some(round))], "x").await;
        let t = std::time::Instant::now();
        r.land(tip, "review/x").await.unwrap();
        let n = r
            .review_overlap_notices("review/x", tip, Some("dan"))
            .await
            .len();
        let took = t.elapsed();
        println!("land ({round}): {took:?}, {n} notices");
    }
}
