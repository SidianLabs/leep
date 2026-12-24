//! `land_stack`: the stack a land replays is the one the old search per
//! member found, on random histories; the walk is bounded by the land's
//! deadline; and a long stack forked far below is collected within a
//! store-call budget.

use std::collections::BTreeMap;
use std::sync::Arc;

use bytes::Bytes;
use leep_core::api::{LandResponse, RebaseResponse};
use leep_core::{Changeset, ChangesetId, Error, FileChange, FileKind, RepoPath};

use crate::land::ReplayDeadline;
use crate::tests::{commit, repo};
use crate::Repo;

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as usize
    }
}

fn far(target_ref: &str) -> ReplayDeadline<'_> {
    ReplayDeadline {
        at: tokio::time::Instant::now() + std::time::Duration::from_secs(600),
        target_ref,
    }
}

type Shape = std::result::Result<(Vec<ChangesetId>, Option<ChangesetId>, bool), String>;

fn shape(r: leep_core::Result<crate::land_stack::Collected>) -> Shape {
    match r {
        Ok(c) => Ok((c.stack, c.fork, c.trunk)),
        Err(Error::Invalid(m)) => Err(m),
        Err(e) => panic!("unexpected error: {e}"),
    }
}

/// Random histories of commits, stacks, merges, picks and lands (which
/// move `main` and make copies): for random landing changesets and heads,
/// the members, the fork and whether it is the head's are the reference's,
/// errors (a merge in the stack) included. Each landing changeset is then
/// asked again against a second head with the same `origins`, as a land
/// whose head moved between attempts. `LEEP_LAND_STACK_SEEDS=N` runs N
/// histories (default 12); `LEEP_LAND_STACK_SEED=S` reruns one.
#[tokio::test]
async fn the_stack_is_the_one_the_search_per_member_found() {
    let seeds: Vec<u64> = match std::env::var("LEEP_LAND_STACK_SEED") {
        Ok(s) => vec![s.parse().unwrap()],
        Err(_) => {
            let n = std::env::var("LEEP_LAND_STACK_SEEDS")
                .ok()
                .map_or(12, |v| v.parse().unwrap());
            (1..=n).collect()
        }
    };
    let mut seen = Shapes::default();
    for seed in &seeds {
        random_history_agrees(*seed, &mut seen).await;
    }
    // The shapes the walk must meet, so a generator that stopped making
    // one is noticed (one seed alone need not hold all).
    if seeds.len() > 1 {
        assert!(
            seen.first_parent > 0
                && seen.joined_by_walk > 0
                && seen.walked_past > 0
                && seen.kept_walking > 0
                && seen.at_landed_copy > 0
                && seen.landed_copy_after_walk > 0,
            "{seen:?}"
        );
    }
    eprintln!("{seen:?}");
}

/// What the queries of [`random_history_agrees`] met.
#[derive(Debug, Default)]
struct Shapes {
    /// The stack joins the head on its first-parent chain: no walk.
    first_parent: usize,
    /// The walk finds where it joins (off the head's first-parent chain,
    /// or below a parent the walk already answered).
    joined_by_walk: usize,
    /// A member's parent the walk had to answer no for.
    walked_past: usize,
    /// One walk answered for two members or more.
    kept_walking: usize,
    /// The stack stops at an entry whose copy the head has.
    at_landed_copy: usize,
    /// It stops there after the walk answered no for a member above.
    landed_copy_after_walk: usize,
}

