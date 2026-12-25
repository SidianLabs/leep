//! A land check answers what the land answers, and changes nothing (ADR
//! 0060 section 3).

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use leep_core::api::LandResponse;
use leep_core::memory::{MemoryBlobStore, MemoryMetaStore};
use leep_core::{ChangesetId, Error, LandId, Result};

use crate::land_fast_tests::{apply, create, files_of, random_edits, Edits, Files, Rng};
use crate::{LandFacts, LandPolicy, Repo};

/// Refuses a land on `main` whose new history holds a changeset whose
/// message says so.
struct RefuseMarked;

#[async_trait]
impl LandPolicy for RefuseMarked {
    fn applies_to(&self, target_ref: &str) -> bool {
        target_ref == "main"
    }

    async fn check_land(
        &self,
        repo: &Repo,
        _: &str,
        _: Option<ChangesetId>,
        new_history: &[ChangesetId],
    ) -> Result<()> {
        for id in new_history {
            if repo.get_changeset(*id).await?.message.contains("refuse") {
                return Err(Error::Policy(format!("{id} is marked refuse")));
            }
        }
        Ok(())
    }
}

fn repo(policy: bool) -> Repo {
    let r = Repo::new(
        Arc::new(MemoryBlobStore::new()),
        Arc::new(MemoryMetaStore::new()),
    );
    match policy {
        true => r.with_land_policy(Arc::new(RefuseMarked)),
        false => r,
    }
}

/// Everything the stores hold that a land or a check could write: refs,
/// the ref log, changesets, every derived row of every kind, blobs, and the
/// land records of `ids`.
async fn contents(r: &Repo, ids: &[(String, LandId)]) -> String {
    let m = r.meta();
    let mut out = format!("refs {:?}\n", m.list_refs().await.unwrap());
    for e in m.ref_log(None, None, usize::MAX).await.unwrap() {
        out += &format!("log {e:?}\n");
    }
    out += &format!(
        "changesets {:?}\n",
        m.list_changesets(None, usize::MAX).await.unwrap()
    );
    let kinds = crate::integrity::kinds::kinds()
        .iter()
        .chain(crate::integrity::kinds::retired())
        .map(|k| k.name);
    for kind in kinds {
        let rows = m.list_derived(kind, None, usize::MAX).await.unwrap();
        out += &format!("{kind} {rows:?}\n");
    }
    let blobs = r.blobs().list_page(None, usize::MAX).await.unwrap();
    out += &format!(
        "blobs {:?}\n",
        blobs.iter().map(|b| b.hash).collect::<Vec<_>>()
    );
    for (target, id) in ids {
        let found = m
            .find_lands(target, std::slice::from_ref(id))
            .await
            .unwrap();
        out += &format!("land {target} {id:?} {found:?}\n");
    }
    out
}

/// An answer with `attempts` left out: a check's is 0, a land's 1 or more.
fn answer(r: &Result<LandResponse>, f: &LandFacts) -> String {
    let a = match r {
        Ok(LandResponse::Landed {
            landed, rebased, ..
        }) => format!("Landed {landed} rebased {rebased}"),
        Ok(c @ LandResponse::Conflicts { .. }) => format!("{c:?}"),
        Err(e) => format!("error {e:?}"),
    };
    format!("{a} moved {:?} skipped {:?}", f.moved, f.skipped)
}

fn land_id(rng: &mut Rng) -> LandId {
    let bytes: Vec<u8> = (0..16).map(|_| rng.below(256) as u8).collect();
    LandId::from_bytes(&bytes).unwrap()
}

/// What the random histories covered.
#[derive(Default, Debug)]
struct Seen {
    moves: usize,
    rebased: usize,
    nothing: usize,
    conflicts: usize,
    refused: usize,
    recorded: usize,
    errors: usize,
    /// Refused as a tag, and as a `green/` ref (ADR 0091).
    tags: usize,
    green: usize,
}

