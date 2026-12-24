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

/// A path that cannot be split under a file that a later member turns
/// into a directory again: the member's deletion of the file is taken out
/// with the path under it, and so must every other path under it be,
/// which only becomes related to what cannot be split through that file.
#[tokio::test]
async fn a_file_turned_into_a_directory_over_an_unsplit_path_is_a_conflict() {
    let r = repo();
    let files: Files<'_> = &[
        ("f", Some("1\n2\n3\n")),
        ("g", Some("1\n")),
        ("p", Some("f\n")),
    ];
    let (base, o) = main_with(
        &r,
        files,
        &[(
            &[("p", None), ("p/y", Some("s\n"))],
            &[("p/y", None), ("p", Some("f\n"))],
        )],
    )
    .await;
    let m1 = pick(&r, o[0], base).await;
    let m2 = commit(&r, &[m1], &[("p/y", Some("s2\n"))], "edits p/y").await;
    let m3 = commit(&r, &[m2], &[("p/y", None), ("p", Some("f\n"))], "p a file").await;
    let m4 = commit(
        &r,
        &[m3],
        &[("p", None), ("p/x", Some("x\n")), ("p/y", Some("y\n"))],
        "p a dir again",
    )
    .await;
    let m5 = clash(&r, m4).await;
    let (c, clean) = conflicts(&r, m5).await;
    assert_eq!(paths(&c), ["g", "p", "p/x", "p/y"]);
    assert!(
        clean.keys().all(|p| !p.as_str().starts_with('p')),
        "{clean:?}"
    );
}

/// The same at the last merge, against the head. A member that lands
/// turns the file `p/y` into a directory holding `p/y/w`; a later one
/// edits `p/y/z`, which a left-out member added, so `p/y/z` cannot be
/// split. The last merge then deletes the head's file `p/y`, related to
/// `p/y/z`, and adds `p/y/w`, related only to `p/y`: both are the head's
/// file against the stack's, none clean.
#[tokio::test]
async fn a_file_the_stack_turned_into_a_directory_over_an_unsplit_path_is_a_conflict() {
    let r = repo();
    let files: Files<'_> = &[
        ("f", Some("1\n2\n3\n")),
        ("g", Some("1\n")),
        ("p/y", Some("f\n")),
    ];
    let (base, o) = main_with(
        &r,
        files,
        &[(
            &[("p/y", None), ("p/y/z", Some("s\n"))],
            &[("p/y/z", None), ("p/y", Some("f\n"))],
        )],
    )
    .await;
    let m1 = commit(
        &r,
        &[base],
        &[("p/y", None), ("p/y/w", Some("w\n"))],
        "p/y a dir",
    )
    .await;
    let m2 = pick(&r, o[0], m1).await;
    let m3 = commit(&r, &[m2], &[("p/y/z", Some("s2\n"))], "edits p/y/z").await;
    let m4 = clash(&r, m3).await;
    let (c, clean) = conflicts(&r, m4).await;
    assert_eq!(paths(&c), ["g", "p/y", "p/y/w", "p/y/z"]);
    let w = c.iter().find(|c| c.path.as_str() == "p/y/w").unwrap();
    assert!(w.ours.is_none() && w.theirs.is_some(), "{w:?}");
    assert!(
        clean.keys().all(|p| !p.as_str().starts_with('p')),
        "{clean:?}"
    );
}

