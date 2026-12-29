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

/// What reading every page took.
#[derive(Default)]
struct Pages {
    ids: Vec<ChangesetId>,
    visited: usize,
    pages: usize,
    most_bytes: u64,
    stops: Vec<String>,
}

/// Every page, `limit` entries at a time, until the cursor runs out.
async fn read_pages(
    r: &Repo,
    at: ChangesetId,
    path: &RepoPath,
    s: u32,
    e: u32,
    limit: usize,
) -> Pages {
    let mut out = Pages::default();
    let mut next: Option<String> = None;
    loop {
        let mut query = q(path, s, e);
        query.limit = Some(limit);
        query.cursor = next.as_deref();
        let (resp, stats) = r.line_log_page(at, &query).await.unwrap();
        assert!(resp.entries.len() <= limit);
        out.ids.extend(ids(&resp));
        out.visited += stats.visited;
        out.pages += 1;
        out.most_bytes = out.most_bytes.max(stats.bytes);
        out.stops
            .extend(resp.stops.iter().map(|s| s.reason.clone()));
        match resp.next {
            Some(n) => {
                assert_ne!(Some(&n), next.as_ref(), "a cursor that does not move on");
                next = Some(n);
            }
            None => return out,
        }
    }
}

async fn all_pages(
    r: &Repo,
    at: ChangesetId,
    path: &RepoPath,
    s: u32,
    e: u32,
    limit: usize,
) -> Vec<ChangesetId> {
    read_pages(r, at, path, s, e, limit).await.ids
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

/// A branch that merged main, and whose edit after it the merge back leaves
/// out, holds the file's newest changer, off main's first-parent chain. The
/// range is followed down main all the same: no changeset of the branch,
/// none of which changed the range on main, is an entry.
#[tokio::test]
async fn a_merged_branchs_ancestors_are_not_followed_for_the_chains() {
    let p = rp("a.rs");
    let v = |two: &str| lines(3, |i| if i == 2 { two.into() } else { "c1".into() });
    for on_branch in 1..=20 {
        let r = repo();
        let root = commit(&r, &[], &[("a.rs", Some(&v("c1")))]).await;
        let changed = commit(&r, &[root], &[("a.rs", Some(&v("new")))]).await;
        // A merge above the change, so that the walk goes down the chain.
        let other = commit(&r, &[changed], &[("other", Some("x\n"))]).await;
        let main = commit(&r, &[changed], &[("main", Some("x\n"))]).await;
        let main = commit(&r, &[main, other], &[]).await;
        let mut branch = root;
        for i in 0..on_branch {
            branch = commit(&r, &[branch], &[("branch", Some(&format!("{i}\n")))]).await;
        }
        let update = commit(&r, &[branch, main], &[("a.rs", Some(&v("new")))]).await;
        let edit = commit(&r, &[update], &[("a.rs", Some(&v("edited")))]).await;
        let main = commit(&r, &[main], &[("main", Some("y\n"))]).await;
        let tip = commit(&r, &[main, edit], &[]).await;
        let got = ids(&r.line_log(tip, &q(&p, 2, 2)).await.unwrap());
        assert_eq!(got, vec![changed, root], "{on_branch} on the branch");
    }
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
    let one = read_pages(&r, tip, &p, 1, (n + 1) as u32, 1000).await;
    let got = one.ids.clone();
    let mut sorted = got.clone();
    sorted.sort();
    sorted.dedup();
    assert_eq!(sorted.len(), got.len(), "a changeset listed twice");
    want.sort();
    assert_eq!(sorted, want);
    // Each of the 3n + 1 versions is visited once: doubling at each merge
    // would visit the root 2^n times.
    assert_eq!(one.visited, 3 * n + 1);
    // Paged a few at a time, the same list, and no version visited twice.
    let paged = read_pages(&r, tip, &p, 1, (n + 1) as u32, 7).await;
    assert_eq!(paged.ids, got);
    assert_eq!(paged.visited, 3 * n + 1);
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

/// An entry whose text would pass 10,000 lines or 1 MiB as JSON sends it
/// carries its numbers only: empty lines count by lines, control characters
/// by their six-byte escapes.
#[tokio::test]
async fn an_entry_too_large_to_send_carries_numbers_only() {
    let r = repo();
    let p = rp("a.rs");
    let c1 = commit(&r, &[], &[("a.rs", Some(&"\n".repeat(20_000)))]).await;
    let c2 = commit(&r, &[c1], &[("a.rs", Some(&"x\n".repeat(20_000)))]).await;
    let resp = r.line_log(c2, &q(&p, 1, 20_000)).await.unwrap();
    assert_eq!(ids(&resp), vec![c2, c1]);
    for e in &resp.entries {
        assert!(e.text_omitted);
        let r0 = &e.ranges[0];
        assert!(r0.old.is_empty() && r0.new.is_empty());
        assert_eq!((r0.new_start, r0.new_lines), (1, 20_000));
    }
    assert_eq!(resp.entries[0].ranges[0].old_lines, 20_000);
    assert_eq!(resp.entries[1].ranges[0].old_lines, 0);
    // 2,000 lines of 100 control characters: 1.2 MB as sent.
    let ctl = format!("{}\n", "\u{1}".repeat(100));
    let big = commit(&r, &[], &[("b.rs", Some(&ctl.repeat(2_000)))]).await;
    let resp = r.line_log(big, &q(&rp("b.rs"), 1, 2_000)).await.unwrap();
    assert!(resp.entries[0].text_omitted);
    // Half of that is sent whole.
    let half = commit(&r, &[], &[("c.rs", Some(&ctl.repeat(1_000)))]).await;
    let resp = r.line_log(half, &q(&rp("c.rs"), 1, 1_000)).await.unwrap();
    assert!(!resp.entries[0].text_omitted);
    assert_eq!(resp.entries[0].ranges[0].new.len(), 1_000);
    let json = serde_json::to_string(&resp).unwrap();
    assert!(
        json.len() > 600_000 && json.len() < 700_000,
        "{}",
        json.len()
    );
}

/// Bytes JSON sends for range text, as `sent` counts them.
fn sent_bytes(resp: &LineLogResponse) -> usize {
    resp.entries
        .iter()
        .flat_map(|e| &e.ranges)
        .flat_map(|r| r.old.iter().chain(&r.new))
        .map(|l| serde_json::to_string(l).unwrap().len() + 1)
        .sum()
}

/// A page ends before an entry that would take its range text past 4 MiB
/// as sent; the next page has it.
#[tokio::test]
async fn a_page_ends_before_an_entry_would_pass_the_answer_bound() {
    let r = repo();
    let p = rp("a.rs");
    let version = |k: usize| format!("{}\n", format!("v{k} ").repeat(110)).repeat(1_000);
    let mut tip = commit(&r, &[], &[("a.rs", Some(&version(0)))]).await;
    for k in 1..8 {
        tip = commit(&r, &[tip], &[("a.rs", Some(&version(k)))]).await;
    }
    let mut next: Option<String> = None;
    let (mut listed, mut pages) = (0, 0);
    loop {
        let mut query = q(&p, 1, 1_000);
        query.cursor = next.as_deref();
        let resp = r.line_log(tip, &query).await.unwrap();
        assert!(sent_bytes(&resp) <= 4 << 20, "{}", sent_bytes(&resp));
        assert!(resp.entries.iter().all(|e| !e.text_omitted));
        listed += resp.entries.len();
        pages += 1;
        match resp.next {
            Some(n) => next = Some(n),
            None => break,
        }
    }
    assert_eq!(listed, 8);
    assert!(pages >= 2, "{pages}");
}

/// A merge's parents are read in order and only until one explains the
/// range; past the fourth they are not read at all.
#[tokio::test]
async fn merges_read_parents_in_order_and_cap_them() {
    let r = repo();
    let p = rp("a.rs");
    let v = |two: &str, other: usize| {
        lines(12, |i| match i {
            2 => two.into(),
            i if i == other => format!("o{other}"),
            _ => "c0".into(),
        })
    };
    let c0 = commit(&r, &[], &[("a.rs", Some(&v("c0", 0)))]).await;
    // The first parent changed line 2; the second has it as the merge does;
    // the third is not text, which a read would report.
    let p1 = commit(&r, &[c0], &[("a.rs", Some(&v("p1", 0)))]).await;
    let p2 = commit(&r, &[c0], &[("a.rs", Some(&v("m", 5)))]).await;
    let p3 = commit_bytes(&r, &[c0], &[("a.rs", Some(b"\xff\xfe\n"))]).await;
    let m = commit(&r, &[p1, p2, p3], &[("a.rs", Some(&v("m", 7)))]).await;
    let resp = r.line_log(m, &q(&p, 2, 2)).await.unwrap();
    assert_eq!(ids(&resp), vec![p2, c0]);
    assert!(resp.stops.is_empty(), "{:?}", resp.stops);
    // Six parents, none with the merge's line 2: the fifth and sixth, of
    // 1 MiB each, are neither followed nor read.
    let pad = "p\n".repeat(1 << 19);
    let mut parents = Vec::new();
    for k in 0..6 {
        let mut text = v(&format!("s{k}"), 0);
        if k >= 4 {
            text.push_str(&pad);
        }
        parents.push(commit(&r, &[c0], &[("a.rs", Some(&text))]).await);
    }
    let o = commit(&r, &parents, &[("a.rs", Some(&v("octopus", 0)))]).await;
    let (resp, stats) = r.line_log_page(o, &q(&p, 2, 2)).await.unwrap();
    assert!(stats.bytes < 1 << 10, "{}", stats.bytes);
    let got = ids(&resp);
    assert_eq!(got[0], o);
    for (k, s) in parents.iter().enumerate() {
        assert_eq!(got.contains(s), k < 4, "parent {k}");
    }
    let capped: Vec<_> = resp
        .stops
        .iter()
        .filter(|s| s.reason == super::stops::TOO_MANY_PARENTS)
        .map(|s| s.changeset)
        .collect();
    assert_eq!(capped, parents[4..].to_vec());
}

/// A merge a parent explains reports no stops: not for the parents past
/// the fourth, which are never read, nor for a parent before the explaining
/// one that is not text. Nothing of the range was cut.
#[tokio::test]
async fn an_explained_merge_reports_no_stops() {
    let r = repo();
    let p = rp("a.rs");
    let v = |two: &str| lines(6, |i| if i == 2 { two.into() } else { "c".into() });
    let c0 = commit(&r, &[], &[("a.rs", Some(&v("c0")))]).await;
    // Six parents, the first with the merge's line 2; the others, of 1 MiB
    // each, are not read.
    let pad = "p\n".repeat(1 << 19);
    let mut parents = vec![commit(&r, &[c0], &[("a.rs", Some(&v("m")))]).await];
    for k in 1..6 {
        let text = format!("{}{pad}", v(&format!("s{k}")));
        parents.push(commit(&r, &[c0], &[("a.rs", Some(&text))]).await);
    }
    let m = commit(&r, &parents, &[("a.rs", Some(&v("m")))]).await;
    let got = read_pages(&r, m, &p, 2, 2, 100).await;
    assert_eq!(got.ids, vec![parents[0], c0]);
    assert!(got.stops.is_empty(), "{:?}", got.stops);
    assert!(got.most_bytes < 1 << 10, "{}", got.most_bytes);
    // A first parent that changed the line, a second that is not text, a
    // third that explains it, and three more.
    let mut parents = vec![
        commit(&r, &[c0], &[("a.rs", Some(&v("p1")))]).await,
        commit_bytes(&r, &[c0], &[("a.rs", Some(b"\xff\xfe\n"))]).await,
        commit(&r, &[c0], &[("a.rs", Some(&v("n")))]).await,
    ];
    for k in 3..6 {
        parents.push(commit(&r, &[c0], &[("a.rs", Some(&v(&format!("t{k}"))))]).await);
    }
    let n = commit(&r, &parents, &[("a.rs", Some(&v("n")))]).await;
    let got = read_pages(&r, n, &p, 2, 2, 100).await;
    assert_eq!(got.ids, vec![parents[2], c0]);
    assert!(got.stops.is_empty(), "{:?}", got.stops);
}

/// A merge with stops that a page puts back for the next one, here for the
/// byte bound, reports each stop once over all the pages.
#[tokio::test]
async fn a_merge_put_back_reports_its_stops_once() {
    let r = repo();
    let p = rp("a.rs");
    // 12 MiB versions, each with its own line 1.
    let version = |k: usize| {
        let body = format!("{}\n", "x".repeat(12 * 1024 - 1)).repeat(999);
        format!("first {k}\n{body}")
    };
    // Six parents, none explaining line 1; the third is not text.
    let mut parents = Vec::new();
    for k in 0..6 {
        parents.push(if k == 2 {
            commit_bytes(&r, &[], &[("a.rs", Some(b"\xff\xfe\n"))]).await
        } else {
            commit(&r, &[], &[("a.rs", Some(&version(k)))]).await
        });
    }
    let m = commit(&r, &parents, &[("a.rs", Some(&version(10)))]).await;
    let t1 = commit(&r, &[m], &[("a.rs", Some(&version(11)))]).await;
    let t2 = commit(&r, &[t1], &[("a.rs", Some(&version(12)))]).await;
    let got = read_pages(&r, t2, &p, 1, 1, 1000).await;
    // The tip, t1 and m are 36 MiB; m's parents take the page past 64 MiB,
    // so the next page has m.
    assert!(got.pages >= 2, "{}", got.pages);
    assert_eq!(got.ids[..3], [t2, t1, m]);
    let count = |reason: &str| got.stops.iter().filter(|s| *s == reason).count();
    assert_eq!(count(super::stops::TOO_MANY_PARENTS), 2, "{:?}", got.stops);
    assert_eq!(count(super::stops::NOT_TEXT), 1, "{:?}", got.stops);
    assert_eq!(got.stops.len(), 3, "{:?}", got.stops);
}

/// A version over 1,000,000 lines or 16 MiB is refused when asked for and
/// ends its line with `too_large` below.
#[tokio::test]
async fn a_version_too_large_is_refused_or_stops_its_line() {
    let r = repo();
    let p = rp("a.rs");
    let many = "\n".repeat(1_000_001);
    let wide = "x".repeat((16 << 20) + 1);
    for big in [many, wide] {
        let c1 = commit(&r, &[], &[("a.rs", Some(&big))]).await;
        let err = r.line_log(c1, &q(&p, 1, 1)).await.unwrap_err();
        assert!(matches!(err, Error::Invalid(_)), "{err:?}");
        let c2 = commit(&r, &[c1], &[("a.rs", Some("a\nb\n"))]).await;
        let resp = r.line_log(c2, &q(&p, 1, 2)).await.unwrap();
        assert_eq!(ids(&resp), vec![c2]);
        assert!(resp.entries[0].ranges[0].old.is_empty());
        assert_eq!(resp.entries[0].ranges[0].new, ["a\n", "b\n"]);
        assert_eq!(resp.stops.len(), 1);
        assert_eq!(resp.stops[0].changeset, c1);
        assert_eq!(resp.stops[0].reason, super::stops::TOO_LARGE);
    }
}

/// Past 64 versions open at once, the newest arrival ends with
/// `too_many_lines`: a merge of 4 merges of 4 merges of 4 leaves opens 64
/// leaves, and the first leaf taken opens two versions more.
#[tokio::test]
async fn too_many_open_versions_stop_the_newest() {
    let r = repo();
    let p = rp("a.rs");
    let v = |tag: String| format!("{tag}\nsame\n");
    let c0 = commit(&r, &[], &[("a.rs", Some(&v("c0".into())))]).await;
    let mut n = 0;
    let mut tag = || {
        n += 1;
        format!("n{n}")
    };
    let mut level = Vec::new();
    for _ in 0..64 {
        let root = commit(&r, &[], &[("a.rs", Some(&v(tag())))]).await;
        level.push(commit(&r, &[c0, root], &[("a.rs", Some(&v(tag())))]).await);
    }
    while level.len() > 1 {
        let mut up = Vec::new();
        for four in level.chunks(4) {
            up.push(commit(&r, four, &[("a.rs", Some(&v(tag())))]).await);
        }
        level = up;
    }
    let got = read_pages(&r, level[0], &p, 1, 1, 1000).await;
    assert_eq!(got.stops, [super::stops::TOO_MANY_LINES]);
    // The 85 merges, c0, and every root but the one stopped.
    assert_eq!(got.ids.len(), 85 + 1 + 63);
}

/// Lines come back exactly as stored: the last line without its newline,
/// and CRLF endings whole.
#[tokio::test]
async fn lines_come_back_as_stored() {
    let r = repo();
    let p = rp("a.rs");
    let c1 = commit(&r, &[], &[("a.rs", Some("a\nb\nc"))]).await;
    let c2 = commit(&r, &[c1], &[("a.rs", Some("a\nB\nC"))]).await;
    let resp = r.line_log(c2, &q(&p, 2, 3)).await.unwrap();
    assert_eq!(ids(&resp), vec![c2, c1]);
    let r0 = &resp.entries[0].ranges[0];
    assert_eq!(r0.old, ["b\n", "c"]);
    assert_eq!(r0.new, ["B\n", "C"]);
    assert_eq!(resp.entries[1].ranges[0].new, ["b\n", "c"]);
    let d1 = commit(&r, &[], &[("b.rs", Some("a\r\nb\r\nc\r\n"))]).await;
    let d2 = commit(&r, &[d1], &[("b.rs", Some("a\r\nB\r\nc\r\n"))]).await;
    let resp = r.line_log(d2, &q(&rp("b.rs"), 2, 2)).await.unwrap();
    assert_eq!(ids(&resp), vec![d2, d1]);
    let r0 = &resp.entries[0].ranges[0];
    assert_eq!(r0.old, ["b\r\n"]);
    assert_eq!(r0.new, ["B\r\n"]);
    assert_eq!(resp.entries[1].ranges[0].new, ["b\r\n"]);
}

/// Pages read at most 64 MiB of versions, the asked one included, and go
/// on from there.
#[tokio::test]
async fn pages_stay_within_the_byte_bound() {
    let r = repo();
    let p = rp("a.rs");
    // 12 MiB versions of 1,000 long lines, each changing line 1.
    let version = |k: usize| {
        let body = format!("{}\n", "x".repeat(12 * 1024 - 1)).repeat(999);
        format!("first {k}\n{body}")
    };
    let mut tip = commit(&r, &[], &[("a.rs", Some(&version(0)))]).await;
    let mut want = vec![tip];
    for k in 1..8 {
        tip = commit(&r, &[tip], &[("a.rs", Some(&version(k)))]).await;
        want.push(tip);
    }
    want.reverse();
    let got = read_pages(&r, tip, &p, 1, 1, 1000).await;
    assert_eq!(got.ids, want);
    assert!(got.pages >= 2, "{}", got.pages);
    assert!(got.most_bytes <= 64 << 20, "{}", got.most_bytes);
    assert_eq!(got.visited, 8);
}

/// The peak memory of the costliest request the bounds allow: a file of
/// 1,000,000 lines and 16 MiB, every line different from its four parents'
/// versions, each also 16 MiB, asked for whole. Run with
/// `cargo test --release -p leep-derive line_log_peak -- --ignored --nocapture`
/// on Linux.
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn line_log_peak_memory() {
    fn status(key: &str) -> u64 {
        let s = std::fs::read_to_string("/proc/self/status").unwrap();
        let line = s.lines().find(|l| l.starts_with(key)).unwrap().to_string();
        line.split_whitespace()
            .nth(1)
            .unwrap()
            .parse::<u64>()
            .unwrap()
            * 1024
    }
    let r = repo();
    let p = rp("a.rs");
    // Lines of 15 bytes plus the newline, distinct, mostly control
    // characters: the most lines, distinct ones and escapes the bounds
    // allow.
    let version = |k: u8| {
        let mut out = String::with_capacity(16 << 20);
        for i in 0..1_000_000u32 {
            out.push_str(&format!("{k:02x}{i:07x}\u{1}\u{2}\u{3}\u{4}\u{5}\u{6}\n"));
        }
        out
    };
    let base = commit(&r, &[], &[("a.rs", Some(&version(0)))]).await;
    let mut parents = Vec::new();
    for k in 1..=4 {
        parents.push(commit(&r, &[base], &[("a.rs", Some(&version(k)))]).await);
    }
    let top = commit(&r, &parents, &[("a.rs", Some(&version(9)))]).await;
    // Built and read once, so the stores' own memory is counted before.
    let mut query = q(&p, 1, 1_000_000);
    query.limit = Some(1);
    let _ = r.line_log_page(top, &query).await.unwrap();
    std::fs::write("/proc/self/clear_refs", "5").unwrap();
    let before = status("VmRSS:");
    let started = std::time::Instant::now();
    let (resp, stats) = r.line_log_page(top, &query).await.unwrap();
    let peak = status("VmHWM:");
    eprintln!(
        "peak {} MiB over {} MiB before; {} entries, read {} MiB, {:?}, json {} bytes",
        (peak - before) >> 20,
        before >> 20,
        resp.entries.len(),
        stats.bytes >> 20,
        started.elapsed(),
        serde_json::to_string(&resp).unwrap().len()
    );
}
