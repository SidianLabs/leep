//! A text merge that would hold a CPU for long is refused on every path
//! that merges (S-10, ADR 0122), and refusing it changes nothing.

use leep_core::api::{LandResponse, RebaseOntoResponse};
use leep_core::{ChangesetId, Error};

use crate::tests::{commit, merge_req, repo, text};
use crate::Repo;

fn lines(side: &str, n: usize) -> String {
    (0..n).map(|i| format!("{side}{i}\n")).collect()
}

/// `main` at a base, and two changesets on it that each rewrite all 40,000
/// lines of `big` (and one small file of their own).
async fn rewritten_twice(r: &Repo) -> (ChangesetId, ChangesetId, ChangesetId) {
    const N: usize = 40_000;
    let base = commit(r, &[], &[("big", Some(&lines("b", N)))], "base").await;
    r.land(base, "main").await.unwrap();
    let side = |name: &'static str| {
        let big = lines(name, N);
        async move {
            commit(
                r,
                &[base],
                &[("big", Some(&big)), (name, Some("x\n"))],
                name,
            )
            .await
        }
    };
    (base, side("o").await, side("t").await)
}

#[track_caller]
fn assert_refused<T: std::fmt::Debug>(how: &str, got: leep_core::Result<T>) {
    match got {
        Err(Error::Invalid(m)) if m.starts_with("cannot merge big: ") => {}
        other => panic!("{how}: {other:?}"),
    }
}

#[tokio::test]
async fn a_huge_text_merge_is_refused_everywhere() {
    let r = repo();
    let (base, ours, theirs) = rewritten_twice(&r).await;
    assert_refused("merge", r.merge(merge_req(ours, theirs)).await);
    assert_refused("rebase", r.rebase(theirs, ours).await);
    r.land(ours, "main").await.unwrap();
    assert_refused("land", r.land(theirs, "main").await);
    assert_refused(
        "rebase-onto",
        r.rebase_onto("main", theirs, base, None, None).await,
    );
    assert_eq!(r.meta().get_ref("main").await.unwrap(), Some(ours));

    // The ref's queue goes on, for this file too once the change is made on
    // top of what landed.
    let again = commit(&r, &[ours], &[("big", Some(&lines("t", 40_000)))], "again").await;
    let other = commit(&r, &[base], &[("other", Some("y\n"))], "other").await;
    for cs in [again, other] {
        let got = r.land(cs, "main").await.unwrap();
        assert!(matches!(got, LandResponse::Landed { .. }), "{got:?}");
    }
}

/// A refused member refuses its whole stack: nothing under it lands alone.
#[tokio::test]
async fn a_refused_stack_lands_nothing() {
    let r = repo();
    let (base, ours, _) = rewritten_twice(&r).await;
    r.land(ours, "main").await.unwrap();
    let low = commit(&r, &[base], &[("low", Some("1\n"))], "low").await;
    let big = commit(&r, &[low], &[("big", Some(&lines("t", 40_000)))], "big").await;
    assert_refused("stack", r.land(big, "main").await);
    assert_eq!(r.meta().get_ref("main").await.unwrap(), Some(ours));
    assert_eq!(text(&r, ours, "low").await, None);
}

