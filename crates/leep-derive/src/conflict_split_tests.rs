//! The whole-stack conflict answer leaves out the changes of the members a
//! land leaves out (ADR 0135): its clean side never brings back a change
//! the head reverted, and a path the land cannot split is a conflict
//! between the head's file and the stack's, every difference marked.

use std::collections::BTreeMap;

use leep_core::api::{Conflict, LandResponse, RebaseResponse};
use leep_core::{ChangesetId, FileChange, RepoPath};

use crate::tests::{commit, repo, text};
use crate::{LandConflicts, Repo};

type Clean = BTreeMap<RepoPath, FileChange>;
/// Paths and their contents (`None`: deleted).
type Files<'a> = &'a [(&'a str, Option<&'a str>)];

async fn head(r: &Repo) -> ChangesetId {
    r.meta().get_ref("main").await.unwrap().unwrap()
}

async fn pick(r: &Repo, cs: ChangesetId, onto: ChangesetId) -> ChangesetId {
    match r.rebase(cs, onto).await.unwrap() {
        RebaseResponse::Rebased { id } => id,
        other => panic!("expected a copy: {other:?}"),
    }
}

/// Main: `base` (f, g), `y`, then each of `origins` landed and reverted,
/// then `h` setting g to `H`. Returns `base` and the origins.
async fn main_with(
    r: &Repo,
    base_files: Files<'_>,
    origins: &[(Files<'_>, Files<'_>)],
) -> (ChangesetId, Vec<ChangesetId>) {
    let base = commit(r, &[], base_files, "base").await;
    r.land(base, "main").await.unwrap();
    let y = commit(r, &[base], &[("y", Some("y\n"))], "y").await;
    r.land(y, "main").await.unwrap();
    let mut ids = Vec::new();
    for (i, (change, undo)) in origins.iter().enumerate() {
        let o = commit(r, &[head(r).await], change, &format!("o{i}")).await;
        r.land(o, "main").await.unwrap();
        let u = commit(r, &[o], undo, &format!("revert o{i}")).await;
        r.land(u, "main").await.unwrap();
        ids.push(o);
    }
    let h = commit(r, &[head(r).await], &[("g", Some("H\n"))], "h").await;
    r.land(h, "main").await.unwrap();
    (base, ids)
}

const BASE: &[(&str, Option<&str>)] = &[("f", Some("1\n2\n3\n")), ("g", Some("1\n"))];

/// A member on `under` setting g, which clashes with the head's g.
async fn clash(r: &Repo, under: ChangesetId) -> ChangesetId {
    commit(r, &[under], &[("g", Some("M\n"))], "clash").await
}

async fn conflicts(r: &Repo, tip: ChangesetId) -> (Vec<Conflict>, Clean) {
    match r.land(tip, "main").await.unwrap() {
        LandResponse::Conflicts {
            conflicts, clean, ..
        } => (conflicts, clean),
        other => panic!("expected conflicts: {other:?}"),
    }
}

fn paths(c: &[Conflict]) -> Vec<String> {
    c.iter().map(|c| c.path.to_string()).collect()
}

async fn clean_text(r: &Repo, clean: &Clean, path: &str) -> Option<String> {
    match clean.get(&RepoPath::new(path).unwrap())? {
        FileChange::Modify { content, .. } => {
            let b = r.blobs().get(content).await.unwrap().unwrap();
            Some(String::from_utf8(b.to_vec()).unwrap())
        }
        FileChange::Delete => Some("<deleted>".into()),
    }
}

/// The reproduction: a pick of a change main reverted, left out, under a
/// member that clashes. The clean side must not carry the pick's change.
#[tokio::test]
async fn the_clean_side_leaves_out_a_skipped_members_change() {
    let r = repo();
    let (base, o) = main_with(
        &r,
        BASE,
        &[(&[("f", Some("A\n2\n3\n"))], &[("f", Some("1\n2\n3\n"))])],
    )
    .await;
    let m1 = pick(&r, o[0], base).await;
    let m2 = clash(&r, m1).await;
    let (c, clean) = conflicts(&r, m2).await;
    assert_eq!(paths(&c), ["g"]);
    assert_eq!(clean_text(&r, &clean, "f").await, None, "{clean:?}");
}

