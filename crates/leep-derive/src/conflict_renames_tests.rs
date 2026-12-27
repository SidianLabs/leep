//! Conflicts name where a deleted file went (ADR 0147).

use std::time::Duration;

use leep_core::api::{Conflict, LandResponse, MergeResponse, RebaseResponse};
use leep_core::rename::RenameOptions;
use leep_core::ChangesetId;

use crate::conflict_renames::{Merged, Side};
use crate::tests::{commit, merge_req, repo, rp};
use crate::Repo;

const TEXT: &str = "one\ntwo\nthree\nfour\nfive\nsix\nseven\neight\n";

fn edited() -> String {
    format!("{TEXT}nine\n")
}

async fn merge_conflicts(r: &Repo, ours: ChangesetId, theirs: ChangesetId) -> Vec<Conflict> {
    match r.merge(merge_req(ours, theirs)).await.unwrap() {
        MergeResponse::Conflicts { conflicts, .. } => conflicts,
        MergeResponse::Merged { .. } => panic!("expected conflicts"),
    }
}

fn only<'a>(conflicts: &'a [Conflict], path: &str) -> &'a Conflict {
    conflicts
        .iter()
        .find(|c| c.path.as_str() == path)
        .unwrap_or_else(|| panic!("no conflict at {path}: {conflicts:?}"))
}

/// The trial's case: ours moved `a`, theirs edited it. The conflict names
/// the new path on ours' side.
#[tokio::test]
async fn a_merge_names_where_our_side_moved_the_file() {
    let r = repo();
    let base = commit(&r, &[], &[("d/a.txt", Some(TEXT))], "base").await;
    let ours = commit(
        &r,
        &[base],
        &[("d/a.txt", None), ("d/b.txt", Some(TEXT))],
        "move",
    )
    .await;
    let theirs = commit(&r, &[base], &[("d/a.txt", Some(&edited()))], "edit").await;
    let conflicts = merge_conflicts(&r, ours, theirs).await;
    let c = only(&conflicts, "d/a.txt");
    assert!(c.ours.is_none() && c.theirs.is_some());
    let named = c.renamed.as_ref().expect("named");
    assert_eq!(named.to.as_str(), "d/b.txt");
    assert!(named.exact);
    assert_eq!((named.similarity, named.also), (100, 0));
    assert!(!c.rename_unsearched);

    // The other way round: theirs moved it, ours edited it.
    let conflicts = merge_conflicts(&r, theirs, ours).await;
    let c = only(&conflicts, "d/a.txt");
    assert!(c.ours.is_some() && c.theirs.is_none());
    assert_eq!(c.renamed.as_ref().unwrap().to.as_str(), "d/b.txt");
}

/// A move with an edit is named with its similarity; a delete with no
/// match, or a rewrite below the threshold, names nothing and says the
/// search finished.
#[tokio::test]
async fn similar_moves_are_named_and_plain_deletes_are_not() {
    let r = repo();
    let base = commit(
        &r,
        &[],
        &[
            ("a.txt", Some(TEXT)),
            ("gone.txt", Some(TEXT)),
            ("w.txt", Some(TEXT)),
        ],
        "base",
    )
    .await;
    let ours = commit(
        &r,
        &[base],
        &[
            ("a.txt", None),
            ("b.txt", Some(&TEXT.replace("two", "TWO"))),
            ("gone.txt", None),
            ("w.txt", None),
            ("x.txt", Some("nothing\nalike\n")),
        ],
        "ours",
    )
    .await;
    let theirs = commit(
        &r,
        &[base],
        &[
            ("a.txt", Some(&edited())),
            ("gone.txt", Some(&edited())),
            ("w.txt", Some(&edited())),
        ],
        "theirs",
    )
    .await;
    let conflicts = merge_conflicts(&r, ours, theirs).await;
    let named = only(&conflicts, "a.txt").renamed.as_ref().expect("named");
    assert_eq!(named.to.as_str(), "b.txt");
    assert!(!named.exact);
    assert!((50..100).contains(&named.similarity), "{named:?}");
    for p in ["gone.txt", "w.txt"] {
        let c = only(&conflicts, p);
        assert!(c.renamed.is_none() && !c.rename_unsearched, "{c:?}");
    }
}

