//! `land_stack`: the stack a land replays is the one the old search per
//! member found, on random histories; the walk is bounded by the land's
//! deadline; and a long stack forked far below is collected within a
//! store-call budget.

use std::collections::{BTreeMap, HashMap};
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
    for seed in seeds {
        random_history_agrees(seed).await;
    }
}

async fn random_history_agrees(seed: u64) {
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
        let mut origins = HashMap::new();
        for h in [h1, h2] {
            let got = shape(r.collect_stack(cs, h, &mut origins, far("main")).await);
            let want = shape(r.collect_stack_reference(cs, h, &mut HashMap::new()).await);
            assert_eq!(got, want, "seed {seed}, query {q}: cs {cs}, head {h}");
        }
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
    let mut origins = HashMap::new();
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

/// The walk for the stack's join stops at the land's deadline, which then
/// answers as every past-deadline land does.
#[tokio::test]
async fn the_walk_for_the_join_stops_at_the_deadline() {
    let (blobs, meta, top, head) = copies_forked_far_below(3_000).await;
    let r = Repo::new(blobs, meta);
    let soon = ReplayDeadline {
        at: tokio::time::Instant::now() + std::time::Duration::from_millis(1),
        target_ref: "main",
    };
    match r.collect_stack(top, head, &mut HashMap::new(), soon).await {
        Err(Error::Conflict(m)) => assert!(m.contains("did not finish"), "{m}"),
        Err(e) => panic!("{e}"),
        Ok(c) => panic!("collected {} members past the deadline", c.stack.len()),
    }
}
