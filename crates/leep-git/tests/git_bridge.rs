use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use bytes::Bytes;
use leep_core::memory::{MemoryBlobStore, MemoryMetaStore};
use leep_core::{Changeset, ChangesetId, FileChange, FileKind, RepoPath};
use leep_derive::Repo;
use leep_git::{export, import, ExportOptions, ImportOptions, ImportReport, SUBMODULE_PATHS_KEPT};

fn git(dir: &Path, args: &[&str]) -> String {
    git_env(dir, args, 1_700_000_000, "+0000")
}

fn git_env(dir: &Path, args: &[&str], time: i64, tz: &str) -> String {
    let date = format!("{time} {tz}");
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", "Ada Lovelace")
        .env("GIT_AUTHOR_EMAIL", "ada@example.com")
        .env("GIT_AUTHOR_DATE", &date)
        .env("GIT_COMMITTER_NAME", "Grace Hopper")
        .env("GIT_COMMITTER_EMAIL", "grace@example.com")
        .env("GIT_COMMITTER_DATE", &date)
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

fn write(dir: &Path, path: &str, content: &str) {
    let p = dir.join(path);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, content).unwrap();
}

fn init() -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    git(d.path(), &["init", "-q", "-b", "main"]);
    d
}

fn commit(dir: &Path, msg: &str) {
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", msg]);
}

fn new_repo() -> Repo {
    Repo::new(
        Arc::new(MemoryBlobStore::new()),
        Arc::new(MemoryMetaStore::new()),
    )
}

/// Compare the Leep snapshot of `head` with `git ls-tree -r HEAD`.
async fn assert_matches_git(repo: &Repo, head: ChangesetId, dir: &Path, rev: &str) {
    let files = repo.list_files(head, "").await.unwrap();
    let ls = git(dir, &["ls-tree", "-r", rev]);
    let expected: Vec<(String, String)> = ls
        .lines()
        .filter(|l| !l.starts_with("160000"))
        .map(|l| {
            let (meta, path) = l.split_once('\t').unwrap();
            (
                meta.split(' ').next().unwrap().to_string(),
                path.to_string(),
            )
        })
        .collect();
    assert_eq!(files.len(), expected.len());
    for (f, (mode, path)) in files.iter().zip(&expected) {
        assert_eq!(f.path.as_str(), path);
        let want = match mode.as_str() {
            "100644" => FileKind::Regular,
            "100755" => FileKind::Executable,
            "120000" => FileKind::Symlink,
            m => panic!("unexpected mode {m}"),
        };
        assert_eq!(f.kind, want, "{path}");
        let (_, data) = repo.read_file(head, &f.path).await.unwrap().unwrap();
        let out = Command::new("git")
            .args(["show", &format!("{rev}:{path}")])
            .current_dir(dir)
            .output()
            .unwrap();
        assert_eq!(data.as_ref(), out.stdout.as_slice(), "{path}");
    }
}

fn linear_fixture() -> tempfile::TempDir {
    let d = init();
    let p = d.path();
    write(p, "a.txt", "alpha\n");
    write(p, "dir/sub/b.txt", "bravo\n");
    write(p, "dir/c.txt", "charlie\n");
    write(p, "run.sh", "#!/bin/sh\n");
    // Exec bits and symlinks are Unix shapes; the rest of the history is
    // exercised everywhere.
    #[cfg(unix)]
    {
        std::fs::set_permissions(
            p.join("run.sh"),
            std::os::unix::fs::PermissionsExt::from_mode(0o755),
        )
        .unwrap();
        std::os::unix::fs::symlink("a.txt", p.join("link")).unwrap();
    }
    commit(p, "first\n\nbody line");
    write(p, "a.txt", "alpha 2\n");
    git(p, &["rm", "-q", "dir/c.txt"]);
    commit(p, "modify and delete");
    git(p, &["mv", "dir/sub/b.txt", "dir/renamed.txt"]);
    write(p, "new/deep/er/f.txt", "deep\n");
    commit(p, "rename and add");
    // dir -> file and file -> dir type changes
    git(p, &["rm", "-rq", "new"]);
    write(p, "new", "now a file\n");
    git(p, &["rm", "-q", "a.txt"]);
    write(p, "a.txt/inner", "dir now\n");
    commit(p, "type changes");
    d
}

#[tokio::test]
async fn linear_history_matches_git() {
    let d = linear_fixture();
    let repo = new_repo();
    let r = import(
        &repo,
        d.path().join(".git").as_path(),
        "HEAD",
        &ImportOptions::default(),
    )
    .await
    .unwrap();
    assert_eq!(r.commits_imported, 4);
    assert_eq!(r.commits_skipped, 0);
    let head = r.head.unwrap();
    assert_eq!(repo.generation(head).await.unwrap(), 4);
    assert_matches_git(&repo, head, d.path(), "HEAD").await;
    for n in 1..4 {
        let rev = format!("HEAD~{n}");
        // Walk first-parent chain in Leep.
        let mut id = head;
        for _ in 0..n {
            id = repo.get_changeset(id).await.unwrap().parents[0];
        }
        assert_matches_git(&repo, id, d.path(), &rev).await;
    }
    let cs = repo.get_changeset(head).await.unwrap();
    assert_eq!(cs.author, "Ada Lovelace <ada@example.com>");
    assert_eq!(cs.timestamp, 1_700_000_000);
    assert_eq!(cs.message, "type changes\n");
    assert_eq!(
        cs.extra["git.commit"],
        git(d.path(), &["rev-parse", "HEAD"])
    );
    assert_eq!(
        cs.extra["git.committer"],
        "Grace Hopper <grace@example.com> 1700000000"
    );
}

#[tokio::test]
async fn merge_commit() {
    let d = init();
    let p = d.path();
    write(p, "base.txt", "base\n");
    commit(p, "base");
    git(p, &["checkout", "-q", "-b", "side"]);
    write(p, "side.txt", "side\n");
    commit(p, "side");
    git(p, &["checkout", "-q", "main"]);
    write(p, "main.txt", "main\n");
    commit(p, "main");
    git(p, &["merge", "-q", "--no-ff", "-m", "merge side", "side"]);
    let repo = new_repo();
    let r = import(&repo, &p.join(".git"), "main", &ImportOptions::default())
        .await
        .unwrap();
    assert_eq!(r.commits_imported, 4);
    let head = r.head.unwrap();
    let cs = repo.get_changeset(head).await.unwrap();
    assert_eq!(cs.parents.len(), 2);
    assert_eq!(repo.generation(head).await.unwrap(), 3);
    // First-parent diff: the merge adds side.txt only.
    assert_eq!(cs.changes.len(), 1);
    assert_matches_git(&repo, head, p, "main").await;
}

