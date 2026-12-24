//! The CLI's model of the server's merge of one path
//! (`leep_cli::stacked::merge3`, used to check a branch stacked on a
//! squashed one) against the server's real merge (`Repo::merge`), on random
//! states of one path: absent, a text, an executable, a symlink, binary.
//! The two copies of the kind and content rules must not drift apart.
//!
//! `LEEP_E2E_MODEL_CASES` sets the number of cases (default 600).

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use bytes::Bytes;
use leep_cli::stacked::{merge3, Conflict, State, Texts};
use leep_core::api::{Authorship, MergeRequest, MergeResponse};
use leep_core::memory::{MemoryBlobStore, MemoryMetaStore};
use leep_core::{Changeset, ChangesetId, FileChange, FileKind, Hash, RepoPath};
use leep_derive::Repo;

/// Contents a path may hold: texts that differ in one or two lines, so
/// line merges come out clean or not, and two that are not UTF-8.
const CONTENTS: [&[u8]; 8] = [
    b"l1\nl2\nl3\nl4\n",
    b"x1\nl2\nl3\nl4\n",
    b"l1\nl2\nl3\nx4\n",
    b"l1\ny2\nl3\nl4\n",
    b"l1\nz2\nl3\nl4\n",
    b"x1\nl2\nl3\nx4\n",
    b"\xff\x00a\n",
    b"\xff\x00b\n",
];

const KINDS: [FileKind; 3] = [FileKind::Regular, FileKind::Executable, FileKind::Symlink];

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }

    /// Absent one time in five, else a kind and a content.
    fn state(&mut self) -> Option<(FileKind, usize)> {
        if self.below(5) == 0 {
            return None;
        }
        Some((KINDS[self.below(3) as usize], self.below(8) as usize))
    }
}

/// A changeset on `parents` whose path `p` is `state`; `was` is what the
/// parent has there.
async fn changeset(
    repo: &Repo,
    parents: Vec<ChangesetId>,
    was: Option<(FileKind, usize)>,
    state: Option<(FileKind, usize)>,
    n: u64,
) -> ChangesetId {
    let mut changes = BTreeMap::new();
    let path = RepoPath::new("p".to_string()).unwrap();
    match state {
        _ if state == was && !parents.is_empty() => {}
        Some((kind, c)) => {
            let content = repo
                .put_blob(Bytes::from_static(CONTENTS[c]))
                .await
                .unwrap();
            let size = CONTENTS[c].len() as u64;
            changes.insert(
                path,
                FileChange::Modify {
                    content,
                    kind,
                    size,
                },
            );
        }
        None if was.is_some() => {
            changes.insert(path, FileChange::Delete);
        }
        None => {}
    }
    // Something of its own, so two sides with one state are two changesets.
    let mark = format!("{n}\n");
    let size = mark.len() as u64;
    let mark = repo.put_blob(Bytes::from(mark)).await.unwrap();
    changes.insert(
        RepoPath::new(format!("mark{n}")).unwrap(),
        FileChange::Modify {
            content: mark,
            kind: FileKind::Regular,
            size,
        },
    );
    repo.create_changeset(Changeset {
        parents,
        author: "model".into(),
        timestamp: n as i64,
        message: format!("c{n}"),
        changes,
        extra: BTreeMap::new(),
    })
    .await
    .unwrap()
}

fn hashed(s: Option<(FileKind, usize)>) -> State {
    s.map(|(k, c)| (k, Hash::of_blob(CONTENTS[c])))
}

#[tokio::test]
async fn the_clients_merge_of_a_path_is_the_servers() {
    let cases: u64 = std::env::var("LEEP_E2E_MODEL_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(600);
    let repo = Repo::new(
        Arc::new(MemoryBlobStore::new()),
        Arc::new(MemoryMetaStore::new()),
    );
    let texts: HashMap<Hash, Vec<u8>> = CONTENTS
        .iter()
        .map(|c| (Hash::of_blob(c), c.to_vec()))
        .collect();
    let read = |h: &Hash| texts.get(h).cloned();
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let (mut clean, mut conflicts) = (0, 0);
    for n in 0..cases {
        let (b, o, t) = (rng.state(), rng.state(), rng.state());
        let base = changeset(&repo, vec![], None, b, 3 * n).await;
        let ours = changeset(&repo, vec![base], b, o, 3 * n + 1).await;
        let theirs = changeset(&repo, vec![base], b, t, 3 * n + 2).await;
        let served = repo
            .merge(MergeRequest {
                parents: [ours, theirs],
                message: "m".into(),
                authorship: Authorship {
                    author: "model".into(),
                    timestamp: Some(1),
                },
                extra: BTreeMap::new(),
            })
            .await
            .unwrap();
        let served: Result<State, ()> = match served {
            MergeResponse::Merged { id } => {
                let files = repo.diff(None, id, "p").await.unwrap();
                let at = files.iter().find(|e| e.path.as_str() == "p");
                Ok(at.and_then(|e| e.new.as_ref()).map(|f| (f.kind, f.content)))
            }
            MergeResponse::Conflicts { conflicts, .. } => {
                assert!(
                    conflicts.iter().all(|c| c.path.as_str() == "p"),
                    "{conflicts:?}"
                );
                Err(())
            }
        };
        let modelled = merge3(
            hashed(b),
            hashed(o),
            hashed(t),
            &Texts::new(&read, u64::MAX),
        );
        let modelled = match modelled {
            Ok(s) => Ok(s),
            Err(Conflict::Seen) => Err(()),
            Err(Conflict::NotCompared) => panic!("case {n}: a text was not read"),
        };
        assert_eq!(
            modelled, served,
            "case {n}: base {b:?} ours {o:?} theirs {t:?}"
        );
        match served {
            Ok(_) => clean += 1,
            Err(()) => conflicts += 1,
        }
    }
    eprintln!("merge model: {cases} cases, {clean} clean, {conflicts} conflicts");
    assert!(
        clean > cases / 4 && conflicts > cases / 20,
        "{clean} {conflicts}"
    );
}