/// A land of one changeset pays for each file it merges once, also when it
/// conflicts: it is refused only when one merge of its files is above the
/// limit. A longer stack that conflicts is merged a second time, as a whole.
#[tokio::test]
async fn a_lone_land_that_conflicts_pays_for_its_merges_once() {
    let r = repo();
    let (b, o, t) = (lines("b", 50), lines("o", 50), lines("t", 50));
    let both = |body| [("f", Some(body)), ("g", Some(body))];
    let base = commit(&r, &[], &both(b.as_str()), "base").await;
    r.land(base, "main").await.unwrap();
    let ours = commit(&r, &[base], &both(o.as_str()), "ours").await;
    r.land(ours, "main").await.unwrap();
    let theirs = commit(&r, &[base], &both(t.as_str()), "theirs").await;
    let low = commit(&r, &[base], &[("low", Some("1\n"))], "low").await;
    let stacked = commit(&r, &[low], &both(t.as_str()), "stacked").await;

    let one = leep_core::text_merge::merge_cost(&b, &o, &t, u64::MAX).unwrap();
    let may_cost = |steps| *r.land_queues.merge_steps.lock().unwrap() = Some(steps);
    let conflicts = |got| match got {
        LandResponse::Conflicts { conflicts, .. } => conflicts.len(),
        other => panic!("{other:?}"),
    };
    for steps in [2 * one, 3 * one] {
        may_cost(steps);
        assert_eq!(conflicts(r.land(theirs, "main").await.unwrap()), 2);
    }
    for (cs, steps) in [(theirs, 2 * one - 1), (stacked, 3 * one)] {
        may_cost(steps);
        let got = r.land(cs, "main").await;
        assert!(matches!(got, Err(Error::Invalid(_))), "{got:?}");
    }
    may_cost(4 * one);
    assert_eq!(conflicts(r.land(stacked, "main").await.unwrap()), 2);
    assert_eq!(r.meta().get_ref("main").await.unwrap(), Some(ours));
}

/// Merges too large for the async worker give what small ones do.
#[tokio::test]
async fn a_large_ordinary_merge_is_made_on_a_blocking_thread() {
    let r = repo();
    let body = lines("l", 10_000);
    let base = commit(&r, &[], &[("f", Some(&body))], "base").await;
    let (o, t) = (
        body.replace("l10\n", "ours\n"),
        body.replace("l4000\n", "theirs\n"),
    );
    let ours = commit(&r, &[base], &[("f", Some(&o))], "ours").await;
    let theirs = commit(&r, &[base], &[("f", Some(&t))], "theirs").await;
    r.land(ours, "main").await.unwrap();
    let got = r
        .rebase_onto("main", theirs, base, None, None)
        .await
        .unwrap();
    let RebaseOntoResponse::Moved { head, .. } = got else {
        panic!("{got:?}")
    };
    let want = o.replace("l4000\n", "theirs\n");
    assert_eq!(text(&r, head, "f").await.as_deref(), Some(want.as_str()));
}

fn scopes(paths: &[&str]) -> leep_core::agent::Grants {
    leep_core::agent::Grants {
        paths: paths.iter().map(|p| p.to_string()).collect(),
        ..Default::default()
    }
}

/// Whether a merge is clean outside some paths does not depend on the texts
/// inside them, however large; outside, the texts are merged.
#[tokio::test]
async fn what_a_merge_writes_is_found_without_merging_the_files_it_may_write() {
    let r = repo();
    let (_, ours, theirs) = rewritten_twice(&r).await;
    let settled = [("big", Some("settled\n")), ("t", Some("x\n"))];
    let m = commit(&r, &[ours, theirs], &settled, "settled").await;
    let within = scopes(&["big"]);
    assert_eq!(r.merge_writes_outside(m, &within).await.unwrap(), None);
    let short = commit(&r, &[ours, theirs], &settled[..1], "t is missing").await;
    let got = r.merge_writes_outside(short, &within).await.unwrap();
    assert_eq!(got.unwrap().as_str(), "t");
    let nothing = r.merge_writes_outside(m, &scopes(&["none"])).await;
    assert!(matches!(nothing, Err(Error::Invalid(_))), "{nothing:?}");
}