/// One random history: stacks built on the head, on older heads and on
/// landed copies, landed under random land ids (some sent again, some
/// reused for another changeset), onto `main` and now and then onto a
/// missing ref, a tag or a `green/` ref. Before each land a check on the
/// same head must answer what the land then answers, and leave the stores
/// as they were.
async fn checked_history(seed: u64, seen: &mut Seen) {
    let mut rng = Rng::new(seed);
    let r = repo(seed.is_multiple_of(2));
    let base: Edits = random_edits(&mut rng, &Files::new(), 8, "")
        .into_iter()
        .filter(|(_, v)| v.is_some())
        .collect();
    let base = create(&r, &[], &base, "base").await;
    r.land(base, "main").await.unwrap();
    let mut heads = vec![base];
    // Lands sent so far, to send again: changeset, target, id.
    let mut sent: Vec<(ChangesetId, String, Option<LandId>)> = Vec::new();
    let mut ids: Vec<(String, LandId)> = Vec::new();
    for round in 0..8 {
        let mut now = Vec::new();
        for agent in 0..1 + rng.below(4) {
            // Mostly the head; now and then an older one, or a landed copy.
            let from = match rng.below(6) {
                0 => heads[rng.below(heads.len())],
                _ => *heads.last().unwrap(),
            };
            let mut parent = from;
            let mut have = files_of(&r, from).await;
            for d in 0..1 + rng.below(3) {
                let ops = 1 + rng.below(3);
                let e = random_edits(&mut rng, &have, ops, &format!("p{agent}"));
                have = apply(&have, &e);
                let mark = if rng.below(10) == 0 { " refuse" } else { "" };
                parent = create(
                    &r,
                    &[parent],
                    &e,
                    &format!("seed {seed} round {round} agent {agent} step {d}{mark}"),
                )
                .await;
            }
            let target = match rng.below(20) {
                0 => "missing".to_string(),
                1 => "green/main".to_string(),
                2 => "tags/v1".to_string(),
                _ => "main".to_string(),
            };
            let id = (rng.below(2) == 0).then(|| land_id(&mut rng));
            now.push((parent, target, id));
        }
        // Sent again: as it was, or its id with another changeset.
        for _ in 0..rng.below(3) {
            if sent.is_empty() {
                break;
            }
            let (cs, target, id) = sent[rng.below(sent.len())].clone();
            match (rng.below(3), &id) {
                (0, Some(id)) => now.push((now[0].0, target, Some(id.clone()))),
                _ => now.push((cs, target, id)),
            }
        }
        for (cs, target, id) in now {
            let create_ref = target != "missing" || rng.below(2) == 0;
            if let Some(id) = &id {
                ids.push((target.clone(), id.clone()));
            }
            let before = contents(&r, &ids).await;
            let (checked, cf) = r
                .land_check_facts(cs, &target, create_ref, id.clone())
                .await;
            assert_eq!(
                contents(&r, &ids).await,
                before,
                "seed {seed} round {round}: the check of {cs} onto {target} changed the stores"
            );
            assert!(cf.before.is_none());
            if let Ok(LandResponse::Landed { attempts, .. }) = &checked {
                assert_eq!(*attempts, 0, "seed {seed}: a check answers attempts 0");
            }
            let (landed, lf) = r
                .land_keyed_facts(cs, &target, None, create_ref, id.clone())
                .await;
            assert_eq!(
                answer(&checked, &cf),
                answer(&landed, &lf),
                "seed {seed} round {round}: check and land of {cs} onto {target}"
            );
            match &landed {
                Ok(LandResponse::Landed { landed, .. }) => {
                    if lf.moved == Some(false) {
                        seen.nothing += 1;
                    } else if lf.skipped.is_none() && id.is_some() && lf.before.is_none() {
                        seen.recorded += 1;
                    } else {
                        seen.moves += 1;
                        if *landed != cs {
                            seen.rebased += 1;
                        }
                    }
                    if target == "main" && !heads.contains(landed) {
                        heads.push(*landed);
                    }
                }
                Ok(LandResponse::Conflicts { .. }) => seen.conflicts += 1,
                Err(Error::Invalid(m)) if m.contains("tags are immutable") => seen.tags += 1,
                Err(Error::Policy(m)) if m.contains(leep_core::check::PROMOTION_ONLY_MARKER) => {
                    seen.green += 1
                }
                Err(Error::Policy(_)) => seen.refused += 1,
                Err(_) => seen.errors += 1,
            }
            sent.push((cs, target, id));
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_check_answers_what_the_land_answers_on_random_histories() {
    let mut seen = Seen::default();
    let seeds = std::env::var("LEEP_LAND_CHECK_SEEDS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(30u64);
    for seed in 1..=seeds {
        checked_history(seed, &mut seen).await;
    }
    // Every kind of answer came up, so the comparison covered each.
    assert!(seen.moves > 50, "{seen:?}");
    assert!(seen.rebased > 30, "{seen:?}");
    assert!(seen.nothing > 3, "{seen:?}");
    assert!(seen.conflicts > 10, "{seen:?}");
    assert!(seen.refused > 3, "{seen:?}");
    assert!(seen.recorded > 3, "{seen:?}");
    assert!(seen.errors > 3, "{seen:?}");
    assert!(seen.tags > 3, "{seen:?}");
    assert!(seen.green > 3, "{seen:?}");
}

/// The check of a land that would move the ref names the copy the land
/// then makes, which no store holds until the land.
#[tokio::test]
async fn a_check_names_the_copy_the_land_makes_without_storing_it() {
    let r = repo(false);
    let base = create(&r, &[], &edits(&[("a", "1\n")]), "base").await;
    r.land(base, "main").await.unwrap();
    let theirs = create(&r, &[base], &edits(&[("b", "2\n")]), "theirs").await;
    r.land(theirs, "main").await.unwrap();
    let mine = create(&r, &[base], &edits(&[("c", "3\n")]), "mine").await;
    let (checked, facts) = r.land_check_facts(mine, "main", true, None).await;
    let Ok(LandResponse::Landed {
        landed,
        rebased: true,
        attempts: 0,
    }) = checked
    else {
        panic!("{checked:?}");
    };
    assert_eq!(facts.moved, Some(true));
    assert!(r.meta().get_changeset(&landed).await.unwrap().is_none());
    assert_eq!(r.meta().get_ref("main").await.unwrap(), Some(theirs));
    let Ok(LandResponse::Landed { landed: real, .. }) = r.land(mine, "main").await else {
        panic!("the land conflicted");
    };
    assert_eq!(real, landed);
}

fn edits(list: &[(&str, &str)]) -> Edits {
    list.iter()
        .map(|(p, t)| (p.to_string(), Some((t.to_string(), false))))
        .collect::<BTreeMap<_, _>>()
}

/// A conflict's `clean` names text the replay merged: the land stores it
/// for the client, the check does not.
#[tokio::test]
async fn a_check_stores_no_merged_text() {
    let r = repo(false);
    let lines = "1\n2\n3\n4\n5\n6\n7\n8\n";
    let base = create(&r, &[], &edits(&[("a", lines), ("b", "x\n")]), "base").await;
    r.land(base, "main").await.unwrap();
    let theirs = edits(&[("a", &lines.replace("1\n", "one\n")), ("b", "y\n")]);
    let theirs = create(&r, &[base], &theirs, "theirs").await;
    r.land(theirs, "main").await.unwrap();
    let mine = edits(&[("a", &lines.replace("8\n", "eight\n")), ("b", "z\n")]);
    let mine = create(&r, &[base], &mine, "mine").await;
    let before = contents(&r, &[]).await;
    let (checked, _) = r.land_check_facts(mine, "main", true, None).await;
    assert_eq!(contents(&r, &[]).await, before);
    let Ok(LandResponse::Conflicts { clean, .. }) = &checked else {
        panic!("{checked:?}");
    };
    let merged = match clean.get(&leep_core::RepoPath::new("a").unwrap()) {
        Some(leep_core::FileChange::Modify { content, .. }) => *content,
        other => panic!("{other:?}"),
    };
    assert!(!r.blobs().contains(&merged).await.unwrap());
    let landed = r.land(mine, "main").await;
    assert_eq!(format!("{landed:?}"), format!("{checked:?}"));
    assert!(r.blobs().contains(&merged).await.unwrap());
}

/// While a changeset sweep is under way (ADR 0059), a check of a land
/// whose changeset the sweep condemned rescues nothing and writes nothing:
/// the changeset stays condemned. The land afterwards rescues it, as ever.
#[tokio::test]
async fn a_check_rescues_nothing_while_a_sweep_runs() {
    let r = repo(false);
    let base = create(&r, &[], &edits(&[("a", "1\n")]), "base").await;
    r.land(base, "main").await.unwrap();
    let theirs = create(&r, &[base], &edits(&[("b", "2\n")]), "theirs").await;
    r.land(theirs, "main").await.unwrap();
    let mine = create(&r, &[base], &edits(&[("c", "3\n")]), "mine").await;
    let opts = crate::changeset_sweep::SweepOptions {
        grace: std::time::Duration::ZERO,
        ..Default::default()
    };
    crate::changeset_sweep::condemn(&r, &opts, &crate::gc::SystemClock)
        .await
        .unwrap();
    assert!(crate::changeset_gc::is_condemned_for_test(&r, mine).await);
    assert!(r.changeset_fence_active(true).await.unwrap());

    let before = contents(&r, &[]).await;
    let (checked, facts) = r.land_check_facts(mine, "main", true, None).await;
    assert!(
        matches!(
            checked,
            Ok(LandResponse::Landed {
                rebased: true,
                attempts: 0,
                ..
            })
        ),
        "{checked:?}"
    );
    assert_eq!(facts.moved, Some(true));
    assert_eq!(contents(&r, &[]).await, before, "the check wrote");
    assert!(crate::changeset_gc::is_condemned_for_test(&r, mine).await);

    let copy = |a: &LandResponse| match a {
        LandResponse::Landed { landed, .. } => *landed,
        other => panic!("{other:?}"),
    };
    let landed = r.land(mine, "main").await.unwrap();
    assert_eq!(copy(&landed), copy(checked.as_ref().unwrap()));
    assert!(!crate::changeset_gc::is_condemned_for_test(&r, mine).await);
}

/// A squash the check staged answers what the stored squash's land then
/// answers, with the stores unchanged by the check; a claim that does not
/// hold is refused as the create refuses it.
#[tokio::test]
async fn a_staged_squash_answers_as_the_stored_one_lands() {
    let r = repo(false);
    let base = create(&r, &[], &edits(&[("a", "1\n"), ("b", "1\n")]), "base").await;
    r.land(base, "main").await.unwrap();
    let c1 = create(&r, &[base], &edits(&[("a", "2\n")]), "one").await;
    let tip = create(&r, &[c1], &edits(&[("c", "3\n")]), "two").await;
    let theirs = create(&r, &[base], &edits(&[("b", "9\n")]), "theirs").await;
    r.land(theirs, "main").await.unwrap();
    let squash = leep_core::Changeset {
        parents: vec![base],
        author: "t".into(),
        timestamp: 1_700_000_000,
        message: "squash".into(),
        // `a` from the first commit and `c` from the second.
        changes: r
            .meta()
            .get_changesets(&[c1, tip])
            .await
            .unwrap()
            .into_iter()
            .flat_map(|c| c.unwrap().changes)
            .collect(),
        extra: BTreeMap::new(),
    };
    let before = contents(&r, &[]).await;
    let check = r.land_check();
    let id = check
        .stage_squash(squash.clone(), tip, Some("agent"))
        .await
        .unwrap();
    assert_eq!(id, squash.id());
    let (checked, facts) = check.facts(id, "main", true, None).await;
    assert_eq!(contents(&r, &[]).await, before);
    let (stored, _) = r
        .create_squash(squash.clone(), tip, Some("agent"))
        .await
        .unwrap();
    assert_eq!(stored, id);
    let (landed, lf) = r.land_keyed_facts(id, "main", None, true, None).await;
    assert_eq!(answer(&checked, &facts), answer(&landed, &lf));
    assert!(matches!(
        checked,
        Ok(LandResponse::Landed { rebased: true, .. })
    ));

    // Not the tip's tree: refused before anything is staged.
    let mut wrong = squash;
    wrong.message = "wrong".into();
    wrong.changes.clear();
    let e = r
        .land_check()
        .stage_squash(wrong, tip, None)
        .await
        .unwrap_err();
    assert!(matches!(e, Error::Invalid(_)), "{e:?}");
}

/// The squash of a branch whose first commit `main` took on its own, made
/// from where the branch left `main`: it holds that commit, which `main`
/// has. The staged squash must be held as the stored one is (the
/// `squash-held-v1` rows a merge base reads, ADR 0129), and the check
/// answer what the create and land then answer, with and without a policy.
#[tokio::test]
async fn a_staged_squash_is_held_as_the_stored_one_is() {
    for policy in [false, true] {
        let r = repo(policy);
        let base = create(&r, &[], &edits(&[("a", "1\n"), ("b", "1\n")]), "base").await;
        r.land(base, "main").await.unwrap();
        let c1 = create(&r, &[base], &edits(&[("a", "2\n")]), "one").await;
        let tip = create(&r, &[c1], &edits(&[("c", "3\n")]), "two").await;
        r.land(c1, "main").await.unwrap();
        let theirs = create(&r, &[c1], &edits(&[("a", "5\n")]), "theirs").await;
        r.land(theirs, "main").await.unwrap();
        let squash = squash_of(&r, base, &[c1, tip], "squash").await;

        let before = contents(&r, &[]).await;
        let check = r.land_check();
        let id = check.stage_squash(squash.clone(), tip, None).await.unwrap();
        let staged = check.repo();
        assert_eq!(
            held(&staged, c1).await,
            vec![id],
            "the staged squash is not held"
        );
        let (checked, facts) = check.facts(id, "main", true, None).await;
        drop(check);
        assert_eq!(contents(&r, &[]).await, before);

        let (stored, _) = r.create_squash(squash, tip, None).await.unwrap();
        assert_eq!(stored, id);
        assert_eq!(held(&r, c1).await, vec![id]);
        let (landed, lf) = r.land_keyed_facts(id, "main", None, true, None).await;
        assert_eq!(answer(&checked, &facts), answer(&landed, &lf), "{policy}");
    }
}

async fn squash_of(
    r: &Repo,
    parent: ChangesetId,
    of: &[ChangesetId],
    message: &str,
) -> leep_core::Changeset {
    leep_core::Changeset {
        parents: vec![parent],
        author: "t".into(),
        timestamp: 1_700_000_000,
        message: message.into(),
        changes: r
            .meta()
            .get_changesets(of)
            .await
            .unwrap()
            .into_iter()
            .flat_map(|c| c.unwrap().changes)
            .collect(),
        extra: BTreeMap::new(),
    }
}

async fn held(r: &Repo, id: ChangesetId) -> Vec<ChangesetId> {
    let row = r
        .meta()
        .get_derived(leep_core::squash_of::SQUASH_HELD_KIND, &id.0)
        .await
        .unwrap();
    row.map(|b| {
        leep_core::squash_of::SquashHeld::decode(&b)
            .unwrap()
            .squashes
    })
    .unwrap_or_default()
}

/// The check shares the node, tree, ancestry and skiplist caches with real
/// requests. On one handle whose caches the history warmed: check a squash
/// that is not stored, then create it with its claim and land it. The land
/// must make the copy the check named, and a full verify find nothing:
/// no create skipped a write because the check had cached what it wrote.
#[tokio::test]
async fn a_check_leaves_no_cached_value_a_create_trusts() {
    let r = repo(false);
    let base = create(&r, &[], &edits(&[("a", "1\n"), ("d/x", "1\n")]), "base").await;
    r.land(base, "main").await.unwrap();
    let c1 = create(&r, &[base], &edits(&[("a", "2\n"), ("d/y", "2\n")]), "one").await;
    let tip = create(&r, &[c1], &edits(&[("d/z", "3\n")]), "two").await;
    let theirs = create(&r, &[base], &edits(&[("b", "9\n")]), "theirs").await;
    r.land(theirs, "main").await.unwrap();
    // Warm: every tree, ancestry and skiplist the check and land read.
    for id in [base, c1, tip, theirs] {
        r.root_tree(id).await.unwrap();
        r.is_ancestor(base, id).await.unwrap();
    }
    r.merge_base(tip, theirs).await.unwrap();
    let squash = squash_of(&r, base, &[c1, tip], "squash").await;

    let check = r.land_check();
    let id = check
        .stage_squash(squash.clone(), tip, Some("agent"))
        .await
        .unwrap();
    let (checked, _) = check.facts(id, "main", true, None).await;
    drop(check);
    let Ok(LandResponse::Landed { landed: named, .. }) = checked else {
        panic!("{checked:?}");
    };

    let (stored, _) = r.create_squash(squash, tip, Some("agent")).await.unwrap();
    assert_eq!(stored, id);
    let Ok(LandResponse::Landed { landed, .. }) = r.land(id, "main").await else {
        panic!("the land conflicted");
    };
    assert_eq!(landed, named);
    let opts = crate::integrity::VerifyOptions {
        full: true,
        ..Default::default()
    };
    let report = crate::integrity::verify(&r, &opts, &crate::integrity::Quiet)
        .await
        .unwrap();
    assert!(report.ok(), "{:#?}", report.problems);
}