/// The resolution of that answer, committed on the head and landed, keeps
/// the revert.
#[tokio::test]
async fn landing_the_resolution_keeps_the_revert() {
    let r = repo();
    let (base, o) = main_with(
        &r,
        BASE,
        &[(&[("f", Some("A\n2\n3\n"))], &[("f", Some("1\n2\n3\n"))])],
    )
    .await;
    let m1 = pick(&r, o[0], base).await;
    let m2 = clash(&r, m1).await;
    let (c, clean) = conflicts(&r, m2).await;
    assert_eq!(paths(&c), ["g"]);
    let h = head(&r).await;
    let mut files: Vec<(String, String)> = Vec::new();
    for p in clean.keys() {
        files.push((
            p.to_string(),
            clean_text(&r, &clean, p.as_str()).await.unwrap(),
        ));
    }
    files.push(("g".into(), "R\n".into()));
    let files: Vec<(&str, Option<&str>)> = files
        .iter()
        .map(|(p, t)| (p.as_str(), Some(t.as_str())))
        .collect();
    let resolved = commit(&r, &[h], &files, "resolved").await;
    r.land(resolved, "main").await.unwrap();
    let now = head(&r).await;
    assert_eq!(
        text(&r, now, "f").await.as_deref(),
        Some("1\n2\n3\n"),
        "the revert stands"
    );
    assert_eq!(text(&r, now, "g").await.as_deref(), Some("R\n"));
}

/// A member that lands edits the lines a left-out member wrote: f cannot
/// be split, and is a conflict between the head's text and the stack's,
/// every difference marked, never clean.
#[tokio::test]
async fn a_path_that_cannot_be_split_is_a_marked_conflict() {
    let r = repo();
    let (base, o) = main_with(
        &r,
        BASE,
        &[(&[("f", Some("A\n2\n3\n"))], &[("f", Some("1\n2\n3\n"))])],
    )
    .await;
    let m1 = pick(&r, o[0], base).await;
    let m2 = commit(&r, &[m1], &[("f", Some("B\n2\n3\n"))], "edits a's line").await;
    let m3 = commit(&r, &[m2], &[("f", Some("B\n2\nZ\n"))], "and another").await;
    let m4 = clash(&r, m3).await;
    let (c, clean) = conflicts(&r, m4).await;
    assert_eq!(paths(&c), ["f", "g"]);
    assert_eq!(clean_text(&r, &clean, "f").await, None);
    assert_eq!(
        c[0].merged_with_markers.as_deref(),
        Some("<<<<<<< ours\n1\n=======\nB\n>>>>>>> theirs\n2\n<<<<<<< ours\n3\n=======\nZ\n>>>>>>> theirs\n")
    );
    assert_eq!(
        text(&r, c[0].theirs.as_ref().map(|_| m3).unwrap(), "f")
            .await
            .as_deref(),
        Some("B\n2\nZ\n")
    );
}

/// Two left-out members on one path: neither change is on the clean side,
/// and the path is no conflict.
#[tokio::test]
async fn two_skipped_members_on_one_path_leave_it_alone() {
    let r = repo();
    let (base, o) = main_with(
        &r,
        BASE,
        &[
            (&[("f", Some("A\n2\n3\n"))], &[("f", Some("1\n2\n3\n"))]),
            (&[("f", Some("1\n2\nC\n"))], &[("f", Some("1\n2\n3\n"))]),
        ],
    )
    .await;
    let m1 = pick(&r, o[0], base).await;
    let m2 = pick(&r, o[1], m1).await;
    let m3 = clash(&r, m2).await;
    let (c, clean) = conflicts(&r, m3).await;
    assert_eq!(paths(&c), ["g"]);
    assert_eq!(clean_text(&r, &clean, "f").await, None, "{clean:?}");
}

/// A member that changes other lines of a file a left-out member changed
/// splits cleanly: the clean side has its own lines only.
#[tokio::test]
async fn a_member_beside_a_skipped_change_keeps_only_its_own_lines() {
    let r = repo();
    let (base, o) = main_with(
        &r,
        BASE,
        &[(&[("f", Some("A\n2\n3\n"))], &[("f", Some("1\n2\n3\n"))])],
    )
    .await;
    let m1 = pick(&r, o[0], base).await;
    let m2 = commit(&r, &[m1], &[("f", Some("A\n2\nZ\n"))], "line 3").await;
    let m3 = clash(&r, m2).await;
    let (c, clean) = conflicts(&r, m3).await;
    assert_eq!(paths(&c), ["g"]);
    assert_eq!(
        clean_text(&r, &clean, "f").await.as_deref(),
        Some("1\n2\nZ\n")
    );
}