/// A file copied before the delete has two targets of the same content:
/// the first in path order is named, and the count says one more matches.
#[tokio::test]
async fn a_copy_beside_the_move_is_counted() {
    let r = repo();
    let base = commit(&r, &[], &[("a.txt", Some(TEXT))], "base").await;
    let ours = commit(
        &r,
        &[base],
        &[
            ("a.txt", None),
            ("c.txt", Some(TEXT)),
            ("b.txt", Some(TEXT)),
        ],
        "copy and move",
    )
    .await;
    let theirs = commit(&r, &[base], &[("a.txt", Some(&edited()))], "edit").await;
    let conflicts = merge_conflicts(&r, ours, theirs).await;
    let named = only(&conflicts, "a.txt").renamed.clone().unwrap();
    assert_eq!((named.to.as_str(), named.also), ("b.txt", 1));

    // A copy the caller may not read is not counted.
    let who = "renames-test-no-copy";
    crate::reads::refuse_in_tests(who, "c.txt");
    let conflicts = match r
        .merge_by(merge_req(ours, theirs), Some(who))
        .await
        .unwrap()
    {
        MergeResponse::Conflicts { conflicts, .. } => conflicts,
        MergeResponse::Merged { .. } => panic!("expected conflicts"),
    };
    let named = only(&conflicts, "a.txt").renamed.clone().unwrap();
    assert_eq!((named.to.as_str(), named.also), ("b.txt", 0));
}

/// A folder moved on one side and every file in it edited on the other:
/// each conflict names its own file, from one search.
#[tokio::test]
async fn a_moved_folder_names_every_file() {
    let r = repo();
    let n = 40;
    let names: Vec<String> = (0..n).map(|i| format!("{i:02}.txt")).collect();
    let texts: Vec<String> = (0..n).map(|i| format!("{TEXT}file {i}\n")).collect();
    let files =
        |dir: &str, body: &dyn Fn(usize) -> Option<String>| -> Vec<(String, Option<String>)> {
            (0..n)
                .map(|i| (format!("{dir}/{}", names[i]), body(i)))
                .collect()
        };
    let as_refs = |v: &[(String, Option<String>)]| -> Vec<(String, Option<String>)> { v.to_vec() };
    let base_files = files("old", &|i| Some(texts[i].clone()));
    let mut moved = files("old", &|_| None);
    moved.extend(files("new", &|i| Some(texts[i].clone())));
    let edits = files("old", &|i| Some(format!("{}edited\n", texts[i])));
    let mut ids = Vec::new();
    for (parents, set, msg) in [
        (vec![], as_refs(&base_files), "base"),
        (vec![0], as_refs(&moved), "move the folder"),
        (vec![0], as_refs(&edits), "edit every file"),
    ] {
        let parents: Vec<ChangesetId> = parents.iter().map(|&i: &usize| ids[i]).collect();
        let set: Vec<(&str, Option<&str>)> = set
            .iter()
            .map(|(p, t)| (p.as_str(), t.as_deref()))
            .collect();
        ids.push(commit(&r, &parents, &set, msg).await);
    }
    let (ours, theirs) = (ids[1], ids[2]);
    let conflicts = merge_conflicts(&r, ours, theirs).await;
    assert_eq!(conflicts.len(), n);
    for (i, name) in names.iter().enumerate() {
        let c = only(&conflicts, &format!("old/{name}"));
        assert_eq!(
            c.renamed.as_ref().map(|x| x.to.to_string()),
            Some(format!("new/{name}")),
            "{i}"
        );
    }
}

/// The name is what `GET /v1/diff?renames` shows for the deleting side's
/// diff from the merge base.
#[tokio::test]
async fn the_name_is_the_diffs_rename() {
    let r = repo();
    let base = commit(
        &r,
        &[],
        &[
            ("a.txt", Some(TEXT)),
            ("k.txt", Some(&TEXT.replace("one", "uno"))),
        ],
        "base",
    )
    .await;
    // Two deleted files that both resemble the one added: the diff pairs
    // greedily, and the conflict must agree with it.
    let ours = commit(
        &r,
        &[base],
        &[
            ("a.txt", None),
            ("k.txt", None),
            ("z.txt", Some(&TEXT.replace("eight", "EIGHT"))),
        ],
        "ours",
    )
    .await;
    let theirs = commit(
        &r,
        &[base],
        &[("a.txt", Some(&edited())), ("k.txt", Some(&edited()))],
        "theirs",
    )
    .await;
    let conflicts = merge_conflicts(&r, ours, theirs).await;
    let diff = r
        .diff_page(
            Some(base),
            ours,
            "",
            Some(&RenameOptions::default()),
            None,
            None,
        )
        .await
        .unwrap();
    for c in &conflicts {
        let by_diff = diff.renames.iter().find(|x| x.from == c.path);
        assert_eq!(
            c.renamed.as_ref().map(|x| (&x.to, x.similarity, x.exact)),
            by_diff.map(|x| (&x.to, x.similarity, x.exact)),
            "{}",
            c.path
        );
    }
    assert_eq!(
        conflicts.iter().filter(|c| c.renamed.is_some()).count(),
        1,
        "one added file pairs once: {conflicts:?}"
    );
}

