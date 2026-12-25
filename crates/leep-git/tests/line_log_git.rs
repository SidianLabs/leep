//! `GET /v1/log/{id}/lines` (ADR 0144) lists the changesets `git log -L`
//! lists, on a self-made history imported from git: edits, a rename, and
//! branches merged back. Every line is unique and no edit moves lines, so
//! the two line diffs cannot align differently (on real histories they can:
//! ADR 0144 lists what that changes).

use std::collections::BTreeSet;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use leep_core::memory::{MemoryBlobStore, MemoryMetaStore};
use leep_core::RepoPath;
use leep_derive::line_log::LineLogQuery;
use leep_derive::Repo;
use leep_git::{import, ImportOptions};

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", "Ada")
        .env("GIT_AUTHOR_EMAIL", "ada@example.com")
        .env("GIT_COMMITTER_NAME", "Ada")
        .env("GIT_COMMITTER_EMAIL", "ada@example.com")
        .env("GIT_AUTHOR_DATE", "1700000000 +0000")
        .env("GIT_COMMITTER_DATE", "1700000000 +0000")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout)
        .unwrap()
        .trim_end()
        .to_string()
}

struct Lcg(u64);

impl Lcg {
    fn below(&mut self, n: usize) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        ((self.0 >> 33) as usize) % n
    }
}

/// The file as lines, edited with fresh unique lines.
struct File {
    lines: Vec<String>,
    next: usize,
}

impl File {
    fn fresh(&mut self, n: usize) -> Vec<String> {
        (0..n)
            .map(|_| {
                self.next += 1;
                format!("line {}\n", self.next)
            })
            .collect()
    }

    /// Replace, insert or delete a few lines in `lo..hi` (a half of the
    /// file, so a branch and its trunk never touch the same lines).
    fn edit(&mut self, rng: &mut Lcg, lo: usize, hi: usize) {
        let hi = hi.min(self.lines.len());
        let at = lo + rng.below((hi - lo).max(1));
        let n = 1 + rng.below(3);
        let end = (at + n).min(hi);
        let new = self.fresh(1 + rng.below(3));
        match rng.below(3) {
            0 => drop(self.lines.splice(at..end, new)),
            1 => drop(self.lines.splice(at..at, new)),
            _ if hi - lo > 8 => drop(self.lines.drain(at..end)),
            _ => drop(self.lines.splice(at..at, new)),
        }
    }

    fn text(&self) -> String {
        self.lines.concat()
    }
}

#[tokio::test]
async fn line_log_lists_what_git_log_l_lists() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path();
    git(p, &["init", "-q", "-b", "main"]);
    let mut rng = Lcg(144);
    let mut f = File {
        lines: Vec::new(),
        next: 0,
    };
    // Two halves with a fixed line between them, which nothing edits, so
    // branches that edit different halves merge cleanly.
    f.lines = f.fresh(20);
    f.lines.push("middle\n".into());
    let tail = f.fresh(20);
    f.lines.extend(tail);
    let mut name = "src/a.rs".to_string();
    std::fs::create_dir_all(p.join("src")).unwrap();
    let save = |name: &str, f: &File| std::fs::write(p.join(name), f.text()).unwrap();
    save(&name, &f);
    git(p, &["add", "-A"]);
    git(p, &["commit", "-q", "-m", "c0"]);
    let middle = |f: &File| f.lines.iter().position(|l| l == "middle\n").unwrap();
    for round in 0..12 {
        if round == 5 {
            git(p, &["mv", &name, "src/b.rs"]);
            name = "src/b.rs".into();
            git(p, &["commit", "-q", "-m", "rename"]);
        }
        // A branch edits the second half while main edits the first.
        git(p, &["checkout", "-q", "-b", &format!("side{round}")]);
        let mut side = File {
            lines: f.lines.clone(),
            next: f.next + 10_000,
        };
        for k in 0..1 + rng.below(3) {
            let m = middle(&side) + 1;
            side.edit(&mut rng, m, side.lines.len());
            save(&name, &side);
            git(p, &["commit", "-q", "-am", &format!("side {round} {k}")]);
        }
        git(p, &["checkout", "-q", "main"]);
        f.next = side.next + 10_000;
        for k in 0..1 + rng.below(3) {
            let m = middle(&f);
            f.edit(&mut rng, 0, m);
            save(&name, &f);
            git(p, &["commit", "-q", "-am", &format!("main {round} {k}")]);
        }
        git(
            p,
            &[
                "merge",
                "-q",
                "--no-ff",
                "-m",
                &format!("merge {round}"),
                &format!("side{round}"),
            ],
        );
        f.lines = std::fs::read_to_string(p.join(&name))
            .unwrap()
            .split_inclusive('\n')
            .map(String::from)
            .collect();
    }

    let repo = Repo::new(
        Arc::new(MemoryBlobStore::new()),
        Arc::new(MemoryMetaStore::new()),
    );
    let report = import(&repo, &p.join(".git"), "main", &ImportOptions::default())
        .await
        .unwrap();
    let head = report.head.unwrap();
    let path = RepoPath::new(name.clone()).unwrap();
    let n = f.lines.len();
    let (mut compared, mut listed, mut most) = (0, 0, 0);
    for _ in 0..60 {
        let s = 1 + rng.below(n);
        let e = (s + rng.below(8)).min(n);
        let want: Vec<String> = git(
            p,
            &[
                "log",
                &format!("-L{s},{e}:{name}"),
                "--format=%H",
                "--no-patch",
                "main",
            ],
        )
        .lines()
        .map(String::from)
        .collect();
        let mut got: Vec<String> = Vec::new();
        let mut after: Option<String> = None;
        loop {
            let q = LineLogQuery {
                path: &path,
                start: s as u32,
                end: e as u32,
                limit: Some(3),
                cursor: after.as_deref(),
                principal: None,
            };
            let page = repo.line_log(head, &q).await.unwrap();
            assert!(page.stops.is_empty(), "{:?}", page.stops);
            got.extend(
                page.entries
                    .iter()
                    .map(|x| x.changeset.changeset.extra["git.commit"].clone()),
            );
            after = page.next;
            if after.is_none() {
                break;
            }
        }
        let set: BTreeSet<&String> = got.iter().collect();
        assert_eq!(set.len(), got.len(), "listed twice, -L{s},{e}");
        let want_set: BTreeSet<&String> = want.iter().collect();
        assert_eq!(set, want_set, "-L{s},{e}:{name}");
        compared += 1;
        listed += got.len();
        most = most.max(got.len());
    }
    assert_eq!(compared, 60);
    eprintln!("{listed} changesets listed, at most {most} for one range");
    // Not a vacuous comparison: ranges reach several changesets each.
    assert!(listed > 3 * compared && most > 6, "{listed} {most}");
}
