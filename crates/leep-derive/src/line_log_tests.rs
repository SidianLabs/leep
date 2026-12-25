//! The history of a range of lines (ADR 0144): which changesets a range
//! reaches, through edits around it, renames and merges, and how pages and
//! cursors bound it.

use std::collections::BTreeMap;
use std::sync::Arc;

use bytes::Bytes;
use leep_core::api::LineLogResponse;
use leep_core::memory::{MemoryBlobStore, MemoryMetaStore};
use leep_core::{Changeset, ChangesetId, Error, FileChange, FileKind, RepoPath};

use super::{hunks, map_span, LineLogQuery, Open, Resume};
use crate::cursor::{self, CursorKind, Fingerprint};
use crate::Repo;

fn rp(s: &str) -> RepoPath {
    RepoPath::new(s).unwrap()
}

fn repo() -> Repo {
    Repo::new(
        Arc::new(MemoryBlobStore::new()),
        Arc::new(MemoryMetaStore::new()),
    )
}

async fn commit_bytes(
    r: &Repo,
    parents: &[ChangesetId],
    files: &[(&str, Option<&[u8]>)],
) -> ChangesetId {
    let mut changes = BTreeMap::new();
    for (p, data) in files {
        let ch = match data {
            Some(d) => FileChange::Modify {
                content: r.blobs().put(Bytes::copy_from_slice(d)).await.unwrap(),
                kind: FileKind::Regular,
                size: d.len() as u64,
            },
            None => FileChange::Delete,
        };
        changes.insert(rp(p), ch);
    }
    r.create_changeset(Changeset {
        parents: parents.to_vec(),
        author: "t".into(),
        timestamp: 1,
        message: format!("{files:?}").chars().take(60).collect(),
        changes,
        extra: BTreeMap::new(),
    })
    .await
    .unwrap()
}

async fn commit(r: &Repo, parents: &[ChangesetId], files: &[(&str, Option<&str>)]) -> ChangesetId {
    let files: Vec<(&str, Option<&[u8]>)> = files
        .iter()
        .map(|(p, t)| (*p, t.map(str::as_bytes)))
        .collect();
    commit_bytes(r, parents, &files).await
}

/// Lines `1..=n`, line `i` reading `{tag(i)} line i`.
fn lines(n: usize, tag: impl Fn(usize) -> String) -> String {
    (1..=n).map(|i| format!("{} line {i}\n", tag(i))).collect()
}

fn q<'a>(path: &'a RepoPath, start: u32, end: u32) -> LineLogQuery<'a> {
    LineLogQuery {
        path,
        start,
        end,
        limit: None,
        cursor: None,
        principal: None,
    }
}

fn ids(resp: &LineLogResponse) -> Vec<ChangesetId> {
    resp.entries.iter().map(|e| e.changeset.id).collect()
}

/// Every page, `limit` entries at a time, until the cursor runs out.
async fn all_pages(
    r: &Repo,
    at: ChangesetId,
    path: &RepoPath,
    s: u32,
    e: u32,
    limit: usize,
) -> Vec<ChangesetId> {
    let mut out = Vec::new();
    let mut next: Option<String> = None;
    loop {
        let mut query = q(path, s, e);
        query.limit = Some(limit);
        query.cursor = next.as_deref();
        let resp = r.line_log(at, &query).await.unwrap();
        assert!(resp.entries.len() <= limit);
        out.extend(ids(&resp));
        match resp.next {
            Some(n) => {
                assert_ne!(Some(&n), next.as_ref(), "a cursor that does not move on");
                next = Some(n);
            }
            None => return out,
        }
    }
}

#[test]
fn a_span_maps_through_inserts_deletes_and_replacements() {
    use similar::DiffTag::*;
    // Old 0..10; new: 0..3 kept, 2 inserted, 3..5 replaced by 1, 5..10 kept.
    let ops = vec![
        (Equal, 0..3, 0..3),
        (Insert, 3..3, 3..5),
        (Replace, 3..5, 5..6),
        (Equal, 5..10, 6..11),
    ];
    assert_eq!(map_span(&ops, 0, 3), (false, Some((0, 3))));
    assert_eq!(map_span(&ops, 6, 11), (false, Some((5, 10))));
    assert_eq!(map_span(&ops, 3, 5), (true, None));
    assert_eq!(map_span(&ops, 2, 4), (true, Some((2, 3))));
    assert_eq!(map_span(&ops, 5, 6), (true, Some((3, 5))));
    assert_eq!(map_span(&ops, 4, 7), (true, Some((3, 6))));
    // Lines deleted inside a span change it; next to it they do not.
    let ops = vec![
        (Equal, 0..4, 0..4),
        (Delete, 4..6, 4..4),
        (Equal, 6..9, 4..7),
    ];
    assert_eq!(map_span(&ops, 2, 6), (true, Some((2, 8))));
    assert_eq!(map_span(&ops, 4, 7), (false, Some((6, 9))));
    assert_eq!(map_span(&ops, 0, 4), (false, Some((0, 4))));
}