/// A search past its budget, or one that fails, names nothing and says
/// the search did not finish; it never fails the answer. Conflicts that do
/// not delete against a change are left alone.
#[tokio::test]
async fn a_search_cut_short_marks_the_conflicts() {
    let r = repo();
    let base = commit(
        &r,
        &[],
        &[("a.txt", Some(TEXT)), ("m.txt", Some(TEXT))],
        "base",
    )
    .await;
    let ours = commit(
        &r,
        &[base],
        &[
            ("a.txt", None),
            ("b.txt", Some(TEXT)),
            ("m.txt", Some("ours\n")),
        ],
        "ours",
    )
    .await;
    let theirs = commit(
        &r,
        &[base],
        &[("a.txt", Some(&edited())), ("m.txt", Some("theirs\n"))],
        "theirs",
    )
    .await;
    let mut fresh = merge_conflicts(&r, ours, theirs).await;
    for c in &mut fresh {
        c.renamed = None;
        c.rename_unsearched = false;
    }
    let merged = Merged {
        base: r.root_tree(base).await.unwrap(),
        base_at: Some(base),
        ours: Side {
            tree: r.root_tree(ours).await.unwrap(),
            at: ours,
        },
        theirs: Side {
            tree: r.root_tree(theirs).await.unwrap(),
            at: theirs,
        },
    };

    let mut slow = fresh.clone();
    let late = async {
        tokio::time::sleep(Duration::from_secs(30)).await;
        Ok(merged)
    };
    r.name_conflict_renames(&mut slow, late, &[], None, Duration::from_millis(20))
        .await;
    let mut failed = fresh.clone();
    let broken = async { Err(leep_core::Error::Storage("read failed".into())) };
    r.name_conflict_renames(&mut failed, broken, &[], None, Duration::from_secs(5))
        .await;
    for cut in [&slow, &failed] {
        let a = only(cut, "a.txt");
        assert!(a.renamed.is_none() && a.rename_unsearched, "{a:?}");
        let m = only(cut, "m.txt");
        assert!(m.renamed.is_none() && !m.rename_unsearched, "{m:?}");
    }

    let mut done = fresh.clone();
    r.name_conflict_renames(
        &mut done,
        async { Ok(merged) },
        &[],
        None,
        Duration::from_secs(5),
    )
    .await;
    assert_eq!(
        only(&done, "a.txt").renamed.as_ref().unwrap().to.as_str(),
        "b.txt"
    );
}

/// A land's conflict answer names the target both ways round: the head
/// moved the file the stack edits, and the stack moved the file the head
/// edited.
#[tokio::test]
async fn a_land_names_where_the_file_went() {
    let r = repo();
    let c1 = commit(
        &r,
        &[],
        &[("a.txt", Some(TEXT)), ("c.txt", Some(TEXT))],
        "c1",
    )
    .await;
    r.land(c1, "main").await.unwrap();
    let moved = commit(
        &r,
        &[c1],
        &[("a.txt", None), ("b.txt", Some(TEXT))],
        "main moves a",
    )
    .await;
    r.land(moved, "main").await.unwrap();
    // A stack of two whose first member edits the moved file.
    let s1 = commit(&r, &[c1], &[("a.txt", Some(&edited()))], "edit a").await;
    let s2 = commit(&r, &[s1], &[("x.txt", Some("x\n"))], "more").await;
    let LandResponse::Conflicts { conflicts, .. } = r.land(s2, "main").await.unwrap() else {
        panic!("expected conflicts");
    };
    let c = only(&conflicts, "a.txt");
    assert!(c.ours.is_none(), "the head deleted it: {c:?}");
    assert_eq!(c.renamed.as_ref().unwrap().to.as_str(), "b.txt");

    // The stack moves c.txt; the head edits it meanwhile.
    let head = moved;
    let edit = commit(&r, &[head], &[("c.txt", Some(&edited()))], "main edits c").await;
    r.land(edit, "main").await.unwrap();
    let mv = commit(
        &r,
        &[head],
        &[("c.txt", None), ("d.txt", Some(TEXT))],
        "move c",
    )
    .await;
    let LandResponse::Conflicts { conflicts, .. } = r.land(mv, "main").await.unwrap() else {
        panic!("expected conflicts");
    };
    let c = only(&conflicts, "c.txt");
    assert!(c.theirs.is_none(), "the stack deleted it: {c:?}");
    assert_eq!(c.renamed.as_ref().unwrap().to.as_str(), "d.txt");
}

/// `/v1/rebase` answers name it too.
#[tokio::test]
async fn a_rebase_names_where_the_file_went() {
    let r = repo();
    let base = commit(&r, &[], &[("a.txt", Some(TEXT))], "base").await;
    let onto = commit(
        &r,
        &[base],
        &[("a.txt", None), ("b.txt", Some(TEXT))],
        "move",
    )
    .await;
    let cs = commit(&r, &[base], &[("a.txt", Some(&edited()))], "edit").await;
    let RebaseResponse::Conflicts { conflicts, .. } = r.rebase(cs, onto).await.unwrap() else {
        panic!("expected conflicts");
    };
    assert_eq!(
        only(&conflicts, "a.txt").renamed.as_ref().unwrap().to,
        rp("b.txt")
    );
}