/// Random stacks of members that land and picks the land leaves out, over
/// a few paths that turn from files into directories and back, under a
/// member that clashes with the head: the land answers without an error,
/// no clean path is the same as, above or below a conflict's, the clean
/// files apply to the head, and every path where the stack replayed
/// without its left-out members differs from the head is clean with that
/// content or a conflict, so no change is dropped. A pick is left out
/// when it changes nothing or no member below it picked the same change
/// (the parent then lacks it). `LEEP_SPLIT_SEEDS=N` runs N stacks
/// (default 200); `LEEP_SPLIT_SEED=S` reruns one.
#[tokio::test]
async fn random_stacks_of_files_and_directories_answer_consistently() {
    let seeds: Vec<u64> = match std::env::var("LEEP_SPLIT_SEED") {
        Ok(s) => vec![s.parse().unwrap()],
        Err(_) => {
            let n = std::env::var("LEEP_SPLIT_SEEDS")
                .ok()
                .map_or(200, |v| v.parse().unwrap());
            (1..=n).collect()
        }
    };
    let mut seen = (0, 0, 0);
    for seed in seeds {
        let (left_out, turned, unsplit) = random_split(seed).await;
        seen.0 += left_out;
        seen.1 += turned;
        seen.2 += unsplit;
    }
    // Left-out members, files turned into directories or back, and
    // answers holding a path that could not be split.
    assert!(seen.0 > 0 && seen.1 > 0 && seen.2 > 0, "{seen:?}");
}

struct SplitRng(u64);

impl SplitRng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as usize
    }
}

/// The paths the stacks write, files at one time and directories at
/// another.
const SPLIT_PATHS: &[&str] = &["p", "p/x", "p/y", "p/y/z", "p/y/w", "q"];

type State = BTreeMap<String, String>;
/// Paths and what they are set to (`None`: deleted).
type Changes = Vec<(String, Option<String>)>;

fn is_under(p: &str, dir: &str) -> bool {
    p.strip_prefix(dir).is_some_and(|r| r.starts_with('/'))
}

/// `state` with `path` written (the files above it and below it go) or,
/// for `None`, deleted, and the changes that make it.
fn write(state: &State, path: &str, body: Option<String>) -> (State, Changes) {
    let mut next = state.clone();
    let mut changes = Vec::new();
    for p in state.keys() {
        if p == path || is_under(p, path) || is_under(path, p) {
            next.remove(p);
            changes.push((p.clone(), None));
        }
    }
    if let Some(b) = body {
        next.insert(path.to_string(), b.clone());
        changes.retain(|(p, _)| p != path);
        changes.push((path.to_string(), Some(b)));
    }
    (next, changes)
}

/// The changes from `from` to `to`.
fn between(from: &State, to: &State) -> Changes {
    let mut changes: Changes = from
        .keys()
        .filter(|p| !to.contains_key(*p))
        .map(|p| (p.clone(), None))
        .collect();
    for (p, b) in to {
        if from.get(p) != Some(b) {
            changes.push((p.clone(), Some(b.clone())));
        }
    }
    changes
}

async fn commit_state(
    r: &Repo,
    parent: ChangesetId,
    changes: &[(String, Option<String>)],
    msg: &str,
) -> Option<ChangesetId> {
    let files: Vec<(&str, Option<&str>)> = changes
        .iter()
        .map(|(p, b)| (p.as_str(), b.as_deref()))
        .collect();
    crate::tests::try_commit(r, &[parent], &files, msg)
        .await
        .ok()
}