/// A deletion next to an insertion is one replaced block, whichever comes
/// first, so a range in the inserted lines comes from the deleted ones.
#[test]
fn adjacent_changes_are_one_block() {
    use similar::DiffTag::*;
    let ops = vec![
        (Insert, 0..0, 0..11),
        (Delete, 0..3, 11..11),
        (Equal, 3..5, 11..13),
    ];
    let h = hunks(&ops);
    assert_eq!(h, vec![(Replace, 0..3, 0..11), (Equal, 3..5, 11..13)]);
    assert_eq!(map_span(&h, 9, 11), (true, Some((0, 3))));
    let ops = vec![
        (Delete, 0..2, 0..0),
        (Insert, 2..2, 0..4),
        (Equal, 2..3, 4..5),
        (Delete, 3..4, 5..5),
    ];
    assert_eq!(
        hunks(&ops),
        vec![
            (Replace, 0..2, 0..4),
            (Equal, 2..3, 4..5),
            (Delete, 3..4, 5..5)
        ]
    );
}

/// Edits around the range move it and are not entries; edits in it are,
/// with the range's text before and after.
#[tokio::test]
async fn a_range_follows_edits_around_it() {
    let r = repo();
    let p = rp("a.rs");
    let v1 = lines(10, |_| "c1".into());
    let c1 = commit(&r, &[], &[("a.rs", Some(&v1))]).await;
    let v2 = lines(10, |i| if i == 3 { "c2" } else { "c1" }.into());
    let c2 = commit(&r, &[c1], &[("a.rs", Some(&v2))]).await;
    let v3 = lines(10, |i| match i {
        3 => "c2".into(),
        8 => "c3".into(),
        _ => "c1".into(),
    });
    let c3 = commit(&r, &[c2], &[("a.rs", Some(&v3))]).await;
    let v4 = format!("new top\nnew top 2\n{v3}");
    let c4 = commit(&r, &[c3], &[("a.rs", Some(&v4))]).await;

    let resp = r.line_log(c4, &q(&p, 5, 5)).await.unwrap();
    assert_eq!(ids(&resp), vec![c2, c1]);
    assert!(resp.next.is_none() && resp.stops.is_empty());
    let r2 = &resp.entries[0].ranges;
    assert_eq!(r2.len(), 1);
    assert_eq!((r2[0].old_start, r2[0].new_start), (3, 3));
    assert_eq!(r2[0].old, vec!["c1 line 3\n"]);
    assert_eq!(r2[0].new, vec!["c2 line 3\n"]);
    let r1 = &resp.entries[1].ranges[0];
    assert_eq!((r1.old_start, r1.new_start), (0, 3));
    assert!(r1.old.is_empty());
    assert_eq!(r1.new, vec!["c1 line 3\n"]);
    assert!(resp.entries[1].created && !resp.entries[0].created);

    let resp = r.line_log(c4, &q(&p, 10, 10)).await.unwrap();
    assert_eq!(ids(&resp), vec![c3, c1]);
    // The lines added on top are an entry of their own range only.
    let resp = r.line_log(c4, &q(&p, 1, 3)).await.unwrap();
    assert_eq!(ids(&resp), vec![c4, c1]);
    let top = &resp.entries[0].ranges[0];
    assert_eq!(top.old, vec!["c1 line 1\n"]);
    assert_eq!(top.new.len(), 3);
}

