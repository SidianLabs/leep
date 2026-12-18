//! A land finds a change already on the ref through its server copies,
//! however many times the server rebased it, and does not land it again.

use leep_core::api::LandResponse;
use leep_core::ChangesetId;

use crate::tests::{commit, repo};
use crate::Repo;

/// How many changesets on `head`'s first-parent history carry `message`.
pub(crate) async fn on_ref(r: &Repo, head: ChangesetId, message: &str) -> usize {
    let mut n = 0;
    let mut cur = Some(head);
    while let Some(id) = cur {
        let c = r.get_changeset(id).await.unwrap();
        n += usize::from(c.message == message);
        cur = c.parents.first().copied();
    }
    n
}

/// Whether `head`'s tree holds exactly `files`, each once: the same tree
/// as a single commit of them.
async fn tree_is(r: &Repo, head: ChangesetId, files: &[(&str, &str)]) {
    let files: Vec<_> = files.iter().map(|(p, c)| (*p, Some(*c))).collect();
    let want = commit(r, &[], &files, "expected").await;
    assert_eq!(
        r.root_tree(head).await.unwrap(),
        r.root_tree(want).await.unwrap(),
        "tree of {head}"
    );
}

fn landed(resp: LandResponse) -> ChangesetId {
    match resp {
        LandResponse::Landed { landed, .. } => landed,
        other => panic!("expected a land: {other:?}"),
    }
}

/// On a Leep-primary ref: O lands on a review ref that moved (copy C1),
/// C1 lands on main that moved (copy C2, whose row names C1), and work
/// built on O lands on main. O must not land a second time.
#[tokio::test]
async fn a_change_copied_through_a_review_ref_is_not_landed_again() {
    let r = repo();
    let base = commit(&r, &[], &[("base", Some("0\n"))], "base").await;
    r.land(base, "main").await.unwrap();
    r.land(base, "review/x").await.unwrap();
    let x = commit(&r, &[base], &[("x", Some("x\n"))], "x").await;
    r.land(x, "review/x").await.unwrap();
    let o = commit(&r, &[base], &[("o", Some("o\n"))], "o").await;
    let c1 = landed(r.land(o, "review/x").await.unwrap());
    assert_ne!(c1, o, "rebased onto the moved review ref");
    let y = commit(&r, &[base], &[("y", Some("y\n"))], "y").await;
    r.land(y, "main").await.unwrap();
    let c2 = landed(r.land(c1, "main").await.unwrap());
    assert_eq!(r.rebased_origin(c2).await.unwrap(), Some(c1));
    let d = commit(&r, &[o], &[("d", Some("d\n"))], "d").await;
    // The land succeeds: d is rebased onto main, whose c2 stands for o.
    let LandResponse::Landed {
        landed: head,
        rebased,
        ..
    } = r.land(d, "main").await.unwrap()
    else {
        panic!("expected a land")
    };
    assert!(rebased);
    assert_eq!(r.get_changeset(head).await.unwrap().parents, vec![c2]);
    for m in ["o", "x", "y", "d"] {
        assert_eq!(on_ref(&r, head, m).await, 1, "{m} on main once");
    }
    tree_is(
        &r,
        head,
        &[
            ("base", "0\n"),
            ("y", "y\n"),
            ("x", "x\n"),
            ("o", "o\n"),
            ("d", "d\n"),
        ],
    )
    .await;
}

/// A stack whose middle parent is a change copied twice: replay_stack's
/// per-parent check finds it below the stack's first new member, and only
/// the members main lacks land.
#[tokio::test]
async fn a_stack_on_a_twice_copied_middle_parent_lands_only_what_is_new() {
    let r = repo();
    let base = commit(&r, &[], &[("base", Some("0\n"))], "base").await;
    r.land(base, "main").await.unwrap();
    r.land(base, "review/x").await.unwrap();
    let x = commit(&r, &[base], &[("x", Some("x\n"))], "x").await;
    r.land(x, "review/x").await.unwrap();
    let o = commit(&r, &[base], &[("o", Some("o\n"))], "o").await;
    let c1 = landed(r.land(o, "review/x").await.unwrap());
    let y = commit(&r, &[base], &[("y", Some("y\n"))], "y").await;
    r.land(y, "main").await.unwrap();
    let c2 = landed(r.land(c1, "main").await.unwrap());
    // n2 on n1 on o: o is the stack's middle parent, below new n1.
    let n1 = commit(&r, &[o], &[("n1", Some("1\n"))], "n1").await;
    let n2 = commit(&r, &[n1], &[("n2", Some("2\n"))], "n2").await;
    let head = landed(r.land(n2, "main").await.unwrap());
    let n1_copy = r.get_changeset(head).await.unwrap().parents[0];
    assert_eq!(r.get_changeset(n1_copy).await.unwrap().parents, vec![c2]);
    for m in ["o", "x", "y", "n1", "n2"] {
        assert_eq!(on_ref(&r, head, m).await, 1, "{m} on main once");
    }
    tree_is(
        &r,
        head,
        &[
            ("base", "0\n"),
            ("y", "y\n"),
            ("x", "x\n"),
            ("o", "o\n"),
            ("n1", "1\n"),
            ("n2", "2\n"),
        ],
    )
    .await;
}

