use std::collections::BTreeMap;
use std::collections::HashMap;
use std::sync::atomic::Ordering::SeqCst;
use std::sync::atomic::{AtomicU64, AtomicUsize};
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use leep_core::api::SearchResponse;
use leep_core::memory::{MemoryBlobStore, MemoryMetaStore};
use leep_core::{Changeset, ChangesetId, Error, FileChange, FileKind, Hash, RepoPath, TreeEntry};
use regex::RegexBuilder;

use super::index::{BLOB_KEYFRAME_KIND, BLOB_KIND, KEYFRAME_KIND, TREE_KIND};
use super::trigram::{BlobRow, Bloom, StoredBlob, TreeRow, MAX_INDEXED_BYTES};
use super::{SearchQuery, MAX_LIMIT};

use crate::Repo;

fn repo() -> Repo {
    Repo::new(
        Arc::new(MemoryBlobStore::new()),
        Arc::new(MemoryMetaStore::new()),
    )
}

type File<'a> = (&'a str, Option<&'a [u8]>);

async fn commit_kind(
    r: &Repo,
    parents: &[ChangesetId],
    files: &[File<'_>],
    kind: FileKind,
) -> ChangesetId {
    let mut changes = BTreeMap::new();
    for (p, c) in files {
        let change = match c {
            Some(data) => FileChange::Modify {
                content: r.blobs().put(Bytes::copy_from_slice(data)).await.unwrap(),
                kind,
                size: data.len() as u64,
            },
            None => FileChange::Delete,
        };
        changes.insert(RepoPath::new(*p).unwrap(), change);
    }
    r.create_changeset(Changeset {
        parents: parents.to_vec(),
        author: "t".into(),
        timestamp: 1,
        message: format!("c{}", parents.len()),
        changes,
        extra: BTreeMap::new(),
    })
    .await
    .unwrap()
}

async fn commit(r: &Repo, parents: &[ChangesetId], files: &[File<'_>]) -> ChangesetId {
    commit_kind(r, parents, files, FileKind::Regular).await
}

fn hits(r: &SearchResponse) -> Vec<(String, u64)> {
    r.matches
        .iter()
        .map(|m| (m.path.to_string(), m.line_number))
        .collect()
}

#[tokio::test]
async fn finds_lines_with_ranges_in_path_order() {
    let r = repo();
    let c = commit(
        &r,
        &[],
        &[
            ("a/b.txt", Some(b"nothing\nthe needle here\n")),
            ("a.txt", Some(b"needle needle\r\nx")),
            ("a-b", Some(b"last\nneedle")),
            ("z.bin", Some(b"needle\0binary")),
        ],
    )
    .await;
    let res = r.search(c, &SearchQuery::new("needle")).await.unwrap();
    assert_eq!(
        hits(&res),
        [
            ("a-b".into(), 2),
            ("a.txt".into(), 1),
            ("a/b.txt".into(), 2)
        ]
    );
    let ranges: Vec<(u32, u32)> = res.matches[1]
        .ranges
        .iter()
        .map(|r| (r.start, r.end))
        .collect();
    assert_eq!(ranges, [(0, 6), (7, 13)]);
    assert_eq!(res.matches[1].line, "needle needle");
    assert!(!res.truncated && res.stats.indexed);
    assert_eq!(res.stats.files_considered, 4);
    assert_eq!(res.stats.files_skipped, 1);
    assert_eq!(res.stats.files_scanned, 3);
}

#[tokio::test]
async fn case_insensitive_and_regex_queries() {
    let r = repo();
    let c = commit(
        &r,
        &[],
        &[
            ("a.rs", Some(b"fn Main() {}\nfn other() {}\n")),
            ("b.rs", Some(b"MAIN loop\nlet main = 1;\n")),
        ],
    )
    .await;
    let q = SearchQuery::new("main");
    assert_eq!(hits(&r.search(c, &q).await.unwrap()), [("b.rs".into(), 2)]);
    let q = SearchQuery {
        case_insensitive: true,
        ..SearchQuery::new("main")
    };
    assert_eq!(
        hits(&r.search(c, &q).await.unwrap()),
        [("a.rs".into(), 1), ("b.rs".into(), 1), ("b.rs".into(), 2)]
    );
    let q = SearchQuery {
        regex: true,
        ..SearchQuery::new(r"fn\s+(Main|other)\(")
    };
    assert_eq!(
        hits(&r.search(c, &q).await.unwrap()),
        [("a.rs".into(), 1), ("a.rs".into(), 2)]
    );
    // No required trigram: scanned without the index, same answer.
    let q = SearchQuery {
        regex: true,
        ..SearchQuery::new(r"\bfn\b")
    };
    let res = r.search(c, &q).await.unwrap();
    assert!(!res.stats.indexed);
    assert_eq!(res.matches.len(), 2);
    assert_eq!(res.stats.blob_rows_derived, 0);
    assert_eq!(res.stats.tree_rows_derived, 0);
}

#[tokio::test]
async fn invalid_queries_are_invalid_errors() {
    let r = repo();
    let c = commit(&r, &[], &[("a", Some(b"x"))]).await;
    for q in [
        SearchQuery::new(""),
        SearchQuery {
            regex: true,
            ..SearchQuery::new("(")
        },
        SearchQuery {
            glob: Some("[".into()),
            ..SearchQuery::new("x")
        },
    ] {
        assert!(matches!(r.search(c, &q).await, Err(Error::Invalid(_))));
    }
}

#[tokio::test]
async fn path_prefix_and_glob_restrict_the_search() {
    let r = repo();
    let c = commit(
        &r,
        &[],
        &[
            ("src/a.rs", Some(b"token")),
            ("src/deep/b.rs", Some(b"token")),
            ("src/c.md", Some(b"token")),
            ("docs/d.rs", Some(b"token")),
            ("e.rs", Some(b"token")),
        ],
    )
    .await;
    let paths = |res: SearchResponse| -> Vec<String> {
        res.matches.iter().map(|m| m.path.to_string()).collect()
    };
    let with = |path: &str, glob: Option<&str>| SearchQuery {
        path: path.into(),
        glob: glob.map(String::from),
        ..SearchQuery::new("token")
    };
    assert_eq!(
        paths(r.search(c, &with("src", None)).await.unwrap()),
        ["src/a.rs", "src/c.md", "src/deep/b.rs"]
    );
    assert_eq!(
        paths(r.search(c, &with("src/", None)).await.unwrap()),
        ["src/a.rs", "src/c.md", "src/deep/b.rs"]
    );
    assert_eq!(
        paths(r.search(c, &with("e.rs", None)).await.unwrap()),
        ["e.rs"]
    );
    assert!(paths(r.search(c, &with("sr", None)).await.unwrap()).is_empty());
    assert!(paths(r.search(c, &with("nope/x", None)).await.unwrap()).is_empty());
    // Empty and `.` components name nothing more; `..` finds nothing.
    for path in ["./src", "src//", "/./src/.", ".//src"] {
        assert_eq!(
            paths(r.search(c, &with(path, None)).await.unwrap()),
            ["src/a.rs", "src/c.md", "src/deep/b.rs"],
            "{path}"
        );
    }
    for path in ["src//deep", "src/./deep/", "./src//deep/b.rs"] {
        assert_eq!(
            paths(r.search(c, &with(path, None)).await.unwrap()),
            ["src/deep/b.rs"],
            "{path}"
        );
    }
    assert_eq!(
        paths(r.search(c, &with(".", None)).await.unwrap()).len(),
        5,
        "the root"
    );
    for path in ["..", "src/..", "src/../e.rs"] {
        assert!(paths(r.search(c, &with(path, None)).await.unwrap()).is_empty());
    }
    assert_eq!(
        paths(r.search(c, &with("", Some("**/*.rs"))).await.unwrap()),
        ["docs/d.rs", "e.rs", "src/a.rs", "src/deep/b.rs"]
    );
    // `*` stays within one level.
    assert_eq!(
        paths(r.search(c, &with("", Some("*.rs"))).await.unwrap()),
        ["e.rs"]
    );
    assert_eq!(
        paths(r.search(c, &with("", Some("src/*.rs"))).await.unwrap()),
        ["src/a.rs"]
    );
    assert_eq!(
        paths(r.search(c, &with("src", Some("**/b.rs"))).await.unwrap()),
        ["src/deep/b.rs"]
    );
    // A glob with a literal directory prefix never reads other directories.
    let res = r.search(c, &with("", Some("docs/*.rs"))).await.unwrap();
    assert_eq!(paths(res.clone()), ["docs/d.rs"]);
    assert_eq!(res.stats.files_considered, 1);
}

#[tokio::test]
async fn skips_symlinks_binary_and_oversize_files() {
    let r = repo();
    let big = format!("needle{}", "x".repeat(MAX_INDEXED_BYTES as usize));
    let c = commit(
        &r,
        &[],
        &[
            ("big.txt", Some(big.as_bytes())),
            ("bin", Some(b"needle\0")),
            ("latin1", Some(b"needle \xe9")),
            ("ok.txt", Some(b"needle")),
        ],
    )
    .await;
    let c = commit_kind(&r, &[c], &[("link", Some(b"needle"))], FileKind::Symlink).await;
    for use_index in [true, false] {
        let q = SearchQuery {
            use_index,
            ..SearchQuery::new("needle")
        };
        let res = r.search(c, &q).await.unwrap();
        assert_eq!(hits(&res), [("ok.txt".into(), 1)], "index={use_index}");
        assert_eq!(res.stats.files_skipped, 4, "index={use_index}");
        assert_eq!(res.stats.files_considered, 5);
    }
    // The oversize blob is recorded without being read.
    let row = r
        .meta()
        .get_derived(BLOB_KIND, &Hash::of_blob(big.as_bytes()))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        BlobRow::decode(&row).unwrap(),
        BlobRow::NotIndexed(super::trigram::Skip::TooLarge)
    );
}

#[tokio::test]
async fn prunes_directories_and_files_by_trigram() {
    let r = repo();
    let c = commit(
        &r,
        &[],
        &[
            ("src/a.rs", Some(b"let unique_alpha_token = 1;\n")),
            ("src/b.rs", Some(b"let other = 2;\n")),
            ("docs/c.md", Some(b"prose about nothing\n")),
            ("lib/d.rs", Some(b"pub fn lib() {}\n")),
            ("split/x", Some(b"abcxyz\n")),
            ("split/y", Some(b"bcdwvu\n")),
        ],
    )
    .await;
    let res = r
        .search(c, &SearchQuery::new("unique_alpha_token"))
        .await
        .unwrap();
    assert_eq!(hits(&res), [("src/a.rs".into(), 1)]);
    assert_eq!(res.stats.dirs_pruned, 3, "docs, lib and split");
    assert_eq!(res.stats.files_considered, 2);
    assert_eq!(res.stats.files_pruned, 1);
    assert_eq!(res.stats.files_scanned, 1);
    assert_eq!(res.stats.bytes_scanned, 28);

    // Both trigrams exist in `split`, in different files: the directory
    // survives, the files do not.
    let res = r.search(c, &SearchQuery::new("abcd")).await.unwrap();
    assert!(res.matches.is_empty());
    assert_eq!(res.stats.dirs_pruned, 3);
    assert_eq!(res.stats.files_considered, 2);
    assert_eq!(res.stats.files_pruned, 2);
    assert_eq!(res.stats.files_scanned, 0);
    assert_eq!(res.stats.bytes_scanned, 0);
}

#[tokio::test]
async fn derivation_is_lazy_idempotent_and_shared_across_revisions() {
    let r = repo();
    let c1 = commit(
        &r,
        &[],
        &[
            ("a/x/1.txt", Some(b"one one one")),
            ("a/x/2.txt", Some(b"two two two")),
            ("b/3.txt", Some(b"three three")),
        ],
    )
    .await;
    let first = r.search(c1, &SearchQuery::new("three")).await.unwrap();
    assert_eq!(first.stats.blob_rows_derived, 3);
    assert_eq!(first.stats.tree_rows_derived, 4, "root, a, a/x, b");
    let again = r.search(c1, &SearchQuery::new("three")).await.unwrap();
    assert_eq!(
        (again.stats.blob_rows_derived, again.stats.tree_rows_derived),
        (0, 0)
    );
    assert_eq!(first.matches, again.matches);
    let report = r.derive_search(c1).await.unwrap();
    assert_eq!((report.blob_rows, report.tree_rows), (0, 0));

    // Changing one file derives one blob row and the rows on its path only.
    let c2 = commit(&r, &[c1], &[("a/x/1.txt", Some(b"uno uno uno"))]).await;
    let report = r.derive_search(c2).await.unwrap();
    assert_eq!((report.blob_rows, report.tree_rows), (1, 3), "root, a, a/x");
    assert_eq!(r.derive_search(c2).await.unwrap().tree_rows, 0);

    // Rows are a pure function of content: rebuilding them elsewhere gives the
    // same bytes.
    let other = repo();
    let c1b = commit(
        &other,
        &[],
        &[
            ("a/x/1.txt", Some(b"one one one")),
            ("a/x/2.txt", Some(b"two two two")),
            ("b/3.txt", Some(b"three three")),
        ],
    )
    .await;
    other.derive_search(c1b).await.unwrap();
    assert_eq!(c1, c1b);
    let root = r.root_tree(c1).await.unwrap();
    let get = |repo: &Repo, kind: &'static str, key: Hash| {
        let m = repo.meta().clone();
        async move { m.get_derived(kind, &key).await.unwrap().unwrap() }
    };
    assert_eq!(
        get(&r, TREE_KIND, root).await,
        get(&other, TREE_KIND, root).await
    );
    let blob = Hash::of_blob(b"one one one");
    assert_eq!(
        get(&r, BLOB_KIND, blob).await,
        get(&other, BLOB_KIND, blob).await
    );
}