/// A rename is followed; the entry that renames names the old path.
#[tokio::test]
async fn a_range_follows_a_rename() {
    let r = repo();
    let v1 = lines(12, |_| "c1".into());
    let c0 = commit(&r, &[], &[("other", Some("x\n"))]).await;
    let c1 = commit(&r, &[c0], &[("src/old.rs", Some(&v1))]).await;
    let v2 = lines(12, |i| if i == 2 { "c2" } else { "c1" }.into());
    let c2 = commit(
        &r,
        &[c1],
        &[("src/old.rs", None), ("src/new.rs", Some(&v2))],
    )
    .await;
    let v3 = lines(12, |i| match i {
        2 => "c2".into(),
        9 => "c3".into(),
        _ => "c1".into(),
    });
    let c3 = commit(&r, &[c2], &[("src/new.rs", Some(&v3))]).await;
    let p = rp("src/new.rs");
    let resp = r.line_log(c3, &q(&p, 2, 2)).await.unwrap();
    assert_eq!(ids(&resp), vec![c2, c1]);
    assert_eq!(resp.entries[0].path, p);
    assert_eq!(resp.entries[0].from, Some(rp("src/old.rs")));
    assert_eq!(resp.entries[1].path, rp("src/old.rs"));
    let resp = r.line_log(c3, &q(&p, 9, 9)).await.unwrap();
    assert_eq!(ids(&resp), vec![c3, c1]);
}

/// A merge that takes the range from one parent is not an entry and is
/// followed into that parent only; a merge that changes the range itself is.
#[tokio::test]
async fn merges_follow_the_parent_that_explains_the_range() {
    let r = repo();
    let p = rp("a.rs");
    let v = |two: &str, five: &str, eight: &str| {
        lines(10, |i| match i {
            2 => two.into(),
            5 => five.into(),
            8 => eight.into(),
            _ => "c1".into(),
        })
    };
    let c1 = commit(&r, &[], &[("a.rs", Some(&v("c1", "c1", "c1")))]).await;
    let a = commit(&r, &[c1], &[("a.rs", Some(&v("a", "c1", "c1")))]).await;
    let b = commit(&r, &[c1], &[("a.rs", Some(&v("c1", "c1", "b")))]).await;
    let m = commit(&r, &[a, b], &[("a.rs", Some(&v("a", "c1", "b")))]).await;
    assert_eq!(
        ids(&r.line_log(m, &q(&p, 2, 2)).await.unwrap()),
        vec![a, c1]
    );
    assert_eq!(
        ids(&r.line_log(m, &q(&p, 8, 8)).await.unwrap()),
        vec![b, c1]
    );
    assert_eq!(ids(&r.line_log(m, &q(&p, 5, 5)).await.unwrap()), vec![c1]);
    // An evil merge: line 5 is the merge's own.
    let e = commit(&r, &[a, b], &[("a.rs", Some(&v("a", "m", "b")))]).await;
    let resp = r.line_log(e, &q(&p, 5, 5)).await.unwrap();
    assert_eq!(ids(&resp), vec![e, c1]);
    assert_eq!(resp.entries[0].ranges[0].old, vec!["c1 line 5\n"]);
}

/// A range both sides of a merge changed is an entry at the merge, then at
/// each side, and the fork below them once.
#[tokio::test]
async fn a_diamond_reaches_its_fork_once() {
    let r = repo();
    let p = rp("a.rs");
    let v = |two: &str, eight: &str| {
        lines(10, |i| match i {
            2 => two.into(),
            8 => eight.into(),
            _ => "c1".into(),
        })
    };
    let c1 = commit(&r, &[], &[("a.rs", Some(&v("c1", "c1")))]).await;
    let a = commit(&r, &[c1], &[("a.rs", Some(&v("a", "c1")))]).await;
    let b = commit(&r, &[c1], &[("a.rs", Some(&v("c1", "b")))]).await;
    let m = commit(&r, &[a, b], &[("a.rs", Some(&v("a", "b")))]).await;
    let resp = r.line_log(m, &q(&p, 1, 10)).await.unwrap();
    let got = ids(&resp);
    assert_eq!(got.len(), 4, "{got:?}");
    assert_eq!(got[0], m);
    assert_eq!(got[3], c1);
    assert!(got.contains(&a) && got.contains(&b));
    // The merge's entry is against its first parent: line 8 came from b.
    let mr = &resp.entries[0].ranges;
    assert_eq!(mr.len(), 1);
    assert!(mr[0].old.contains(&"c1 line 8\n".to_string()));
    assert!(mr[0].new.contains(&"b line 8\n".to_string()));
}