/// A merge Leep makes writes nothing of its own, criss-cross or not.
#[tokio::test]
async fn a_clean_merge_writes_nothing_of_its_own() {
    use leep_core::api::MergeResponse;
    let r = repo();
    let five = |a: &str, b: &str| format!("{a}\n2\n3\n4\n{b}\n");
    let base = commit(
        &r,
        &[],
        &[("f", Some(&five("1", "5"))), ("g", Some("g"))],
        "b",
    )
    .await;
    let a = commit(&r, &[base], &[("f", Some(&five("one", "5")))], "a").await;
    let b = commit(
        &r,
        &[base],
        &[("f", Some(&five("1", "five"))), ("g", None)],
        "c",
    )
    .await;
    let merge = |x, y| {
        let r = &r;
        async move {
            match r.merge(merge_req(x, y)).await.unwrap() {
                MergeResponse::Merged { id } => id,
                other => panic!("{other:?}"),
            }
        }
    };
    let (ab, ba) = (merge(a, b).await, merge(b, a).await);
    let x = commit(&r, &[ab], &[("h", Some("h"))], "x").await;
    let y = commit(&r, &[ba], &[("i", Some("i"))], "y").await;
    let cross = merge(x, y).await;
    for m in [ab, ba, cross] {
        let got = r.merge_writes_outside(m, &scopes(&["none"])).await.unwrap();
        assert_eq!(got, None);
    }
    // A merge of three, which Leep never makes: it may differ from no parent.
    let three = commit(&r, &[base, a, b], &[], "three").await;
    let got = r.merge_writes_outside(three, &scopes(&["none"])).await;
    assert_eq!(got.unwrap().unwrap().as_str(), "f");
}

/// In a criss-cross too, a file inside the scope may be too large to merge.
#[tokio::test]
async fn a_large_file_inside_does_not_stop_a_criss_cross_check() {
    let r = repo();
    let (base, o, t) = rewritten_twice(&r).await;
    let settled =
        |body: &'static str| [("big", Some(body)), ("o", Some("x\n")), ("t", Some("x\n"))];
    let ot = commit(&r, &[o, t], &settled("one\n"), "ot").await;
    let to = commit(&r, &[t, o], &settled("two\n"), "to").await;
    assert_eq!(r.merge_bases(ot, to).await.unwrap().len(), 2, "over {base}");
    let m = commit(&r, &[ot, to], &[("big", Some("three\n"))], "m").await;
    let within = scopes(&["big"]);
    assert_eq!(r.merge_writes_outside(m, &within).await.unwrap(), None);
    let m = commit(&r, &[ot, to], &[("o", None)], "m").await;
    let got = r.merge_writes_outside(m, &within).await.unwrap();
    assert_eq!(got.unwrap().as_str(), "o");
}

/// The check agrees with the merge Leep makes where a path is a file on one
/// side and a directory on the other, whatever is inside the scope, and it
/// stores no merged text.
#[tokio::test]
async fn the_check_agrees_with_the_real_merge_and_stores_no_text() {
    use leep_core::api::MergeResponse;
    type Side<'a> = &'a [(&'a str, Option<&'a str>)];
    let (one, two) = ("1\n2\n3\n4\n5\n", "one\n2\n3\n4\n5\n");
    let five = "1\n2\n3\n4\nfive\n";
    let sides: [(Side, Side); 6] = [
        (&[("d", Some(two))], &[("d", Some(five))]),
        (&[("d", None), ("d/x", Some("x"))], &[("d", Some(five))]),
        (&[("d", Some(two))], &[("d", None), ("d/x", Some("x"))]),
        (
            &[("d", None), ("d/x", Some("x"))],
            &[("d", None), ("d/y", Some("y"))],
        ),
        (&[("e/x", Some(two))], &[("e/x", None), ("e", Some("file"))]),
        (
            &[("e/x", None), ("e", Some("file"))],
            &[("e/x", Some(five))],
        ),
    ];
    for (i, (ours, theirs)) in sides.into_iter().enumerate() {
        let r = repo();
        let base = commit(&r, &[], &[("d", Some(one)), ("e/x", Some(one))], "base").await;
        let o = commit(&r, &[base], ours, "o").await;
        let t = commit(&r, &[base], theirs, "t").await;
        // One that keeps ours: the check merges everything outside.
        let idle = commit(&r, &[o, t], &[], "idle").await;
        let mut kept = Vec::new();
        for inside in ["none", "d", "e"] {
            let got = r.merge_writes_outside(idle, &scopes(&[inside])).await;
            kept.push((inside, got.unwrap()));
        }
        let merged = leep_core::Hash::of_blob(b"one\n2\n3\n4\nfive\n");
        assert!(r.blobs().get(&merged).await.unwrap().is_none(), "{i}");
        let touched: Vec<String> = match r.merge(merge_req(o, t)).await.unwrap() {
            MergeResponse::Merged { id } => {
                for (inside, _) in &kept {
                    let got = r.merge_writes_outside(id, &scopes(&[inside])).await;
                    assert_eq!(got.unwrap(), None, "{i} {inside}");
                }
                let made = r.get_changeset(id).await.unwrap().changes;
                made.keys().map(|p| p.as_str().to_string()).collect()
            }
            MergeResponse::Conflicts {
                conflicts, clean, ..
            } => conflicts
                .iter()
                .map(|c| c.path.as_str().to_string())
                .chain(clean.keys().map(|p| p.as_str().to_string()))
                .collect(),
        };
        for (inside, got) in kept {
            let grants = scopes(&[inside]);
            let outside = touched.iter().any(|p| !grants.path_allowed(p));
            assert_eq!(got.is_some(), outside, "{i} {inside}: {touched:?}");
        }
    }
}

