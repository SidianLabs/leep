//! `POST /v1/ref-status` (ADR 0153): each held state, each edge case the
//! ADR defines, and the time limit.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use leep_core::api::{HeldState, LandResponse, RefStatus, RefStatusResponse, MAX_REF_STATUS};
use leep_core::changeset::EXTRA_REVERT_OF;
use leep_core::memory::{MemoryBlobStore, MemoryMetaStore};
use leep_core::{Changeset, ChangesetId, Error, FileChange, FileKind, RepoPath};
use tokio::time::Instant;

use super::Shared;
use crate::{RefStatusAsk, Repo};

fn repo() -> Repo {
    Repo::new(
        Arc::new(MemoryBlobStore::new()),
        Arc::new(MemoryMetaStore::new()),
    )
}

async fn changeset(r: &Repo, parents: &[ChangesetId], files: &[(&str, &str)]) -> Changeset {
    let mut changes = BTreeMap::new();
    for (path, body) in files {
        let content = r.put_blob(Bytes::from((*body).to_string())).await.unwrap();
        changes.insert(
            RepoPath::new(*path).unwrap(),
            FileChange::Modify {
                content,
                kind: FileKind::Regular,
                size: body.len() as u64,
            },
        );
    }
    Changeset {
        parents: parents.to_vec(),
        author: "agent".into(),
        timestamp: 1,
        message: format!("{files:?}"),
        changes,
        extra: BTreeMap::new(),
    }
}

async fn commit(r: &Repo, parents: &[ChangesetId], files: &[(&str, &str)]) -> ChangesetId {
    let cs = changeset(r, parents, files).await;
    r.create_changeset(cs).await.unwrap()
}

async fn set(r: &Repo, name: &str, id: ChangesetId) {
    let old = r.meta().get_ref(name).await.unwrap();
    r.meta().cas_ref(name, old, Some(id)).await.unwrap();
}

async fn landed(r: &Repo, id: ChangesetId) -> ChangesetId {
    match r.land(id, "main").await.unwrap() {
        LandResponse::Landed { landed, .. } => landed,
        other => panic!("{other:?}"),
    }
}

/// `main` at `base` (file `a`) plus one change (`m`); `t1` -> `t2` on
/// `base`, unlanded, on ref `t`.
struct World {
    r: Repo,
    base: ChangesetId,
    t1: ChangesetId,
    t2: ChangesetId,
}

async fn world() -> World {
    let r = repo();
    // An empty store's index of squashes is complete; merges count them.
    r.index_squash_holds().await.unwrap();
    let base = commit(&r, &[], &[("a", "a\n")]).await;
    let main = commit(&r, &[base], &[("m", "m\n")]).await;
    set(&r, "main", main).await;
    let t1 = commit(&r, &[base], &[("b", "b\n")]).await;
    let t2 = commit(&r, &[t1], &[("c", "c\n")]).await;
    set(&r, "t", t2).await;
    World { r, base, t1, t2 }
}

/// Squash `t1`..`t2` on `base` and land it on `main`; the landed copy.
async fn land_squash(w: &World) -> (ChangesetId, ChangesetId) {
    let cs = changeset(&w.r, &[w.base], &[("b", "b\n"), ("c", "c\n")]).await;
    let (s, _) = w.r.create_squash(cs, w.t2, None).await.unwrap();
    (s, landed(&w.r, s).await)
}

async fn status_with(r: &Repo, refs: &[&str], copies: bool, time: Duration) -> RefStatusResponse {
    let refs: Vec<String> = refs.iter().map(|s| s.to_string()).collect();
    r.ref_status(RefStatusAsk {
        target: "main",
        refs: &refs,
        copies,
        until: Instant::now() + time,
    })
    .await
    .unwrap()
}

async fn status(r: &Repo, refs: &[&str]) -> RefStatusResponse {
    status_with(r, refs, true, Duration::from_secs(60)).await
}

async fn one(r: &Repo, name: &str) -> RefStatus {
    let mut got = status(r, &[name]).await;
    assert!(got.complete);
    got.refs.pop().unwrap()
}

#[tokio::test]
async fn an_unlanded_ref_is_not_known_with_its_files_compared() {
    let w = world().await;
    let s = one(&w.r, "t").await;
    assert_eq!(s.head, Some(w.t2));
    assert_eq!(s.held.state, HeldState::NotKnown);
    assert_eq!(s.held.ahead, Some(2));
    let files = s.files.unwrap();
    assert_eq!((files.changed, files.differ), (2, 2));
}