async fn random_history_agrees(seed: u64, seen: &mut Shapes) {
    let r = repo();
    let mut g = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
    let base = commit(&r, &[], &[("f", Some("0\n"))], "base").await;
    r.land(base, "main").await.unwrap();
    let mut nodes = vec![base];
    let mut n = 0;
    while nodes.len() < 60 {
        n += 1;
        let at = nodes[g.below(nodes.len())];
        let tip = *nodes.last().unwrap();
        let made = match g.below(8) {
            0..=2 => {
                let on = if g.below(3) > 0 { tip } else { at };
                let file = format!("p{n}");
                Some(commit(&r, &[on], &[(file.as_str(), Some("x\n"))], &format!("c{n}")).await)
            }
            3 => {
                let other = nodes[g.below(nodes.len())];
                match r.merge(crate::tests::merge_req(at, other)).await {
                    Ok(leep_core::api::MergeResponse::Merged { id }) => Some(id),
                    _ => None,
                }
            }
            4 => {
                let onto = nodes[g.below(nodes.len())];
                match r.rebase(at, onto).await {
                    Ok(RebaseResponse::Rebased { id }) => Some(id),
                    _ => None,
                }
            }
            _ => match r.land(at, "main").await {
                Ok(LandResponse::Landed { landed, .. }) => Some(landed),
                _ => None,
            },
        };
        if let Some(id) = made {
            if !nodes.contains(&id) {
                nodes.push(id);
            }
        }
        assert!(n < 3_000, "seed {seed}: the history does not grow");
    }
    for q in 0..40 {
        let cs = nodes[g.below(nodes.len())];
        let h1 = nodes[g.below(nodes.len())];
        let h2 = nodes[g.below(nodes.len())];
        let mut origins = crate::land_damaged_origin::Origins::default();
        for h in [h1, h2] {
            let got = shape(r.collect_stack(cs, h, &mut origins, far("main")).await);
            let want = shape(
                r.collect_stack_reference(
                    cs,
                    h,
                    &mut crate::land_damaged_origin::Origins::default(),
                )
                .await,
            );
            assert_eq!(got, want, "seed {seed}, query {q}: cs {cs}, head {h}");
            if let Ok((stack, fork, trunk)) = &want {
                count_shapes(&r, stack, *fork, *trunk, h, seen).await;
            }
        }
    }
}

/// Which of [`Shapes`] one collected stack met: the parents of its members
/// in order, each with whether the walk (not a cheap answer) said so.
async fn count_shapes(
    r: &Repo,
    stack: &[ChangesetId],
    fork: Option<ChangesetId>,
    trunk: bool,
    head: ChangesetId,
    seen: &mut Shapes,
) {
    let hg = r.generation(head).await.unwrap();
    // A parent is the walk's to answer when it is below the head and not
    // on its first-parent chain; only the first such one starts the walk.
    let walked = |p: ChangesetId| async move {
        if p == head {
            return false;
        }
        let g = r.generation(p).await.unwrap();
        g < hg && !r.on_first_parent_chain(p, g, head).await.unwrap()
    };
    let parents: Vec<ChangesetId> = stack[1..].iter().copied().chain(fork).collect();
    let mut asked = 0;
    let mut said_no = 0;
    for (i, &p) in parents.iter().enumerate() {
        let last = i + 1 == parents.len();
        // Past the first walked parent every one is the walk's.
        if asked > 0 || walked(p).await {
            asked += 1;
            if !(last && trunk) {
                said_no += 1;
            }
        }
    }
    if said_no > 0 {
        seen.walked_past += 1;
    }
    if asked >= 2 {
        seen.kept_walking += 1;
    }
    match (fork, trunk) {
        (Some(_), true) if asked == 0 => seen.first_parent += 1,
        (Some(_), true) => seen.joined_by_walk += 1,
        (Some(_), false) => {
            seen.at_landed_copy += 1;
            if said_no > 0 {
                seen.landed_copy_after_walk += 1;
            }
        }
        _ => {}
    }
}