/// A left-out member added a file a later member edits: there is nothing
/// to split it from, and the head lacks it (reverted), so it is a conflict
/// without markers (one side has no file).
#[tokio::test]
async fn an_edit_of_a_file_a_skipped_member_added_is_a_conflict() {
    let r = repo();
    let (base, o) = main_with(&r, BASE, &[(&[("n", Some("n\n"))], &[("n", None)])]).await;
    let m1 = pick(&r, o[0], base).await;
    let m2 = commit(&r, &[m1], &[("n", Some("n2\n"))], "edits n").await;
    let m3 = clash(&r, m2).await;
    let (c, clean) = conflicts(&r, m3).await;
    assert_eq!(paths(&c), ["g", "n"]);
    let n = &c[1];
    assert!(n.ours.is_none() && n.theirs.is_some());
    assert_eq!(n.merged_with_markers, None);
    assert_eq!(clean_text(&r, &clean, "n").await, None);
}

/// A left-out member deleted a file a later member writes again: a
/// conflict between the head's file (the revert brought it back) and the
/// stack's, marked.
#[tokio::test]
async fn a_rewrite_of_a_file_a_skipped_member_deleted_is_a_conflict() {
    let r = repo();
    let files: &[(&str, Option<&str>)] = &[
        ("f", Some("1\n2\n3\n")),
        ("g", Some("1\n")),
        ("d", Some("d\n")),
    ];
    let (base, o) = main_with(&r, files, &[(&[("d", None)], &[("d", Some("d\n"))])]).await;
    let m1 = pick(&r, o[0], base).await;
    let m2 = commit(&r, &[m1], &[("d", Some("d2\n"))], "writes d").await;
    let m3 = clash(&r, m2).await;
    let (c, clean) = conflicts(&r, m3).await;
    assert_eq!(paths(&c), ["d", "g"]);
    assert_eq!(
        c[0].merged_with_markers.as_deref(),
        Some("<<<<<<< ours\nd\n=======\nd2\n>>>>>>> theirs\n")
    );
    assert_eq!(clean_text(&r, &clean, "d").await, None);
}

/// A path that cannot be split turns into a directory later in the stack:
/// the files under it are conflicts too, never clean.
#[tokio::test]
async fn a_directory_where_an_unsplit_file_was_is_a_conflict() {
    let r = repo();
    let (base, o) = main_with(&r, BASE, &[(&[("p", Some("p\n"))], &[("p", None)])]).await;
    let m1 = pick(&r, o[0], base).await;
    let m2 = commit(&r, &[m1], &[("p", Some("p2\n"))], "edits p").await;
    let m3 = commit(
        &r,
        &[m2],
        &[("p", None), ("p/z", Some("z\n"))],
        "p becomes a dir",
    )
    .await;
    let m4 = clash(&r, m3).await;
    let (c, clean) = conflicts(&r, m4).await;
    assert_eq!(paths(&c), ["g", "p/z"]);
    assert!(
        clean.keys().all(|p| !p.as_str().starts_with('p')),
        "{clean:?}"
    );
}

/// Under the strict policy the whole stack is judged first, the same way:
/// the answer leaves the skipped change out.
#[tokio::test]
async fn the_strict_answer_leaves_out_a_skipped_members_change() {
    let r = repo().with_land_conflicts(LandConflicts::strict());
    let (base, o) = main_with(
        &r,
        BASE,
        &[(&[("f", Some("A\n2\n3\n"))], &[("f", Some("1\n2\n3\n"))])],
    )
    .await;
    let m1 = pick(&r, o[0], base).await;
    let m2 = clash(&r, m1).await;
    let (c, clean) = conflicts(&r, m2).await;
    assert_eq!(paths(&c), ["g"]);
    assert_eq!(clean_text(&r, &clean, "f").await, None, "{clean:?}");
}

/// A stack that replays member by member lands as before: the rebuilt
/// side is only read for an answer of conflicts.
#[tokio::test]
async fn a_stack_that_replays_cleanly_still_lands() {
    let r = repo();
    let (base, o) = main_with(
        &r,
        BASE,
        &[(&[("f", Some("A\n2\n3\n"))], &[("f", Some("1\n2\n3\n"))])],
    )
    .await;
    let m1 = pick(&r, o[0], base).await;
    let m2 = commit(&r, &[m1], &[("f", Some("A\n2\nZ\n"))], "line 3").await;
    let got = match r.land(m2, "main").await.unwrap() {
        LandResponse::Landed { landed, .. } => landed,
        other => panic!("expected a land: {other:?}"),
    };
    assert_eq!(text(&r, got, "f").await.as_deref(), Some("1\n2\nZ\n"));
}