/// Many merges in a row, each of a branch that changed the range: every
/// changeset is one entry, and the walk does not double at each merge.
#[tokio::test]
async fn a_chain_of_merges_does_not_double_the_work() {
    let r = repo();
    let p = rp("a.rs");
    let n = 40usize;
    let mut text: Vec<String> = (1..=n + 1).map(|i| format!("base line {i}\n")).collect();
    let c1 = commit(&r, &[], &[("a.rs", Some(&text.concat()))]).await;
    let mut tip = c1;
    let mut want = vec![c1];
    for k in 0..n {
        let mut side = text.clone();
        side[k] = format!("side {k}\n");
        let s = commit(&r, &[tip], &[("a.rs", Some(&side.concat()))]).await;
        let mut main = text.clone();
        main[k + 1] = format!("main {k}\n");
        let m1 = commit(&r, &[tip], &[("a.rs", Some(&main.concat()))]).await;
        text[k] = side[k].clone();
        text[k + 1] = main[k + 1].clone();
        tip = commit(&r, &[m1, s], &[("a.rs", Some(&text.concat()))]).await;
        want.extend([s, m1, tip]);
    }
    let started = std::time::Instant::now();
    let got = all_pages(&r, tip, &p, 1, (n + 1) as u32, 1000).await;
    assert!(started.elapsed() < std::time::Duration::from_secs(20));
    let mut sorted = got.clone();
    sorted.sort();
    sorted.dedup();
    assert_eq!(sorted.len(), got.len(), "a changeset listed twice");
    want.sort();
    assert_eq!(sorted, want);
    // Paged a few at a time, the same list.
    assert_eq!(all_pages(&r, tip, &p, 1, (n + 1) as u32, 7).await, got);
}

/// Pages of one entry each list the same changesets as one page.
#[tokio::test]
async fn pages_resume_where_they_ended() {
    let r = repo();
    let p = rp("a.rs");
    let mut tip = commit(&r, &[], &[("a.rs", Some(&lines(6, |_| "c0".into())))]).await;
    for k in 1..12usize {
        let line = k % 6 + 1;
        let text = lines(6, |i| {
            if i == line {
                format!("c{k}")
            } else {
                "c0".into()
            }
        });
        tip = commit(&r, &[tip], &[("a.rs", Some(&text))]).await;
    }
    let one = all_pages(&r, tip, &p, 2, 4, 1000).await;
    assert_eq!(all_pages(&r, tip, &p, 2, 4, 1).await, one);
    assert!(one.len() > 3);
}