#[tokio::test]
async fn batched_import_matches_one_commit_at_a_time() {
    let d = init();
    let p = d.path();
    for i in 0..9 {
        write(p, &format!("dir/f{}", i % 4), &format!("{i}\n"));
        commit(p, &format!("main {i}"));
        if i == 3 {
            git(p, &["checkout", "-q", "-b", "side"]);
            write(p, "side/s.txt", "side\n");
            commit(p, "side");
            git(p, &["checkout", "-q", "-"]);
        }
        if i == 6 {
            git(p, &["merge", "-q", "--no-ff", "-m", "merge side", "side"]);
        }
    }
    let lone = new_repo();
    let one = ImportOptions {
        set_ref: Some("main".into()),
        batch_commits: 1,
    };
    let r1 = import(&lone, &p.join(".git"), "HEAD", &one).await.unwrap();
    // Batches of three end inside the side branch and across the merge.
    let batched = new_repo();
    let three = ImportOptions {
        set_ref: Some("main".into()),
        batch_commits: 3,
    };
    let r3 = import(&batched, &p.join(".git"), "HEAD", &three)
        .await
        .unwrap();
    assert_eq!(r1.commits_imported, 11);
    assert_eq!(r3.commits_imported, r1.commits_imported);
    assert_eq!(r3.head, r1.head);
    let head = r3.head.unwrap();
    assert_eq!(batched.resolve("main").await.unwrap(), head);
    assert_matches_git(&batched, head, p, "HEAD").await;
    // A rerun finds every commit mapped and stores nothing.
    let again = import(&batched, &p.join(".git"), "HEAD", &three)
        .await
        .unwrap();
    assert_eq!((again.commits_imported, again.blobs_uploaded), (0, 0));
}

#[tokio::test]
async fn incremental_import_and_set_ref() {
    let d = init();
    let p = d.path();
    write(p, "a", "1\n");
    commit(p, "one");
    write(p, "a", "2\n");
    commit(p, "two");
    let repo = new_repo();
    let opts = ImportOptions {
        set_ref: Some("main".into()),
        ..Default::default()
    };
    let r1 = import(&repo, &p.join(".git"), "HEAD", &opts).await.unwrap();
    assert_eq!((r1.commits_imported, r1.commits_skipped), (2, 0));
    assert_eq!(repo.resolve("main").await.unwrap(), r1.head.unwrap());

    let r2 = import(&repo, &p.join(".git"), "HEAD", &opts).await.unwrap();
    assert_eq!((r2.commits_imported, r2.blobs_uploaded), (0, 0));
    assert_eq!(r2.head, r1.head);

    write(p, "b", "3\n");
    commit(p, "three");
    write(p, "b", "4\n");
    commit(p, "four");
    let r3 = import(&repo, &p.join(".git"), "HEAD", &opts).await.unwrap();
    assert_eq!((r3.commits_imported, r3.commits_skipped), (2, 1));
    assert_eq!(repo.resolve("main").await.unwrap(), r3.head.unwrap());
    assert_eq!(repo.generation(r3.head.unwrap()).await.unwrap(), 4);
    assert_matches_git(&repo, r3.head.unwrap(), p, "HEAD").await;
    // Only the two moves are logged; the no-op re-import is not.
    let log = repo.meta().ref_log(Some("main"), None, 10).await.unwrap();
    assert_eq!(log.len(), 2);
    assert!(log.iter().all(|e| e.operation == "import"));
    assert_eq!(log[0].new, r3.head);
    assert_eq!(log[1].old, None);

    // A divergent history must not move the ref.
    git(p, &["checkout", "-q", "-b", "other", "HEAD~3"]);
    write(p, "z", "z\n");
    commit(p, "diverge");
    let err = import(&repo, &p.join(".git"), "other", &opts)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("fast-forward"), "{err}");
    assert_eq!(repo.resolve("main").await.unwrap(), r3.head.unwrap());
}

/// A file whose bytes are an object's hash preimage cannot be stored as a
/// blob (ADR 0041). Import stops at that commit with an error naming the
/// file, after importing the commits before it; a text file that only starts
/// with `leep:` imports normally.
#[tokio::test]
async fn reserved_blob_prefix_stops_import_clearly() {
    let d = init();
    let p = d.path();
    write(p, "config.yml", "leep: true\n");
    commit(p, "ordinary");
    write(p, "evil.bin", "leep:tree-v1\0\0");
    commit(p, "reserved");
    let repo = new_repo();
    let err = import(&repo, &p.join(".git"), "HEAD", &ImportOptions::default())
        .await
        .unwrap_err();
    assert!(matches!(err, leep_core::Error::Invalid(_)), "{err}");
    assert!(err.to_string().contains("evil.bin"), "{err}");

    let r = import(&repo, &p.join(".git"), "HEAD~1", &ImportOptions::default())
        .await
        .unwrap();
    assert_eq!(r.commits_imported + r.commits_skipped, 1);
    assert_matches_git(&repo, r.head.unwrap(), p, "HEAD~1").await;
}

fn have_git() -> bool {
    let ok = Command::new("git")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success());
    if !ok {
        // Once, on the real stderr: `eprintln!` is captured and the tests
        // that skip read `ok`.
        static SAID: std::sync::Once = std::sync::Once::new();
        SAID.call_once(|| {
            use std::io::Write;
            let _ = writeln!(
                std::io::stderr().lock(),
                "SKIPPED: git (install git) in leep-git git_bridge"
            );
        });
    }
    ok
}

/// A repository whose history adds gitlinks `vendor/sub` and `deps/x/lib`
/// (inside a new directory), then moves `vendor/sub` to another commit.
fn repo_with_gitlinks() -> tempfile::TempDir {
    let d = init();
    let p = d.path();
    let gitlink = |sha: &str, path: &str| {
        git(
            p,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{sha},{path}"),
            ],
        );
    };
    write(p, "a", "1\n");
    git(p, &["add", "a"]);
    gitlink("1111111111111111111111111111111111111111", "vendor/sub");
    git(p, &["commit", "-q", "-m", "with gitlink"]);
    gitlink("2222222222222222222222222222222222222222", "vendor/sub");
    gitlink("3333333333333333333333333333333333333333", "deps/x/lib");
    git(p, &["commit", "-q", "-m", "bump and add"]);
    d
}

#[tokio::test]
async fn submodules_are_skipped_and_their_paths_reported() {
    if !have_git() {
        return;
    }
    let d = repo_with_gitlinks();
    let p = d.path();
    let repo = new_repo();
    let r = import(&repo, &p.join(".git"), "HEAD", &ImportOptions::default())
        .await
        .unwrap();
    // Three gitlink updates, two distinct paths.
    assert_eq!(r.submodules_skipped, 3);
    assert_eq!(r.submodule_paths, ["deps/x/lib", "vendor/sub"]);
    assert_eq!(r.submodule_paths_omitted, 0);
    assert_eq!(repo.list_files(r.head.unwrap(), "").await.unwrap().len(), 1);
    let w = r.submodule_warning().unwrap();
    assert!(w.contains("2 submodule paths were not imported"), "{w}");
    assert!(w.contains("\n  deps/x/lib\n  vendor/sub\n"), "{w}");
    assert!(w.contains("export"), "{w}");
}