#[tokio::test]
async fn directory_summary_covers_every_file_below() {
    let r = repo();
    let c = commit(
        &r,
        &[],
        &[
            ("a/b/c/deep.txt", Some(b"deepest content")),
            ("a/top.txt", Some(b"upper content")),
            ("link", Some(b"never indexed")),
        ],
    )
    .await;
    r.derive_search(c).await.unwrap();
    let root = r.root_tree(c).await.unwrap();
    let bloom = stored_filter(&r, root).await.unwrap();
    for t in super::trigram::extract(b"deepest content")
        .into_iter()
        .chain(super::trigram::extract(b"upper content"))
    {
        assert!(bloom.contains(t));
    }
    // Small directories use the compact encoding.
    let row = stored(r.meta().as_ref(), TREE_KIND, &root).await.unwrap();
    assert_eq!(row[0], 2, "a first revision's filters are whole");
    assert!(row.len() < 400, "{} bytes", row.len());
    // An empty tree has an empty summary.
    let empty = commit(
        &r,
        &[c],
        &[
            ("a/b/c/deep.txt", None),
            ("a/top.txt", None),
            ("link", None),
        ],
    )
    .await;
    let root = r.root_tree(empty).await.unwrap();
    r.derive_search(empty).await.unwrap();
    assert_eq!(stored_filter(&r, root).await, Some(Bloom::default()));
    let res = r.search(empty, &SearchQuery::new("content")).await.unwrap();
    assert!(res.matches.is_empty() && !res.truncated);
}

#[tokio::test]
async fn symlinks_do_not_enter_the_summary() {
    let r = repo();
    let c = commit_kind(
        &r,
        &[],
        &[("link", Some(b"zzyzx target"))],
        FileKind::Symlink,
    )
    .await;
    let c = commit(&r, &[c], &[("f", Some(b"plain"))]).await;
    r.derive_search(c).await.unwrap();
    let root = r.root_tree(c).await.unwrap();
    let bloom = stored_filter(&r, root).await.unwrap();
    assert!(!bloom.contains(super::trigram::code(b'z', b'z', b'y')));
    assert!(bloom.contains(super::trigram::code(b'p', b'l', b'a')));
}

#[tokio::test]
async fn limits_truncate_deterministically() {
    let r = repo();
    let body = "hit\nmiss\n".repeat(20);
    let files: Vec<(String, Vec<u8>)> = (0..10)
        .map(|i| (format!("f{i}.txt"), body.clone().into_bytes()))
        .collect();
    let refs: Vec<File> = files
        .iter()
        .map(|(p, b)| (p.as_str(), Some(b.as_slice())))
        .collect();
    let c = commit(&r, &[], &refs).await;
    let q = |limit| SearchQuery {
        limit,
        ..SearchQuery::new("hit")
    };
    let res = r.search(c, &q(25)).await.unwrap();
    assert_eq!(res.matches.len(), 25);
    assert!(res.truncated);
    assert_eq!(res.matches[24].path.as_str(), "f1.txt");
    assert_eq!(res.matches[24].line_number, 9, "5th hit of f1");
    // Exactly as many matches as the limit is not truncation.
    let res = r.search(c, &q(200)).await.unwrap();
    assert_eq!((res.matches.len(), res.truncated), (200, false));
    let res = r.search(c, &q(199)).await.unwrap();
    assert_eq!((res.matches.len(), res.truncated), (199, true));
    // Limits are clamped, never zero.
    assert_eq!(r.search(c, &q(0)).await.unwrap().matches.len(), 1);
    assert_eq!(
        r.search(c, &q(usize::MAX)).await.unwrap().matches.len(),
        200
    );

    // The scan budget stops the walk at a file boundary.
    let budget = SearchQuery {
        max_scan_bytes: 3 * body.len() as u64 + 1,
        ..SearchQuery::new("hit")
    };
    let res = r.search(c, &budget).await.unwrap();
    assert!(res.truncated);
    assert_eq!(res.stats.files_scanned, 3);
    assert_eq!(res.matches.len(), 60);
    assert_eq!(res.matches[59].path.as_str(), "f2.txt");
}

#[tokio::test]
async fn stops_walking_once_the_limit_is_reached() {
    let r = repo();
    let names: Vec<String> = (0..300).map(|i| format!("d{:03}/f.txt", i)).collect();
    let refs: Vec<File> = names
        .iter()
        .map(|p| (p.as_str(), Some(&b"hit\n"[..])))
        .collect();
    let c = commit(&r, &[], &refs).await;
    for use_index in [true, false] {
        let q = SearchQuery {
            limit: 1,
            use_index,
            ..SearchQuery::new("hit")
        };
        let res = r.search(c, &q).await.unwrap();
        assert_eq!(hits(&res), [("d000/f.txt".into(), 1)]);
        assert!(res.truncated);
        assert!(
            res.stats.files_considered < 100,
            "walked {} files for one match",
            res.stats.files_considered
        );
    }
}

#[tokio::test]
async fn a_path_prefix_limits_what_the_first_search_derives() {
    let r = repo();
    let c = commit(
        &r,
        &[],
        &[
            ("a/x/1", Some(b"alpha one")),
            ("a/y/2", Some(b"alpha two")),
            ("b/z/3", Some(b"beta three")),
        ],
    )
    .await;
    let q = SearchQuery {
        path: "a".into(),
        ..SearchQuery::new("alpha")
    };
    let res = r.search(c, &q).await.unwrap();
    assert_eq!(res.matches.len(), 2);
    assert_eq!(res.stats.blob_rows_derived, 2);
    assert_eq!(
        res.stats.tree_rows_derived, 3,
        "a, a/x, a/y; nothing under b"
    );
    // The whole-tree search later reuses those rows and derives the rest.
    let res = r.search(c, &SearchQuery::new("beta")).await.unwrap();
    assert_eq!(res.matches.len(), 1);
    assert_eq!(res.stats.blob_rows_derived, 1);
    assert_eq!(res.stats.tree_rows_derived, 3, "b/z, b and the root");
}

#[tokio::test]
async fn deep_trees_do_not_recurse_on_the_stack() {
    let r = repo();
    let dir = vec!["d"; 600].join("/");
    let path = format!("{dir}/leaf.txt");
    let c = commit(
        &r,
        &[],
        &[
            (path.as_str(), Some(b"bottom needle")),
            ("top", Some(b"needle")),
        ],
    )
    .await;
    let res = r.search(c, &SearchQuery::new("needle")).await.unwrap();
    assert_eq!(hits(&res), [(path, 1), ("top".into(), 1)]);
    assert_eq!(res.stats.tree_rows_derived, 601);
}

#[tokio::test]
async fn unknown_path_through_a_file_is_empty() {
    let r = repo();
    let c = commit(&r, &[], &[("f", Some(b"x"))]).await;
    let q = SearchQuery {
        path: "f/g".into(),
        ..SearchQuery::new("x")
    };
    assert!(r.search(c, &q).await.unwrap().matches.is_empty());
    let root = r.root_tree(c).await.unwrap();
    assert!(matches!(
        r.read_tree(root).await.unwrap().entries["f"],
        TreeEntry::File { .. }
    ));
}

// ---- property test: the index never changes the answer ----

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    fn pick<'a, T>(&mut self, s: &'a [T]) -> &'a T {
        &s[self.below(s.len())]
    }
}

const WORDS: &[&str] = &[
    "alpha",
    "beta",
    "gamma",
    "delta",
    "fn main",
    "let x = 1;",
    "TODO",
    "Error",
    "error",
    "foo_bar",
    "fooBar",
    "h\u{e9}llo",
    "\u{65e5}\u{672c}\u{8a9e}",
    "a.b",
    "x{2}",
    "([0-9]+)",
    "return",
    "use std::io;",
    "KELVIN",
    "ab",
    "z",
];

fn random_file(rng: &mut Rng) -> Vec<u8> {
    match rng.below(12) {
        0 => return b"bin\0ary alpha".to_vec(),
        1 => return b"latin \xe9 alpha beta".to_vec(),
        _ => {}
    }
    let mut out = String::new();
    for _ in 0..rng.below(25) {
        for w in 0..1 + rng.below(5) {
            if w > 0 {
                out.push(' ');
            }
            out.push_str(rng.pick(WORDS));
        }
        out.push_str(if rng.below(5) == 0 { "\r\n" } else { "\n" });
    }
    if rng.below(3) == 0 {
        out.push_str("no newline at end");
    }
    out.into_bytes()
}

fn random_query(rng: &mut Rng, texts: &[String]) -> SearchQuery {
    let esc = |w: &str| regex::escape(w);
    let (a, b) = (*rng.pick(WORDS), *rng.pick(WORDS));
    let mut q = if rng.below(2) == 0 {
        // A literal: a word, a slice of real content, or something absent.
        let lit = match rng.below(3) {
            0 => a.to_string(),
            1 if !texts.is_empty() => {
                let t = rng.pick(texts);
                let line = t
                    .lines()
                    .nth(rng.below(t.lines().count().max(1)))
                    .unwrap_or("");
                let chars: Vec<char> = line.chars().collect();
                let start = rng.below(chars.len().max(1));
                let len = 1 + rng.below(8);
                let s: String = chars.iter().skip(start).take(len).collect();
                if s.is_empty() {
                    a.to_string()
                } else {
                    s
                }
            }
            _ => "zzqx".to_string(),
        };
        SearchQuery::new(lit)
    } else {
        let p = match rng.below(15) {
            0 => format!("{}|{}", esc(a), esc(b)),
            1 => format!("{}.*{}", esc(a), esc(b)),
            2 => format!(r"{}\s+{}", esc(a), esc(b)),
            3 => format!("^{}", esc(a)),
            4 => format!("{}$", esc(a)),
            5 => format!("[a-c]{}", esc(a)),
            6 => format!("({}|{})+", esc(a), esc(b)),
            7 => format!("(?i){}", esc(a)),
            8 => format!(r"\b{}\b", esc(a)),
            9 => format!("{}?{}", esc(a), esc(b)),
            10 => ".*".to_string(),
            11 => r"\w+".to_string(),
            12 => "[a-z]+_[a-z]+".to_string(),
            13 => format!("(?i)({}|{}){{2}}", esc(a), esc(b)),
            _ => format!("{}[^x]{}", esc(a), esc(b)),
        };
        SearchQuery {
            regex: true,
            ..SearchQuery::new(p)
        }
    };
    q.case_insensitive = rng.below(3) == 0;
    q.path = ["", "", "src", "lib/x", "docs"][rng.below(5)].to_string();
    q.glob = [
        None,
        None,
        Some("*.rs"),
        Some("**/*.rs"),
        Some("src/**"),
        Some("docs/*"),
    ][rng.below(6)]
    .map(String::from);
    q.limit = *rng.pick(&[1, 3, 1000]);
    q
}

/// Reference answer by brute force over `list_files`, sharing no code with
/// the planner, the index or the walk.
async fn oracle(r: &Repo, id: ChangesetId, q: &SearchQuery) -> (Vec<String>, bool) {
    let src = if q.regex {
        q.pattern.clone()
    } else {
        regex::escape(&q.pattern)
    };
    let re = RegexBuilder::new(&src)
        .case_insensitive(q.case_insensitive)
        .build()
        .unwrap();
    let glob = q.glob.as_ref().map(|g| {
        globset::GlobBuilder::new(g)
            .literal_separator(true)
            .build()
            .unwrap()
            .compile_matcher()
    });
    let mut out = Vec::new();
    for f in r.list_files(id, &q.path).await.unwrap() {
        if f.kind == FileKind::Symlink
            || glob.as_ref().is_some_and(|g| !g.is_match(f.path.as_str()))
        {
            continue;
        }
        let data = r.blobs().get(&f.content).await.unwrap().unwrap();
        if data.len() as u64 > MAX_INDEXED_BYTES || data.contains(&0) {
            continue;
        }
        let Ok(text) = std::str::from_utf8(&data) else {
            continue;
        };
        for (i, line) in text.lines().enumerate() {
            if re.is_match(line) {
                let ranges: Vec<(usize, usize)> = re
                    .find_iter(line)
                    .filter(|m| !m.is_empty())
                    .map(|m| (m.start(), m.end()))
                    .collect();
                out.push(format!("{}:{}:{line}:{ranges:?}", f.path, i + 1));
            }
        }
    }
    let limit = q.limit.clamp(1, MAX_LIMIT);
    let truncated = out.len() > limit;
    out.truncate(limit);
    (out, truncated)
}

fn render(r: &SearchResponse) -> Vec<String> {
    r.matches
        .iter()
        .map(|m| {
            let ranges: Vec<(usize, usize)> = m
                .ranges
                .iter()
                .map(|x| (x.start as usize, x.end as usize))
                .collect();
            format!("{}:{}:{}:{ranges:?}", m.path, m.line_number, m.line)
        })
        .collect()
}

#[tokio::test]
async fn indexed_search_equals_a_naive_scan_on_random_trees() {
    let (mut pruned, mut searches, mut found) = (0, 0, 0);
    for seed in 1..=60u64 {
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let r = repo();
        let mut parent: Vec<ChangesetId> = Vec::new();
        let mut live: BTreeMap<String, Vec<u8>> = BTreeMap::new();
        for _ in 0..1 + rng.below(3) {
            let mut files: BTreeMap<String, Option<Vec<u8>>> = BTreeMap::new();
            for _ in 0..3 + rng.below(14) {
                // `f1/` and `f1.x/` sit beside files `f1`, `f1.rs` and `f10`, where
                // string order and directory order could disagree.
                let dir = [
                    "",
                    "src/",
                    "src/deep/",
                    "lib/x/",
                    "docs/",
                    "a/b/c/",
                    "f1/",
                    "f1.x/",
                    "f1-/",
                ][rng.below(9)];
                let ext = [".rs", ".md", ".txt", ""][rng.below(4)];
                let path = format!("{dir}f{}{ext}", rng.below(12));
                if files.contains_key(&path) {
                    continue;
                }
                // A prefix directory and a file of the same name cannot coexist.
                let clash = live.keys().chain(files.keys()).any(|p| {
                    p.starts_with(&format!("{path}/")) || path.starts_with(&format!("{p}/"))
                });
                if clash {
                    continue;
                }
                if live.contains_key(&path) && rng.below(3) == 0 {
                    files.insert(path, None);
                } else {
                    files.insert(path, Some(random_file(&mut rng)));
                }
            }
            for (p, c) in &files {
                match c {
                    Some(c) => live.insert(p.clone(), c.clone()),
                    None => live.remove(p),
                };
            }
            let refs: Vec<File> = files
                .iter()
                .map(|(p, c)| (p.as_str(), c.as_deref()))
                .collect();
            parent = vec![commit(&r, &parent, &refs).await];
        }
        let id = parent[0];
        let texts: Vec<String> = live
            .values()
            .filter_map(|b| String::from_utf8(b.clone()).ok())
            .collect();
        for _ in 0..25 {
            let q = random_query(&mut rng, &texts);
            let want = oracle(&r, id, &q).await;
            let got = r.search(id, &q).await.unwrap();
            assert_eq!(
                (render(&got), got.truncated),
                want,
                "seed {seed} indexed query {q:?}"
            );
            let scan = r
                .search(
                    id,
                    &SearchQuery {
                        use_index: false,
                        ..q.clone()
                    },
                )
                .await
                .unwrap();
            assert_eq!(
                (render(&scan), scan.truncated),
                want,
                "seed {seed} scan query {q:?}"
            );
            searches += 1;
            pruned += got.stats.dirs_pruned + got.stats.files_pruned;
            found += got.matches.len();
        }
    }
    assert!(
        searches == 1500 && pruned > 100,
        "pruning was exercised: {pruned}"
    );
    assert!(found > 1000, "queries found something: {found}");
}