/// `n` changesets above `fork`, every tenth a merge of a one-changeset
/// side branch, then 200 originals, all on `main`; and the server's copies
/// of the originals stacked on `fork`. Returns the repo's stores, the
/// stack's top and `main`'s head.
async fn copies_forked_far_below(
    n: usize,
) -> (
    Arc<dyn leep_core::BlobStore>,
    Arc<dyn leep_core::MetaStore>,
    ChangesetId,
    ChangesetId,
) {
    let blobs: Arc<dyn leep_core::BlobStore> = Arc::new(leep_core::memory::MemoryBlobStore::new());
    let meta: Arc<dyn leep_core::MetaStore> = Arc::new(leep_core::memory::MemoryMetaStore::new());
    let r = Repo::new(blobs.clone(), meta.clone());
    let mut files = Vec::new();
    for body in ["x\n", "y\n"] {
        let content = r
            .blobs()
            .put(Bytes::from_static(body.as_bytes()))
            .await
            .unwrap();
        files.push(FileChange::Modify {
            content,
            kind: FileKind::Regular,
            size: 2,
        });
    }
    let mut w = r.write_batch();
    let mut seq = 0u32;
    let mut cs = |parents: Vec<ChangesetId>, path: Option<String>| {
        seq += 1;
        let mut changes = BTreeMap::new();
        if let Some(p) = path {
            changes.insert(RepoPath::new(p).unwrap(), files[(seq % 2) as usize].clone());
        }
        Changeset {
            parents,
            author: "a".into(),
            timestamp: 1_600_000_000 + i64::from(seq),
            message: format!("c{seq}"),
            changes,
            extra: BTreeMap::new(),
        }
    };
    let base = w
        .create_changeset_with_rows(cs(vec![], Some("base".into())), vec![])
        .await
        .unwrap();
    let fork = w
        .create_changeset_with_rows(cs(vec![base], Some("f".into())), vec![])
        .await
        .unwrap();
    let mut tip = fork;
    for k in 0..n {
        tip = if k % 10 == 9 {
            let side = w
                .create_changeset_with_rows(cs(vec![tip], Some(format!("s{}", k % 7))), vec![])
                .await
                .unwrap();
            w.create_changeset_with_rows(cs(vec![tip, side], None), vec![])
                .await
                .unwrap()
        } else {
            w.create_changeset_with_rows(cs(vec![tip], Some(format!("m{}", k % 5))), vec![])
                .await
                .unwrap()
        };
    }
    let mut originals = Vec::new();
    for i in 0..200 {
        tip = w
            .create_changeset_with_rows(cs(vec![tip], Some(format!("o/{i}"))), vec![])
            .await
            .unwrap();
        originals.push(tip);
    }
    w.flush().await.unwrap();
    r.land(tip, "main").await.unwrap();
    let mut s = fork;
    for &o in &originals {
        s = match r.rebase(o, s).await.unwrap() {
            RebaseResponse::Rebased { id } => id,
            other => panic!("{other:?}"),
        };
    }
    (blobs, meta, s, tip)
}

/// The stack of 200 copies forked 2,000 changesets below the head is
/// collected in one walk of the head's history, not one per member. This
/// guards against the search per member, which took about 2,800 store
/// calls here, walking the head's history once per member; it takes about
/// 1,300, of which 1,024 are the head's landed-copy scan reading rows
/// singly (a land's batch reads them in one call first).
#[tokio::test]
async fn a_long_stack_forked_far_below_is_collected_within_budget() {
    let (blobs, meta, top, head) = copies_forked_far_below(2_000).await;
    let budget = leep_testkit::budget::Budget::new(blobs, meta);
    let r = Repo::new(budget.clone(), budget.clone());
    let mut origins = crate::land_damaged_origin::Origins::default();
    budget.start();
    let got = r
        .collect_stack(top, head, &mut origins, far("main"))
        .await
        .unwrap();
    let usage = budget.stop();
    assert_eq!(got.stack.len(), 200);
    assert!(got.trunk);
    let calls = usage.meta_calls();
    assert!(
        calls <= 1_500,
        "{calls} metadata calls: {:?} {:?}",
        usage.ops,
        usage.kinds
    );
}