#[tokio::test]
async fn import_warns_about_dropped_submodules_on_stderr() {
    if !have_git() {
        return;
    }
    let d = repo_with_gitlinks();
    let mut c = Command::new(env!("CARGO_BIN_EXE_leep-git"));
    for (k, _) in std::env::vars() {
        if k.starts_with("LEEP_") {
            c.env_remove(k);
        }
    }
    let out = c
        .args([
            "import",
            "--meta",
            "mem://",
            "--blobs",
            "mem://",
            "--git-dir",
        ])
        .arg(d.path())
        .output()
        .unwrap();
    assert!(out.status.success());
    let (stdout, stderr) = (
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    assert!(stdout.contains("3 submodules skipped"), "{stdout}");
    assert!(!stdout.contains("vendor/sub"), "{stdout}");
    assert!(stderr.contains("  vendor/sub\n"), "{stderr}");
    assert!(stderr.contains("will not contain them"), "{stderr}");

    // Nothing to say without submodules.
    let plain = init();
    write(plain.path(), "a", "1\n");
    commit(plain.path(), "plain");
    let mut c = Command::new(env!("CARGO_BIN_EXE_leep-git"));
    for (k, _) in std::env::vars() {
        if k.starts_with("LEEP_") {
            c.env_remove(k);
        }
    }
    let out = c
        .args([
            "import",
            "--meta",
            "mem://",
            "--blobs",
            "mem://",
            "--git-dir",
        ])
        .arg(plain.path())
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(!String::from_utf8_lossy(&out.stderr).contains("submodule"));
}

#[test]
fn the_submodule_warning_caps_its_list() {
    let r = ImportReport {
        submodules_skipped: 1005,
        submodule_paths: (0..SUBMODULE_PATHS_KEPT)
            .map(|i| format!("s/{i}"))
            .collect(),
        submodule_paths_omitted: 5,
        ..Default::default()
    };
    let w = r.submodule_warning().unwrap();
    assert!(w.contains("1005 submodule paths were not imported"), "{w}");
    assert!(w.contains("\n  and 5 more\n"), "{w}");
    assert_eq!(w.lines().count(), SUBMODULE_PATHS_KEPT + 3);
    assert!(ImportReport::default().submodule_warning().is_none());
}

#[tokio::test]
async fn round_trip_is_byte_exact() {
    let d = linear_fixture();
    let p = d.path();
    // Merge plus a non-UTC timezone, to exercise header fidelity.
    git(p, &["checkout", "-q", "-b", "side", "HEAD~1"]);
    write(p, "side.txt", "side\n");
    git(p, &["add", "-A"]);
    git_env(p, &["commit", "-q", "-m", "side"], 1_700_001_000, "+0530");
    git(p, &["checkout", "-q", "main"]);
    git_env(
        p,
        &["merge", "-q", "--no-ff", "-m", "merge", "side"],
        1_700_002_000,
        "-0800",
    );

    let repo = new_repo();
    let r = import(&repo, &p.join(".git"), "main", &ImportOptions::default())
        .await
        .unwrap();
    let out = tempfile::tempdir().unwrap();
    let bare = out.path().join("out.git");
    let e = export(
        &repo,
        r.head.unwrap(),
        &bare,
        "main",
        &ExportOptions::default(),
    )
    .await
    .unwrap();
    assert_eq!(e.commits_written, 6);

    let want = git(p, &["rev-list", "--topo-order", "main"]);
    let got = git(&bare, &["rev-list", "--topo-order", "main"]);
    assert_eq!(want, got);
    assert_eq!(
        git(p, &["rev-parse", "main"]),
        git(&bare, &["rev-parse", "main"])
    );
    git(&bare, &["fsck", "--strict"]);

    // Exporting again is a no-op.
    let e2 = export(
        &repo,
        r.head.unwrap(),
        &bare,
        "main",
        &ExportOptions::default(),
    )
    .await
    .unwrap();
    assert_eq!(e2.commits_written, 0);
}

/// Write a commit object from raw bytes, so a test can use headers git's
/// own porcelain would not produce (`-0000`, non-UTF-8 text).
fn raw_commit(dir: &Path, parent: Option<&str>, headers: &[&[u8]], message: &[u8]) -> String {
    use std::io::Write;
    let tree = git(dir, &["write-tree"]);
    let mut body = format!("tree {tree}\n").into_bytes();
    if let Some(p) = parent {
        body.extend(format!("parent {p}\n").bytes());
    }
    for h in headers {
        body.extend_from_slice(h);
        body.push(b'\n');
    }
    body.push(b'\n');
    body.extend_from_slice(message);
    let mut child = Command::new("git")
        .args(["hash-object", "-t", "commit", "-w", "--stdin"])
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(&body).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

/// Import `main` of `src`, export it into a fresh bare repo and return it.
async fn re_export(src: &Path, commits: usize) -> tempfile::TempDir {
    let repo = new_repo();
    let r = import(&repo, &src.join(".git"), "main", &ImportOptions::default())
        .await
        .unwrap();
    let out = tempfile::tempdir().unwrap();
    let e = export(
        &repo,
        r.head.unwrap(),
        &out.path().join("out.git"),
        "main",
        &ExportOptions::default(),
    )
    .await
    .unwrap();
    assert_eq!(e.commits_written, commits);
    out
}

fn assert_same_history(src: &Path, out: &tempfile::TempDir) {
    let bare = out.path().join("out.git");
    assert_eq!(
        git(src, &["rev-list", "--topo-order", "main"]),
        git(&bare, &["rev-list", "--topo-order", "main"])
    );
}

#[tokio::test]
async fn negative_zero_timezone_round_trips() {
    // `-0000` is "UTC, offset unknown"; hg-git and fast-import tools write it.
    let d = init();
    let p = d.path();
    write(p, "a.txt", "a\n");
    git(p, &["add", "-A"]);
    let c1 = raw_commit(
        p,
        None,
        &[
            b"author Ada <ada@example.com> 1700000000 -0000",
            b"committer Grace <grace@example.com> 1700000001 +0000",
        ],
        b"one\n",
    );
    let c2 = raw_commit(
        p,
        Some(&c1),
        &[
            b"author Ada <ada@example.com> 1700000002 +0000",
            b"committer Grace <grace@example.com> 1700000003 -0000",
        ],
        b"two\n",
    );
    git(p, &["update-ref", "refs/heads/main", &c2]);
    let out = re_export(p, 2).await;
    assert_same_history(p, &out);
}

#[tokio::test]
async fn non_utf8_commit_round_trips() {
    let d = init();
    let p = d.path();
    write(p, "a.txt", "a\n");
    git(p, &["add", "-A"]);
    let c1 = raw_commit(
        p,
        None,
        &[
            b"author Jos\xe9 <jose@example.com> 1700000000 +0100",
            b"committer Ren\xe9e <renee@example.com> 1700000001 +0100",
            b"encoding ISO-8859-1",
            b"x-note caf\xe9",
        ],
        b"caf\xe9 au lait\n",
    );
    let c2 = raw_commit(
        p,
        Some(&c1),
        &[
            b"author Ada <ada@example.com> 1700000002 +0000",
            b"committer Ada <ada@example.com> 1700000002 +0000",
        ],
        b"child of a Latin-1 commit\n",
    );
    git(p, &["update-ref", "refs/heads/main", &c2]);
    let out = re_export(p, 2).await;
    assert_same_history(p, &out);
}

fn native(
    parents: Vec<ChangesetId>,
    msg: &str,
    changes: BTreeMap<RepoPath, FileChange>,
    extra: BTreeMap<String, String>,
) -> Changeset {
    Changeset {
        parents,
        author: "Bot <bot@example.com>".into(),
        timestamp: 1_750_000_000,
        message: msg.into(),
        changes,
        extra,
    }
}

async fn put_file(repo: &Repo, path: &str, data: &str, kind: FileKind) -> (RepoPath, FileChange) {
    let content = repo
        .blobs()
        .put(Bytes::from(data.to_string()))
        .await
        .unwrap();
    (
        RepoPath::new(path).unwrap(),
        FileChange::Modify {
            content,
            kind,
            size: data.len() as u64,
        },
    )
}

#[tokio::test]
async fn export_native_changesets() {
    let repo = new_repo();
    let c1 = repo
        .create_changeset(native(
            vec![],
            "initial\n",
            BTreeMap::from([
                put_file(&repo, "README.md", "hi\n", FileKind::Regular).await,
                put_file(
                    &repo,
                    "src/deep/main.rs",
                    "fn main() {}\n",
                    FileKind::Regular,
                )
                .await,
                put_file(&repo, "bin/tool", "#!/bin/sh\n", FileKind::Executable).await,
                put_file(&repo, "link", "README.md", FileKind::Symlink).await,
                // Names that stress git's tree ordering.
                put_file(&repo, "a.b", "x", FileKind::Regular).await,
                put_file(&repo, "a/c", "y", FileKind::Regular).await,
            ]),
            BTreeMap::new(),
        ))
        .await
        .unwrap();
    let c2 = repo
        .create_changeset(native(
            vec![c1],
            "second",
            BTreeMap::from([
                (RepoPath::new("README.md").unwrap(), FileChange::Delete),
                put_file(&repo, "src/lib.rs", "pub fn f() {}\n", FileKind::Regular).await,
            ]),
            BTreeMap::from([
                ("agent.model".to_string(), "test-model".to_string()),
                ("agent.session_id".to_string(), "s-1".to_string()),
                ("review.by".to_string(), "someone".to_string()),
            ]),
        ))
        .await
        .unwrap();

    for trailers in [false, true] {
        let out = tempfile::tempdir().unwrap();
        let bare = out.path().join("n.git");
        let e = export(
            &repo,
            c2,
            &bare,
            "trunk",
            &ExportOptions {
                provenance_trailers: trailers,
            },
        )
        .await
        .unwrap();
        assert!(e.commits_written >= 1);
        git(&bare, &["fsck", "--strict"]);
        assert_eq!(git(&bare, &["rev-list", "--count", "trunk"]), "2");
        assert_eq!(
            git(&bare, &["log", "-1", "--format=%an <%ae>", "trunk"]),
            "Bot <bot@example.com>"
        );
        let files = git(&bare, &["ls-tree", "-r", "--name-only", "trunk"]);
        assert_eq!(
            files.lines().collect::<Vec<_>>(),
            [
                "a.b",
                "a/c",
                "bin/tool",
                "link",
                "src/deep/main.rs",
                "src/lib.rs"
            ]
        );
        let ls = git(&bare, &["ls-tree", "trunk", "bin/tool", "link"]);
        assert!(ls.contains("100755") && ls.contains("120000"), "{ls}");
        let body = git(&bare, &["log", "-1", "--format=%B", "trunk"]);
        if trailers {
            assert_eq!(
                body,
                "second\n\nLeep-Agent-Model: test-model\nLeep-Agent-Session-Id: s-1"
            );
        } else {
            assert_eq!(body, "second");
        }
        assert!(!body.contains("review"));
        let first = git(&bare, &["log", "--format=%B", "trunk~1"]);
        assert_eq!(first, "initial");
    }
}

#[tokio::test]
async fn export_into_existing_repo_after_import_is_incremental() {
    let d = init();
    let p = d.path();
    write(p, "a", "1\n");
    commit(p, "one");
    let repo = new_repo();
    let r = import(&repo, &p.join(".git"), "HEAD", &ImportOptions::default())
        .await
        .unwrap();
    // Add a Leep-native child of the imported head, then export to a clone.
    let c = repo
        .create_changeset(native(
            vec![r.head.unwrap()],
            "native child\n",
            BTreeMap::from([put_file(&repo, "b", "2\n", FileKind::Regular).await]),
            BTreeMap::new(),
        ))
        .await
        .unwrap();
    git(p, &["branch", "-q", "leep"]);
    let e = export(&repo, c, &p.join(".git"), "leep", &ExportOptions::default())
        .await
        .unwrap();
    assert_eq!((e.commits_written, e.commits_skipped), (1, 1));
    git(p, &["fsck", "--strict"]);
    assert_eq!(git(p, &["rev-list", "--count", "leep"]), "2");
    assert_eq!(
        git(p, &["rev-parse", "leep~1"]),
        git(p, &["rev-parse", "main"])
    );
}

/// Commits made on github.com carry a `gpgsig` header; dropping it (or other
/// extra headers like `encoding`) would change every exported sha.
#[tokio::test]
async fn signed_commits_round_trip() {
    let d = init();
    write(d.path(), "a.txt", "one\n");
    commit(d.path(), "first");
    let tree = git(d.path(), &["rev-parse", "HEAD^{tree}"]);
    let parent = git(d.path(), &["rev-parse", "HEAD"]);
    let raw = format!(
        "tree {tree}\nparent {parent}\n\
         author Ada Lovelace <ada@example.com> 1700000100 +0530\n\
         committer GitHub <noreply@github.com> 1700000100 +0000\n\
         encoding UTF-8\n\
         gpgsig -----BEGIN PGP SIGNATURE-----\n \n wsFcBAABCAAQ\n =abcd\n -----END PGP SIGNATURE-----\n\
         \nsigned commit\n"
    );
    let path = d.path().join("raw-commit");
    std::fs::write(&path, raw).unwrap();
    let signed = git(
        d.path(),
        &["hash-object", "-t", "commit", "-w", path.to_str().unwrap()],
    );
    git(d.path(), &["update-ref", "refs/heads/main", &signed]);

    let repo = new_repo();
    let head = import(
        &repo,
        &d.path().join(".git"),
        "main",
        &ImportOptions::default(),
    )
    .await
    .unwrap()
    .head
    .unwrap();
    let out = tempfile::tempdir().unwrap();
    let bare = out.path().join("out.git");
    export(&repo, head, &bare, "main", &ExportOptions::default())
        .await
        .unwrap();
    assert_eq!(git(&bare, &["rev-parse", "main"]), signed);
    git(&bare, &["fsck", "--strict"]);
}

/// More commits than the importer decodes ahead, with contents that come
/// back again and again, so in-flight commits share blobs; plus merges.
#[tokio::test]
async fn long_history_with_repeated_blobs_matches_git() {
    let d = init();
    let p = d.path();
    for i in 0..60 {
        write(p, "flip.txt", if i % 2 == 0 { "even\n" } else { "odd\n" });
        write(p, &format!("dir{}/f.txt", i % 5), &format!("v{}\n", i % 3));
        commit(p, &format!("c{i}"));
        if i % 20 == 19 {
            git(p, &["checkout", "-q", "-b", &format!("side{i}"), "HEAD~3"]);
            write(p, &format!("side{i}.txt"), "side\n");
            commit(p, &format!("side {i}"));
            git(p, &["checkout", "-q", "-"]);
            git(p, &["merge", "-q", "--no-edit", &format!("side{i}")]);
        }
    }
    let repo = new_repo();
    let r = import(
        &repo,
        p.join(".git").as_path(),
        "HEAD",
        &ImportOptions::default(),
    )
    .await
    .unwrap();
    let expected: usize = git(p, &["rev-list", "--count", "HEAD"]).parse().unwrap();
    assert_eq!(r.commits_imported, expected);
    let head = r.head.unwrap();
    assert_matches_git(&repo, head, p, "HEAD").await;
    let mut id = head;
    for n in 1..=40 {
        id = repo.get_changeset(id).await.unwrap().parents[0];
        assert_matches_git(&repo, id, p, &format!("HEAD~{n}")).await;
    }
    // A rerun finds every commit mapped.
    let again = import(
        &repo,
        p.join(".git").as_path(),
        "HEAD",
        &ImportOptions::default(),
    )
    .await
    .unwrap();
    assert_eq!((again.commits_imported, again.head), (0, Some(head)));
}

/// Exporting changesets a changeset sweep condemned rescues them before
/// their mirror map rows name them (ADR 0059).
#[tokio::test]
async fn export_rescues_condemned_changesets_before_mapping_them() {
    use leep_core::MetaStore;
    use leep_derive::changeset_gc::{fence_flag_key, CS_CONDEMNED, CS_RESCUE, GC_FENCE_ACTIVE};

    let blobs = Arc::new(MemoryBlobStore::new());
    let meta = Arc::new(MemoryMetaStore::new());
    let repo = Repo::new(blobs.clone(), meta.clone());
    let mut parent = None;
    let mut ids = Vec::new();
    for (i, name) in ["base", "a", "b"].into_iter().enumerate() {
        let data = Bytes::from(format!("{name}\n"));
        let content = repo.put_blob(data.clone()).await.unwrap();
        let id = repo
            .create_changeset(Changeset {
                parents: parent.into_iter().collect(),
                author: "agent".into(),
                timestamp: i as i64,
                message: name.into(),
                changes: BTreeMap::from([(
                    RepoPath::new(format!("{name}.txt")).unwrap(),
                    FileChange::Modify {
                        content,
                        kind: FileKind::Regular,
                        size: data.len() as u64,
                    },
                )]),
                extra: BTreeMap::new(),
            })
            .await
            .unwrap();
        ids.push(id);
        parent = Some(id);
    }
    let (a, b) = (ids[1], ids[2]);
    // Condemn the stack and raise the flag, as a sweep's condemn would.
    let at = Bytes::copy_from_slice(&1_000i64.to_be_bytes());
    for id in [a, b] {
        meta.put_derived(CS_CONDEMNED, &id.0, at.clone())
            .await
            .unwrap();
    }
    meta.put_derived(GC_FENCE_ACTIVE, &fence_flag_key(), at.clone())
        .await
        .unwrap();

    // A process that has not read the flag yet; `repo` cached it down
    // while creating the stack.
    let repo = Repo::new(blobs, meta.clone());
    let out = tempfile::tempdir().unwrap();
    let r = export(
        &repo,
        b,
        &out.path().join("out.git"),
        "main",
        &ExportOptions::default(),
    )
    .await
    .unwrap();
    assert_eq!(r.commits_written, 3);
    for id in [a, b] {
        assert_eq!(
            meta.get_derived(CS_RESCUE, &id.0).await.unwrap(),
            Some(at.clone()),
            "{id} rescued"
        );
    }
    assert_eq!(
        meta.get_derived(CS_RESCUE, &ids[0].0).await.unwrap(),
        None,
        "a live changeset needs no rescue"
    );
}

#[tokio::test]
async fn import_of_a_shallow_clone_fails_cleanly() {
    if !have_git() {
        return;
    }
    let full = init();
    for n in 0..3 {
        write(full.path(), "a", &format!("{n}\n"));
        commit(full.path(), &format!("c{n}"));
    }
    let shallow = tempfile::tempdir().unwrap();
    let url = format!("file://{}", full.path().display());
    git(
        shallow.path(),
        &["clone", "-q", "--depth", "1", &url, "clone"],
    );
    let clone = shallow.path().join("clone");

    let err = import(&new_repo(), &clone, "HEAD", &ImportOptions::default())
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("shallow"), "{err}");
    assert!(err.contains("git fetch --unshallow"), "{err}");

    let mut c = Command::new(env!("CARGO_BIN_EXE_leep-git"));
    for (k, _) in std::env::vars() {
        if k.starts_with("LEEP_") {
            c.env_remove(k);
        }
    }
    let out = c
        .env("RUST_BACKTRACE", "1")
        .args([
            "import",
            "--meta",
            "mem://",
            "--blobs",
            "mem://",
            "--git-dir",
        ])
        .arg(&clone)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.starts_with("error: "), "{stderr}");
    assert!(stderr.contains("git fetch --unshallow"), "{stderr}");
    assert!(!stderr.contains("backtrace"), "{stderr}");

    // After unshallowing, the whole history imports.
    git(&clone, &["fetch", "-q", "--unshallow"]);
    let r = import(&new_repo(), &clone, "HEAD", &ImportOptions::default())
        .await
        .unwrap();
    assert_eq!(r.commits_imported, 3);
}

