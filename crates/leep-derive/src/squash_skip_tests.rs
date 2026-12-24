//! The land's skip rule over squashes (`land_parent_scan`): a branch that
//! holds a change only inside a squash (ADR 0129) holds it, so a pick of
//! it made again after a revert lands and is not left out.

use bytes::Bytes;
use leep_core::api::{LandResponse, RebaseResponse};
use leep_core::squash_of::{SquashLooks, SquashOf, SQUASH_LOOKS_KIND, SQUASH_OF_KIND};
use leep_core::{Changeset, ChangesetId, FileChange};

use crate::land_parent_scan::Holds;
use crate::tests::{commit, repo, text};
use crate::Repo;

const ONE: &str = "1\n2\n3\n";
const A: &str = "A\n2\n3\n";

async fn pick(r: &Repo, cs: ChangesetId, onto: ChangesetId) -> ChangesetId {
    match r.rebase(cs, onto).await.unwrap() {
        RebaseResponse::Rebased { id } => id,
        other => panic!("expected a copy: {other:?}"),
    }
}

/// Sweep `id` with its rows, as after its review ref was deleted.
async fn sweep(r: &Repo, id: ChangesetId) {
    r.meta()
        .delete_changesets(
            &[id],
            &[
                crate::REBASED_ORIGIN_KIND,
                SQUASH_OF_KIND,
                SQUASH_LOOKS_KIND,
            ],
        )
        .await
        .unwrap();
}

/// Drop the looks row of squash `s`, as for a squash made before ADR 0138.
async fn drop_looks(r: &Repo, s: ChangesetId) {
    r.meta()
        .delete_derived_keys(&[SQUASH_LOOKS_KIND], &[s.0])
        .await
        .unwrap();
}

/// A changeset on `parent` with the tree of `tip`, as `leep land --squash`
/// makes it.
pub(crate) async fn squash_cs(
    r: &Repo,
    parent: ChangesetId,
    tip: ChangesetId,
    msg: &str,
) -> Changeset {
    let mut changes = std::collections::BTreeMap::new();
    for e in r.diff(Some(parent), tip, "").await.unwrap() {
        let change = match e.new {
            Some(f) => FileChange::Modify {
                content: f.content,
                kind: f.kind,
                size: f.size,
            },
            None => FileChange::Delete,
        };
        changes.insert(e.path, change);
    }
    Changeset {
        parents: vec![parent],
        author: "t".into(),
        timestamp: 2,
        message: msg.into(),
        changes,
        extra: Default::default(),
    }
}

/// A squash of `tip` on `parent` with its row.
async fn squash(r: &Repo, parent: ChangesetId, tip: ChangesetId, msg: &str) -> ChangesetId {
    let cs = squash_cs(r, parent, tip, msg).await;
    let (id, row) = r.create_squash(cs, tip, None).await.unwrap();
    assert!(row.is_some_and(|row| row.holds.contains(&tip)));
    id
}

/// How the branch below holds the pick `p` of `o`.
#[derive(Clone, Copy, Debug)]
enum Held {
    /// `p` itself.
    Plain,
    /// A squash of `p`, with its row.
    Squash,
    /// A squash of `p` stored without a row, as a server older than ADR
    /// 0129 stored it.
    NoRow,
    /// A squash of `p` whose row does not decode.
    DamagedRow,
    /// A squash of `p`, `p` then swept with its row: its look is in the
    /// squash's looks row.
    Swept,
    /// As `Swept`, the squash made before ADR 0138: no looks row.
    SweptNoLooks,
    /// A squash of `p` whose looks row does not decode: `p` is read.
    DamagedLooks,
    /// A squash of a squash of `p`, made after `p` was swept: the outer
    /// squash takes `p`'s look from the inner one's looks row.
    InnerSwept,
    /// A squash of a review ref that took a squash of `p` and went on: its
    /// row lists `p` with the inner squash.
    TwoLevels,
    /// As `TwoLevels`, with a row naming only the inner squash.
    TwoLevelsUnlisted,
}