/// Directories are opened ahead of the walk on their own tasks, a few at a
/// time. With more of them than run at once, on several levels, answers and
/// their order stay those of a brute-force scan, and a complete search counts
/// every pruned directory once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn opening_directories_ahead_keeps_the_answer() {
    let r = repo();
    let mut files: Vec<(String, Vec<u8>)> = vec![
        ("a.txt".into(), b"needle at the top\n".to_vec()),
        ("d03/z.txt".into(), b"needle in the middle\n".to_vec()),
    ];
    for a in 0..12 {
        for b in 0..12 {
            for f in 0..3 {
                let body = if (a * 12 + b + f) % 5 == 0 {
                    format!("needle {a} {b} {f}\nhay\nneedle again\n")
                } else {
                    format!("hay {a} {b} {f}\n")
                };
                files.push((format!("d{a:02}/e{b:02}/f{f}.txt"), body.into_bytes()));
            }
        }
    }
    let refs: Vec<File> = files
        .iter()
        .map(|(p, b)| (p.as_str(), Some(b.as_slice())))
        .collect();
    let c = commit(&r, &[], &refs).await;
    for pattern in ["needle", "needle again", "nothing here", "hay 7 1"] {
        for limit in [1, 2, 7, 50, 1000] {
            let q = SearchQuery {
                limit,
                ..SearchQuery::new(pattern)
            };
            let want = oracle(&r, c, &q).await;
            let got = r.search(c, &q).await.unwrap();
            assert_eq!(
                (render(&got), got.truncated),
                want,
                "{pattern:?} limit {limit}"
            );
        }
    }
    let q = SearchQuery {
        limit: MAX_LIMIT,
        ..SearchQuery::new("nothing here")
    };
    let res = r.search(c, &q).await.unwrap();
    let scan = r
        .search(
            c,
            &SearchQuery {
                use_index: false,
                ..q.clone()
            },
        )
        .await
        .unwrap();
    assert!(res.matches.is_empty() && !res.truncated);
    assert_eq!(scan.stats.files_considered, files.len() as u64);
    // Every leaf directory is ruled out by its filter, or the whole tree is.
    assert!(res.stats.dirs_pruned >= 1 && res.stats.dirs_pruned <= 1 + 12 + 144);
    // A complete search's counts do not depend on how the reads interleaved.
    for _ in 0..3 {
        assert_eq!(r.search(c, &q).await.unwrap().stats, res.stats);
    }
}

/// A tree of `dirs` directories `d{i}/s`, each file with its own words, so
/// every directory has a filter of a few kilobytes.
async fn wide_tree(r: &Repo, dirs: usize) -> ChangesetId {
    let files: Vec<(String, Vec<u8>)> = (0..dirs)
        .map(|d| {
            let words: String = (0..60)
                .map(|w| format!("w{}x{} ", d * 977 + w * 31, w))
                .collect();
            (
                format!("d{d}/s/f.txt"),
                format!("only_in_{d}_here {words}\n").into_bytes(),
            )
        })
        .collect();
    let refs: Vec<File> = files
        .iter()
        .map(|(p, c)| (p.as_str(), Some(c.as_slice())))
        .collect();
    commit(r, &[], &refs).await
}

#[tokio::test]
async fn repeated_searches_read_directory_filters_from_the_cache() {
    let r = repo();
    let c = wide_tree(&r, 20).await;
    r.derive_search(c).await.unwrap();
    assert!(
        r.search_trees.entries().is_empty(),
        "derivation does not fill it"
    );
    let q = SearchQuery::new("only_in_7_here");
    let first = r.search(c, &q).await.unwrap();
    assert_eq!(hits(&first), [("d7/s/f.txt".into(), 1)]);
    assert_eq!(first.stats.dirs_pruned, 19);

    // Root, the 20 `d*` filters (19 of them pruned) and `d7/s`, each the
    // stored row, charged what it holds.
    let cached = r.search_trees.entries();
    assert_eq!(cached.len(), 22);
    let mut total = 0;
    for (h, row, size) in &cached {
        let stored = r.meta().get_derived(TREE_KIND, h).await.unwrap().unwrap();
        assert_eq!(**row, stored);
        assert_eq!(*size, crate::cache_cost::charge(&stored));
        total += size;
    }
    assert_eq!(r.search_trees.held_bytes(), total);

    // Replace every stored filter with one that admits nothing: a handle
    // with its own caches now finds nothing, and this one, whose cache
    // serves the filters, answers as before without touching them.
    for (h, ..) in &cached {
        r.meta()
            .put_derived(TREE_KIND, h, Bytes::from_static(&[2]))
            .await
            .unwrap();
    }
    let again = r.search(c, &q).await.unwrap();
    assert_eq!(again.matches, first.matches);
    assert_eq!(again.stats, first.stats);
    let fresh = Repo::new(r.blobs().clone(), r.meta().clone());
    let res = fresh.search(c, &q).await.unwrap();
    assert!(res.matches.is_empty() && res.stats.dirs_pruned == 1);
}

#[tokio::test]
async fn the_directory_filter_cache_stays_within_its_budget() {
    let r = repo();
    let c = wide_tree(&r, 60).await;
    r.derive_search(c).await.unwrap();
    let small = Repo::new(r.blobs().clone(), r.meta().clone())
        .with_cache_budget(crate::DEFAULT_CACHE_BYTES >> 12);
    let budget = small.search_trees.budget();
    assert_eq!(budget, 16 << 10);
    let mut stored = 0;
    for (_, row) in r.meta().list_derived(TREE_KIND, None, 1000).await.unwrap() {
        stored += row.len();
    }
    assert!(stored > 4 * budget, "{stored} bytes of filters");
    for round in 0..3 {
        for d in [3, 59, 0, 31, 17, 44] {
            let q = SearchQuery::new(format!("only_in_{d}_here"));
            let got = small.search(c, &q).await.unwrap();
            assert_eq!(got.matches, r.search(c, &q).await.unwrap().matches);
            assert_eq!(hits(&got), [(format!("d{d}/s/f.txt"), 1)], "round {round}");
            let held = small.search_trees.held_bytes();
            assert!(held <= budget, "{held} > {budget}");
            assert!(!small.search_trees.entries().is_empty());
        }
    }
}

/// Counts the batched row reads in flight, and stalls each briefly so
/// concurrent ones overlap.
struct CountingReads {
    inner: Arc<dyn leep_core::MetaStore>,
    now: std::sync::atomic::AtomicUsize,
    most: std::sync::atomic::AtomicUsize,
}

#[async_trait::async_trait]
impl leep_core::MetaStore for CountingReads {
    async fn put_changeset(&self, cs: &Changeset) -> leep_core::Result<ChangesetId> {
        self.inner.put_changeset(cs).await
    }
    async fn get_changeset(&self, id: &ChangesetId) -> leep_core::Result<Option<Changeset>> {
        self.inner.get_changeset(id).await
    }
    async fn list_changesets(
        &self,
        after: Option<ChangesetId>,
        limit: usize,
    ) -> leep_core::Result<Vec<ChangesetId>> {
        self.inner.list_changesets(after, limit).await
    }
    async fn get_ref(&self, name: &str) -> leep_core::Result<Option<ChangesetId>> {
        self.inner.get_ref(name).await
    }
    async fn cas_ref_logged(
        &self,
        name: &str,
        expected: Option<ChangesetId>,
        new: Option<ChangesetId>,
        ctx: &leep_core::RefUpdateContext,
    ) -> leep_core::Result<bool> {
        self.inner.cas_ref_logged(name, expected, new, ctx).await
    }
    async fn find_lands(
        &self,
        name: &str,
        ids: &[leep_core::LandId],
    ) -> leep_core::Result<Vec<Option<leep_core::LandRecord>>> {
        self.inner.find_lands(name, ids).await
    }
    async fn ref_log(
        &self,
        name: Option<&str>,
        before_seq: Option<u64>,
        limit: usize,
    ) -> leep_core::Result<Vec<leep_core::RefLogEntry>> {
        self.inner.ref_log(name, before_seq, limit).await
    }
    async fn list_refs(&self) -> leep_core::Result<BTreeMap<String, ChangesetId>> {
        self.inner.list_refs().await
    }
    async fn get_derived(&self, kind: &str, key: &Hash) -> leep_core::Result<Option<Bytes>> {
        self.inner.get_derived(kind, key).await
    }
    async fn get_derived_many(
        &self,
        kind: &str,
        keys: &[Hash],
    ) -> leep_core::Result<Vec<Option<Bytes>>> {
        use std::sync::atomic::Ordering::SeqCst;
        let now = self.now.fetch_add(1, SeqCst) + 1;
        self.most.fetch_max(now, SeqCst);
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        let rows = self.inner.get_derived_many(kind, keys).await;
        self.now.fetch_sub(1, SeqCst);
        rows
    }
    async fn put_derived(&self, kind: &str, key: &Hash, value: Bytes) -> leep_core::Result<()> {
        self.inner.put_derived(kind, key, value).await
    }
    async fn put_derived_many(&self, rows: &[leep_core::DerivedRow]) -> leep_core::Result<()> {
        self.inner.put_derived_many(rows).await
    }

    async fn cas_derived(
        &self,
        kind: &str,
        key: &Hash,
        expected: Option<&[u8]>,
        new: Bytes,
    ) -> leep_core::Result<bool> {
        self.inner.cas_derived(kind, key, expected, new).await
    }
}

/// The most batched row reads that many concurrent searches had in flight
/// at once, over a wide tree, with `permits` search pool permits.
async fn most_rows_reads_at_once(permits: Option<usize>) -> usize {
    let store = Arc::new(CountingReads {
        inner: Arc::new(MemoryMetaStore::new()),
        now: Default::default(),
        most: Default::default(),
    });
    let r = Repo::new(Arc::new(MemoryBlobStore::new()), store.clone())
        .with_search_pool_permits(permits);
    let mut files: Vec<(String, Vec<u8>)> = Vec::new();
    for a in 0..8 {
        for b in 0..8 {
            files.push((format!("d{a}/e{b}/f.txt"), format!("hay {a} {b}\n").into()));
        }
    }
    let refs: Vec<File> = files
        .iter()
        .map(|(p, b)| (p.as_str(), Some(b.as_slice())))
        .collect();
    let c = commit(&r, &[], &refs).await;
    // Rows first, so the searches below only read them. Derived rather than
    // searched, so the directory filter cache starts empty and every search
    // reads its filters from the store.
    r.derive_search(c).await.unwrap();
    store.most.store(0, std::sync::atomic::Ordering::SeqCst);
    let searches: Vec<_> = (0..8)
        .map(|i| {
            let r = r.clone();
            tokio::spawn(async move {
                let q = SearchQuery {
                    limit: MAX_LIMIT,
                    ..SearchQuery::new(format!("hay {i}"))
                };
                r.search(c, &q).await.unwrap()
            })
        })
        .collect();
    let done = tokio::time::timeout(
        std::time::Duration::from_secs(60),
        futures_util::future::join_all(searches),
    )
    .await
    .expect("searches finish: the pool and ahead permits never wait on each other");
    for (i, s) in done.into_iter().enumerate() {
        assert_eq!(s.unwrap().matches.len(), 8, "search {i}");
    }
    store.most.load(std::sync::atomic::Ordering::SeqCst)
}

/// Searches together hold at most two metadata reads per search pool permit
/// (a directory open joins its filter and row reads), however many run and
/// however far ahead each opens directories; without permits they hold more.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn search_pool_permits_bound_the_reads_of_all_searches() {
    assert!(most_rows_reads_at_once(Some(1)).await <= 2);
    assert!(most_rows_reads_at_once(Some(2)).await <= 4);
    assert!(most_rows_reads_at_once(None).await > 4);
}

// ---- level-batched derivation: rows, closure, batches, round trips ----

/// A metadata store that counts calls, can add latency to each, and can
/// fail or hold `put_derived_many`: for the round-trip, fault and
/// single-flight tests of search derivation.
pub(crate) struct Probe {
    inner: Arc<dyn leep_core::MetaStore>,
    delay: std::time::Duration,
    /// Every call.
    pub(crate) calls: AtomicU64,
    /// `put_derived_many` calls.
    pub(crate) puts: AtomicU64,
    /// Keys asked of `get_derived_many`.
    pub(crate) keys_read: AtomicU64,
    /// The most keys one read of directory filters (or their keyframes)
    /// asked for.
    pub(crate) most_filter_keys: AtomicUsize,
    /// Bytes of directory filters and keyframes the probe returned that are
    /// still held somewhere, and the most that were at once.
    pub(crate) filters_held: Arc<Gauge>,
    /// The most rows, and bytes, one `put_derived_many` carried.
    pub(crate) most_rows: AtomicUsize,
    pub(crate) most_bytes: AtomicUsize,
    /// How often each row was written by `put_derived_many`.
    written: Mutex<HashMap<(String, Hash), u64>>,
    /// Fail this `put_derived_many` call (1-based), after storing this many
    /// of its rows: after an error any prefix may be stored.
    pub(crate) fail: Mutex<Option<(u64, usize)>>,
    /// When set, every call takes one of these slots when it starts and
    /// holds it, for `slow` more, until it ends, as a pool's connection is
    /// held: a call started and then not polled keeps its slot.
    pub(crate) slots: Mutex<Option<(Arc<tokio::sync::Semaphore>, std::time::Duration)>>,
    /// While it names a kind (`*`: any), a `put_derived_many` that carries
    /// a row of it waits for a permit of `gate`.
    pub(crate) hold: Mutex<Option<String>>,
    pub(crate) gate: tokio::sync::Semaphore,
    /// Writes waiting at the gate.
    pub(crate) held: AtomicU64,
}