#[tokio::test]
async fn an_ancestor_and_the_target_itself_are_held() {
    let w = world().await;
    set(&w.r, "old", w.base).await;
    let s = one(&w.r, "old").await;
    assert_eq!(s.held.state, HeldState::Ancestor);
    assert_eq!(s.held.ahead, Some(0));
    assert!(s.files.is_none());
    let s = one(&w.r, "main").await;
    assert_eq!(s.held.state, HeldState::Ancestor);
    assert_eq!(s.held.ahead, Some(0));
}

#[tokio::test]
async fn a_landed_squash_holds_the_ref_and_a_revert_undoes_it() {
    let w = world().await;
    let (s, copy) = land_squash(&w).await;
    let got = one(&w.r, "t").await;
    assert_eq!(got.held.state, HeldState::Squash, "{got:?}");
    assert_eq!(got.held.squash, Some(copy));
    assert!(got.files.is_none());

    // Until the index is complete no squash counts, and the ref says why.
    w.r.unmark_squash_held().await.unwrap();
    let got = one(&w.r, "t").await;
    assert_eq!(got.held.state, HeldState::NotKnown, "{got:?}");
    let why = got.held.why.unwrap();
    assert!(why.contains("squashes not counted"), "{why}");
    assert_eq!(got.files.map(|f| f.differ), Some(0));
    w.r.index_squash_holds().await.unwrap();

    let mut revert = changeset(&w.r, &[copy], &[("b", "gone\n")]).await;
    revert.extra.insert(EXTRA_REVERT_OF.into(), s.to_string());
    let revert = w.r.create_changeset(revert).await.unwrap();
    let revert = landed(&w.r, revert).await;
    let got = one(&w.r, "t").await;
    assert_eq!(got.held.state, HeldState::Reverted, "{got:?}");
    assert_eq!(got.held.revert, Some(revert));
}

#[tokio::test]
async fn a_squash_of_an_earlier_commit_holds_it_only_up_to_there() {
    let w = world().await;
    let (_, copy) = land_squash(&w).await;
    let t3 = commit(&w.r, &[w.t2], &[("d", "d\n")]).await;
    set(&w.r, "t", t3).await;
    let got = one(&w.r, "t").await;
    assert_eq!(got.held.state, HeldState::Earlier, "{got:?}");
    assert_eq!(got.held.base, Some(w.t2));
    assert_eq!(got.held.squash, Some(copy));
}

#[tokio::test]
async fn a_rebased_copy_is_found_only_for_a_caller_who_may_look() {
    let w = world().await;
    let copy = landed(&w.r, w.t1).await;
    set(&w.r, "t", w.t1).await;
    let got = one(&w.r, "t").await;
    assert_eq!(got.held.state, HeldState::Copies, "{got:?}");
    assert_eq!(got.held.copy, Some(copy));

    let got = status_with(&w.r, &["t"], false, Duration::from_secs(60)).await;
    assert!(!got.copies_looked_up);
    let s = &got.refs[0];
    assert_eq!(s.held.state, HeldState::NotKnown);
    let why = s.held.why.as_deref().unwrap();
    assert!(
        why.contains("copies not looked up: needs write access"),
        "{why}"
    );
    // Its one file is on main as the ref has it: maybe landed.
    let files = s.files.clone().unwrap();
    assert_eq!((files.changed, files.differ), (1, 0));
}

#[tokio::test]
async fn a_ref_with_no_changes_of_its_own_compares_no_files() {
    let w = world().await;
    let empty = commit(&w.r, &[w.base], &[]).await;
    set(&w.r, "empty", empty).await;
    let s = one(&w.r, "empty").await;
    assert_eq!(s.held.state, HeldState::NotKnown);
    assert_eq!(s.held.ahead, Some(1));
    let files = s.files.unwrap();
    assert_eq!((files.changed, files.differ), (0, 0));
}

