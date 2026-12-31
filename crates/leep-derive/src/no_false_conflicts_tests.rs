//! A path is a conflict only where the two sides really disagree. Each case
//! runs through every merge the server makes, which the CLI's `merge`,
//! `sync`, `rebase`, `cherry-pick`, `revert`, `stash apply` and `land` all
//! use: `merge`, `rebase` (under both land conflict policies) and `land`.

use leep_core::api::{LandResponse, MergeResponse, RebaseResponse};
use leep_core::ChangesetId;

use crate::tests::{commit, merge_req, repo, text};
use crate::text_merge::MergeWork;
use crate::{ConflictPolicy, Repo};

type Files<'a> = &'a [(&'a str, Option<&'a str>)];

/// The file at `path` after merging, rebasing and landing `theirs`' change
/// onto `ours`, both made from `base`. Panics on any conflict.
async fn merged_everywhere(
    base: Files<'_>,
    ours: Files<'_>,
    theirs: Files<'_>,
    path: &str,
    policies: &[ConflictPolicy],
) -> Option<String> {
    let mut answers = Vec::new();
    // merge
    {
        let r = repo();
        let (o, t) = sides(&r, base, ours, theirs).await;
        match r.merge(merge_req(o, t)).await.unwrap() {
            MergeResponse::Merged { id } => answers.push(("merge", text(&r, id, path).await)),
            MergeResponse::Conflicts { conflicts, .. } => {
                panic!("merge: false conflict at {:?}", paths(&conflicts))
            }
        }
    }
    // rebase (sync, stash apply, cherry-pick, revert), per policy
    for &policy in policies {
        let r = repo();
        let (o, t) = sides(&r, base, ours, theirs).await;
        match r.rebase_as(t, o, policy, &MergeWork::new()).await.unwrap() {
            RebaseResponse::Rebased { id } => {
                answers.push((policy.name(), text(&r, id, path).await))
            }
            RebaseResponse::Conflicts { conflicts, .. } => {
                panic!(
                    "rebase ({}): false conflict at {:?}",
                    policy.name(),
                    paths(&conflicts)
                )
            }
        }
    }
    // land onto a ref that moved to `ours`
    {
        let r = repo();
        let (o, t) = sides(&r, base, ours, theirs).await;
        r.land(o, "main").await.unwrap();
        match r.land(t, "main").await.unwrap() {
            LandResponse::Landed { landed, .. } => {
                answers.push(("land", text(&r, landed, path).await))
            }
            LandResponse::Conflicts { conflicts, .. } => {
                panic!("land: false conflict at {:?}", paths(&conflicts))
            }
        }
    }
    let first = answers[0].1.clone();
    for (how, got) in &answers {
        assert_eq!(*got, first, "{how} disagrees with merge");
    }
    first
}

fn paths(cs: &[leep_core::api::Conflict]) -> Vec<String> {
    cs.iter().map(|c| c.path.to_string()).collect()
}

async fn sides(
    r: &Repo,
    base: Files<'_>,
    ours: Files<'_>,
    theirs: Files<'_>,
) -> (ChangesetId, ChangesetId) {
    let b = commit(r, &[], base, "base").await;
    r.land(b, "main").await.unwrap();
    let o = commit(r, &[b], ours, "ours").await;
    let t = commit(r, &[b], theirs, "theirs").await;
    (o, t)
}

const BOTH: &[ConflictPolicy] = &[ConflictPolicy::Merge, ConflictPolicy::Strict];
const MERGE: &[ConflictPolicy] = &[ConflictPolicy::Merge];

const BODY: &str = "1\n2\n3\n4\n5\n6\n7\n8\n";

/// Only one side changed the file; the other left it as the base has it,
/// while changing another file.
#[tokio::test]
async fn one_side_equal_to_the_base_takes_the_other() {
    let base: Files = &[("f", Some(BODY)), ("g", Some("g\n"))];
    let changed = BODY.replace("4\n", "four\n");
    let edits_f: Files = &[("f", Some(&changed))];
    let edits_g: Files = &[("g", Some("g2\n"))];
    for (ours, theirs) in [(edits_g, edits_f), (edits_f, edits_g)] {
        let got = merged_everywhere(base, ours, theirs, "f", BOTH).await;
        assert_eq!(got.as_deref(), Some(changed.as_str()));
    }
}

/// Both sides changed the file, in different places: each hunk has one
/// side equal to the base.
#[tokio::test]
async fn hunks_one_side_left_alone_merge() {
    let base: Files = &[("f", Some(BODY))];
    let o = BODY.replace("2\n", "two\n");
    let t = BODY.replace("7\n", "seven\n");
    let got = merged_everywhere(base, &[("f", Some(&o))], &[("f", Some(&t))], "f", MERGE).await;
    assert_eq!(got.as_deref(), Some("1\ntwo\n3\n4\n5\n6\nseven\n8\n"));
}