/// Bytes held now, and the most held at once.
#[derive(Default)]
pub(crate) struct Gauge {
    now: AtomicUsize,
    pub(crate) most: AtomicUsize,
}

impl Gauge {
    /// A copy of `b` that counts as held until its last clone is dropped.
    fn track(self: &Arc<Self>, b: &[u8]) -> Bytes {
        let now = self.now.fetch_add(b.len(), SeqCst) + b.len();
        self.most.fetch_max(now, SeqCst);
        Bytes::from_owner(Held(b.to_vec(), self.clone()))
    }

    /// Count the most held at once from now on.
    pub(crate) fn restart(&self) {
        self.most.store(self.now.load(SeqCst), SeqCst);
    }
}

struct Held(Vec<u8>, Arc<Gauge>);

impl AsRef<[u8]> for Held {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        self.1.now.fetch_sub(self.0.len(), SeqCst);
    }
}

impl Probe {
    pub(crate) fn new(delay: std::time::Duration) -> Arc<Probe> {
        Probe::wrapping(Arc::new(MemoryMetaStore::new()), delay)
    }

    /// A probe in front of `inner`.
    pub(crate) fn wrapping(
        inner: Arc<dyn leep_core::MetaStore>,
        delay: std::time::Duration,
    ) -> Arc<Probe> {
        Arc::new(Probe {
            inner,
            delay,
            calls: AtomicU64::new(0),
            puts: AtomicU64::new(0),
            keys_read: AtomicU64::new(0),
            most_filter_keys: AtomicUsize::new(0),
            filters_held: Arc::default(),
            most_rows: AtomicUsize::new(0),
            most_bytes: AtomicUsize::new(0),
            written: Mutex::default(),
            fail: Mutex::new(None),
            hold: Mutex::new(None),
            gate: tokio::sync::Semaphore::new(0),
            held: AtomicU64::new(0),
            slots: Mutex::new(None),
        })
    }

    pub(crate) fn calls(&self) -> u64 {
        self.calls.load(SeqCst)
    }

    /// Times `put_derived_many` wrote `key` of `kind`.
    pub(crate) fn writes_of(&self, kind: &str, key: Hash) -> u64 {
        let w = self.written.lock().unwrap();
        w.get(&(kind.to_string(), key)).copied().unwrap_or(0)
    }

    async fn call(&self) -> Option<tokio::sync::OwnedSemaphorePermit> {
        self.calls.fetch_add(1, SeqCst);
        if !self.delay.is_zero() {
            tokio::time::sleep(self.delay).await;
        }
        let slots = self.slots.lock().unwrap().clone();
        let (slots, slow) = slots?;
        let slot = slots.acquire_owned().await.unwrap();
        tokio::time::sleep(slow).await;
        Some(slot)
    }
}

#[async_trait::async_trait]
impl leep_core::MetaStore for Probe {
    async fn put_changeset(&self, cs: &Changeset) -> leep_core::Result<ChangesetId> {
        let _slot = self.call().await;
        self.inner.put_changeset(cs).await
    }
    async fn get_changeset(&self, id: &ChangesetId) -> leep_core::Result<Option<Changeset>> {
        let _slot = self.call().await;
        self.inner.get_changeset(id).await
    }
    async fn get_changesets(
        &self,
        ids: &[ChangesetId],
    ) -> leep_core::Result<Vec<Option<Changeset>>> {
        let _slot = self.call().await;
        self.inner.get_changesets(ids).await
    }
    async fn list_changesets(
        &self,
        after: Option<ChangesetId>,
        limit: usize,
    ) -> leep_core::Result<Vec<ChangesetId>> {
        let _slot = self.call().await;
        self.inner.list_changesets(after, limit).await
    }
    async fn get_ref(&self, name: &str) -> leep_core::Result<Option<ChangesetId>> {
        let _slot = self.call().await;
        self.inner.get_ref(name).await
    }
    async fn cas_ref_logged(
        &self,
        name: &str,
        expected: Option<ChangesetId>,
        new: Option<ChangesetId>,
        ctx: &leep_core::RefUpdateContext,
    ) -> leep_core::Result<bool> {
        let _slot = self.call().await;
        self.inner.cas_ref_logged(name, expected, new, ctx).await
    }
    async fn find_lands(
        &self,
        name: &str,
        ids: &[leep_core::LandId],
    ) -> leep_core::Result<Vec<Option<leep_core::LandRecord>>> {
        let _slot = self.call().await;
        self.inner.find_lands(name, ids).await
    }
    async fn ref_log(
        &self,
        name: Option<&str>,
        before_seq: Option<u64>,
        limit: usize,
    ) -> leep_core::Result<Vec<leep_core::RefLogEntry>> {
        let _slot = self.call().await;
        self.inner.ref_log(name, before_seq, limit).await
    }
    async fn list_refs(&self) -> leep_core::Result<BTreeMap<String, ChangesetId>> {
        let _slot = self.call().await;
        self.inner.list_refs().await
    }
    async fn get_derived(&self, kind: &str, key: &Hash) -> leep_core::Result<Option<Bytes>> {
        let _slot = self.call().await;
        self.inner.get_derived(kind, key).await
    }
    async fn get_derived_many(
        &self,
        kind: &str,
        keys: &[Hash],
    ) -> leep_core::Result<Vec<Option<Bytes>>> {
        let _slot = self.call().await;
        self.keys_read.fetch_add(keys.len() as u64, SeqCst);
        let rows = self.inner.get_derived_many(kind, keys).await?;
        if kind != TREE_KIND && kind != KEYFRAME_KIND {
            return Ok(rows);
        }
        self.most_filter_keys.fetch_max(keys.len(), SeqCst);
        Ok(rows
            .into_iter()
            .map(|row| row.map(|b| self.filters_held.track(&b)))
            .collect())
    }
    async fn list_derived(
        &self,
        kind: &str,
        after: Option<Hash>,
        limit: usize,
    ) -> leep_core::Result<Vec<(Hash, Bytes)>> {
        self.inner.list_derived(kind, after, limit).await
    }
    fn supports_leases(&self) -> bool {
        self.inner.supports_leases()
    }
    async fn lease(
        &self,
        key: &leep_core::LeaseKey,
        timing: leep_core::LeaseTiming,
    ) -> leep_core::Result<Option<leep_core::Lease>> {
        self.inner.lease(key, timing).await
    }
    async fn acquire_lease(
        &self,
        claim: &leep_core::LeaseClaim<'_>,
        timing: leep_core::LeaseTiming,
    ) -> leep_core::Result<leep_core::Lease> {
        self.inner.acquire_lease(claim, timing).await
    }
    async fn delete_derived_keys(&self, kinds: &[&str], keys: &[Hash]) -> leep_core::Result<u64> {
        let _slot = self.call().await;
        self.inner.delete_derived_keys(kinds, keys).await
    }
    async fn put_derived(&self, kind: &str, key: &Hash, value: Bytes) -> leep_core::Result<()> {
        let _slot = self.call().await;
        self.inner.put_derived(kind, key, value).await
    }
    async fn put_derived_many(&self, rows: &[leep_core::DerivedRow]) -> leep_core::Result<()> {
        let _slot = self.call().await;
        let n = self.puts.fetch_add(1, SeqCst) + 1;
        self.most_rows.fetch_max(rows.len(), SeqCst);
        let bytes = rows.iter().map(|r| r.value.len()).sum();
        self.most_bytes.fetch_max(bytes, SeqCst);
        let hold = self.hold.lock().unwrap().clone();
        if hold.is_some_and(|k| k == "*" || rows.iter().any(|r| r.kind == k)) {
            self.held.fetch_add(1, SeqCst);
            let permit = self.gate.acquire().await;
            self.held.fetch_sub(1, SeqCst);
            drop(permit);
        }
        let fail = *self.fail.lock().unwrap();
        let (rows, result) = match fail {
            Some((nth, prefix)) if nth == n => (
                &rows[..prefix.min(rows.len())],
                Err(Error::Storage("injected put_derived_many failure".into())),
            ),
            _ => (rows, Ok(())),
        };
        self.inner.put_derived_many(rows).await?;
        let mut w = self.written.lock().unwrap();
        for r in rows {
            *w.entry((r.kind.clone(), r.key)).or_default() += 1;
        }
        result
    }

    async fn cas_derived(
        &self,
        kind: &str,
        key: &Hash,
        expected: Option<&[u8]>,
        new: Bytes,
    ) -> leep_core::Result<bool> {
        self.inner.cas_derived(kind, key, expected, new).await
    }
}

/// A repo on a [`Probe`] with no added latency.
pub(crate) fn probed() -> (Repo, Arc<Probe>) {
    let probe = Probe::new(std::time::Duration::ZERO);
    (
        Repo::new(Arc::new(MemoryBlobStore::new()), probe.clone()),
        probe,
    )
}

/// Files by path, with content and kind.
pub(crate) type Files = BTreeMap<String, (Vec<u8>, FileKind)>;

pub(crate) async fn commit_files(r: &Repo, parents: &[ChangesetId], files: &Files) -> ChangesetId {
    let mut changes = BTreeMap::new();
    for (p, (data, kind)) in files {
        let content = r.blobs().put(Bytes::copy_from_slice(data)).await.unwrap();
        changes.insert(
            RepoPath::new(p.as_str()).unwrap(),
            FileChange::Modify {
                content,
                kind: *kind,
                size: data.len() as u64,
            },
        );
    }
    r.create_changeset(Changeset {
        parents: parents.to_vec(),
        author: "t".into(),
        timestamp: 1,
        message: format!("c{}", parents.len()),
        changes,
        extra: BTreeMap::new(),
    })
    .await
    .unwrap()
}

/// A random tree for the derivation tests: directories up to four deep,
/// one subtree repeated at depths 1, 2 and 4 (the same missing directory
/// under parents of different heights), files repeated across directories,
/// and symlinks, binary and oversize files.
pub(crate) fn level_tree(seed: u64, n: usize) -> Files {
    let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let mut out = Files::new();
    for i in 0..n {
        let mut path = String::new();
        for _ in 0..rng.below(5) {
            path.push_str(["a", "b", "c", "d"][rng.below(4)]);
            path.push('/');
        }
        path.push_str(&format!("f{i}"));
        let kind = if rng.below(15) == 0 {
            FileKind::Symlink
        } else {
            FileKind::Regular
        };
        out.insert(path, (random_file(&mut rng), kind));
    }
    let shared: Vec<Vec<u8>> = (0..1 + rng.below(4))
        .map(|_| random_file(&mut rng))
        .collect();
    for prefix in ["dup", "x/dup", "x/y/z/dup"] {
        for (i, body) in shared.iter().enumerate() {
            out.insert(format!("{prefix}/s{i}"), (body.clone(), FileKind::Regular));
        }
    }
    if rng.below(4) == 0 {
        let huge = vec![b'x'; MAX_INDEXED_BYTES as usize + 1];
        out.insert("big/huge".into(), (huge, FileKind::Regular));
    }
    out
}

/// A directory: its hash, its subdirectories, and its searchable files'
/// contents and sizes.
pub(crate) type DirShape = (Hash, Vec<Hash>, Vec<(Hash, u64)>);

/// Every distinct directory of the tree `root`.
pub(crate) async fn tree_shape(r: &Repo, root: Hash) -> Vec<DirShape> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::from([root]);
    let mut todo = vec![root];
    while let Some(h) = todo.pop() {
        let mut dirs = Vec::new();
        let mut files = Vec::new();
        for e in r.read_tree(h).await.unwrap().entries.into_values() {
            match e {
                TreeEntry::Dir { tree } => {
                    dirs.push(tree);
                    if seen.insert(tree) {
                        todo.push(tree);
                    }
                }
                TreeEntry::File {
                    content,
                    kind,
                    size,
                } if kind != FileKind::Symlink => files.push((content, size)),
                TreeEntry::File { .. } => {}
            }
        }
        out.push((h, dirs, files));
    }
    out
}

/// The filter a directory's stored row stands for, its keyframe applied;
/// `None` if saturated.
pub(crate) async fn stored_filter(r: &Repo, tree: Hash) -> Option<Bloom> {
    let row = stored(r.meta().as_ref(), TREE_KIND, &tree)
        .await
        .expect("a stored filter");
    let keyframe = match TreeRow::parse(&row).unwrap() {
        TreeRow::Patch(p) => stored(r.meta().as_ref(), KEYFRAME_KIND, &p.base).await,
        _ => None,
    };
    Bloom::of_row(&row, keyframe.as_deref()).unwrap()
}

async fn stored(meta: &dyn leep_core::MetaStore, kind: &str, key: &Hash) -> Option<Bytes> {
    meta.get_derived(kind, key).await.unwrap()
}

/// Every stored filter below `root` has its whole subtree stored: its
/// subdirectories' filters and its files' rows, and a patch its keyframe.
/// Returns the stored filters.
pub(crate) async fn assert_closed(r: &Repo, root: Hash, what: &str) -> usize {
    let meta = r.meta().as_ref();
    let mut n = 0;
    for (h, dirs, files) in tree_shape(r, root).await {
        if stored(meta, TREE_KIND, &h).await.is_none() {
            continue;
        }
        n += 1;
        let row = stored(meta, TREE_KIND, &h).await.unwrap();
        if let TreeRow::Patch(p) = TreeRow::parse(&row).unwrap() {
            assert!(
                stored(meta, KEYFRAME_KIND, &p.base).await.is_some(),
                "{what}: filter of {h} stored without its keyframe {}",
                p.base
            );
        }
        for d in &dirs {
            assert!(
                stored(meta, TREE_KIND, d).await.is_some(),
                "{what}: filter of {h} stored without that of subdirectory {d}"
            );
        }
        for (f, _) in &files {
            let row = stored(meta, BLOB_KIND, f).await;
            assert!(
                row.is_some(),
                "{what}: filter of {h} stored without the row of file {f}"
            );
            if let Some(base) = row.and_then(|r| StoredBlob::parse(&r).unwrap().base()) {
                assert!(
                    stored(meta, BLOB_KEYFRAME_KIND, &base).await.is_some(),
                    "{what}: row of file {f} stored without its keyframe {base}"
                );
            }
        }
    }
    n
}