/// Every imported commit, its tree and its blobs get their own git ids
/// back from the derived maps (ADR 0090): no export, no recorded mapping.
async fn assert_derived_ids_are_gits(repo: &Repo, dir: &Path) {
    use leep_derive::git_map::GitObject;
    let shas = git(dir, &["rev-list", "main"]);
    for sha in shas.lines() {
        let key = leep_core::Hash::of_object("git-commit", &hex(sha));
        let id = repo
            .meta()
            .get_derived(leep_git::GIT_TO_LEEP, &key)
            .await
            .unwrap()
            .expect("imported");
        let id = ChangesetId(leep_core::Hash(id.as_ref().try_into().unwrap()));
        let oid = repo.git_commit_id(id).await.unwrap();
        assert_eq!(oid.to_string(), sha);
        assert_eq!(
            repo.git_object(&oid).await.unwrap(),
            Some(GitObject::Commit(id))
        );
        let root = repo.root_tree(id).await.unwrap();
        let tree = repo.git_tree_id(root).await.unwrap();
        assert_eq!(
            tree.to_string(),
            git(dir, &["rev-parse", &format!("{sha}^{{tree}}")])
        );
    }
    for line in git(dir, &["ls-tree", "-r", "main"]).lines() {
        let (meta, path) = line.split_once('\t').unwrap();
        let blob = meta.split(' ').nth(2).unwrap();
        let data = Command::new("git")
            .args(["cat-file", "blob", blob])
            .current_dir(dir)
            .output()
            .unwrap()
            .stdout;
        let hash = leep_core::Hash::of_blob(&data);
        let ids = repo.git_blob_ids(&[hash]).await.unwrap();
        assert_eq!(ids[0].to_string(), blob, "{path}");
        assert_eq!(
            repo.git_object(&ids[0]).await.unwrap(),
            Some(GitObject::Blob(hash))
        );
    }
}