/// Main: `base`, `y`, `o` (`x` landed as a copy), `o` reverted. A branch
/// from `base` holds a pick `p` of `o` as `held` says, reverts it, and
/// picks `o` again as `m`. Answers what the parent walk says of `m`'s
/// parent and `f` on main after `m` lands.
async fn land_branch(held: Held) -> (Holds, Option<String>) {
    let r = repo();
    let base = commit(&r, &[], &[("f", Some(ONE))], "base").await;
    r.land(base, "main").await.unwrap();
    let y = commit(&r, &[base], &[("y", Some("y\n"))], "y").await;
    r.land(y, "main").await.unwrap();
    let x = commit(&r, &[base], &[("f", Some(A))], "x").await;
    let o = match r.land(x, "main").await.unwrap() {
        LandResponse::Landed { landed, .. } => landed,
        other => panic!("{other:?}"),
    };
    let head = r.meta().get_ref("main").await.unwrap().unwrap();
    let undo = commit(&r, &[head], &[("f", Some(ONE))], "revert o").await;
    r.land(undo, "main").await.unwrap();

    let b0 = commit(&r, &[base], &[("b", Some("b\n"))], "branch").await;
    let p = pick(&r, o, b0).await;
    let on = match held {
        Held::Plain => p,
        Held::Squash => squash(&r, b0, p, "squash of p").await,
        Held::NoRow => {
            let cs = squash_cs(&r, b0, p, "squash of p").await;
            let id = r.create_changeset(cs).await.unwrap();
            assert_eq!(r.squash_of(id).await.unwrap(), None);
            id
        }
        Held::DamagedRow => {
            let s = squash(&r, b0, p, "squash of p").await;
            r.meta()
                .put_derived(SQUASH_OF_KIND, &s.0, Bytes::from_static(b"\xff"))
                .await
                .unwrap();
            s
        }
        Held::Swept | Held::SweptNoLooks => {
            let s = squash(&r, b0, p, "squash of p").await;
            if let Held::SweptNoLooks = held {
                drop_looks(&r, s).await;
            }
            sweep(&r, p).await;
            s
        }
        Held::DamagedLooks => {
            let s = squash(&r, b0, p, "squash of p").await;
            r.meta()
                .put_derived(SQUASH_LOOKS_KIND, &s.0, Bytes::from_static(b"\x05"))
                .await
                .unwrap();
            s
        }
        Held::InnerSwept => {
            let s1 = squash(&r, b0, p, "squash of p").await;
            sweep(&r, p).await;
            let u = commit(&r, &[s1], &[("u", Some("u\n"))], "u").await;
            let s2 = squash(&r, b0, u, "squash of u").await;
            let row = r.squash_of(s2).await.unwrap().unwrap();
            assert!(r.squash_looks(s2, &row).await.unwrap().is_some());
            s2
        }
        Held::TwoLevels | Held::TwoLevelsUnlisted => {
            let s1 = squash(&r, b0, p, "squash of p").await;
            let u = commit(&r, &[s1], &[("u", Some("u\n"))], "u").await;
            let s2 = squash(&r, b0, u, "squash of u").await;
            let row = r.squash_of(s2).await.unwrap().unwrap();
            assert_eq!(
                row.holds,
                vec![u, s1, p],
                "the inner squash's row is listed"
            );
            if let Held::TwoLevelsUnlisted = held {
                let row = SquashOf {
                    tip: u,
                    holds: vec![u, s1],
                };
                r.meta()
                    .put_derived(SQUASH_OF_KIND, &s2.0, Bytes::from(row.encode()))
                    .await
                    .unwrap();
            }
            s2
        }
    };
    let rv = commit(&r, &[on], &[("f", Some(ONE))], "revert on the branch").await;
    let m = pick(&r, o, rv).await;
    assert_eq!(text(&r, m, "f").await.as_deref(), Some(A));
    // A cold repo: the walk reads what the store holds.
    let cold = Repo::new(r.blobs().clone(), r.meta().clone());
    let holds = cold
        .parent_holds(
            o,
            rv,
            Some(b0),
            &mut crate::land_damaged_origin::Origins::default(),
            &mut Default::default(),
        )
        .await
        .unwrap();
    let got = match cold.land(m, "main").await.unwrap() {
        LandResponse::Landed { landed, .. } => landed,
        other => panic!("{other:?}"),
    };
    (holds, text(&cold, got, "f").await)
}