/// A chain of `copies` server rebases from `o`, the last landed on main;
/// then work built on `o` lands. Returns the land's answer.
async fn land_on_a_chain(copies: usize) -> (Repo, leep_core::Result<LandResponse>) {
    let r = repo();
    let base = commit(&r, &[], &[("base", Some("0\n"))], "base").await;
    r.land(base, "main").await.unwrap();
    let o = commit(&r, &[base], &[("o", Some("o\n"))], "o").await;
    let mut copy = o;
    for i in 0..copies {
        let t = commit(
            &r,
            &[r.resolve("main").await.unwrap()],
            &[(&format!("t{i}"), Some("t\n"))],
            "t",
        )
        .await;
        r.land(t, "main").await.unwrap();
        copy = match r.rebase(copy, t).await.unwrap() {
            leep_core::api::RebaseResponse::Rebased { id } => id,
            other => panic!("{other:?}"),
        };
    }
    landed(r.land(copy, "main").await.unwrap());
    let d = commit(&r, &[o], &[("d", Some("d\n"))], "d").await;
    let resp = r.land(d, "main").await;
    (r, resp)
}

/// The bound, at its edge: a chain of
/// [`MAX_REBASE_CHAIN`](crate::signatures::MAX_REBASE_CHAIN) copies (as many
/// as `rebase_chain` follows) is followed to its original, one copy more is
/// refused (400, so a client does not resend it) with what to do, and
/// nothing lands a second time. Work built on `o` is refused by
/// replay_stack's check of its parent `o` (the land of `d` itself looks
/// only at copies like `d`); a land of `o` again, by the land's own check.
#[tokio::test]
async fn a_chain_past_the_bound_is_refused_not_landed_again() {
    let at = crate::signatures::MAX_REBASE_CHAIN;
    let (r, head) = land_on_a_chain(at).await;
    let head = landed(head.unwrap());
    assert_eq!(on_ref(&r, head, "o").await, 1, "o on main once");
    assert_eq!(on_ref(&r, head, "d").await, 1, "d on main once");
    let (r, refused) = land_on_a_chain(at + 1).await;
    match refused {
        Err(leep_core::Error::Invalid(m)) => {
            assert!(m.contains("onto the ref's head"), "{m}");
        }
        other => panic!("expected a refusal past the bound: {other:?}"),
    }
    let main = r.resolve("main").await.unwrap();
    assert_eq!(on_ref(&r, main, "o").await, 1, "nothing landed");
    // The original itself, landed again: found at the edge, refused past it.
    for (copies, found) in [(at, true), (at + 1, false)] {
        let (r, _) = land_on_a_chain(copies).await;
        let main = r.resolve("main").await.unwrap();
        let o = original(&r, main).await;
        match (found, r.land(o, "main").await) {
            (true, Ok(LandResponse::Landed { landed, .. })) => assert_eq!(landed, main),
            (false, Err(leep_core::Error::Invalid(_))) => {}
            (_, other) => panic!("{copies} copies: {other:?}"),
        }
        assert_eq!(r.resolve("main").await.unwrap(), main, "main did not move");
    }
}

/// The changeset `o` that main's head is the last copy of.
async fn original(r: &Repo, mut cur: ChangesetId) -> ChangesetId {
    while let Some(o) = r.rebased_origin(cur).await.unwrap() {
        cur = o;
    }
    cur
}

/// A chain past the bound of some other change does not concern a land:
/// only copies that look like the changeset landed are followed, so the
/// land goes ahead instead of being refused.
#[tokio::test]
async fn an_unrelated_chain_past_the_bound_does_not_block_a_land() {
    let (r, refused) = land_on_a_chain(crate::signatures::MAX_REBASE_CHAIN + 1).await;
    assert!(
        matches!(refused, Err(leep_core::Error::Invalid(_))),
        "{refused:?}"
    );
    let main = r.resolve("main").await.unwrap();
    let mut cur = main;
    // The chain's root changeset, below every t.
    loop {
        let c = r.get_changeset(cur).await.unwrap();
        if c.message == "base" {
            break;
        }
        cur = c.parents[0];
    }
    let e = commit(&r, &[cur], &[("e", Some("e\n"))], "e").await;
    let head = landed(r.land(e, "main").await.unwrap());
    assert_eq!(on_ref(&r, head, "e").await, 1);
    assert_eq!(on_ref(&r, head, "o").await, 1);
}