fn hex(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

#[tokio::test]
async fn derived_git_ids_equal_the_imported_history() {
    let d = linear_fixture();
    let p = d.path();
    git(p, &["checkout", "-q", "-b", "side", "HEAD~1"]);
    write(p, "side.txt", "side\n");
    git(p, &["add", "-A"]);
    git_env(p, &["commit", "-q", "-m", "side"], 1_700_001_000, "+0530");
    git(p, &["checkout", "-q", "main"]);
    git_env(
        p,
        &["merge", "-q", "--no-ff", "-m", "merge", "side"],
        1_700_002_000,
        "-0800",
    );
    // A commit git's porcelain would not write: `-0000` and Latin-1.
    write(p, "z.txt", "z\n");
    git(p, &["add", "-A"]);
    let head = git(p, &["rev-parse", "main"]);
    let odd = raw_commit(
        p,
        Some(&head),
        &[
            b"author Jos\xe9 <jose@example.com> 1700000000 -0000",
            b"committer Ren\xe9e <renee@example.com> 1700000001 +0100",
            b"encoding ISO-8859-1",
        ],
        b"caf\xe9\n",
    );
    git(p, &["update-ref", "refs/heads/main", &odd]);

    let repo = new_repo();
    import(&repo, &p.join(".git"), "main", &ImportOptions::default())
        .await
        .unwrap();
    assert_derived_ids_are_gits(&repo, p).await;
    // From a cold store: the same ids with every git row dropped.
    for k in ["git-blob-v1", "git-tree-v1", "git-commit-v1", "git-oid-v1"] {
        repo.meta().delete_derived_kind(k).await.unwrap();
    }
    let fresh = Repo::new(repo.blobs().clone(), repo.meta().clone());
    assert_derived_ids_are_gits(&fresh, p).await;
}

/// `leep-git export` of a store that recorded its commit style writes the
/// commits the store's git maps derive; one whose flags disagree is refused.
#[tokio::test]
async fn export_follows_the_recorded_style() {
    let repo = new_repo();
    let c1 = repo
        .create_changeset(native(
            vec![],
            "initial\n",
            BTreeMap::from([put_file(&repo, "README.md", "hi\n", FileKind::Regular).await]),
            BTreeMap::from([("agent.model".to_string(), "m".to_string())]),
        ))
        .await
        .unwrap();
    repo.set_git_style(leep_gitobj::CommitStyle::default())
        .await
        .unwrap();
    let out = tempfile::tempdir().unwrap();
    let bare = out.path().join("s.git");
    let e = export(&repo, c1, &bare, "main", &ExportOptions::default())
        .await
        .unwrap();
    assert_eq!(e.head, Some(repo.git_commit_id(c1).await.unwrap()));
    let body = git(&bare, &["log", "-1", "--format=%B", "main"]);
    assert_eq!(body, format!("initial\n\nLeep-Changeset: {c1}"));
    git(&bare, &["fsck", "--strict"]);

    let other = tempfile::tempdir().unwrap();
    let err = export(
        &repo,
        c1,
        &other.path().join("p.git"),
        "main",
        &ExportOptions {
            provenance_trailers: true,
        },
    )
    .await
    .unwrap_err();
    assert!(
        err.to_string().contains("drop --provenance-trailers"),
        "{err}"
    );
}

/// An import that moves a ref while a sweep runs rescues the rebase chains
/// of the new head's landed-copy window, as any ref move does (ADR 0059
/// root 3): `x`, a copy of the copy `m` of `o`, comes into `main`'s window
/// through a git commit on it, so `m` and `o`, condemned while no head's
/// window held `x`, must be rescued, though neither is an ancestor of the
/// head.
#[tokio::test]
async fn an_import_rescues_the_chains_its_ref_move_brings_in() {
    use leep_core::api::RebaseResponse;
    use leep_core::MetaStore;
    use leep_derive::changeset_gc::{fence_flag_key, CS_CONDEMNED, CS_RESCUE, GC_FENCE_ACTIVE};

    let blobs = Arc::new(MemoryBlobStore::new());
    let meta = Arc::new(MemoryMetaStore::new());
    let repo = Repo::new(blobs.clone(), meta.clone());
    let make = |parent: Option<ChangesetId>, name: &'static str, t: i64| {
        let repo = repo.clone();
        async move {
            let data = Bytes::from(format!("{name}\n"));
            let content = repo.put_blob(data.clone()).await.unwrap();
            repo.create_changeset(Changeset {
                parents: parent.into_iter().collect(),
                author: "agent".into(),
                timestamp: t,
                message: name.into(),
                changes: BTreeMap::from([(
                    RepoPath::new(format!("{name}.txt")).unwrap(),
                    FileChange::Modify {
                        content,
                        kind: FileKind::Regular,
                        size: data.len() as u64,
                    },
                )]),
                extra: BTreeMap::new(),
            })
            .await
            .unwrap()
        }
    };
    let base = make(None, "base", 0).await;
    let a = make(Some(base), "a", 1).await;
    let b = make(Some(a), "b", 2).await;
    let o = make(Some(base), "o", 3).await;
    let copy = |cs: ChangesetId, onto: ChangesetId| {
        let repo = repo.clone();
        async move {
            match repo.rebase(cs, onto).await.unwrap() {
                RebaseResponse::Rebased { id } => id,
                other => panic!("{other:?}"),
            }
        }
    };
    let m = copy(o, a).await;
    let x = copy(m, b).await;
    assert!(meta.cas_ref("main", None, Some(b)).await.unwrap());

    let out = tempfile::tempdir().unwrap();
    let bare = out.path().join("out.git");
    export(&repo, x, &bare, "main", &ExportOptions::default())
        .await
        .unwrap();
    let work = out.path().join("work");
    git(out.path(), &["clone", "-q", "out.git", "work"]);
    write(&work, "y.txt", "y");
    commit(&work, "y");

    // Condemn the chain and raise the flag, as a sweep's condemn would.
    let at = Bytes::copy_from_slice(&1_000i64.to_be_bytes());
    for id in [m, o] {
        meta.put_derived(CS_CONDEMNED, &id.0, at.clone())
            .await
            .unwrap();
    }
    meta.put_derived(GC_FENCE_ACTIVE, &fence_flag_key(), at.clone())
        .await
        .unwrap();

    let repo = Repo::new(blobs, meta.clone());
    let opts = ImportOptions {
        set_ref: Some("main".into()),
        ..Default::default()
    };
    let r = import(&repo, &work, "main", &opts).await.unwrap();
    assert_eq!(r.commits_imported, 1, "{r:?}");
    assert_eq!(meta.get_ref("main").await.unwrap(), r.head);
    for id in [m, o] {
        assert_eq!(
            meta.get_derived(CS_RESCUE, &id.0).await.unwrap(),
            Some(at.clone()),
            "{id} rescued"
        );
    }
}