/// Every stored filter below `root` is what `recompute_tree_row` computes
/// with no rows to start from, and every stored blob row is that of the
/// blob's bytes.
pub(crate) async fn assert_rows_recomputed(r: &Repo, root: Hash, what: &str) {
    let fresh = Repo::new(r.blobs().clone(), Arc::new(MemoryMetaStore::new()));
    let mut memo = super::index::TreeRowMemo::new();
    let meta = r.meta().as_ref();
    for (h, _, files) in tree_shape(r, root).await {
        if let Some(row) = stored(meta, TREE_KIND, &h).await {
            let want = fresh.recompute_tree_row(h, &mut memo).await.unwrap();
            assert!(
                r.same_filter(&row, &want).await.unwrap(),
                "{what}: filter of {h}"
            );
        }
        for (f, size) in files {
            if let Some(row) = stored(meta, BLOB_KIND, &f).await {
                let want = if size > MAX_INDEXED_BYTES {
                    BlobRow::NotIndexed(super::trigram::Skip::TooLarge)
                } else {
                    BlobRow::of(&r.blobs().get(&f).await.unwrap().unwrap())
                };
                assert!(
                    r.same_blob_set(&row, &want.encode()).await.unwrap(),
                    "{what}: row of blob {f}"
                );
            }
        }
    }
}

/// Version after version of a directory, with files added, changed and
/// removed at random: a memo carried across them gives byte for byte the
/// row of an empty one.
#[tokio::test]
async fn a_carried_memo_recomputes_the_rows_an_empty_one_does() {
    let r = repo();
    let mut rng = Rng(0x5EED);
    let mut files: BTreeMap<String, Vec<u8>> = (0..150)
        .map(|i| (format!("d/f{i:03}"), random_file(&mut rng)))
        .collect();
    let mut carried = super::index::TreeRowMemo::new();
    for version in 0..30 {
        for _ in 0..3 {
            let path = format!("d/f{:03}", rng.below(200));
            if rng.below(3) == 0 {
                files.remove(&path);
            } else {
                files.insert(path, random_file(&mut rng));
            }
        }
        let list: Vec<File<'_>> = (files.iter())
            .map(|(p, c)| (p.as_str(), Some(c.as_slice())))
            .collect();
        let root = r.root_tree(commit(&r, &[], &list).await).await.unwrap();
        let got = r.recompute_tree_row(root, &mut carried).await.unwrap();
        let mut empty = super::index::TreeRowMemo::new();
        let want = r.recompute_tree_row(root, &mut empty).await.unwrap();
        assert!(got == want, "version {version}");
    }
}

/// Store the filters of some directories of `root` (each with its subtree,
/// as derivation does) and the rows of some files.
pub(crate) async fn index_some(r: &Repo, seed: u64, id: ChangesetId) {
    let mut rng = Rng(seed ^ 0x05ee_d0f1_e7e1);
    let c = super::index::Counters::default();
    // Under the changeset whose tree it indexes, as a search reads.
    Repo::under(&[id], async {
        let root = r.root_tree(id).await.unwrap();
        for (h, _, files) in tree_shape(r, root).await {
            if rng.below(4) == 0 {
                r.tree_row(h, &c).await.unwrap();
            }
            for (f, size) in files {
                if rng.below(3) == 0 {
                    r.blob_row(f, size, &c).await.unwrap();
                }
            }
        }
    })
    .await
}

/// Derived in level batches over random trees and random partial indexes
/// (an earlier revision's rows, some subtrees', some files'), every stored
/// row is byte for byte what `recompute_tree_row` gives, every stored filter
/// has its subtree stored, and deriving again computes nothing.
#[tokio::test]
async fn level_batches_store_the_rows_recompute_gives() {
    for seed in 1..=40u64 {
        let what = format!("seed {seed}");
        let (r, _) = probed();
        let mut rng = Rng(seed | 1);
        let files = level_tree(seed, 5 + rng.below(70));
        let c1 = commit_files(&r, &[], &files).await;
        if rng.below(2) == 0 {
            r.derive_search(c1).await.unwrap();
        }
        let paths: Vec<&String> = files.keys().collect();
        let mut edits = Files::new();
        for _ in 0..rng.below(8) {
            let p = paths[rng.below(paths.len())].clone();
            edits.insert(p, (random_file(&mut rng), FileKind::Regular));
        }
        let c2 = commit_files(&r, &[c1], &edits).await;
        let root = r.root_tree(c2).await.unwrap();
        if rng.below(3) != 0 {
            index_some(&r, seed, c2).await;
        }
        assert_closed(&r, root, &what).await;
        r.derive_search(c2).await.unwrap();
        assert!(stored(r.meta().as_ref(), TREE_KIND, &root).await.is_some());
        let dirs = assert_closed(&r, root, &what).await;
        assert_eq!(dirs, tree_shape(&r, root).await.len(), "{what}");
        assert_rows_recomputed(&r, root, &what).await;
        let again = r.derive_search(c2).await.unwrap();
        assert_eq!((again.blob_rows, again.tree_rows), (0, 0), "{what}");
    }
}

/// Opening a wide directory reads its subdirectories' filters a chunk of
/// bounded bytes at a time, dropping each before the next (within the aim
/// for dense filters, past it but within its limit for small filters
/// followed by dense ones), and the walk
/// opens subdirectories ahead a few at a time, not on a task each (issue
/// 168). Every subdirectory matches, so none is pruned. The answer is that
/// of an unindexed search.
#[tokio::test]
async fn a_wide_directory_is_opened_in_bounded_chunks() {
    let (r, probe) = probed();
    // Random printable text: each directory's filter is dense (64 KiB).
    let mut rng = Rng(168);
    let mut dense = Files::new();
    for d in 0..400 {
        let mut body: Vec<u8> = (0..40_000).map(|_| b' ' + rng.below(95) as u8).collect();
        body.extend_from_slice(b"\nneedle here\n");
        dense.insert(format!("w/d{d:03}/f"), (body, FileKind::Regular));
    }
    let mut small = Files::new();
    for d in 0..1_000 {
        let body = format!("small {d}\n").into_bytes();
        small.insert(format!("w/d{d:04}/f"), (body, FileKind::Regular));
    }
    // Small filters before dense ones: a later chunk is sized for the small
    // ones and holds dense ones, past the aim but within `MOST_HELD`. The
    // subdirectories are those above, so their filters are derived already.
    let mut mixed = dense.clone();
    for (path, file) in small.iter().take(200) {
        mixed.insert(path.replace("w/d", "w/a"), file.clone());
    }
    let (aim, most) = (super::OPEN_BYTES, super::MOST_HELD);
    for (files, query, bytes) in [
        (dense, "needle", Some((aim / 4, aim))),
        (small, "small", None),
        (mixed, "needle", Some((aim, most))),
    ] {
        let c = commit_files(&r, &[], &files).await;
        r.derive_search(c).await.unwrap();
        let plain = SearchQuery {
            use_index: false,
            limit: MAX_LIMIT,
            ..SearchQuery::new(query)
        };
        let want = r.search(c, &plain).await.unwrap();
        assert!(!want.matches.is_empty());
        // Read every filter from the store, not the cache.
        r.search_trees.clear();
        probe.filters_held.restart();
        probe.most_filter_keys.store(0, SeqCst);
        let q = SearchQuery {
            limit: MAX_LIMIT,
            ..SearchQuery::new(query)
        };
        // The test's runtime runs on this thread, so a task that yields
        // sees every point at which the search yields.
        let most_tasks = Arc::new(AtomicUsize::new(0));
        let sampler = tokio::spawn({
            let most = most_tasks.clone();
            async move {
                loop {
                    let tasks = tokio::runtime::Handle::current()
                        .metrics()
                        .num_alive_tasks();
                    most.fetch_max(tasks, SeqCst);
                    tokio::task::yield_now().await;
                }
            }
        });
        let got = r.search(c, &q).await.unwrap();
        sampler.abort();
        assert_eq!(hits(&got), hits(&want), "{query}");
        let keys = probe.most_filter_keys.load(SeqCst);
        assert!(keys <= super::OPEN_KEYS, "{keys} filters in one read");
        let held = probe.filters_held.most.load(SeqCst);
        if let Some((least, most)) = bytes {
            assert!(held <= most, "{query}: {held} bytes of filters held");
            assert!(
                held > least,
                "{query}: {held} bytes: dense filters filled chunks"
            );
        }
        let tasks = most_tasks.load(SeqCst);
        assert!(tasks <= 4 * super::OPEN_AHEAD, "{tasks} tasks");
    }
}

/// A chunk with a missing filter is judged only once the reads already in
/// flight have finished: a read started and left waiting would hold its pool
/// connection while the derivation of the missing filter waits for one. With
/// a single slot, taken for the length of each read as a pool's connection
/// is, two searches that meet the same missing filter, the second waiting for
/// the first one's derivation, both finish.
#[tokio::test]
async fn a_missing_filter_waits_for_the_reads_in_flight() {
    let (r, probe) = probed();
    let mut files = Files::new();
    for d in 0..500 {
        let body = format!("small {d}\n").into_bytes();
        files.insert(format!("w/d{d:03}/f"), (body, FileKind::Regular));
    }
    let c = commit_files(&r, &[], &files).await;
    r.derive_search(c).await.unwrap();
    // A subdirectory in the second chunk loses its filter.
    let lost = Repo::reading_under(
        &[c],
        Box::pin(async {
            let root = r.read_tree(r.root_tree(c).await?).await?;
            let Some(TreeEntry::Dir { tree: w }) = root.entries.get("w").cloned() else {
                panic!("w is a directory");
            };
            let w = r.read_tree(w).await?;
            let Some(TreeEntry::Dir { tree }) = w.entries.get("d200").cloned() else {
                panic!("d200 is a directory");
            };
            Ok::<Hash, Error>(tree)
        }),
    )
    .await
    .unwrap();
    const { assert!(super::FIRST_CHUNK < 200 && 200 < super::FIRST_CHUNK + super::OPEN_KEYS) };
    r.meta()
        .delete_derived_keys(&[TREE_KIND], &[lost])
        .await
        .unwrap();
    r.search_trees.clear();
    let q = SearchQuery {
        limit: MAX_LIMIT,
        ..SearchQuery::new("small 20")
    };
    let want = r
        .search(
            c,
            &SearchQuery {
                use_index: false,
                ..q.clone()
            },
        )
        .await
        .unwrap();
    assert_eq!(want.matches.len(), 11);
    let slot = Arc::new(tokio::sync::Semaphore::new(1));
    *probe.slots.lock().unwrap() = Some((slot, std::time::Duration::from_millis(20)));
    let both = futures_util::future::join(r.search(c, &q), r.search(c, &q));
    let (a, b) = tokio::time::timeout(std::time::Duration::from_secs(30), both)
        .await
        .expect("both searches finish with one slot");
    assert_eq!(hits(&a.unwrap()), hits(&want));
    assert_eq!(hits(&b.unwrap()), hits(&want));
    *probe.slots.lock().unwrap() = None;
    assert!(r
        .meta()
        .get_derived(TREE_KIND, &lost)
        .await
        .unwrap()
        .is_some());
}

/// A level wider than a batch is split, a directory of more files than a
/// batch is a batch of its own, and every write stays within the rows and
/// bytes a batch may carry, with the rows those of a single derivation.
#[tokio::test]
async fn wide_levels_split_into_bounded_batches() {
    let (r, probe) = probed();
    let mut files = Files::new();
    for i in 0..5_000 {
        files.insert(
            format!("flat/f{i}"),
            (format!("flat {i}\n").into(), FileKind::Regular),
        );
    }
    for d in 0..1_500 {
        for f in 0..2 {
            let body = format!("narrow {d} {f}\n").into_bytes();
            files.insert(format!("n/d{d}/f{f}"), (body, FileKind::Regular));
        }
    }
    // Random printable text: tens of thousands of distinct trigrams, so
    // each of these directories' filters is dense (64 KiB).
    let mut rng = Rng(77);
    for d in 0..300 {
        let body: Vec<u8> = (0..40_000).map(|_| b' ' + rng.below(95) as u8).collect();
        files.insert(format!("dense/d{d}/f"), (body, FileKind::Regular));
    }
    let c = commit_files(&r, &[], &files).await;
    let root = r.root_tree(c).await.unwrap();
    let report = r.derive_search(c).await.unwrap();
    assert_eq!(report.blob_rows, 5_000 + 3_000 + 300);
    assert_eq!(report.tree_rows, 1 + 1 + 1 + 1 + 1_500 + 300);
    let dense = r
        .meta()
        .get_derived(
            TREE_KIND,
            &tree_shape(&r, root)
                .await
                .into_iter()
                .find(|(_, dirs, files)| {
                    dirs.is_empty() && files.len() == 1 && files[0].1 == 40_000
                })
                .unwrap()
                .0,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        dense.len(),
        1 + (super::trigram::BLOOM_BITS / 8),
        "a dense filter"
    );
    assert!(probe.most_rows.load(SeqCst) <= super::index::WRITE_ROWS);
    let most = probe.most_bytes.load(SeqCst);
    assert!(
        most <= super::index::BATCH_BYTES + dense.len(),
        "{most} bytes in one write"
    );
    assert!(
        most > super::index::BATCH_BYTES / 2,
        "{most}: dense filters filled a write"
    );
    // Each row written once.
    for (h, _, files) in tree_shape(&r, root).await {
        assert_eq!(probe.writes_of(TREE_KIND, h), 1);
        for (f, _) in files {
            assert_eq!(probe.writes_of(BLOB_KIND, f), 1);
        }
    }
    assert_closed(&r, root, "wide").await;
    assert_rows_recomputed(&r, root, "wide").await;
}

