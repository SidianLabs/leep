//! Open review refs that change the same files (ADR 0140), over HTTP: a
//! land on a review ref carries `review_ref` notices once the other ref is
//! known, `Leep-Notices: off` leaves them out, and
//! `GET /v1/refs/{name}/overlaps` answers from the same comparison.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::time::Duration;

use bytes::Bytes;
use leep_core::api::{
    LandAnswer, LandRequest, ReviewOverlapsResponse, ReviewRefsResponse, REVIEW_REF_NOTICE,
};
use leep_core::memory::{MemoryBlobStore, MemoryMetaStore};
use leep_core::{Changeset, ChangesetId, FileChange, FileKind, RepoPath};
use leep_derive::Repo;
use std::sync::Arc;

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

async fn serve(repo: Repo) -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = leep_server::router(repo);
    tokio::spawn(leep_server::serve(listener, app, std::future::pending()));
    addr
}

async fn land(addr: SocketAddr, cs: ChangesetId, target: &str, off: bool) -> LandAnswer {
    let body = serde_json::to_vec(&LandRequest {
        changeset: cs,
        target_ref: target.into(),
        create: None,
        land_id: None,
    })
    .unwrap();
    let mut req = reqwest::Client::new()
        .post(format!("http://{addr}/v1/land"))
        .header("content-type", "application/json");
    if off {
        req = req.header(leep_core::api::NOTICES_HEADER, "off");
    }
    let resp = req.body(body).send().await.unwrap();
    assert_eq!(resp.status(), 200);
    serde_json::from_slice(&resp.bytes().await.unwrap()).unwrap()
}

async fn overlaps(addr: SocketAddr, name: &str) -> (u16, Option<ReviewOverlapsResponse>) {
    let resp = reqwest::get(format!("http://{addr}/v1/refs/{name}/overlaps"))
        .await
        .unwrap();
    let status = resp.status().as_u16();
    let body = resp.bytes().await.unwrap();
    (status, serde_json::from_slice(&body).ok())
}

/// Ask until the background has worked out every other ref.
async fn settled(addr: SocketAddr, name: &str) -> ReviewOverlapsResponse {
    for _ in 0..500 {
        let (_, got) = overlaps(addr, name).await;
        let got = got.unwrap();
        if !got.pending {
            return got;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("still pending");
}

#[tokio::test]
async fn lands_on_review_refs_hear_of_each_other() {
    // A budget no runner misses: the 50 ms one is tested in leep-derive.
    let repo = Repo::new(
        Arc::new(MemoryBlobStore::new()),
        Arc::new(MemoryMetaStore::new()),
    )
    .with_review_overlap_budget(Duration::from_secs(30));
    let base = commit(&repo, &[], "a", "0\n").await;
    let addr = serve(repo.clone()).await;
    land(addr, base, "main", false).await;
    let one = commit(&repo, &[base], "a", "1\n").await;
    let first = land(addr, one, "review/one", false).await;
    assert!(first.notices.is_empty());
    let two = commit(&repo, &[base], "a", "2\n").await;
    let answer = land(addr, two, "review/two", false).await;
    // `review/one` was worked out by its own land, so this land names it.
    let listed = settled(addr, "review/two").await;
    assert_eq!(listed.head, Some(two));
    assert_eq!(listed.notices.len(), 1, "{listed:?}");
    let n = &listed.notices[0];
    assert_eq!(n.level, REVIEW_REF_NOTICE);
    assert_eq!(n.untrusted.title, "review/one");
    assert_eq!(n.untrusted.paths, vec!["a".to_string()]);
    let told_at_land = answer.notices.iter().any(|n| n.level == REVIEW_REF_NOTICE);
    // The same overlap is told once, and a land with notices off tells
    // nothing.
    let three = commit(&repo, &[two], "a", "3\n").await;
    let quiet = land(addr, three, "review/two", true).await;
    assert!(quiet.notices.is_empty());
    let four = commit(&repo, &[three], "a", "4\n").await;
    let later = land(addr, four, "review/two", false).await;
    let told_later = later.notices.iter().any(|n| n.level == REVIEW_REF_NOTICE);
    assert!(told_at_land, "{answer:?}");
    assert!(!told_later, "{later:?}");
    // Main and refs outside review/ hear nothing; a missing ref is 404.
    let m = commit(&repo, &[base], "a", "m\n").await;
    assert!(land(addr, m, "main", false).await.notices.is_empty());
    let (status, _) = overlaps(addr, "review/none").await;
    assert_eq!(status, 404);
    let (status, main) = overlaps(addr, "main").await;
    assert_eq!(status, 200);
    assert!(main.unwrap().notices.is_empty());
}

/// `GET /v1/review-refs?path=p` names the open review refs that change
/// `p`, once the background has worked them out; a bad path is 400.
#[tokio::test]
async fn a_path_names_the_review_refs_that_change_it() {
    let repo = Repo::new(
        Arc::new(MemoryBlobStore::new()),
        Arc::new(MemoryMetaStore::new()),
    );
    let base = commit(&repo, &[], "d/a", "0\n").await;
    let addr = serve(repo.clone()).await;
    land(addr, base, "main", false).await;
    let one = commit(&repo, &[base], "d/a", "1\n").await;
    land(addr, one, "review/one", false).await;
    let other = commit(&repo, &[base], "e", "1\n").await;
    land(addr, other, "review/other", false).await;
    let ask = |q: &'static str| async move {
        let resp = reqwest::get(format!("http://{addr}/v1/review-refs?{q}"))
            .await
            .unwrap();
        let status = resp.status().as_u16();
        (status, resp.bytes().await.unwrap())
    };
    let mut got = None;
    for _ in 0..500 {
        let (status, body) = ask("path=d").await;
        assert_eq!(status, 200);
        let r: ReviewRefsResponse = serde_json::from_slice(&body).unwrap();
        if !r.pending && !r.refs.is_empty() {
            got = Some(r);
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let got = got.expect("still pending");
    assert_eq!(got.refs.len(), 1, "{got:?}");
    assert_eq!(got.refs[0].name, "review/one");
    assert_eq!(got.refs[0].head, one);
    assert_eq!(got.refs[0].paths, vec!["d/a".to_string()]);
    for bad in ["", "path=", "path=a/../b"] {
        assert_eq!(ask(bad).await.0, 400, "{bad}");
    }
}