/// A cursor is checked like a request: one for another query, made up, or
/// naming a version outside the file's history is a 400.
#[tokio::test]
async fn bad_cursors_are_refused() {
    let r = repo();
    let p = rp("a.rs");
    let c1 = commit(&r, &[], &[("a.rs", Some(&lines(5, |_| "c1".into())))]).await;
    let c2 = commit(
        &r,
        &[c1],
        &[(
            "a.rs",
            Some(&lines(5, |i| if i == 1 { "x".into() } else { "c1".into() })),
        )],
    )
    .await;
    let c3 = commit(
        &r,
        &[c2],
        &[(
            "a.rs",
            Some(&lines(5, |i| if i == 1 { "y".into() } else { "c1".into() })),
        )],
    )
    .await;
    let other = commit(&r, &[], &[("b.rs", Some("b\n"))]).await;
    let mut query = q(&p, 1, 1);
    query.limit = Some(1);
    let first = r.line_log(c3, &query).await.unwrap();
    let next = first.next.expect("a second page");
    let refused = |res: leep_core::Result<LineLogResponse>| {
        assert!(
            matches!(res, Err(Error::Invalid(ref m)) if m.contains("cursor")),
            "{res:?}"
        );
    };
    query.cursor = Some("not a cursor");
    refused(r.line_log(c3, &query).await);
    // Another range, path or changeset.
    let mut other_q = q(&p, 1, 2);
    other_q.cursor = Some(&next);
    refused(r.line_log(c3, &other_q).await);
    let mut at_c2 = q(&p, 1, 1);
    at_c2.cursor = Some(&next);
    refused(r.line_log(c2, &at_c2).await);
    // Made up with the right binding.
    let fp = Fingerprint::of(
        CursorKind::LineLog,
        &super::Bound {
            id: c3,
            path: "a.rs",
            start: 1,
            end: 1,
        },
    );
    let forged = |paths: Vec<&str>, open: Vec<Open>| {
        cursor::encode(
            CursorKind::LineLog,
            fp,
            &Resume {
                paths: paths.into_iter().map(String::from).collect(),
                open,
            },
        )
        .unwrap()
    };
    let cases = [
        forged(
            vec!["b.rs"],
            vec![Open {
                cs: other,
                path: 0,
                spans: vec![(0, 1)],
            }],
        ),
        forged(
            vec!["a.rs"],
            vec![Open {
                cs: other,
                path: 0,
                spans: vec![(0, 1)],
            }],
        ),
        forged(
            vec!["a.rs"],
            vec![Open {
                cs: c1,
                path: 1,
                spans: vec![(0, 1)],
            }],
        ),
        forged(
            vec!["a.rs"],
            vec![Open {
                cs: c1,
                path: 0,
                spans: vec![],
            }],
        ),
        forged(
            vec!["a.rs"],
            vec![Open {
                cs: c1,
                path: 0,
                spans: vec![(2, 2)],
            }],
        ),
        forged(
            vec!["a.rs"],
            vec![Open {
                cs: c1,
                path: 0,
                spans: vec![(0, 3), (2, 4)],
            }],
        ),
        forged(
            vec!["a.rs"],
            vec![Open {
                cs: c1,
                path: 0,
                spans: vec![(0, 99)],
            }],
        ),
        forged(
            vec!["a.rs"],
            vec![
                Open {
                    cs: c1,
                    path: 0,
                    spans: vec![(0, 1)],
                },
                Open {
                    cs: c1,
                    path: 0,
                    spans: vec![(2, 3)],
                },
            ],
        ),
        forged(vec!["a.rs"], vec![]),
        forged(
            vec!["../x"],
            vec![Open {
                cs: c1,
                path: 0,
                spans: vec![(0, 1)],
            }],
        ),
    ];
    for c in &cases {
        let mut bad = q(&p, 1, 1);
        bad.cursor = Some(c);
        refused(r.line_log(c3, &bad).await);
    }
    // The real one still works.
    query.cursor = Some(&next);
    let second = r.line_log(c3, &query).await.unwrap();
    assert_eq!(ids(&second), vec![c2]);
}

#[tokio::test]
async fn bad_requests_are_refused() {
    let r = repo();
    let p = rp("a.rs");
    let c1 = commit_bytes(
        &r,
        &[],
        &[
            ("a.rs", Some(b"one\ntwo\n")),
            ("bin", Some(&[0xff, 0xfe, b'\n'])),
        ],
    )
    .await;
    for (s, e) in [(0, 1), (2, 1), (1, 3)] {
        assert!(matches!(
            r.line_log(c1, &q(&p, s, e)).await,
            Err(Error::Invalid(_))
        ));
    }
    let mut zero = q(&p, 1, 1);
    zero.limit = Some(0);
    assert!(matches!(
        r.line_log(c1, &zero).await,
        Err(Error::Invalid(_))
    ));
    let missing = rp("missing");
    assert!(matches!(
        r.line_log(c1, &q(&missing, 1, 1)).await,
        Err(Error::NotFound(_))
    ));
    let bin = rp("bin");
    assert!(matches!(
        r.line_log(c1, &q(&bin, 1, 1)).await,
        Err(Error::Invalid(_))
    ));
    assert_eq!(ids(&r.line_log(c1, &q(&p, 2, 2)).await.unwrap()), vec![c1]);
}

/// An older version that is not text ends the line there with a stop.
#[tokio::test]
async fn a_version_that_is_not_text_stops_its_line() {
    let r = repo();
    let p = rp("a.rs");
    let c1 = commit_bytes(&r, &[], &[("a.rs", Some(b"\xff\xfe\nb\n"))]).await;
    let c2 = commit(&r, &[c1], &[("a.rs", Some("a\nb\n"))]).await;
    let resp = r.line_log(c2, &q(&p, 1, 2)).await.unwrap();
    assert_eq!(ids(&resp), vec![c2]);
    assert!(resp.entries[0].ranges[0].old.is_empty());
    assert!(!resp.entries[0].created);
    assert_eq!(resp.stops.len(), 1);
    assert_eq!(resp.stops[0].changeset, c1);
    assert_eq!(resp.stops[0].reason, super::stops::NOT_TEXT);
}