/// The walk for the stack's join stops at the land's deadline, inside the
/// walk: one member, whose parent the head holds through a merge far
/// below, so no cheap answer and no later check of the loop would catch
/// it. Every read waits 1 ms (paused time), so the deadline passes while
/// the head's history is walked.
#[tokio::test(start_paused = true)]
async fn the_walk_for_the_join_stops_at_the_deadline() {
    use leep_testkit::{Fault, FaultPlan, FaultyMetaStore, Op};
    let (blobs, meta, cs, head) = joined_far_below(10_000).await;
    let plan = FaultPlan::new(3);
    let ms = std::time::Duration::from_millis(1);
    for op in [Op::GetChangeset, Op::GetDerived] {
        plan.rate(&[op], 1000, Fault::Delay(ms));
    }
    let slow: Arc<dyn leep_core::MetaStore> = Arc::new(FaultyMetaStore::new(meta, plan.clone()));
    let r = Repo::new(blobs, slow);
    let soon = ReplayDeadline {
        at: tokio::time::Instant::now() + std::time::Duration::from_millis(40),
        target_ref: "main",
    };
    let before = plan.calls(Op::GetChangeset);
    match r
        .collect_stack(
            cs,
            head,
            &mut crate::land_damaged_origin::Origins::default(),
            soon,
        )
        .await
    {
        Err(Error::Conflict(m)) => assert!(m.contains("did not finish"), "{m}"),
        Err(e) => panic!("{e}"),
        Ok(c) => panic!("collected {} members past the deadline", c.stack.len()),
    }
    // The walk had started: it read changesets of the head's history.
    assert!(plan.calls(Op::GetChangeset) > before + 2);
}

/// `cs`, one commit on `p`, a side commit on the fork merged into `main`
/// as a second parent, with `n` changesets above the merge. Returns the
/// stores, `cs` and `main`'s head.
async fn joined_far_below(
    n: usize,
) -> (
    Arc<dyn leep_core::BlobStore>,
    Arc<dyn leep_core::MetaStore>,
    ChangesetId,
    ChangesetId,
) {
    let blobs: Arc<dyn leep_core::BlobStore> = Arc::new(leep_core::memory::MemoryBlobStore::new());
    let meta: Arc<dyn leep_core::MetaStore> = Arc::new(leep_core::memory::MemoryMetaStore::new());
    let r = Repo::new(blobs.clone(), meta.clone());
    let content = r.blobs().put(Bytes::from_static(b"x\n")).await.unwrap();
    let file = FileChange::Modify {
        content,
        kind: FileKind::Regular,
        size: 2,
    };
    let mut w = r.write_batch();
    let mut seq = 0u32;
    let mut cs = |parents: Vec<ChangesetId>, path: Option<String>| {
        seq += 1;
        let mut changes = BTreeMap::new();
        if let Some(p) = path {
            changes.insert(RepoPath::new(p).unwrap(), file.clone());
        }
        Changeset {
            parents,
            author: "a".into(),
            timestamp: 1_600_000_000 + i64::from(seq),
            message: format!("c{seq}"),
            changes,
            extra: BTreeMap::new(),
        }
    };
    let base = w
        .create_changeset_with_rows(cs(vec![], Some("base".into())), vec![])
        .await
        .unwrap();
    let c1 = w
        .create_changeset_with_rows(cs(vec![base], Some("c1".into())), vec![])
        .await
        .unwrap();
    let p = w
        .create_changeset_with_rows(cs(vec![base], Some("p".into())), vec![])
        .await
        .unwrap();
    let mut tip = w
        .create_changeset_with_rows(cs(vec![c1, p], None), vec![])
        .await
        .unwrap();
    for k in 0..n {
        tip = w
            .create_changeset_with_rows(cs(vec![tip], Some(format!("m{}", k % 5))), vec![])
            .await
            .unwrap();
    }
    let top = w
        .create_changeset_with_rows(cs(vec![p], Some("top".into())), vec![])
        .await
        .unwrap();
    w.flush().await.unwrap();
    meta.cas_ref("main", None, Some(tip)).await.unwrap();
    (blobs, meta, top, tip)
}