/// The git-to-leep row of an imported commit, without its leep-to-git one:
/// what an import killed between the two left, before both went in the
/// changeset's own write. Only the second row makes the changeset a GC root.
async fn halve_map(repo: &Repo, id: ChangesetId) {
    let n = repo
        .meta()
        .delete_derived_keys(&[leep_git::LEEP_TO_GIT], &[id.0])
        .await
        .unwrap();
    assert_eq!(n, 1);
}

async fn has_map_to_git(repo: &Repo, id: ChangesetId) -> bool {
    let row = repo.meta().get_derived(leep_git::LEEP_TO_GIT, &id.0);
    row.await.unwrap().is_some()
}

/// A clock a day ahead, so nothing is young, whose first sleep waits for
/// the test: collect sleeps between batches.
struct SteppedClock {
    now: std::sync::atomic::AtomicI64,
    slept: std::sync::atomic::AtomicBool,
    asleep: tokio::sync::Notify,
    wake: tokio::sync::Notify,
}

impl SteppedClock {
    fn new() -> Self {
        use leep_derive::gc::Clock;
        SteppedClock {
            now: (leep_derive::gc::SystemClock.now() + 86_400).into(),
            slept: false.into(),
            asleep: tokio::sync::Notify::new(),
            wake: tokio::sync::Notify::new(),
        }
    }