/// One random stack; counts what it held.
async fn random_split(seed: u64) -> (usize, usize, usize) {
    let r = repo();
    let mut g = SplitRng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
    let mut n = 0;
    let mut body = |g: &mut SplitRng| {
        n += 1;
        format!("{}\n{n}\n", ["a", "b", "c"][g.below(3)])
    };
    let mut start: State = BTreeMap::from([
        ("f".to_string(), "1\n2\n3\n".to_string()),
        ("g".to_string(), "1\n".to_string()),
    ]);
    for _ in 0..2 {
        let p = SPLIT_PATHS[g.below(SPLIT_PATHS.len())];
        start = write(&start, p, Some(body(&mut g))).0;
    }
    let base_files = between(&BTreeMap::new(), &start);
    let files: Vec<(&str, Option<&str>)> = base_files
        .iter()
        .map(|(p, b)| (p.as_str(), b.as_deref()))
        .collect();
    let base = commit(&r, &[], &files, "base").await;
    r.land(base, "main").await.unwrap();
    // Main: changes landed and reverted, for the stack to pick.
    let mut origins = Vec::new();
    let main_state = start.clone();
    for i in 0..3 {
        let p = SPLIT_PATHS[g.below(SPLIT_PATHS.len())];
        let (next, changes) = write(&main_state, p, Some(body(&mut g)));
        let h = head(&r).await;
        let Some(o) = commit_state(&r, h, &changes, &format!("o{i}")).await else {
            continue;
        };
        r.land(o, "main").await.unwrap();
        let undo = between(&next, &main_state);
        let u = commit_state(&r, o, &undo, &format!("revert o{i}"))
            .await
            .unwrap();
        r.land(u, "main").await.unwrap();
        origins.push(o);
    }
    let h = commit(&r, &[head(&r).await], &[("g", Some("H\n"))], "h").await;
    r.land(h, "main").await.unwrap();

    // The stack: each member's changes, and whether it is left out.
    let mut tip = base;
    let mut state = start.clone();
    // Where the stack starts: `base`, or a change of main picked onto its
    // own parent, which is that change itself.
    let mut fork_state = start.clone();
    let mut members: Vec<(Changes, bool)> = Vec::new();
    let mut picked = std::collections::HashSet::new();
    let (mut left_out, mut turned) = (0, 0);
    for k in 0..6 {
        if !origins.is_empty() && g.below(3) == 0 {
            let o = origins[g.below(origins.len())];
            if let Ok(RebaseResponse::Rebased { id }) = r.rebase(o, tip).await {
                let before = state.clone();
                for p in SPLIT_PATHS {
                    match text(&r, id, p).await {
                        Some(b) => state.insert(p.to_string(), b),
                        None => state.remove(*p),
                    };
                }
                tip = id;
                if id == o {
                    fork_state = state.clone();
                    continue;
                }
                let changes = between(&before, &state);
                let skip = changes.is_empty() || !picked.contains(&o);
                picked.insert(o);
                left_out += usize::from(skip);
                members.push((changes, skip));
            }
            continue;
        }
        let p = SPLIT_PATHS[g.below(SPLIT_PATHS.len())];
        let b = if state.contains_key(p) && g.below(4) == 0 {
            None
        } else {
            Some(body(&mut g))
        };
        let (next, changes) = write(&state, p, b);
        if state.keys().any(|q| is_under(q, p)) || state.keys().any(|q| is_under(p, q)) {
            turned += 1;
        }
        if let Some(id) = commit_state(&r, tip, &changes, &format!("m{k}")).await {
            tip = id;
            state = next;
            members.push((changes, false));
        }
    }
    let tip = clash(&r, tip).await;
    let head_id = head(&r).await;
    let got = r.land(tip, "main").await;
    let (c, clean) = match got {
        Ok(LandResponse::Conflicts {
            conflicts, clean, ..
        }) => (conflicts, clean),
        other => panic!("seed {seed}: expected conflicts: {other:?}"),
    };
    // A clean file beside a conflict could not be written whichever way
    // the conflict goes; a deletion there can (a directory turned into a
    // file deletes what was under it).
    for (p, change) in &clean {
        for k in &c {
            let (a, b) = (p.as_str(), k.path.as_str());
            assert!(
                a != b && (*change == FileChange::Delete || (!is_under(a, b) && !is_under(b, a))),
                "seed {seed}: clean {a} beside conflict {b}"
            );
        }
    }
    let head_tree = r.root_tree(head_id).await.unwrap();
    if let Err(e) = crate::tree_ops::apply_changes(&r, head_tree, &clean).await {
        panic!("seed {seed}: the clean files do not apply to the head: {e}");
    }
    // The oracle: the stack replayed without the members left out, each
    // writing its files as it wrote them.
    let mut rebuilt = fork_state.clone();
    for (changes, skip) in &members {
        if *skip {
            continue;
        }
        for (p, b) in changes {
            match b {
                Some(b) => rebuilt.insert(p.clone(), b.clone()),
                None => rebuilt.remove(p),
            };
        }
    }
    let named: std::collections::HashSet<&str> = c.iter().map(|k| k.path.as_str()).collect();
    // A conflict at the path, or above or below it: a merge names a file
    // against a directory where it sets one, and resolving it decides the
    // other.
    let covered = |p: &str| {
        named
            .iter()
            .any(|n| *n == p || is_under(n, p) || is_under(p, n))
    };
    let shown = |p: &str| {
        format!(
            "seed {seed}: {p} ({:?}, clean {:?})",
            paths(&c),
            clean.keys().collect::<Vec<_>>()
        )
    };
    for p in SPLIT_PATHS.iter().chain(&["f"]) {
        let want = rebuilt.get(*p).cloned();
        let as_clean = Some(want.clone().unwrap_or_else(|| "<deleted>".into()));
        let got = clean_text(&r, &clean, p).await;
        // What the stack changed, its left-out members aside, reaches the
        // head: it has it, it is clean, or a conflict decides it.
        if want != fork_state.get(*p).cloned() && want != text(&r, head_id, p).await && !covered(p)
        {
            assert_eq!(
                got,
                as_clean,
                "{}: a change of the stack is dropped",
                shown(p)
            );
        }
        // And nothing clean is other than that: a left-out member's change
        // never is.
        if got.is_some() {
            assert_eq!(got, as_clean, "{}: clean, but not as replayed", shown(p));
        }
    }
    let unsplit = usize::from(c.iter().any(|k| k.path.as_str() != "g"));
    (left_out, turned, unsplit)
}