/// The swarm's shape (agents' directories beside a larger tree), with a
/// land changing two files of one agent.
async fn swarm_land(r: &Repo, parent: ChangesetId, seq: usize) -> ChangesetId {
    let a = (seq * 7919) % 500;
    let mut files = Files::new();
    for f in 0..2 {
        let path = if seq.is_multiple_of(50) {
            format!("hot/h{}", seq % 8)
        } else {
            format!("agents/a{a}/f{f}")
        };
        let body = format!("swarm a{a} s{seq} file {f}\n").into_bytes();
        files.insert(path, (body, FileKind::Regular));
    }
    commit_files(r, &[parent], &files).await
}

/// Metadata round trips of deriving, and of searching, a head `gap` lands
/// past the indexed one, on the swarm's shape.
async fn round_trips_at(gap: usize) -> (u64, u64) {
    let (r, probe) = probed();
    let mut files = Files::new();
    for top in 0..10 {
        for sub in 0..5 {
            for f in 0..10 {
                let body = format!("fn t{top}_s{sub}_f{f}() {{}}\n").into_bytes();
                files.insert(format!("t{top}/s{sub}/f{f}.c"), (body, FileKind::Regular));
            }
        }
    }
    for i in 0..6 {
        files.insert(
            format!("ROOT{i}"),
            (format!("root {i}\n").into(), FileKind::Regular),
        );
    }
    for a in 0..500 {
        for f in 0..2 {
            let body = format!("swarm a{a} file {f}\n").into_bytes();
            files.insert(format!("agents/a{a}/f{f}"), (body, FileKind::Regular));
        }
    }
    let mut head = commit_files(&r, &[], &files).await;
    r.derive_search(head).await.unwrap();
    let mut seq = 0;
    let mut gap_head = |r: Repo, mut head: ChangesetId| {
        let start = seq;
        seq += gap;
        async move {
            for s in start + 1..=start + gap {
                head = swarm_land(&r, head, s).await;
            }
            r.root_tree(head).await.unwrap();
            head
        }
    };
    head = gap_head(r.clone(), head).await;
    let before = probe.calls();
    r.derive_search(head).await.unwrap();
    let derive = probe.calls() - before;
    head = gap_head(r.clone(), head).await;
    let before = probe.calls();
    let res = r
        .search(head, &SearchQuery::new("swarm a17 "))
        .await
        .unwrap();
    assert!(res.stats.tree_rows_derived > 0);
    (derive, probe.calls() - before)
}

/// Deriving or searching a head many lands past the index costs a few
/// metadata round trips per level of the tree, not a few per land. Deriving
/// a directory at a time made 13, 199 and 769 round trips at gaps of 1, 32
/// and 128 (searching: 17, 201, 769); in level batches it is 10 (14) at any
/// gap. A search reads the filters of `agents/`, 500 subdirectories, in
/// three chunks rather than one (issue 168): two more.
#[tokio::test]
async fn a_gap_of_many_lands_costs_round_trips_per_level() {
    for gap in [1, 32, 128] {
        let (derive, search) = round_trips_at(gap).await;
        eprintln!("gap {gap}: derive_search {derive} round trips, search {search}");
        assert!(derive <= 12, "gap {gap}: derive_search made {derive}");
        assert!(search <= 18, "gap {gap}: search made {search}");
    }
}

// ---- one derivation per root, and warm loops of their own ----

/// Wait, up to 20 s, until `done` says so.
async fn wait_until<F, Fut>(what: &str, mut done: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let start = std::time::Instant::now();
    while !done().await {
        assert!(
            start.elapsed() < std::time::Duration::from_secs(20),
            "timed out waiting until {what}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
}

/// Handles on `root`'s place in line: the map's, and two for each
/// derivation leading or waiting.
fn in_line(r: &Repo, root: Hash) -> usize {
    let flights = r.search_flights.lock().unwrap();
    flights.get(&root).map_or(0, Arc::strong_count)
}

/// Derivations of one root at once, two `derive_search` calls and a
/// search, write each row once: the later ones wait for the first, then
/// find the root's row stored. No place in line is left behind.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_derivations_of_one_root_write_it_once() {
    for seed in 1..=8u64 {
        let probe = Probe::new(std::time::Duration::from_millis(1));
        let r = Repo::new(Arc::new(MemoryBlobStore::new()), probe.clone());
        let c = commit_files(&r, &[], &level_tree(seed, 60)).await;
        let root = r.root_tree(c).await.unwrap();
        let q = SearchQuery::new("alpha");
        let (a, b, s) = tokio::join!(r.derive_search(c), r.derive_search(c), r.search(c, &q));
        let (a, b, s) = (a.unwrap(), b.unwrap(), s.unwrap());
        let dirs = tree_shape(&r, root).await;
        let derived = [a.tree_rows, b.tree_rows, s.stats.tree_rows_derived];
        assert_eq!(
            derived.iter().sum::<u64>(),
            dirs.len() as u64,
            "seed {seed}"
        );
        assert_eq!(derived.iter().filter(|&&n| n > 0).count(), 1, "seed {seed}");
        for (h, _, files) in &dirs {
            assert_eq!(probe.writes_of(TREE_KIND, *h), 1, "seed {seed}: {h}");
            for (f, _) in files {
                assert_eq!(probe.writes_of(BLOB_KIND, *f), 1, "seed {seed}: {f}");
            }
        }
        assert!(r.search_flights.lock().unwrap().is_empty());
    }
}

/// A leader that is cancelled, or fails, just gives up its place: the
/// derivation waiting behind it derives the root itself and never sees the
/// leader's error, and the place in line is removed once both are gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stopped_leader_hands_the_root_to_the_next_in_line() {
    for fail in [false, true] {
        let (r, probe) = probed();
        let c = commit_files(&r, &[], &level_tree(11, 50)).await;
        let root = r.root_tree(c).await.unwrap();
        *probe.hold.lock().unwrap() = Some("*".into());
        let leader = tokio::spawn({
            let r = r.clone();
            async move { r.derive_search(c).await }
        });
        wait_until("the leader writes", || async {
            probe.held.load(SeqCst) == 1
        })
        .await;
        let waiter = tokio::spawn({
            let r = r.clone();
            async move { r.derive_search(c).await }
        });
        wait_until("the waiter is in line", || async { in_line(&r, root) == 5 }).await;
        *probe.hold.lock().unwrap() = None;
        if fail {
            let held_call = probe.puts.load(SeqCst);
            *probe.fail.lock().unwrap() = Some((held_call, 0));
            probe.gate.add_permits(1);
            assert!(leader.await.unwrap().is_err());
        } else {
            leader.abort();
            assert!(leader.await.unwrap_err().is_cancelled());
        }
        let report = waiter.await.unwrap().unwrap();
        assert!(report.tree_rows > 0, "fail {fail}: the waiter derived");
        assert_eq!(
            assert_closed(&r, root, "handed over").await,
            tree_shape(&r, root).await.len()
        );
        assert_rows_recomputed(&r, root, "handed over").await;
        assert!(r.search_flights.lock().unwrap().is_empty(), "fail {fail}");
    }
}

/// A search waiting for another derivation of its root holds no pool
/// permit: with a single permit, a search of an indexed revision completes
/// while it waits.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_search_waiting_for_a_derivation_gives_back_its_pool_permit() {
    let probe = Probe::new(std::time::Duration::ZERO);
    let r = Repo::new(Arc::new(MemoryBlobStore::new()), probe.clone())
        .with_search_pool_permits(Some(1));
    let indexed = commit_files(&r, &[], &level_tree(3, 30)).await;
    r.derive_search(indexed).await.unwrap();
    let cold = commit_files(&r, &[], &level_tree(4, 30)).await;
    let root = r.root_tree(cold).await.unwrap();
    *probe.hold.lock().unwrap() = Some("*".into());
    let warm = tokio::spawn({
        let r = r.clone();
        async move { r.derive_search(cold).await }
    });
    wait_until("the warm writes", || async { probe.held.load(SeqCst) == 1 }).await;
    let q = SearchQuery::new("alpha");
    let waiting = tokio::spawn({
        let (r, q) = (r.clone(), q.clone());
        async move { r.search(cold, &q).await }
    });
    wait_until("the search is in line", || async { in_line(&r, root) == 5 }).await;
    let other = tokio::time::timeout(std::time::Duration::from_secs(10), r.search(indexed, &q))
        .await
        .expect("a search of an indexed tree is not starved of permits")
        .unwrap();
    assert_eq!(other.stats.tree_rows_derived, 0);
    *probe.hold.lock().unwrap() = None;
    probe.gate.add_permits(1);
    assert!(warm.await.unwrap().unwrap().tree_rows > 0);
    let res = waiting.await.unwrap().unwrap();
    assert_eq!(
        (res.stats.blob_rows_derived, res.stats.tree_rows_derived),
        (0, 0),
        "it waited, then read the rows"
    );
    assert_eq!(res.matches, r.search(cold, &q).await.unwrap().matches);
    assert!(r.search_flights.lock().unwrap().is_empty());
}

/// Each index group warms in a loop of its own: with path history's writes
/// held, the search loop still indexes a head that moved after.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_slow_history_group_does_not_delay_search_warming() {
    use crate::derived::DerivedKind;
    let (r, probe) = probed();
    let base = commit_files(&r, &[], &level_tree(5, 20)).await;
    r.meta().cas_ref("main", None, Some(base)).await.unwrap();
    *probe.hold.lock().unwrap() = Some(crate::derived::HistoryTree::NAME.into());
    let task =
        crate::warm::Warmer::new(r.clone(), true).spawn(std::time::Duration::from_millis(10));
    wait_until("history is held", || async { probe.held.load(SeqCst) >= 1 }).await;
    let head = commit_files(&r, &[base], &level_tree(6, 20)).await;
    r.meta()
        .cas_ref("main", Some(base), Some(head))
        .await
        .unwrap();
    let root = r.root_tree(head).await.unwrap();
    let meta = r.meta().clone();
    wait_until("the moved head's search rows are stored", || {
        let meta = meta.clone();
        async move { stored(meta.as_ref(), TREE_KIND, &root).await.is_some() }
    })
    .await;
    assert!(probe.held.load(SeqCst) >= 1, "history is still held");
    let history = stored(meta.as_ref(), crate::derived::HistoryTree::NAME, &head.0).await;
    assert!(history.is_none());
    task.abort();
    let _ = task.await;
    *probe.hold.lock().unwrap() = None;
    probe.gate.add_permits(100);
}

// ---- patched filters (ADR 0094) ----

/// Count the stored `tree-trigrams-v2` rows by tag: whole, saturated,
/// patch.
async fn tags(r: &Repo) -> [usize; 3] {
    let mut out = [0; 3];
    for (_, row) in r
        .meta()
        .list_derived(TREE_KIND, None, usize::MAX)
        .await
        .unwrap()
    {
        match TreeRow::parse(&row).unwrap() {
            TreeRow::Keyframe(_) => out[0] += 1,
            TreeRow::Saturated => out[1] += 1,
            TreeRow::Patch(_) => out[2] += 1,
        }
    }
    out
}

/// Lines of text with about 6 bytes in 7 drawn from the first `letters` of
/// 36 letters and digits: many distinct trigrams, as source code has.
fn noisy_text(rng: &mut Rng, bytes: usize, letters: usize) -> Vec<u8> {
    const ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
    let mut out = Vec::with_capacity(bytes + 1);
    while out.len() < bytes {
        out.push(match rng.below(70) {
            0 => b'\n',
            1..=9 => b' ',
            _ => ALPHABET[rng.below(letters)],
        });
    }
    out.push(b'\n');
    out
}

/// Over chained lands, derived as the warmer derives them (some heads
/// skipped), every filter row is whole, saturated or a patch, and search
/// answers exactly as a scan of the files at every head, through the
/// filters' cache and without it. Big files saturate their directories and
/// every directory above; small edits patch; rewrites start new keyframes.
#[tokio::test]
async fn patched_and_saturated_filters_answer_like_a_scan() {
    let mut totals = [0; 3];
    let mut searches = 0;
    for seed in 1..=24u64 {
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let r = repo();
        let dirs = ["", "src/", "src/deep/", "lib/x/", "docs/", "a/b/c/"];
        let mut live: BTreeMap<String, Vec<u8>> = BTreeMap::new();
        let mut head: Vec<ChangesetId> = Vec::new();
        for land in 0..10 {
            let mut files: BTreeMap<String, Option<Vec<u8>>> = BTreeMap::new();
            let first = land == 0;
            for _ in 0..if first { 30 } else { 1 + rng.below(3) } {
                let path = format!("{}f{}.rs", rng.pick(&dirs), rng.below(6));
                let body = match (live.get(&path), rng.below(10)) {
                    // An edit: a line appended.
                    (Some(old), 0..=5) => {
                        let mut b = old.clone();
                        b.extend(random_file(&mut rng));
                        Some(b)
                    }
                    (Some(_), 6) => None,
                    // Enough distinct trigrams to saturate a filter.
                    (_, 7) if seed % 3 == 0 => Some(noisy_text(&mut rng, 60_000, 36)),
                    _ => Some(random_file(&mut rng)),
                };
                files.insert(path, body);
            }
            for (p, c) in &files {
                match c {
                    Some(c) => live.insert(p.clone(), c.clone()),
                    None => live.remove(p),
                };
            }
            let refs: Vec<File> = files
                .iter()
                .map(|(p, c)| (p.as_str(), c.as_deref()))
                .collect();
            let id = commit(&r, &head, &refs).await;
            head = vec![id];
            // The warmer skips some heads when lands outrun it.
            if rng.below(4) != 0 {
                r.derive_search(id).await.unwrap();
            }
            if land % 3 != 2 {
                continue;
            }
            let texts: Vec<String> = live
                .values()
                .filter_map(|b| String::from_utf8(b.clone()).ok())
                .collect();
            let cold = Repo::new(r.blobs().clone(), r.meta().clone());
            for i in 0..8 {
                let q = random_query(&mut rng, &texts);
                let want = oracle(&r, id, &q).await;
                let by = if i % 2 == 0 { &r } else { &cold };
                let got = by.search(id, &q).await.unwrap();
                assert_eq!(
                    (render(&got), got.truncated),
                    want,
                    "seed {seed} land {land} query {q:?}"
                );
                searches += 1;
            }
        }
        let root = r.root_tree(head[0]).await.unwrap();
        r.derive_search(head[0]).await.unwrap();
        assert_closed(&r, root, &format!("seed {seed}")).await;
        assert_rows_recomputed(&r, root, &format!("seed {seed}")).await;
        let t = tags(&r).await;
        for (a, b) in totals.iter_mut().zip(t) {
            *a += b;
        }
    }
    assert!(searches > 500, "{searches} searches");
    let [whole, saturated, patches] = totals;
    assert!(
        whole > 50 && saturated > 20 && patches > 100,
        "every tag was exercised: {totals:?}"
    );
}