/// A guard against a hang, not a test of the fix: a damaged chain on a
/// copy like the changeset landed, a row naming its own copy or two rows
/// naming each other, ends the walk (its visited set), and the land
/// answers.
#[tokio::test]
async fn a_cyclic_origin_chain_does_not_hang_the_walk() {
    let link = Repo::rebase_link;
    for two in [false, true] {
        let r = repo();
        let base = commit(&r, &[], &[("base", Some("0\n"))], "base").await;
        r.land(base, "main").await.unwrap();
        let o = commit(&r, &[base], &[("o", Some("o\n"))], "o").await;
        let y = commit(&r, &[base], &[("y", Some("y\n"))], "y").await;
        r.land(y, "main").await.unwrap();
        // c, o's copy on main, looks like o; its row is then damaged.
        let c = landed(r.land(o, "main").await.unwrap());
        assert_ne!(c, o);
        let rows = if two {
            vec![link(c, y), link(y, c)]
        } else {
            vec![link(c, c)]
        };
        r.meta().put_derived_many(&rows).await.unwrap();
        let d = commit(&r, &[o], &[("d", Some("d\n"))], "d").await;
        let answer = tokio::time::timeout(std::time::Duration::from_secs(10), r.land(d, "main"))
            .await
            .expect("the walk ends");
        assert!(answer.is_ok(), "two={two}: {answer:?}");
    }
}

/// Not this fix: today's answer for work built on a review ref's commits
/// after a client squash of them landed, which links the squash to nothing
/// (ADR 0129 part C changes it). Guards that such work replays them as
/// changesets with no changes when main still holds their result, and as a
/// conflict when main changed the same lines since, and that the chain walk
/// does not make them look landed. A squash reverted on main is the case
/// part C exists for and is not covered here.
#[tokio::test]
async fn work_on_squashed_commits_replays_them_empty_or_conflicts() {
    for moved in [false, true] {
        let r = repo();
        let base = commit(
            &r,
            &[],
            &[("base", Some("0\n")), ("f", Some("a\nb\n"))],
            "base",
        )
        .await;
        r.land(base, "main").await.unwrap();
        let o1 = commit(&r, &[base], &[("f", Some("A\nb\n"))], "o1").await;
        let o2 = commit(&r, &[o1], &[("o2", Some("2\n"))], "o2").await;
        let y = commit(&r, &[base], &[("y", Some("y\n"))], "y").await;
        r.land(y, "main").await.unwrap();
        let files = [("f", Some("A\nb\n")), ("o2", Some("2\n"))];
        let squash = commit(&r, &[y], &files, "squash").await;
        r.land(squash, "main").await.unwrap();
        if moved {
            let z = commit(&r, &[squash], &[("f", Some("Z\nb\n"))], "z").await;
            r.land(z, "main").await.unwrap();
        }
        let d = commit(&r, &[o2], &[("d", Some("d\n"))], "d").await;
        match (moved, r.land(d, "main").await.unwrap()) {
            (false, LandResponse::Landed { landed: head, .. }) => {
                let o2_copy = r.get_changeset(head).await.unwrap().parents[0];
                let o2_copy = r.get_changeset(o2_copy).await.unwrap();
                assert!(o2_copy.changes.is_empty(), "o2 replays empty");
                let o1_copy = r.get_changeset(o2_copy.parents[0]).await.unwrap();
                assert!(o1_copy.changes.is_empty(), "o1 replays empty");
                tree_is(
                    &r,
                    head,
                    &[
                        ("base", "0\n"),
                        ("f", "A\nb\n"),
                        ("y", "y\n"),
                        ("o2", "2\n"),
                        ("d", "d\n"),
                    ],
                )
                .await;
            }
            (true, LandResponse::Conflicts { conflicts, .. }) => {
                assert_eq!(conflicts.len(), 1);
                assert_eq!(conflicts[0].path.as_str(), "f");
            }
            (_, other) => panic!("moved={moved}: {other:?}"),
        }
    }
}

/// A rebased-origin row that does not decode fails a land (500) only when
/// it is on a chain of copies that look like the changeset landed: there
/// it would be a guess either way. On an unrelated copy in the window the
/// land goes ahead.
#[tokio::test]
async fn a_malformed_row_fails_only_a_land_whose_chain_it_is_on() {
    let bad = || bytes::Bytes::from_static(b"bad");
    for related in [false, true] {
        let r = repo();
        let base = commit(&r, &[], &[("base", Some("0\n"))], "base").await;
        r.land(base, "main").await.unwrap();
        r.land(base, "review/x").await.unwrap();
        let x = commit(&r, &[base], &[("x", Some("x\n"))], "x").await;
        r.land(x, "review/x").await.unwrap();
        let o = commit(&r, &[base], &[("o", Some("o\n"))], "o").await;
        let c1 = landed(r.land(o, "review/x").await.unwrap());
        let y = commit(&r, &[base], &[("y", Some("y\n"))], "y").await;
        r.land(y, "main").await.unwrap();
        landed(r.land(c1, "main").await.unwrap());
        // c1's row, which the walk from o's copy on main reads.
        r.meta()
            .put_derived(crate::REBASED_ORIGIN_KIND, &c1.0, bad())
            .await
            .unwrap();
        let on = if related { o } else { base };
        let d = commit(&r, &[on], &[("d", Some("d\n"))], "d").await;
        match (related, r.land(d, "main").await) {
            (true, Err(leep_core::Error::Encoding(_))) => {}
            (false, Ok(LandResponse::Landed { landed: head, .. })) => {
                assert_eq!(on_ref(&r, head, "d").await, 1);
            }
            (_, other) => panic!("related={related}: {other:?}"),
        }
    }
}