#[tokio::test]
async fn missing_unrelated_and_unreadable_refs_answer_and_the_rest_still_do() {
    let w = world().await;
    let stranger = commit(&w.r, &[], &[("z", "z\n")]).await;
    set(&w.r, "stranger", stranger).await;
    let ghost: ChangesetId = blake3_id(b"never stored");
    w.r.meta()
        .cas_ref("ghost", None, Some(ghost))
        .await
        .unwrap();
    let got = status(&w.r, &["nope", "stranger", "ghost", "t"]).await;
    assert!(got.complete);
    let why = |i: usize| got.refs[i].held.why.clone().unwrap_or_default();
    assert_eq!(got.refs[0].held.state, HeldState::NotKnown);
    assert_eq!(got.refs[0].head, None);
    assert!(why(0).contains("no such ref"), "{}", why(0));
    assert_eq!(got.refs[1].held.state, HeldState::NotKnown);
    assert!(why(1).contains("no common history"), "{}", why(1));
    assert!(got.refs[1].files.is_none());
    assert_eq!(got.refs[2].held.state, HeldState::NotKnown);
    assert_eq!(got.refs[2].head, Some(ghost));
    assert!(why(2).contains("could not be read"), "{}", why(2));
    assert_eq!(got.refs[3].held.state, HeldState::NotKnown);
    assert!(got.refs[3].files.is_some());
}

fn blake3_id(bytes: &[u8]) -> ChangesetId {
    ChangesetId(leep_core::Hash::of_blob(bytes))
}

#[tokio::test]
async fn a_missing_target_is_not_found_and_too_many_refs_invalid() {
    let w = world().await;
    let refs = vec!["t".to_string()];
    let e =
        w.r.ref_status(RefStatusAsk {
            target: "nope",
            refs: &refs,
            copies: true,
            until: Instant::now() + Duration::from_secs(60),
        })
        .await
        .unwrap_err();
    assert!(matches!(e, Error::NotFound(_)), "{e:?}");
    let refs = vec!["t".to_string(); MAX_REF_STATUS + 1];
    let e =
        w.r.ref_status(RefStatusAsk {
            target: "main",
            refs: &refs,
            copies: true,
            until: Instant::now() + Duration::from_secs(60),
        })
        .await
        .unwrap_err();
    assert!(matches!(e, Error::Invalid(_)), "{e:?}");
}

#[tokio::test]
async fn past_the_time_limit_refs_are_not_checked() {
    let w = world().await;
    let got = status_with(&w.r, &["t", "main"], true, Duration::ZERO).await;
    assert!(!got.complete);
    for s in &got.refs {
        assert_eq!(s.held.state, HeldState::NotChecked, "{s:?}");
        assert!(s.files.is_none());
        assert!(s.cut);
    }
}

#[tokio::test]
async fn the_last_move_is_the_refs_newest_log_entry() {
    let w = world().await;
    let s = one(&w.r, "t").await;
    let moved = s.last_move.unwrap();
    assert!(!moved.operation.is_empty());
}

/// Land on `main` a change that reverts `of`, as `leep revert` marks it.
async fn revert(r: &Repo, of: ChangesetId, path: &str) -> ChangesetId {
    let head = r.meta().get_ref("main").await.unwrap().unwrap();
    let mut cs = changeset(r, &[head], &[(path, "reverted\n")]).await;
    cs.extra.insert(EXTRA_REVERT_OF.into(), of.to_string());
    let id = r.create_changeset(cs).await.unwrap();
    landed(r, id).await
}

#[tokio::test]
async fn a_reverted_copy_is_reverted_and_one_put_back_is_not_known() {
    let w = world().await;
    let copy = landed(&w.r, w.t1).await;
    set(&w.r, "t", w.t1).await;
    let undo = revert(&w.r, copy, "b").await;
    let got = one(&w.r, "t").await;
    assert_eq!(got.held.state, HeldState::Reverted, "{got:?}");
    assert_eq!(got.held.copy, Some(copy));
    assert_eq!(got.held.revert, Some(undo));
    assert!(got.files.is_none());

    revert(&w.r, undo, "b").await;
    let got = one(&w.r, "t").await;
    assert_eq!(got.held.state, HeldState::NotKnown, "{got:?}");
    assert_eq!(got.held.copy, Some(copy));
    let why = got.held.why.unwrap();
    assert!(why.contains("reverted and put back"), "{why}");
}

#[tokio::test]
async fn an_ancestor_reverted_since_stays_an_ancestor_and_says_so() {
    let w = world().await;
    let head = w.r.meta().get_ref("main").await.unwrap().unwrap();
    set(&w.r, "done", head).await;
    let got = one(&w.r, "done").await;
    assert_eq!(got.held.state, HeldState::Ancestor);
    assert_eq!((got.held.revert, got.held.why), (None, None));

    let undo = revert(&w.r, head, "m").await;
    let got = one(&w.r, "done").await;
    assert_eq!(got.held.state, HeldState::Ancestor, "{got:?}");
    assert_eq!(got.held.revert, Some(undo));
    assert!(got.held.why.unwrap().contains("reverted since"));
}