/// A long chain of small lands into a few busy directories of a tree with
/// as many distinct trigrams as real source has stores at least five times
/// fewer filter bytes than whole rows (`tree-trigrams-v1`) would.
#[tokio::test]
async fn patches_store_five_times_fewer_filter_bytes_than_whole_rows() {
    let mut rng = Rng(0x0094);
    let r = repo();
    let mut files = Files::new();
    let mut live: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    for top in 0..6 {
        for sub in 0..6 {
            for f in 0..12 {
                let path = format!("t{top}/s{sub}/f{f}.rs");
                let body = noisy_text(&mut rng, 1500, 30);
                live.insert(path.clone(), body.clone());
                files.insert(path, (body, FileKind::Regular));
            }
        }
    }
    let mut head = commit_files(&r, &[], &files).await;
    r.derive_search(head).await.unwrap();
    let rows_of = |r: &Repo, kind: &'static str| {
        let m = r.meta().clone();
        async move {
            m.list_derived(kind, None, usize::MAX)
                .await
                .unwrap()
                .into_iter()
                .collect::<BTreeMap<Hash, Bytes>>()
        }
    };
    let (before, before_kf) = (
        rows_of(&r, TREE_KIND).await,
        rows_of(&r, KEYFRAME_KIND).await,
    );
    let root = r.root_tree(head).await.unwrap();
    assert_eq!(
        stored(r.meta().as_ref(), TREE_KIND, &root).await.unwrap()[0],
        1,
        "dense root"
    );
    let busy = ["t1/s2", "t1/s4", "t3/s0", "t5/s5"];
    for _ in 0..80 {
        let path = format!("{}/f{}.rs", rng.pick(&busy), rng.below(12));
        let body = live.get_mut(&path).unwrap();
        body.extend(noisy_text(&mut rng, 60, 30));
        let one = Files::from([(path, (body.clone(), FileKind::Regular))]);
        head = commit_files(&r, &[head], &one).await;
        r.derive_search(head).await.unwrap();
    }
    let (after, after_kf) = (
        rows_of(&r, TREE_KIND).await,
        rows_of(&r, KEYFRAME_KIND).await,
    );
    let (mut v2, mut v1) = (0, 0);
    for (h, row) in &after {
        if before.contains_key(h) {
            continue;
        }
        v2 += row.len();
        // What `tree-trigrams-v1` stored for the same filter.
        v1 += match stored_filter(&r, *h).await {
            Some(f) => f.encode().len(),
            None => 1 + super::trigram::BLOOM_BITS / 8,
        };
    }
    for (h, row) in &after_kf {
        if !before_kf.contains_key(h) {
            v2 += row.len();
        }
    }
    eprintln!(
        "80 lands: whole rows {v1} bytes, patches and keyframes {v2} bytes ({:.1}x)",
        v1 as f64 / v2 as f64
    );
    assert!(v1 >= 5 * v2, "{v1} bytes whole, {v2} patched");
    assert_rows_recomputed(&r, r.root_tree(head).await.unwrap(), "chain").await;
}

/// A whole row becomes the keyframe of its successor's patch, and a head
/// whose first parent the warmer skipped patches on the nearest indexed
/// first-parent ancestor's keyframe instead of starting a new one.
#[tokio::test]
async fn a_skipped_parent_patches_on_the_nearest_indexed_ancestor() {
    let r = repo();
    let base = commit(&r, &[], &[("src/a.rs", Some(b"fn alpha() {}\n"))]).await;
    r.derive_search(base).await.unwrap();
    let one = commit(&r, &[base], &[("src/a.rs", Some(b"fn alpha() { beta }\n"))]).await;
    r.derive_search(one).await.unwrap();
    let (base_root, one_root) = (
        r.root_tree(base).await.unwrap(),
        r.root_tree(one).await.unwrap(),
    );
    let row = stored(r.meta().as_ref(), TREE_KIND, &one_root)
        .await
        .unwrap();
    match TreeRow::parse(&row).unwrap() {
        TreeRow::Patch(p) => assert_eq!(p.base, base_root, "the whole row became a keyframe"),
        other => panic!("{other:?}"),
    }
    assert_eq!(
        stored(r.meta().as_ref(), KEYFRAME_KIND, &base_root).await,
        stored(r.meta().as_ref(), TREE_KIND, &base_root).await,
        "the keyframe is the predecessor's whole row"
    );
    assert!(stored(r.meta().as_ref(), KEYFRAME_KIND, &one_root)
        .await
        .is_none());
    let two = commit(&r, &[one], &[("src/b.rs", Some(b"gamma\n"))]).await;
    let three = commit(&r, &[two], &[("src/c.rs", Some(b"delta\n"))]).await;
    r.derive_search(three).await.unwrap();
    let root = r.root_tree(three).await.unwrap();
    let row = stored(r.meta().as_ref(), TREE_KIND, &root).await.unwrap();
    match TreeRow::parse(&row).unwrap() {
        TreeRow::Patch(p) => assert_eq!(p.base, base_root, "on the ancestor's keyframe"),
        other => panic!("{other:?}"),
    }
    assert!(stored(r.meta().as_ref(), KEYFRAME_KIND, &root)
        .await
        .is_none());
    let got = r.search(three, &SearchQuery::new("delta")).await.unwrap();
    assert_eq!(hits(&got), [("src/c.rs".into(), 1)]);
    assert_rows_recomputed(&r, root, "skipped").await;
}

/// A patch whose keyframe was deleted (a page-ordered `repair drop`
/// racing a derivation) counts as not stored: search and `derive_search`
/// derive it again and overwrite it, instead of failing.
#[tokio::test]
async fn a_patch_without_its_keyframe_is_derived_again() {
    let mut files = Files::new();
    for d in 0..6 {
        for f in 0..4 {
            let body = format!("fn d{d}_f{f}() {{ needle_{d} }}\n").into_bytes();
            files.insert(format!("src/d{d}/f{f}.rs"), (body, FileKind::Regular));
        }
    }
    for searching in [false, true] {
        let r = repo();
        let base = commit_files(&r, &[], &files).await;
        r.derive_search(base).await.unwrap();
        let mut edit = Files::new();
        edit.insert(
            "src/d2/f1.rs".into(),
            (
                b"fn changed() { needle_2 extra }\n".to_vec(),
                FileKind::Regular,
            ),
        );
        let head = commit_files(&r, &[base], &edit).await;
        r.derive_search(head).await.unwrap();
        let root = r.root_tree(head).await.unwrap();
        let row = stored(r.meta().as_ref(), TREE_KIND, &root).await.unwrap();
        let TreeRow::Patch(p) = TreeRow::parse(&row).unwrap() else {
            panic!("a patch")
        };
        let gone = r
            .meta()
            .delete_derived_keys(&[KEYFRAME_KIND], &[p.base])
            .await
            .unwrap();
        assert_eq!(gone, 1);
        // A new process: nothing cached.
        let fresh = Repo::new(r.blobs().clone(), r.meta().clone());
        if searching {
            let got = fresh
                .search(head, &SearchQuery::new("needle_2 extra"))
                .await
                .unwrap();
            assert_eq!(hits(&got), [("src/d2/f1.rs".into(), 1)]);
        } else {
            fresh.derive_search(head).await.unwrap();
        }
        // A search without the parent at hand rewrites it whole; the
        // warmer's derivation patches it again, its keyframe written first.
        let row = stored(r.meta().as_ref(), TREE_KIND, &root).await.unwrap();
        if searching {
            assert!(
                matches!(TreeRow::parse(&row).unwrap(), TreeRow::Keyframe(_)),
                "rewritten whole"
            );
        }
        assert_closed(&r, root, "rederived").await;
        assert_rows_recomputed(&r, root, "rederived").await;
    }
}

/// `dirs` directories below `wide/`, each with a dense filter (64 KiB): the
/// same large file, and a small one of its own.
fn dense_dirs(dirs: usize) -> Files {
    let mut rng = Rng(77);
    let body: Vec<u8> = (0..40_000).map(|_| b' ' + rng.below(95) as u8).collect();
    let mut files = Files::new();
    for d in 0..dirs {
        let own = format!("own {d}\n").into_bytes();
        files.insert(format!("wide/d{d}/a"), (body.clone(), FileKind::Regular));
        files.insert(format!("wide/d{d}/b"), (own, FileKind::Regular));
    }
    files
}

/// `line` added to the small file of each of `dirs`.
fn edited(dirs: impl IntoIterator<Item = usize>, line: &str) -> Files {
    let edit = |d| (format!("own {d}\n{line}\n").into_bytes(), FileKind::Regular);
    dirs.into_iter()
        .map(|d| (format!("wide/d{d}/b"), edit(d)))
        .collect()
}

/// One changed file below a directory with many subdirectories: all their
/// filters are merged again, and other tasks of the worker get their turns
/// meanwhile. 540 dense filters are more than `KNOWN_BYTES` holds (512),
/// so the ones that do not fit are read again; with half of them stored as
/// patches those are merged with their keyframes. Every filter stored is
/// the one its files give.
#[tokio::test]
async fn deriving_a_wide_directory_lets_other_tasks_run() {
    for (dirs, patched) in [(540, 0), (540, 270)] {
        let what = format!("{dirs} subdirectories, {patched} patched");
        let r = repo();
        let mut head = commit_files(&r, &[], &dense_dirs(dirs)).await;
        r.derive_search(head).await.unwrap();
        if patched > 0 {
            head = commit_files(&r, &[head], &edited(0..patched, "patched")).await;
            r.derive_search(head).await.unwrap();
            assert!(tags(&r).await[2] >= patched, "{what}: {:?}", tags(&r).await);
        }
        head = commit_files(&r, &[head], &edited([dirs - 1], "changed")).await;
        // The tree's nodes are at hand: only the derivation is counted.
        let root = r.root_tree(head).await.unwrap();
        let turns = Arc::new(AtomicUsize::new(0));
        let other = tokio::spawn({
            let turns = turns.clone();
            async move {
                loop {
                    turns.fetch_add(1, SeqCst);
                    tokio::task::yield_now().await;
                }
            }
        });
        let report = r.derive_search(head).await.unwrap();
        let turns = turns.load(SeqCst);
        other.abort();
        assert_eq!(report.tree_rows, 3, "{what}");
        // A turn every four filters of 64 KiB, those read again included.
        assert!(turns >= dirs / 4, "{what}: {turns} turns");
        assert_rows_recomputed(&r, root, &what).await;
    }
}

/// A subdirectory's patch that does not fit its keyframe is no filter to
/// merge: the directory above is not derived from it, by the warmer or by a
/// search, until the damage is repaired.
#[tokio::test]
async fn a_damaged_patch_below_is_not_merged() {
    let r = repo();
    let mut files = Files::new();
    for d in 0..6 {
        let body = format!("fn d{d}() {{ needle_{d} }}\n").into_bytes();
        files.insert(format!("src/d{d}/f.rs"), (body, FileKind::Regular));
    }
    let edit = |d: usize, body: &str| {
        let body = (body.as_bytes().to_vec(), FileKind::Regular);
        Files::from([(format!("src/d{d}/f.rs"), body)])
    };
    let base = commit_files(&r, &[], &files).await;
    r.derive_search(base).await.unwrap();
    let one = commit_files(&r, &[base], &edit(2, "fn d2() { needle_2 more }\n")).await;
    r.derive_search(one).await.unwrap();
    let two = commit_files(&r, &[one], &edit(4, "fn d4() { needle_4 more }\n")).await;
    let root = r.root_tree(two).await.unwrap();
    // The keyframe `src/d2`'s patch stands on becomes another filter, one
    // that has none of the positions.
    let mut d2 = r.root_tree(one).await.unwrap();
    for name in ["src", "d2"] {
        d2 = match Repo::under(&[one], r.read_tree(d2)).await.unwrap().entries[name] {
            TreeEntry::Dir { tree } => tree,
            _ => panic!("{name} is a directory"),
        };
    }
    let row = stored(r.meta().as_ref(), TREE_KIND, &d2).await.unwrap();
    let TreeRow::Patch(p) = TreeRow::parse(&row).unwrap() else {
        panic!("a patch")
    };
    let good = stored(r.meta().as_ref(), KEYFRAME_KIND, &p.base)
        .await
        .unwrap();
    let bad = Bytes::from(Bloom::default().encode());
    let put = |row: Bytes| r.meta().put_derived(KEYFRAME_KIND, &p.base, row);
    put(bad).await.unwrap();
    let cold = || Repo::new(r.blobs().clone(), r.meta().clone());
    let e = cold().derive_search(two).await.unwrap_err();
    assert!(e.to_string().contains("does not fit its keyframe"), "{e}");
    let query = SearchQuery::new("needle_4 more");
    assert!(cold().search(two, &query).await.is_err());
    assert!(stored(r.meta().as_ref(), TREE_KIND, &root).await.is_none());
    put(good).await.unwrap();
    let got = cold().search(two, &query).await.unwrap();
    assert_eq!(hits(&got), [("src/d4/f.rs".into(), 1)]);
    cold().derive_search(two).await.unwrap();
    assert_rows_recomputed(&r, root, "repaired").await;
}

