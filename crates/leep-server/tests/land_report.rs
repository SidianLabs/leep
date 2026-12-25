//! A land's answer says whether it moved the ref and what it left out
//! (ADR 0135), on the server that batched it and through a forward to the
//! lease holder (ADR 0056), whose answer is relayed as it is.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use leep_core::api::{LandAnswer, LandRequest, LandSkip, LandSkipReason, RebaseResponse};
use leep_core::memory::{MemoryBlobStore, MemoryMetaStore};
use leep_core::{Changeset, ChangesetId, FileChange, FileKind, MetaStore, RepoPath};
use leep_derive::land_coord::{CoordinatorConfig, LandCoordinator};
use leep_derive::Repo;

async fn commit(r: &Repo, parents: &[ChangesetId], path: &str, body: &str) -> ChangesetId {
    let content = r.put_blob(Bytes::from(body.to_string())).await.unwrap();
    let changes = BTreeMap::from([(
        RepoPath::new(path).unwrap(),
        FileChange::Modify {
            content,
            kind: FileKind::Regular,
            size: body.len() as u64,
        },
    )]);
    r.create_changeset(Changeset {
        parents: parents.to_vec(),
        author: "t".into(),
        timestamp: 1_700_000_000,
        message: format!("{path}: {body}"),
        changes,
        extra: BTreeMap::new(),
    })
    .await
    .unwrap()
}

/// One server of a coordinated pair, serving on `listener`.
async fn coordinated(
    listener: tokio::net::TcpListener,
    meta: Arc<dyn MetaStore>,
    repo: Repo,
    holder: &str,
) -> Arc<LandCoordinator> {
    let addr: SocketAddr = listener.local_addr().unwrap();
    let mut cfg = CoordinatorConfig::new(holder, format!("http://{addr}/"));
    cfg.forward_wait = Duration::from_secs(5);
    let coordinator = LandCoordinator::new(meta, cfg);
    coordinator.start();
    let repo = repo.with_land_coordinator(coordinator.clone());
    let policy = leep_server::coord::PeerPolicy {
        prefixes: vec!["http://127.0.0.1:".into()],
        ..Default::default()
    };
    let http = leep_server::coord::Coordination::new(policy, holder.into()).unwrap();
    let app = leep_server::coord::layer(leep_server::router(repo), http);
    tokio::spawn(leep_server::serve(listener, app, std::future::pending()));
    coordinator
}

async fn land(addr: SocketAddr, cs: ChangesetId) -> serde_json::Value {
    let body = serde_json::to_vec(&LandRequest {
        changeset: cs,
        target_ref: "main".into(),
        create: None,
        land_id: None,
        expect: None,
    })
    .unwrap();
    let resp = reqwest::Client::new()
        .post(format!("http://{addr}/v1/land"))
        .header("content-type", "application/json")
        .body(body)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    serde_json::from_slice(&resp.bytes().await.unwrap()).unwrap()
}

/// Main has `a` (changing `f`) and its revert; a pick of `a` made on the
/// base, sent to the follower, is forwarded to the leader, which leaves it
/// out: the relayed answer names it, with `a`, and says the ref stayed. A
/// land the leader batches for itself says it moved.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_forwarded_land_says_what_the_leader_left_out() {
    let origin = std::time::Instant::now();
    let clock = Arc::new(move || origin.elapsed().as_millis() as i64);
    let meta: Arc<dyn MetaStore> = Arc::new(MemoryMetaStore::new().with_lease_clock(clock));
    let blobs = Arc::new(MemoryBlobStore::new());
    let r = Repo::new(blobs.clone(), meta.clone());
    let base = commit(&r, &[], "f", "1\n").await;
    assert!(meta.cas_ref("main", None, Some(base)).await.unwrap());
    let y = commit(&r, &[base], "y", "y\n").await;
    let a = commit(&r, &[y], "f", "A\n").await;
    let undo = commit(&r, &[a], "f", "1\n").await;
    r.land(undo, "main").await.unwrap();
    let RebaseResponse::Rebased { id: c } = r.rebase(a, base).await.unwrap() else {
        panic!("conflicts")
    };
    let head = r.meta().get_ref("main").await.unwrap().unwrap();

    let leader_l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let follower_l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (leader_addr, follower_addr) = (
        leader_l.local_addr().unwrap(),
        follower_l.local_addr().unwrap(),
    );
    let leader = coordinated(leader_l, meta.clone(), r.clone(), "leader").await;
    let follower_repo = Repo::new(blobs, meta.clone());
    let follower = coordinated(follower_l, meta, follower_repo, "follower").await;

    // The leader takes the lease with a land it batches itself.
    let x = commit(&r, &[head], "x", "x\n").await;
    let v = land(leader_addr, x).await;
    assert_eq!(leader.held_epoch("main"), Some(1));
    assert_eq!(v["moved"], true, "{v}");
    assert_eq!(v["skipped"], serde_json::json!([]), "{v}");

    let v = land(follower_addr, c).await;
    assert_eq!(follower.held_epoch("main"), None, "forwarded, not led");
    assert_eq!(v["landed"], x.to_string(), "{v}");
    let answer: LandAnswer = serde_json::from_value(v).unwrap();
    assert_eq!(answer.moved, Some(false));
    assert_eq!(
        answer.skipped,
        Some(vec![LandSkip {
            changeset: c,
            reason: LandSkipReason::OriginalInHistory,
            evidence: Some(a),
        }])
    );
}