#[tokio::test]
async fn a_pick_again_over_a_squash_holding_the_change_lands() {
    for held in [
        Held::Plain,
        Held::Squash,
        Held::Swept,
        Held::DamagedLooks,
        Held::TwoLevels,
        Held::TwoLevelsUnlisted,
        Held::InnerSwept,
    ] {
        assert_eq!(
            land_branch(held).await,
            (Holds::Yes, Some(A.into())),
            "{held:?}"
        );
    }
}

/// A damaged row, or a changeset the squash names that is neither stored
/// nor in a looks row, leaves it unknown: the pick replays, and lands.
#[tokio::test]
async fn a_squash_that_cannot_be_read_replays_the_pick() {
    for held in [Held::DamagedRow, Held::SweptNoLooks] {
        assert_eq!(
            land_branch(held).await,
            (Holds::Unknown, Some(A.into())),
            "{held:?}"
        );
    }
}

/// A squash stored without a row cannot be told from any other changeset
/// (its parent and tree are all it has), so the walk does not see what it
/// holds: the pick is still left out and main keeps the revert. Only a
/// squash from a server older than ADR 0129, or one whose claim the server
/// refused (`leep land --squash` warns then), is stored so.
#[tokio::test]
async fn a_squash_without_a_row_is_not_seen() {
    assert_eq!(
        land_branch(Held::NoRow).await,
        (Holds::No, Some(ONE.into()))
    );
}

/// A squash that holds other changes only does not stop the skip: a pick
/// of `o` onto it, `o`'s change being one main has and reverted, is left
/// out as before, also once what the squash holds is swept (a review ref
/// deleted after it landed). Without its looks row, as for a squash made
/// before ADR 0138, the swept changeset cannot be compared: the pick
/// replays and brings the reverted change back.
#[tokio::test]
async fn a_squash_of_other_changes_does_not_hold_the_change() {
    for (swept, looks, want) in [
        (false, true, (Holds::No, ONE)),
        (true, true, (Holds::No, ONE)),
        (true, false, (Holds::Unknown, A)),
    ] {
        let r = repo();
        let base = commit(&r, &[], &[("f", Some(ONE))], "base").await;
        r.land(base, "main").await.unwrap();
        let x = commit(&r, &[base], &[("f", Some(A))], "x").await;
        let o = match r.land(x, "main").await.unwrap() {
            LandResponse::Landed { landed, .. } => landed,
            other => panic!("{other:?}"),
        };
        let undo = commit(&r, &[o], &[("f", Some(ONE))], "revert o").await;
        r.land(undo, "main").await.unwrap();
        let b0 = commit(&r, &[base], &[("b", Some("b\n"))], "branch").await;
        let q = commit(&r, &[b0], &[("q", Some("q\n"))], "q").await;
        let s = squash(&r, b0, q, "squash of q").await;
        if !looks {
            drop_looks(&r, s).await;
        }
        if swept {
            sweep(&r, q).await;
        }
        let m = pick(&r, o, s).await;
        let cold = Repo::new(r.blobs().clone(), r.meta().clone());
        let holds = cold
            .parent_holds(
                o,
                s,
                Some(b0),
                &mut crate::land_damaged_origin::Origins::default(),
                &mut Default::default(),
            )
            .await
            .unwrap();
        let got = match cold.land(m, "main").await.unwrap() {
            LandResponse::Landed { landed, .. } => landed,
            other => panic!("{other:?}"),
        };
        let f = text(&cold, got, "f").await.unwrap();
        assert_eq!((holds, f.as_str()), want, "swept {swept}, looks {looks}");
    }
}