/// The same below a directory that another child saturates, which needs no
/// other filter: the damage is an error for the next commit, not an index in
/// which a search silently misses the word.
#[tokio::test]
async fn a_damaged_patch_below_a_saturated_directory_is_an_error() {
    let mut rng = Rng(5);
    let r = repo();
    let file = |path: &str, body: &[u8]| {
        Files::from([(path.to_string(), (body.to_vec(), FileKind::Regular))])
    };
    let mut files = file("b/f", b"the needle_word is here\nzebra crossing gone\n");
    files.extend(file("c/f", b"other\n"));
    for i in 0..4 {
        let noisy = noisy_text(&mut rng, 200_000, 36);
        files.extend(file(&format!("a/big{i}"), &noisy));
    }
    let base = commit_files(&r, &[], &files).await;
    r.derive_search(base).await.unwrap();
    let edit = file("b/f", b"the needle_word is here\nmore\n");
    let one = commit_files(&r, &[base], &edit).await;
    r.derive_search(one).await.unwrap();
    let top = r.root_tree(one).await.unwrap();
    let top = Repo::under(&[one], r.read_tree(top)).await.unwrap();
    let dir = |name: &str| match top.entries[name] {
        TreeEntry::Dir { tree } => tree,
        _ => panic!("{name} is a directory"),
    };
    let meta = r.meta().as_ref();
    let a = stored(meta, TREE_KIND, &dir("a")).await.unwrap();
    assert!(matches!(TreeRow::parse(&a).unwrap(), TreeRow::Saturated));
    let b = stored(meta, TREE_KIND, &dir("b")).await.unwrap();
    let TreeRow::Patch(p) = TreeRow::parse(&b).unwrap() else {
        panic!("a patch")
    };
    let good = stored(meta, KEYFRAME_KIND, &p.base).await.unwrap();
    let bad = Bytes::from(Bloom::default().encode());
    let put = |row: Bytes| r.meta().put_derived(KEYFRAME_KIND, &p.base, row);
    put(bad).await.unwrap();
    let two = commit_files(&r, &[one], &file("c/f", b"other two\n")).await;
    let cold = || Repo::new(r.blobs().clone(), r.meta().clone());
    let before = all_rows(&r, TREE_KIND).await;
    let query = SearchQuery::new("needle_word");
    let misfit = "does not fit its keyframe";
    let e = cold().derive_search(two).await.unwrap_err();
    assert!(e.to_string().contains(misfit), "{e}");
    let e = cold().search(two, &query).await.unwrap_err();
    assert!(e.to_string().contains(misfit), "{e}");
    let root = r.root_tree(two).await.unwrap();
    let mut after = all_rows(&r, TREE_KIND).await;
    assert!(!after.contains_key(&root), "no filter for the root");
    after.retain(|tree, _| before.contains_key(tree));
    assert_eq!(after, before, "what was stored stays");
    put(good).await.unwrap();
    let got = cold().search(two, &query).await.unwrap();
    assert_eq!(hits(&got), [("b/f".into(), 1)]);
    cold().derive_search(two).await.unwrap();
    assert_rows_recomputed(&r, root, "repaired").await;
}

/// The same with more keyframes than a derivation keeps in memory, dense
/// ones and sparse ones: the saturated directory merges none of them, and
/// still finds the damage of one, whether its keyframe was kept or not.
#[tokio::test]
async fn a_damaged_patch_that_is_not_kept_is_an_error_too() {
    let mut rng = Rng(5);
    let file = |body: Vec<u8>| (body, FileKind::Regular);
    let mut files: Files = (0..900)
        .map(|d| (format!("wide/d{d}/f"), file(format!("own {d}\n").into())))
        .collect();
    for i in 0..4 {
        let noisy = noisy_text(&mut rng, 200_000, 36);
        files.insert(format!("wide/a/big{i}"), file(noisy));
    }
    for (trigrams, dense) in [(40_000, true), (18_000, false)] {
        let r = repo();
        let base = commit_files(&r, &[], &files).await;
        r.derive_search(base).await.unwrap();
        let next = Files::from([("wide/new/f".to_string(), file(b"new\n".to_vec()))]);
        let head = commit_files(&r, &[base], &next).await;
        let root = r.root_tree(head).await.unwrap();
        let at_head = [head];
        let read = |tree| Repo::under(&at_head, r.read_tree(tree));
        let TreeEntry::Dir { tree } = read(root).await.unwrap().entries["wide"] else {
            panic!("a directory")
        };
        let wide = read(tree).await.unwrap();
        // A large filter stands for each of them: 40 MiB of keyframes and
        // more, each with a patch. Nothing merges them, so that it is not
        // the filter of the files does not matter.
        let mut before = Bloom::default();
        (0..trigrams).for_each(|_| before.insert(rng.below(1 << 24) as u32));
        let mut after = before.clone();
        (0..20).for_each(|_| after.insert(rng.below(1 << 24) as u32));
        let good = Bytes::from(before.encode());
        assert_eq!(good[0] == 1, dense);
        assert!(good.len() * 900 > 40 << 20, "{} bytes", good.len());
        let put = |kind: &'static str, key: Hash, row: Bytes| {
            let meta = r.meta().clone();
            async move { meta.put_derived(kind, &key, row).await.unwrap() }
        };
        let key = |d: usize| Hash::of_blob(format!("keyframe {d}").as_bytes());
        for d in 0..900 {
            let TreeEntry::Dir { tree } = wide.entries[format!("d{d}").as_str()] else {
                panic!("d{d} is a directory")
            };
            put(KEYFRAME_KIND, key(d), good.clone()).await;
            put(TREE_KIND, tree, after.patch_on(&key(d), &before).into()).await;
        }
        let cold = || Repo::new(r.blobs().clone(), r.meta().clone());
        // About a quarter are not kept, and which ones is chance.
        for d in (0..900).step_by(45) {
            // The patch adds what this one has already.
            put(KEYFRAME_KIND, key(d), after.encode().into()).await;
            let e = cold().derive_search(head).await.unwrap_err();
            assert!(e.to_string().contains("does not fit"), "d{d}: {e}");
            put(KEYFRAME_KIND, key(d), good.clone()).await;
        }
        cold().derive_search(head).await.unwrap();
    }
}

// ---- blob rows as patches on keyframes (ADR 0102) ----

/// Rows of `kind`, by key.
async fn all_rows(r: &Repo, kind: &str) -> BTreeMap<Hash, Bytes> {
    r.meta()
        .list_derived(kind, None, usize::MAX)
        .await
        .unwrap()
        .into_iter()
        .collect()
}

/// A long chain of small edits to a few source-like files stores at least
/// five times fewer blob row bytes than whole rows (`blob-trigrams-v1`)
/// would, keyframes included, and search answers as a scan throughout.
#[tokio::test]
async fn blob_patches_store_five_times_fewer_bytes_than_whole_rows() {
    let mut rng = Rng(0x0102);
    let r = repo();
    let mut files = Files::new();
    let mut live: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    for d in 0..4 {
        for f in 0..6 {
            let path = format!("src/d{d}/f{f}.rs");
            let body = noisy_text(&mut rng, 6_000, 30);
            live.insert(path.clone(), body.clone());
            files.insert(path, (body, FileKind::Regular));
        }
    }
    let mut head = commit_files(&r, &[], &files).await;
    r.derive_search(head).await.unwrap();
    let before = all_rows(&r, BLOB_KIND).await;
    let busy = ["src/d0/f1.rs", "src/d2/f3.rs", "src/d3/f0.rs"];
    for land in 0..120 {
        let path = rng.pick(&busy).to_string();
        let body = live.get_mut(&path).unwrap();
        // A few words replaced, as a small edit does.
        let at = rng.below(body.len() - 80);
        let words = noisy_text(&mut rng, 12, 30);
        body.splice(at..at + 12, words);
        let one = Files::from([(path, (body.clone(), FileKind::Regular))]);
        head = commit_files(&r, &[head], &one).await;
        r.derive_search(head).await.unwrap();
        if land % 30 == 29 {
            let texts: Vec<String> = live
                .values()
                .filter_map(|b| String::from_utf8(b.clone()).ok())
                .collect();
            for _ in 0..6 {
                let q = random_query(&mut rng, &texts);
                let want = oracle(&r, head, &q).await;
                let got = r.search(head, &q).await.unwrap();
                assert_eq!((render(&got), got.truncated), want, "land {land} {q:?}");
            }
        }
    }
    let (after, keyframes) = (
        all_rows(&r, BLOB_KIND).await,
        all_rows(&r, BLOB_KEYFRAME_KIND).await,
    );
    let (mut stored_bytes, mut whole_bytes, mut patches) = (0, 0, 0);
    for (h, row) in &after {
        if before.contains_key(h) {
            continue;
        }
        stored_bytes += row.len();
        let data = r.blobs().get(h).await.unwrap().unwrap();
        whole_bytes += BlobRow::of(&data).encode().len();
        patches += matches!(StoredBlob::parse(row), Ok(StoredBlob::Patch(_))) as usize;
    }
    stored_bytes += keyframes.values().map(Bytes::len).sum::<usize>();
    eprintln!(
        "120 lands: whole rows {whole_bytes} bytes, patches and {} keyframes {stored_bytes} \
         bytes ({:.1}x), {patches} patches",
        keyframes.len(),
        whole_bytes as f64 / stored_bytes as f64
    );
    assert!(patches >= 100, "{patches} patches");
    assert!(
        whole_bytes >= 5 * stored_bytes,
        "{whole_bytes} bytes whole, {stored_bytes} patched"
    );
    let root = r.root_tree(head).await.unwrap();
    assert_closed(&r, root, "chain").await;
    assert_rows_recomputed(&r, root, "chain").await;
}

/// A store an older server indexed holds only `blob-trigrams-v1` rows. An
/// upgraded server searches it without deriving a blob row, and the next
/// land's row patches on the v1 row's set, promoted to a keyframe.
#[tokio::test]
async fn v1_blob_rows_are_read_until_v2_rows_exist() {
    let mut files = Files::new();
    for d in 0..3 {
        for f in 0..4 {
            let mut body = format!("fn d{d}_f{f}() {{ needle_{d}_{f} }}\n").repeat(40);
            body.push_str(&format!("// tail {d} {f}\n"));
            files.insert(
                format!("src/d{d}/f{f}.rs"),
                (body.into_bytes(), FileKind::Regular),
            );
        }
    }
    let r = repo();
    let base = commit_files(&r, &[], &files).await;
    r.derive_search(base).await.unwrap();
    // What an older server leaves: the same whole rows under the old name.
    for (h, row) in all_rows(&r, BLOB_KIND).await {
        assert_eq!(row[0], 1, "an import's rows are whole");
        r.meta()
            .put_derived(super::index::RETIRED_BLOB_KIND, &h, row)
            .await
            .unwrap();
        r.meta()
            .delete_derived_keys(&[BLOB_KIND], &[h])
            .await
            .unwrap();
    }
    let fresh = Repo::new(r.blobs().clone(), r.meta().clone());
    let got = fresh
        .search(base, &SearchQuery::new("needle_1_2"))
        .await
        .unwrap();
    assert_eq!(hits(&got).len(), 40);
    assert_eq!(got.stats.blob_rows_derived, 0, "read the v1 rows");
    assert!(all_rows(&r, BLOB_KIND).await.is_empty());

    let path = "src/d1/f2.rs";
    let old = files[path].0.clone();
    let mut body = old.clone();
    body.extend(b"fn added() { needle_new }\n");
    let edit = Files::from([(path.to_string(), (body.clone(), FileKind::Regular))]);
    let head = commit_files(&fresh, &[base], &edit).await;
    fresh.derive_search(head).await.unwrap();
    let new_row = stored(r.meta().as_ref(), BLOB_KIND, &Hash::of_blob(&body))
        .await
        .unwrap();
    let StoredBlob::Patch(p) = StoredBlob::parse(&new_row).unwrap() else {
        panic!("a patch on the v1 row's set")
    };
    assert_eq!(p.base, Hash::of_blob(&old));
    assert!(stored(r.meta().as_ref(), BLOB_KEYFRAME_KIND, &p.base)
        .await
        .is_some());
    let got = fresh
        .search(head, &SearchQuery::new("needle_new"))
        .await
        .unwrap();
    assert_eq!(hits(&got), [(path.to_string(), 42)]);
    let root = r.root_tree(head).await.unwrap();
    assert_rows_recomputed(&r, root, "upgraded").await;
}

/// A blob patch whose keyframe was deleted (a `repair drop` racing a
/// derivation) counts as not stored: search derives the row again, whole.
#[tokio::test]
async fn a_blob_patch_without_its_keyframe_is_derived_again() {
    let r = repo();
    let path = "src/main.rs";
    let v1 = "fn main() { let alpha = 1; }\n".repeat(30);
    let base = commit_files(
        &r,
        &[],
        &Files::from([(
            path.to_string(),
            (v1.clone().into_bytes(), FileKind::Regular),
        )]),
    )
    .await;
    r.derive_search(base).await.unwrap();
    let v2 = format!("{v1}fn beta() {{ needle }}\n");
    let head = commit_files(
        &r,
        &[base],
        &Files::from([(
            path.to_string(),
            (v2.clone().into_bytes(), FileKind::Regular),
        )]),
    )
    .await;
    r.derive_search(head).await.unwrap();
    let key = Hash::of_blob(v2.as_bytes());
    let row = stored(r.meta().as_ref(), BLOB_KIND, &key).await.unwrap();
    let base_blob = StoredBlob::parse(&row).unwrap().base().expect("a patch");
    let gone = r
        .meta()
        .delete_derived_keys(&[BLOB_KEYFRAME_KIND], &[base_blob])
        .await
        .unwrap();
    assert_eq!(gone, 1);
    let fresh = Repo::new(r.blobs().clone(), r.meta().clone());
    let got = fresh
        .search(head, &SearchQuery::new("needle"))
        .await
        .unwrap();
    assert_eq!(hits(&got), [(path.to_string(), 31)]);
    assert_eq!(got.stats.blob_rows_derived, 1);
    let row = stored(r.meta().as_ref(), BLOB_KIND, &key).await.unwrap();
    assert_eq!(row[0], 1, "rewritten whole");
}