#[tokio::test]
async fn a_failed_read_keeps_its_text_out_of_the_answer() {
    use leep_testkit::{Fault, FaultPlan, FaultyMetaStore, Op};
    let plan = FaultPlan::new(1);
    let r = Repo::new(
        Arc::new(MemoryBlobStore::new()),
        Arc::new(FaultyMetaStore::new(
            Arc::new(MemoryMetaStore::new()),
            plan.clone(),
        )),
    );
    let base = commit(&r, &[], &[("a", "a\n")]).await;
    set(&r, "main", base).await;
    let t = commit(&r, &[base], &[("b", "b\n")]).await;
    set(&r, "t", t).await;
    // The target's head is the next ref read; the ref's own is the one after.
    plan.script(Op::GetRef, plan.calls(Op::GetRef) + 2, Fault::Fail);
    let got = status(&r, &["t"]).await;
    let s = &got.refs[0];
    assert_eq!(s.held.state, HeldState::NotKnown, "{s:?}");
    let why = s.held.why.clone().unwrap();
    assert!(why.contains("could not be read"), "{why}");
    let text = serde_json::to_string(&got).unwrap();
    assert!(!text.contains("injected fault"), "{text}");
    assert_eq!(plan.injected().total(), 1);
}

/// A repository on a store whose calls `plan` counts and can fail.
fn faulty() -> (Repo, Arc<leep_testkit::FaultPlan>) {
    let plan = leep_testkit::FaultPlan::new(1);
    let r = Repo::new(
        Arc::new(MemoryBlobStore::new()),
        Arc::new(leep_testkit::FaultyMetaStore::new(
            Arc::new(MemoryMetaStore::new()),
            plan.clone(),
        )),
    );
    (r, plan)
}

#[tokio::test]
async fn copy_rows_are_read_once_for_all_refs() {
    use leep_testkit::Op;
    let (r, plan) = faulty();
    r.index_squash_holds().await.unwrap();
    let base = commit(&r, &[], &[("a", "a\n")]).await;
    set(&r, "main", base).await;
    for i in 0..30 {
        let c = commit(&r, &[base], &[(&format!("m{i}"), "m\n")]).await;
        landed(&r, c).await;
    }
    let mut names = Vec::new();
    for i in 0..20 {
        let c = commit(&r, &[base], &[(&format!("r{i}"), "r\n")]).await;
        let name = format!("r{i}");
        set(&r, &name, c).await;
        names.push(name);
    }
    let names: Vec<&str> = names.iter().map(|n| n.as_str()).collect();
    // The derived reads of the look for copies alone: with it, less
    // without it.
    let copy_reads = |n: usize| {
        let (r, plan, names) = (&r, &plan, &names[..n]);
        async move {
            let mut reads = [0; 2];
            for (i, copies) in [true, false].into_iter().enumerate() {
                let before = plan.calls(Op::GetDerived);
                let got = status_with(r, names, copies, Duration::from_secs(60)).await;
                assert!(got.refs.iter().all(|s| s.held.state == HeldState::NotKnown));
                reads[i] = plan.calls(Op::GetDerived) - before;
            }
            reads[0] - reads[1]
        }
    };
    let (two, twenty) = (copy_reads(2).await, copy_reads(20).await);
    assert!(two >= 30, "the scan reads the target's line: {two}");
    assert_eq!(twenty, two, "2 refs: {two} reads, 20 refs: {twenty}");
}

#[tokio::test]
async fn requests_not_read_are_said_and_none_are_read_for_no_refs() {
    use leep_testkit::{Fault, Op};
    let (r, plan) = faulty();
    let base = commit(&r, &[], &[("a", "a\n")]).await;
    set(&r, "main", base).await;
    let t = commit(&r, &[base], &[("b", "b\n")]).await;
    set(&r, "t", t).await;

    let got = status(&r, &["t"]).await;
    assert!(got.requests_read && got.complete);

    plan.script(
        Op::ReviewRequest,
        plan.calls(Op::ReviewRequest) + 1,
        Fault::Fail,
    );
    let got = status(&r, &["t"]).await;
    assert!(!got.requests_read);
    assert!(got.complete, "a failed read is not a cut one");
    assert_eq!(got.refs[0].held.state, HeldState::NotKnown);

    // No refs, no read.
    let before = plan.calls(Op::ReviewRequest);
    let got = status(&r, &[]).await;
    assert!(got.requests_read && got.refs.is_empty());
    assert_eq!(plan.calls(Op::ReviewRequest), before);
}

