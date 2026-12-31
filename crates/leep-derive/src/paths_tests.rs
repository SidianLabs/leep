//! Paths and prefixes with empty or `.` components answer as the path they
//! name, and a path that needs no cleaning keeps the cursors it had.

use leep_core::{ChangesetId, FileKind};

use crate::derived::{self, HistoryTree};
use crate::history::LogParams;
use crate::search::tests::{commit_files, Files};
use crate::Repo;

fn files(v: &str, paths: &[&str]) -> Files {
    paths
        .iter()
        .map(|p| {
            let text = format!("{v} {p}\n").into_bytes();
            (p.to_string(), (text, FileKind::Regular))
        })
        .collect()
}

/// `src/lib/a.rs`, `src/lib/b.rs`, `src/c.rs` and `top.rs`, then a second
/// changeset that changes the three under `src`.
async fn two() -> (Repo, ChangesetId, ChangesetId) {
    let r = crate::tests::repo();
    let all = ["src/lib/a.rs", "src/lib/b.rs", "src/c.rs", "top.rs"];
    let c1 = commit_files(&r, &[], &files("one", &all)).await;
    let c2 = commit_files(&r, &[c1], &files("two", &all[..3])).await;
    derived::derive::<HistoryTree>(&r, c2).await.unwrap();
    (r, c1, c2)
}

fn log_params(path: &str) -> LogParams {
    LogParams {
        path: Some(path.to_string()),
        ..LogParams::default()
    }
}

/// Everything a path reaches, as one comparable text: the tree listing,
/// the file list and diff whole and in pages of one, the log, provenance
/// and the last change.
async fn answers(r: &Repo, c1: ChangesetId, c2: ChangesetId, path: &str) -> String {
    let dir = r.list_dir(c2, path).await;
    let files = r.list_files_page(c2, path, None, None).await;
    let files1 = r.list_files_page(c2, path, Some(1), None).await;
    let files2 = match &files1 {
        Ok(p) => match &p.next {
            Some(n) => Some(r.list_files_page(c2, path, Some(1), Some(n)).await),
            None => None,
        },
        Err(_) => None,
    };
    let diff = r.diff_page(Some(c1), c2, path, None, None, None).await;
    let diff1 = r.diff_page(Some(c1), c2, path, None, Some(1), None).await;
    let log = r.log_page(c2, &log_params(path), 10, None).await;
    let log1 = r.log_page(c2, &log_params(path), 1, None).await;
    let prov = r.provenance(c2, Some(path), 100).await;
    let last = r.last_change(c2, path).await.map(|(i, more)| (i.id, more));
    format!(
        "dir {dir:?}\nfiles {files:?}\nfiles1 {files1:?}\nfiles2 {files2:?}\n\
         diff {diff:?}\ndiff1 {diff1:?}\nlog {log:?}\nlog1 {log1:?}\n\
         provenance {prov:?}\nlast {last:?}"
    )
}

#[tokio::test]
async fn dotted_paths_answer_as_the_path_they_name() {
    let (r, c1, c2) = two().await;
    for (plain, dotted) in [
        (
            "src/lib",
            &["./src/lib", "src//lib", "src/./lib", "/./src//lib/./"][..],
        ),
        ("src", &["./src", "src//", "/./src/."][..]),
        (
            "src/lib/a.rs",
            &["./src/lib/a.rs", "src//lib/a.rs", "src/./lib/a.rs"][..],
        ),
    ] {
        let want = answers(&r, c1, c2, plain).await;
        // Only the tree listing of a file is an error (404).
        let errors = want.matches("Err(").count();
        assert_eq!(
            errors,
            usize::from(plain.ends_with(".rs")),
            "{plain}: {want}"
        );
        for path in dotted {
            assert_eq!(
                answers(&r, c1, c2, path).await,
                want,
                "{path:?} as {plain:?}"
            );
        }
    }
    // `.` is the root: the whole listing and the whole log.
    for path in [".", "./", "/./"] {
        let files = r.list_files_page(c2, path, None, None).await.unwrap();
        assert_eq!(files, r.list_files_page(c2, "", None, None).await.unwrap());
        assert_eq!(r.list_dir(c2, path).await.unwrap().path, "");
        let log = r.log_page(c2, &log_params(path), 10, None).await.unwrap();
        assert_eq!(log.entries.len(), 2, "{path:?}");
    }
    // A followed file, by any spelling.
    let follow = |path: &str| LogParams {
        follow: true,
        ..log_params(path)
    };
    let want = r
        .log_page(c2, &follow("src/lib/a.rs"), 10, None)
        .await
        .unwrap();
    assert_eq!(want.entries.len(), 2);
    for path in ["./src/lib/a.rs", "src//lib/a.rs", "src/./lib/a.rs"] {
        let got = r.log_page(c2, &follow(path), 10, None).await.unwrap();
        assert_eq!(got, want, "{path:?}");
    }
}

/// The cursors of paths that need no more than their outer slashes trimmed,
/// as the code before normalising made them, byte for byte.
#[tokio::test]
async fn clean_paths_keep_their_cursors() {
    let (r, c1, c2) = two().await;
    // Files, diff and log cursors of a first page of one.
    let src = [
        "AQRnBd1YUBt8X0hIqh1o4jk0CHNyYy9jLnJz",
        "AQUcJlkD6WkgLc9Gfk2U4vFFCHNyYy9jLnJz",
        "AQHQ9nNxCFPFk0fY8EZ6io_NAAGsAYoyVe4B1xmT2LUSRtVS4PeGDwQ9OeXzFPR8fvpf8QAAAA",
    ];
    let lib = [
        "AQRGtKQewwl9xZBjsnwzEVeDDHNyYy9saWIvYS5ycw",
        "AQXTFWMs1HfsQJpcUrNtH0yoDHNyYy9saWIvYS5ycw",
        "AQG3pBK6CdkssMjSBh07hnQcAAGsAYoyVe4B1xmT2LUSRtVS4PeGDwQ9OeXzFPR8fvpf8QAAAA",
    ];
    // The dotted spellings now get the cursors of the path they name.
    for (path, want) in [
        ("src", src),
        ("/src/", src),
        ("./src", src),
        ("src/lib", lib),
        ("src/lib/", lib),
        ("src//lib", lib),
    ] {
        let files = r.list_files_page(c2, path, Some(1), None).await.unwrap();
        let diff = r
            .diff_page(Some(c1), c2, path, None, Some(1), None)
            .await
            .unwrap();
        let log = r.log_page(c2, &log_params(path), 1, None).await.unwrap();
        let got = [files.next, diff.next, log.next].map(Option::unwrap);
        assert_eq!(got, want, "{path:?}");
    }
}