/// Both made the same fix to line 2; one side also fixed line 3 next to
/// it. Line 3 has one side equal to the base, line 2 has both sides equal.
#[tokio::test]
async fn a_shared_edit_beside_a_one_sided_edit_merges() {
    let base: Files = &[("f", Some(BODY))];
    let both = BODY.replace("2\n", "two\n");
    let more = both.replace("3\n", "three\n");
    for (o, t) in [(&both, &more), (&more, &both)] {
        let got = merged_everywhere(base, &[("f", Some(o))], &[("f", Some(t))], "f", MERGE).await;
        assert_eq!(got.as_deref(), Some(more.as_str()));
    }
}

/// Both sides made the identical change: nothing to merge, under either
/// land policy.
#[tokio::test]
async fn the_same_change_on_both_sides_is_not_a_conflict() {
    let base: Files = &[("f", Some(BODY))];
    let same = BODY.replace("5\n", "five\n");
    let got = merged_everywhere(
        base,
        &[("f", Some(&same)), ("o", Some("o\n"))],
        &[("f", Some(&same)), ("t", Some("t\n"))],
        "f",
        BOTH,
    )
    .await;
    assert_eq!(got.as_deref(), Some(same.as_str()));
}

/// Both sides added the same new file.
#[tokio::test]
async fn the_same_file_added_on_both_sides_is_not_a_conflict() {
    let base: Files = &[("f", Some(BODY))];
    let got = merged_everywhere(
        base,
        &[("new", Some("n\n")), ("o", Some("o\n"))],
        &[("new", Some("n\n")), ("t", Some("t\n"))],
        "new",
        BOTH,
    )
    .await;
    assert_eq!(got.as_deref(), Some("n\n"));
}

/// One side added an empty file and the other added content at the same
/// path: the result is the content, without a conflict, both ways round.
/// Intended: the missing base counts as empty, so the empty side is
/// unchanged against it and nothing of either side is lost; git
/// (merge-ort) gives the same result. A conflict here would stop agents
/// that both add a file like `__init__.py`. The strict land policy still
/// returns it, as it does any path both sides changed differently.
#[tokio::test]
async fn an_empty_file_and_content_added_at_one_path_merge_to_the_content() {
    let base: Files = &[("f", Some(BODY))];
    let empty: Files = &[("new", Some("")), ("o", Some("o\n"))];
    let full: Files = &[("new", Some("n\n")), ("t", Some("t\n"))];
    for (ours, theirs) in [(empty, full), (full, empty)] {
        let got = merged_everywhere(base, ours, theirs, "new", MERGE).await;
        assert_eq!(got.as_deref(), Some("n\n"));
    }
}

/// One side deleted the file, the other left it alone: it is deleted.
#[tokio::test]
async fn a_delete_against_an_unchanged_file_deletes() {
    let base: Files = &[("f", Some(BODY)), ("g", Some("g\n"))];
    let delete: Files = &[("f", None)];
    let other: Files = &[("g", Some("g2\n"))];
    for (ours, theirs) in [(delete, other), (other, delete)] {
        let got = merged_everywhere(base, ours, theirs, "f", BOTH).await;
        assert_eq!(got, None);
    }
    // Both deleted it.
    let got = merged_everywhere(
        base,
        &[("f", None), ("o", Some("o\n"))],
        &[("f", None), ("t", Some("t\n"))],
        "f",
        BOTH,
    )
    .await;
    assert_eq!(got, None);
}

/// A real conflict stays one, and its marker text holds only the disputed
/// region: a region that only looked disputed is merged in it.
#[tokio::test]
async fn real_conflicts_keep_only_disputed_regions_marked() {
    let r = repo();
    let base: Files = &[("f", Some(BODY))];
    let both = BODY.replace("2\n", "two\n");
    let o = both.replace("3\n", "three\n").replace("7\n", "7o\n");
    let t = both.replace("7\n", "7t\n");
    let (ours, theirs) = sides(&r, base, &[("f", Some(&o))], &[("f", Some(&t))]).await;
    let MergeResponse::Conflicts { conflicts, .. } =
        r.merge(merge_req(ours, theirs)).await.unwrap()
    else {
        panic!("line 7 is a real conflict")
    };
    assert_eq!(
        conflicts[0].merged_with_markers.as_deref(),
        Some(
            "1\ntwo\nthree\n4\n5\n6\n<<<<<<< ours\n7o\n||||||| original\n7\n=======\n7t\n>>>>>>> theirs\n8\n"
        )
    );
}