/// The target passes `may_read` like any path in the answer: a caller who
/// may not read it is told nothing about it, not even that a search ran
/// short, and another caller still gets the name.
#[tokio::test]
async fn a_target_the_caller_may_not_read_is_not_named() {
    let who = "renames-test-no-target";
    crate::reads::refuse_in_tests(who, "d/b.txt");
    let r = repo();
    let base = commit(&r, &[], &[("d/a.txt", Some(TEXT))], "base").await;
    let ours = commit(
        &r,
        &[base],
        &[("d/a.txt", None), ("d/b.txt", Some(TEXT))],
        "move",
    )
    .await;
    let theirs = commit(&r, &[base], &[("d/a.txt", Some(&edited()))], "edit").await;
    let conflicts = match r
        .merge_by(merge_req(ours, theirs), Some(who))
        .await
        .unwrap()
    {
        MergeResponse::Conflicts { conflicts, .. } => conflicts,
        MergeResponse::Merged { .. } => panic!("expected conflicts"),
    };
    let c = only(&conflicts, "d/a.txt");
    assert!(c.renamed.is_none() && !c.rename_unsearched, "{c:?}");
    let conflicts = match r
        .merge_by(merge_req(ours, theirs), Some("renames-test-reader"))
        .await
        .unwrap()
    {
        MergeResponse::Conflicts { conflicts, .. } => conflicts,
        MergeResponse::Merged { .. } => panic!("expected conflicts"),
    };
    assert_eq!(
        only(&conflicts, "d/a.txt")
            .renamed
            .as_ref()
            .unwrap()
            .to
            .as_str(),
        "d/b.txt"
    );
}

/// Thousands of equal files moved and each changed on the other side: every
/// conflict counts the others once, and the search finishes in its budget.
#[tokio::test]
async fn many_equal_files_moved_are_counted_once_a_group() {
    let r = repo();
    let n = 3000;
    let path = |dir: &str, i: usize| format!("{dir}/{i:04}/__init__.py");
    let base_files: Vec<(String, Option<String>)> = (0..n)
        .map(|i| (path("old", i), Some(String::new())))
        .collect();
    let mut moved: Vec<(String, Option<String>)> = (0..n).map(|i| (path("old", i), None)).collect();
    moved.extend((0..n).map(|i| (path("new", i), Some(String::new()))));
    let edits: Vec<(String, Option<String>)> = (0..n)
        .map(|i| (path("old", i), Some(format!("x = {i}\n"))))
        .collect();
    let view = |v: &[(String, Option<String>)]| -> Vec<(String, Option<String>)> { v.to_vec() };
    let mut ids: Vec<ChangesetId> = Vec::new();
    for (parent, set, msg) in [
        (None, view(&base_files), "base"),
        (Some(0), view(&moved), "move"),
        (Some(0), view(&edits), "edit"),
    ] {
        let parents: Vec<ChangesetId> = parent.iter().map(|&i: &usize| ids[i]).collect();
        let set: Vec<(&str, Option<&str>)> = set
            .iter()
            .map(|(p, t)| (p.as_str(), t.as_deref()))
            .collect();
        ids.push(commit(&r, &parents, &set, msg).await);
    }
    let mut conflicts = merge_conflicts(&r, ids[1], ids[2]).await;
    assert_eq!(conflicts.len(), n);
    // The merge searched under the real budget, which a loaded runner can
    // run out of; search again with one the clock cannot decide.
    for c in &mut conflicts {
        c.renamed = None;
        c.rename_unsearched = false;
    }
    let merged = Merged {
        base: r.root_tree(ids[0]).await.unwrap(),
        base_at: Some(ids[0]),
        ours: Side {
            tree: r.root_tree(ids[1]).await.unwrap(),
            at: ids[1],
        },
        theirs: Side {
            tree: r.root_tree(ids[2]).await.unwrap(),
            at: ids[2],
        },
    };
    r.name_conflict_renames(
        &mut conflicts,
        async { Ok(merged) },
        &[],
        None,
        Duration::from_secs(600),
    )
    .await;
    for c in &conflicts {
        assert!(!c.rename_unsearched, "the search ran out: {c:?}");
        let named = c.renamed.as_ref().unwrap_or_else(|| panic!("{c:?}"));
        assert!(named.to.as_str().starts_with("new/"), "{c:?}");
        assert!(named.exact);
        assert_eq!(named.also as usize, n - 1, "{c:?}");
    }
}