#[tokio::test(start_paused = true)]
async fn a_slow_request_read_is_cut_by_the_time_limit() {
    use leep_testkit::{Fault, Op};
    let (r, plan) = faulty();
    let base = commit(&r, &[], &[("a", "a\n")]).await;
    set(&r, "main", base).await;
    plan.script(
        Op::ReviewRequest,
        plan.calls(Op::ReviewRequest) + 1,
        Fault::Delay(Duration::from_secs(120)),
    );
    let got = status_with(&r, &["main"], true, Duration::from_secs(5)).await;
    assert!(!got.requests_read);
    assert!(!got.complete);
    assert_eq!(got.refs[0].held.state, HeldState::NotChecked);
}

/// A comparison the limit cuts marks its entry, as a ref not reached is;
/// the entries it did not cut are not marked.
#[tokio::test(start_paused = true)]
async fn a_comparison_the_limit_cuts_marks_its_entry() {
    use leep_testkit::{Fault, FaultPlan, FaultyBlobStore, Op};
    let plan = FaultPlan::new(1);
    let r = Repo::new(
        Arc::new(FaultyBlobStore::new(
            Arc::new(MemoryBlobStore::new()),
            plan.clone(),
        )),
        Arc::new(MemoryMetaStore::new()),
    );
    let base = commit(&r, &[], &[("a", "a\n")]).await;
    set(&r, "main", base).await;
    let t = commit(&r, &[base], &[("b", "b\n")]).await;
    set(&r, "t", t).await;
    set(&r, "old", base).await;
    // From here every blob read waits two minutes: only the comparison
    // reads trees.
    plan.rate(&[Op::Get], 1000, Fault::Delay(Duration::from_secs(120)));
    let got = status_with(&r, &["old", "t"], true, Duration::from_secs(5)).await;
    assert!(!got.complete);
    assert_eq!(got.refs[0].held.state, HeldState::Ancestor);
    assert!(!got.refs[0].cut);
    let s = &got.refs[1];
    assert_eq!(s.held.state, HeldState::NotKnown, "{s:?}");
    assert!(s.cut && s.files.is_none(), "{s:?}");
    assert!(s
        .held
        .why
        .as_deref()
        .unwrap()
        .contains("not compared within the time limit"));
    let text = serde_json::to_value(&got.refs[0]).unwrap();
    assert!(text.get("cut").is_none(), "left out when false: {text}");
}

/// A limit, not a wish: for an ancestor only a revert of the tip itself
/// is looked for (as `branch -d` does). A revert of an earlier commit of
/// the branch is not seen, and the branch still reads as an ancestor with
/// no revert. Should that change, change ADR 0153 and docs/CLI.md too.
#[tokio::test]
async fn a_revert_of_an_earlier_commit_of_an_ancestor_is_not_seen() {
    let w = world().await;
    let head = w.r.meta().get_ref("main").await.unwrap().unwrap();
    let x1 = commit(&w.r, &[head], &[("x1", "x1\n")]).await;
    let x2 = commit(&w.r, &[x1], &[("x2", "x2\n")]).await;
    let tip = landed(&w.r, x2).await;
    set(&w.r, "x", tip).await;
    let undo = revert(&w.r, x1, "x1").await;
    assert_ne!(undo, tip);
    let got = one(&w.r, "x").await;
    assert_eq!(got.held.state, HeldState::Ancestor, "{got:?}");
    assert_eq!((got.held.revert, got.held.why), (None, None), "not seen");
}

/// A failed read of the target's recent log is kept for the request: the
/// next ref that needs it is answered from the failure, not read again.
#[tokio::test]
async fn a_failed_recent_log_read_is_not_tried_again() {
    use leep_testkit::{Fault, Op};
    let (r, plan) = faulty();
    let base = commit(&r, &[], &[("a", "a\n")]).await;
    let head = commit(&r, &[base], &[("m", "m\n")]).await;
    set(&r, "main", head).await;
    let mut shared = Shared {
        head,
        recent: None,
        requests: HashMap::new(),
        origins: Default::default(),
    };
    plan.rate(Op::META, 1000, Fault::Fail);
    assert!(r.recent(&mut shared).await.is_err());
    plan.clear();
    let calls =
        |plan: &leep_testkit::FaultPlan| Op::META.iter().map(|o| plan.calls(*o)).sum::<u64>();
    let before = calls(&plan);
    let again = r.recent(&mut shared).await;
    assert!(again.is_err(), "the failure is kept");
    assert_eq!(calls(&plan), before, "and nothing is read again");
}