/// Past [`HELD_SCAN`] held changesets the answer is unknown, at it the
/// walk still answers. The rows are written by hand: no claim holds that
/// many, and the ids name nothing stored, so their looks rows answer.
#[tokio::test]
async fn past_the_held_cap_the_answer_is_unknown() {
    use crate::land_parent_scan::HELD_SCAN;
    use leep_core::squash_of::MAX_SQUASH_HOLDS;
    for (total, want) in [(HELD_SCAN, Holds::No), (HELD_SCAN + 1, Holds::Unknown)] {
        let r = repo();
        let base = commit(&r, &[], &[("f", Some(ONE))], "base").await;
        let x = commit(&r, &[base], &[("f", Some(A))], "x").await;
        // A line of squashes on the branch, each holding its share.
        let mut tip = commit(&r, &[base], &[("b", Some("b\n"))], "branch").await;
        let mut n = 0usize;
        while n < total {
            let k = (total - n).min(MAX_SQUASH_HOLDS);
            let body = format!("{n}\n");
            tip = commit(&r, &[tip], &[("s", Some(body.as_str()))], &format!("s{n}")).await;
            let holds: Vec<ChangesetId> = (n..n + k)
                .map(|i| {
                    let mut h = [0xeeu8; 32];
                    h[..8].copy_from_slice(&(i as u64).to_le_bytes());
                    ChangesetId(leep_core::Hash(h))
                })
                .collect();
            let looks = SquashLooks {
                looks: vec![[9; 8]; k],
            };
            let row = SquashOf {
                tip: holds[0],
                holds,
            };
            r.meta()
                .put_derived(SQUASH_OF_KIND, &tip.0, Bytes::from(row.encode()))
                .await
                .unwrap();
            r.meta()
                .put_derived(SQUASH_LOOKS_KIND, &tip.0, Bytes::from(looks.encode()))
                .await
                .unwrap();
            n += k;
        }
        let holds = r
            .parent_holds(
                x,
                tip,
                Some(base),
                &mut crate::land_damaged_origin::Origins::default(),
                &mut Default::default(),
            )
            .await
            .unwrap();
        assert_eq!(holds, want, "{total} held");
    }
}

/// One land's walks share what they read. A changeset whose look the
/// first walk took from a squash's looks row is still read when a later
/// walk meets it in a history, for its parents: in a damaged store where
/// it is missing, that walk answers unknown, as without the row, and the
/// land does not fail.
#[tokio::test]
async fn a_look_from_a_row_does_not_stand_in_for_a_missing_changeset() {
    let r = repo();
    let base = commit(&r, &[], &[("f", Some(ONE))], "base").await;
    let o = commit(&r, &[base], &[("f", Some(A))], "o").await;
    let x = commit(&r, &[base], &[("x", Some("x\n"))], "x").await;
    let s = squash(&r, base, x, "squash of x").await;
    let a = commit(&r, &[s], &[("a", Some("a\n"))], "a").await;
    let b = commit(&r, &[x], &[("b", Some("b\n"))], "b").await;
    // Damage: `x` is gone though `b` sits on it.
    r.meta()
        .delete_changesets(&[x], &[crate::REBASED_ORIGIN_KIND])
        .await
        .unwrap();
    let cold = Repo::new(r.blobs().clone(), r.meta().clone());
    let mut origins = crate::land_damaged_origin::Origins::default();
    let mut looks = crate::land_parent_scan::Looks::default();
    let first = cold
        .parent_holds(o, a, None, &mut origins, &mut looks)
        .await
        .unwrap();
    assert_eq!(first, Holds::No, "x's look, from the row, is not o's");
    let second = cold
        .parent_holds(o, b, None, &mut origins, &mut looks)
        .await
        .unwrap();
    assert_eq!(second, Holds::Unknown);
}