/// Found clean under one scope says nothing about another.
#[tokio::test]
async fn a_merge_is_remembered_for_the_scope_it_was_checked_under() {
    let r = repo();
    let base = commit(&r, &[], &[("a", Some("1")), ("b", Some("1"))], "base").await;
    let o = commit(&r, &[base], &[("o", Some("o"))], "o").await;
    let t = commit(&r, &[base], &[("t", Some("t"))], "t").await;
    let wrote = [("a", Some("2")), ("t", Some("t"))];
    let m = commit(&r, &[o, t], &wrote, "m").await;
    let (a, b) = (scopes(&["a"]), scopes(&["b"]));
    assert_eq!(r.merge_writes_outside(m, &a).await.unwrap(), None);
    assert!(r.merge_known_clean(m, &a));
    assert!(!r.merge_known_clean(m, &b));
    for grants in [b, scopes(&["b", "t"])] {
        let got = r.merge_writes_outside(m, &grants).await.unwrap();
        assert_eq!(got.unwrap().as_str(), "a");
    }
    // The order they are listed in does not matter.
    let both = r.merge_writes_outside(m, &scopes(&["a", "b"])).await;
    assert_eq!(both.unwrap(), None);
    assert!(r.merge_known_clean(m, &scopes(&["b", "a"])));
}

/// The cost of the check on a wide merge, beside making that merge.
/// `cargo test -p leep-derive merge_check_cost -- --ignored --nocapture`
#[tokio::test]
#[ignore = "a measurement"]
async fn merge_check_cost() {
    use leep_core::api::MergeResponse;
    for n in [1_000, 10_000, 50_000] {
        let r = repo();
        let names: Vec<String> = (0..n).map(|i| format!("docs/{}/{i}", i % 500)).collect();
        let at = |body: &'static str| -> Vec<(&str, Option<&str>)> {
            names.iter().map(|p| (p.as_str(), Some(body))).collect()
        };
        let base = commit(&r, &[], &at("1"), "base").await;
        let ours = commit(&r, &[base], &[("src/x", Some("x"))], "ours").await;
        let theirs = commit(&r, &[base], &at("2"), "theirs").await;
        let t = std::time::Instant::now();
        let MergeResponse::Merged { id } = r.merge(merge_req(ours, theirs)).await.unwrap() else {
            panic!()
        };
        let made = t.elapsed();
        let t = std::time::Instant::now();
        let got = r.merge_writes_outside(id, &scopes(&["src"])).await;
        assert_eq!(got.unwrap(), None);
        println!(
            "{n} files: merged in {made:?}, checked in {:?}",
            t.elapsed()
        );
    }
}