/// A copy whose own rebased-origin row is damaged, above a member that
/// clashes: whether it is left out cannot be told, so it is not, and the
/// land answers the conflict rather than failing on the row.
#[tokio::test]
async fn a_damaged_row_above_a_clash_answers_the_conflict() {
    let r = repo();
    let (base, o) = main_with(
        &r,
        BASE,
        &[(&[("f", Some("A\n2\n3\n"))], &[("f", Some("1\n2\n3\n"))])],
    )
    .await;
    let m1 = clash(&r, base).await;
    let m2 = pick(&r, o[0], m1).await;
    r.meta()
        .put_derived(
            crate::REBASED_ORIGIN_KIND,
            &m2.0,
            bytes::Bytes::from_static(b"bad"),
        )
        .await
        .unwrap();
    let r = Repo::new(r.blobs().clone(), r.meta().clone());
    let (c, clean) = conflicts(&r, m2).await;
    assert_eq!(paths(&c), ["g"]);
    assert_eq!(
        clean_text(&r, &clean, "f").await.as_deref(),
        Some("A\n2\n3\n"),
        "not left out"
    );
}

/// The same copy alone: it replays, as any member the land cannot tell is
/// left out, and its change lands.
#[tokio::test]
async fn a_copy_with_a_damaged_row_replays() {
    let r = repo();
    let (base, o) = main_with(
        &r,
        BASE,
        &[(&[("f", Some("A\n2\n3\n"))], &[("f", Some("1\n2\n3\n"))])],
    )
    .await;
    let m = pick(&r, o[0], base).await;
    r.meta()
        .put_derived(
            crate::REBASED_ORIGIN_KIND,
            &m.0,
            bytes::Bytes::from_static(b"bad"),
        )
        .await
        .unwrap();
    let r = Repo::new(r.blobs().clone(), r.meta().clone());
    let got = r.land(m, "main").await;
    match got.unwrap() {
        LandResponse::Landed { landed, .. } => {
            assert_eq!(text(&r, landed, "f").await.as_deref(), Some("A\n2\n3\n"));
        }
        other => panic!("expected a land: {other:?}"),
    }
}