    fn advance(&self, secs: i64) {
        self.now
            .fetch_add(secs, std::sync::atomic::Ordering::SeqCst);
    }
}

#[async_trait::async_trait]
impl leep_derive::gc::Clock for SteppedClock {
    fn now(&self) -> i64 {
        self.now.load(std::sync::atomic::Ordering::SeqCst)
    }

    async fn sleep(&self, _: std::time::Duration) {
        if !self.slept.swap(true, std::sync::atomic::Ordering::SeqCst) {
            self.asleep.notify_one();
            self.wake.notified().await;
        }
    }
}

fn sweep_options() -> leep_derive::changeset_sweep::SweepOptions {
    leep_derive::changeset_sweep::SweepOptions {
        grace: std::time::Duration::ZERO,
        batch: 1,
        rate: 1,
        ..Default::default()
    }
}

/// `main` either does not exist or names a stored changeset.
async fn assert_main_is_stored(repo: &Repo) {
    if let Some(id) = repo.meta().get_ref("main").await.unwrap() {
        assert!(
            repo.meta().get_changeset(&id).await.unwrap().is_some(),
            "main names {id}, which is not stored"
        );
    }
}

/// A control for the half-map tests: with both rows written, a sweep keeps
/// the imported changeset. It passes without the fix too.
#[tokio::test]
async fn a_whole_map_keeps_an_imported_changeset_from_a_sweep() {
    use leep_derive::changeset_sweep::condemn;
    let d = init();
    write(d.path(), "a.txt", "1");
    commit(d.path(), "one");
    let repo = new_repo();
    import(&repo, d.path(), "main", &ImportOptions::default())
        .await
        .unwrap();
    let r = condemn(&repo, &sweep_options(), &SteppedClock::new())
        .await
        .unwrap();
    assert_eq!((r.stored, r.unreachable, r.condemned), (1, 0, 0), "{r:?}");
}

#[tokio::test]
async fn an_import_sets_no_ref_to_a_changeset_already_swept() {
    use leep_derive::changeset_sweep::{collect, condemn};
    let d = init();
    write(d.path(), "a.txt", "1");
    commit(d.path(), "one");
    let repo = new_repo();
    let head = import(&repo, d.path(), "main", &ImportOptions::default())
        .await
        .unwrap()
        .head
        .unwrap();
    halve_map(&repo, head).await;

    let clock = SteppedClock::new();
    // Nothing to wait for here.
    clock.slept.store(true, std::sync::atomic::Ordering::SeqCst);
    let opts = sweep_options();
    condemn(&repo, &opts, &clock).await.unwrap();
    clock.advance(3600);
    let swept = collect(&repo, &opts, &clock).await.unwrap();
    assert_eq!(swept.deleted, 1, "{swept:?}");

    let opts = ImportOptions {
        set_ref: Some("main".into()),
        ..Default::default()
    };
    let again = import(&repo, d.path(), "main", &opts).await.unwrap();
    assert_eq!((again.commits_imported, again.commits_skipped), (1, 0));
    assert_eq!(repo.meta().get_ref("main").await.unwrap(), again.head);
    assert_main_is_stored(&repo).await;
    assert!(has_map_to_git(&repo, again.head.unwrap()).await);
}