/// A long branch of `l` originals landed piece by piece: `main` holds a
/// server copy of each (its row, look and claim) and 20 other commits
/// among them; two new commits on the branch's tip land. The stack stops
/// at the tip's landed copy, and only the head's side is walked, down to
/// the tip's generation: about 400 keys. A walk of both sides to their
/// merge base read every original and every copy, about 8,000 keys.
#[tokio::test]
async fn a_branch_landed_in_pieces_is_collected_within_budget() {
    let l = 2_000;
    let blobs: Arc<dyn leep_core::BlobStore> = Arc::new(leep_core::memory::MemoryBlobStore::new());
    let meta: Arc<dyn leep_core::MetaStore> = Arc::new(leep_core::memory::MemoryMetaStore::new());
    let r = Repo::new(blobs.clone(), meta.clone());
    let content = r.blobs().put(Bytes::from_static(b"x\n")).await.unwrap();
    let file = FileChange::Modify {
        content,
        kind: FileKind::Regular,
        size: 2,
    };
    let mut w = r.write_batch();
    let mut seq = 0u32;
    let mut cs = |parents: Vec<ChangesetId>, path: String| {
        seq += 1;
        let mut changes = BTreeMap::new();
        changes.insert(RepoPath::new(path).unwrap(), file.clone());
        Changeset {
            parents,
            author: "a".into(),
            timestamp: 1_600_000_000 + i64::from(seq),
            message: format!("c{seq}"),
            changes,
            extra: BTreeMap::new(),
        }
    };
    let base = w
        .create_changeset_with_rows(cs(vec![], "base".into()), vec![])
        .await
        .unwrap();
    let mut originals = Vec::new();
    let mut tip = base;
    for i in 0..l {
        let c = cs(vec![tip], format!("b/{}", i % 5));
        tip = w
            .create_changeset_with_rows(c.clone(), vec![])
            .await
            .unwrap();
        originals.push((tip, c));
    }
    let otip = tip;
    let mut main = base;
    for (i, (o, oc)) in originals.into_iter().enumerate() {
        let mut copy = oc;
        copy.parents = vec![main];
        copy.extra.insert(
            leep_core::changeset::EXTRA_REBASED_FROM.to_string(),
            o.to_string(),
        );
        let row = leep_core::DerivedRow::new(
            crate::REBASED_ORIGIN_KIND,
            copy.id().0,
            Bytes::copy_from_slice(&o.0 .0),
        );
        main = w.create_changeset_with_rows(copy, vec![row]).await.unwrap();
        if i % 100 == 99 {
            main = w
                .create_changeset_with_rows(cs(vec![main], format!("m/{i}")), vec![])
                .await
                .unwrap();
        }
    }
    let n1 = w
        .create_changeset_with_rows(cs(vec![otip], "n/1".into()), vec![])
        .await
        .unwrap();
    let n2 = w
        .create_changeset_with_rows(cs(vec![n1], "n/2".into()), vec![])
        .await
        .unwrap();
    w.flush().await.unwrap();
    meta.cas_ref("main", None, Some(main)).await.unwrap();

    let budget = leep_testkit::budget::Budget::new(blobs, meta);
    let r = Repo::new(budget.clone(), budget.clone());
    budget.start();
    let got = r
        .collect_stack(
            n2,
            main,
            &mut crate::land_damaged_origin::Origins::default(),
            far("main"),
        )
        .await
        .unwrap();
    let usage = budget.stop();
    assert_eq!(got.stack, vec![n2, n1]);
    assert_eq!((got.fork, got.trunk), (Some(otip), false));
    let keys = usage.meta_keys();
    assert!(
        keys <= 800,
        "{keys} keys in {} metadata calls: {:?} {:?}",
        usage.meta_calls(),
        usage.ops,
        usage.kinds
    );
}