/// Half a map is completed in place, for the head and for the parent of a
/// new commit, and the changeset keeps its id.
#[tokio::test]
async fn an_import_completes_half_a_map() {
    use leep_derive::changeset_sweep::condemn;
    let d = init();
    write(d.path(), "a.txt", "1");
    commit(d.path(), "one");
    let repo = new_repo();
    let opts = ImportOptions::default();
    let one = import(&repo, d.path(), "main", &opts).await.unwrap();
    let id = one.head.unwrap();

    halve_map(&repo, id).await;
    let r = import(&repo, d.path(), "main", &opts).await.unwrap();
    assert_eq!(
        (r.commits_imported, r.commits_skipped, r.maps_completed),
        (0, 1, 1)
    );
    assert_eq!(r.head, Some(id));
    assert!(has_map_to_git(&repo, id).await);
    let c = condemn(&repo, &sweep_options(), &SteppedClock::new())
        .await
        .unwrap();
    assert_eq!(c.condemned, 0, "{c:?}");

    halve_map(&repo, id).await;
    write(d.path(), "a.txt", "2");
    commit(d.path(), "two");
    let r = import(&repo, d.path(), "main", &opts).await.unwrap();
    assert_eq!(
        (r.commits_imported, r.commits_skipped, r.maps_completed),
        (1, 1, 1)
    );
    let two = repo.meta().get_changeset(&r.head.unwrap()).await.unwrap();
    assert_eq!(two.unwrap().parents, [id]);
    assert!(has_map_to_git(&repo, id).await);

    let r = import(&repo, d.path(), "main", &opts).await.unwrap();
    assert_eq!((r.commits_skipped, r.maps_completed), (1, 0));
}

#[tokio::test]
async fn an_import_during_a_collect_keeps_the_head_it_sets() {
    use leep_derive::changeset_sweep::{collect, condemn};
    let d = init();
    write(d.path(), "a.txt", "1");
    commit(d.path(), "one");
    let (blobs, meta) = (
        Arc::new(MemoryBlobStore::new()),
        Arc::new(MemoryMetaStore::new()),
    );
    let repo = Repo::new(blobs.clone(), meta.clone());
    let head = import(&repo, d.path(), "main", &ImportOptions::default())
        .await
        .unwrap()
        .head
        .unwrap();
    halve_map(&repo, head).await;
    // A child, which collect deletes in a batch of its own before its parent.
    let mut child = repo.meta().get_changeset(&head).await.unwrap().unwrap();
    child.parents = vec![head];
    child.message = "child".into();
    child.changes.clear();
    child.extra.clear();
    repo.create_changeset(child).await.unwrap();

    let clock = SteppedClock::new();
    let opts = sweep_options();
    let c = condemn(&repo, &opts, &clock).await.unwrap();
    assert_eq!(c.condemned, 2, "{c:?}");
    clock.advance(3600);

    // `leep-git import` is a process of its own, with its own handle.
    let other = Repo::new(blobs, meta);
    let importing = async {
        clock.asleep.notified().await;
        let opts = ImportOptions {
            set_ref: Some("main".into()),
            ..Default::default()
        };
        let r = import(&other, d.path(), "main", &opts).await;
        clock.wake.notify_one();
        r
    };
    let (swept, imported) = tokio::time::timeout(std::time::Duration::from_secs(60), async {
        tokio::join!(collect(&repo, &opts, &clock), importing)
    })
    .await
    .expect("collect never slept between its batches");
    let swept = swept.unwrap();
    assert_eq!((swept.deleted, swept.abandoned), (1, 1), "{swept:?}");
    let imported = imported.unwrap();
    assert_eq!((imported.head, imported.maps_completed), (Some(head), 1));
    assert_eq!(repo.meta().get_ref("main").await.unwrap(), Some(head));
    assert_main_is_stored(&repo).await;
}

/// An export that creates its repository puts HEAD on the exported branch,
/// not on the machine's `init.defaultBranch`, so a clone checks it out. A
/// repository that existed keeps the HEAD its user chose.
#[tokio::test]
async fn an_export_puts_a_new_head_on_its_branch_and_keeps_a_chosen_one() {
    let blobs = Arc::new(MemoryBlobStore::new());
    let meta = Arc::new(MemoryMetaStore::new());
    let repo = Repo::new(blobs, meta);
    let make = |parent: Option<ChangesetId>, name: &'static str| {
        let repo = repo.clone();
        async move {
            let data = Bytes::from(format!("{name}\n"));
            let content = repo.put_blob(data.clone()).await.unwrap();
            repo.create_changeset(Changeset {
                parents: parent.into_iter().collect(),
                author: "agent".into(),
                timestamp: 0,
                message: name.into(),
                changes: BTreeMap::from([(
                    RepoPath::new(format!("{name}.txt")).unwrap(),
                    FileChange::Modify {
                        content,
                        kind: FileKind::Regular,
                        size: data.len() as u64,
                    },
                )]),
                extra: BTreeMap::new(),
            })
            .await
            .unwrap()
        }
    };
    let a = make(None, "a").await;
    let b = make(Some(a), "b").await;

    let out = tempfile::tempdir().unwrap();
    let bare = out.path().join("out.git");
    // A name that is nobody's default branch.
    export(&repo, a, &bare, "trunk", &ExportOptions::default())
        .await
        .unwrap();
    assert_eq!(
        git(&bare, &["symbolic-ref", "HEAD"]).trim(),
        "refs/heads/trunk"
    );
    git(out.path(), &["clone", "-q", "out.git", "work"]);
    let work = out.path().join("work");
    assert_eq!(
        git(&work, &["rev-parse", "--abbrev-ref", "HEAD"]).trim(),
        "trunk"
    );
    assert_eq!(std::fs::read_to_string(work.join("a.txt")).unwrap(), "a\n");

    // The user points HEAD elsewhere; the next export leaves it there.
    git(&bare, &["symbolic-ref", "HEAD", "refs/heads/other"]);
    let r = export(&repo, b, &bare, "trunk", &ExportOptions::default())
        .await
        .unwrap();
    assert_eq!(
        git(&bare, &["symbolic-ref", "HEAD"]).trim(),
        "refs/heads/other"
    );
    assert_eq!(
        git(&bare, &["rev-parse", "refs/heads/trunk"]).trim(),
        r.head.unwrap().to_string()
    );

    // A branch git cannot name creates no repository.
    let none = out.path().join("none.git");
    let err = export(&repo, a, &none, "bad..name", &ExportOptions::default())
        .await
        .unwrap_err();
    assert!(err.to_string().contains("bad..name"), "{err}");
    assert!(!none.exists());
}
