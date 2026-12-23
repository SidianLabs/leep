//! Against a real server, a move builds the target's files from the
//! record and one diff only when the result's root tree is the server's
//! (`leep_cli::materialize::target_files`): the client's tree hash must be
//! the server's own, or every move would quietly list. Each case also runs
//! on a copy with `LEEP_LIST_BY_DIFF=0`, and the two must end alike.
//!
//! `LEEP_E2E_SWITCH_CASES` sets the number of random cases (default 12).
#![cfg(unix)]

mod common;

use std::collections::BTreeMap;
use std::fs;
use std::net::SocketAddr;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Output;

use common::*;

struct Setup {
    _tmp: tempfile::TempDir,
    _server: Server,
    metrics: SocketAddr,
    by_diff: Client,
    listed: Client,
    root: PathBuf,
}

fn setup() -> Setup {
    let tmp = tempfile::tempdir().unwrap();
    let stores = Stores::sqlite(tmp.path());
    let metrics: SocketAddr = format!("127.0.0.1:{}", free_port()).parse().unwrap();
    let listen = metrics.to_string();
    let server = Server::start_with(
        free_port(),
        &stores,
        tmp.path(),
        &["--metrics-listen", &listen],
    );
    let by_diff = Client::new(&server.url, &tmp.path().join("cache-diff"));
    let listed = Client::new(&server.url, &tmp.path().join("cache-list"));
    Setup {
        root: tmp.path().to_path_buf(),
        _tmp: tmp,
        _server: server,
        metrics,
        by_diff,
        listed,
    }
}

impl Setup {
    fn wc(&self, name: &str) -> PathBuf {
        let p = self.root.join(name);
        fs::create_dir_all(&p).unwrap();
        p
    }

    fn run(&self, listed: bool, cwd: &Path, args: &[&str]) -> Output {
        let c = if listed { &self.listed } else { &self.by_diff };
        c.cmd(cwd)
            .env("LEEP_LIST_BY_DIFF", if listed { "0" } else { "1" })
            .args(args)
            .output()
            .unwrap()
    }

    fn ok(&self, listed: bool, cwd: &Path, args: &[&str]) -> String {
        let out = self.run(listed, cwd, args);
        assert_ok(&out, &format!("leep {args:?}"));
        stdout(&out)
    }
}

/// Requests the server answered on `route`, all statuses.
fn requests(addr: SocketAddr, route: &str) -> u64 {
    let (status, _, body) = http_get(addr, "/metrics", None);
    assert_eq!(status, 200);
    let needle = format!("route=\"{route}\"");
    body.lines()
        .filter(|l| l.starts_with("leep_http_requests_total{") && l.contains(&needle))
        .filter_map(|l| l.rsplit_once(' ')?.1.parse::<f64>().ok())
        .sum::<f64>() as u64
}

const FILES: &str = "/v1/files/{id}";
const DIFF: &str = "/v1/diff";

/// Commit `tree` (path, body, executable) over whatever `wc` holds and
/// land it on `branch`, creating it.
fn put_tree(s: &Setup, wc: &Path, branch: &str, tree: &BTreeMap<String, (String, bool)>) {
    for e in fs::read_dir(wc).unwrap() {
        let p = e.unwrap().path();
        if p.file_name().unwrap() != ".leep" {
            let _ = fs::remove_dir_all(&p).or_else(|_| fs::remove_file(&p));
        }
    }
    for (p, (body, exec)) in tree {
        write(wc, p, body);
        if *exec {
            fs::set_permissions(wc.join(p), fs::Permissions::from_mode(0o755)).unwrap();
        }
    }
    s.ok(false, wc, &["commit", "-m", branch]);
    s.ok(false, wc, &["land", "--create", "--ref", branch]);
}

fn disk(root: &Path) -> BTreeMap<String, (Vec<u8>, bool)> {
    let mut out = BTreeMap::new();
    let mut todo = vec![root.to_path_buf()];
    while let Some(d) = todo.pop() {
        for e in fs::read_dir(&d).unwrap() {
            let p = e.unwrap().path();
            let rel = p.strip_prefix(root).unwrap().to_string_lossy().into_owned();
            if rel == ".leep" {
                continue;
            }
            let md = fs::symlink_metadata(&p).unwrap();
            if md.is_dir() {
                todo.push(p);
            } else {
                out.insert(
                    rel,
                    (fs::read(&p).unwrap(), md.permissions().mode() & 0o111 != 0),
                );
            }
        }
    }
    out
}

fn record(root: &Path) -> serde_json::Value {
    let mut v: serde_json::Value =
        serde_json::from_slice(&fs::read(root.join(".leep/state.json")).unwrap()).unwrap();
    if let Some(files) = v.get_mut("files").and_then(|f| f.as_object_mut()) {
        for f in files.values_mut() {
            f.as_object_mut().unwrap().remove("mtime_ns");
        }
    }
    v
}

fn base_tree(n: usize) -> BTreeMap<String, (String, bool)> {
    (0..n)
        .map(|i| {
            (
                format!("src/m{}/sub{}/f{i}.rs", i % 5, i % 3),
                (format!("v1 {i}\n"), i % 7 == 0),
            )
        })
        .collect()
}

/// A switch a few files away: one diff, no listing, and the same files
/// and record as a copy that lists.
#[test]
fn a_switch_a_few_files_away_uses_the_diff_on_a_real_server() {
    let s = setup();
    let builder = s.wc("builder");
    s.ok(false, &builder, &["init"]);
    let a = base_tree(60);
    put_tree(&s, &builder, "main", &a);
    let mut b = a.clone();
    b.insert("src/m1/sub1/f1.rs".into(), ("v2\n".into(), false));
    b.remove("src/m2/sub2/f2.rs");
    b.insert("docs/new.md".into(), ("new\n".into(), true));
    put_tree(&s, &builder, "other", &b);

    let (x, y) = (s.wc("x"), s.wc("y"));
    s.ok(false, &x, &["init"]);
    s.ok(true, &y, &["init"]);
    let (files, diffs) = (requests(s.metrics, FILES), requests(s.metrics, DIFF));
    s.ok(false, &x, &["switch", "other"]);
    assert_eq!(
        requests(s.metrics, FILES),
        files,
        "listed: the tree hashes differ"
    );
    assert_eq!(requests(s.metrics, DIFF), diffs + 1);
    s.ok(true, &y, &["switch", "other"]);
    assert_eq!(disk(&x), disk(&y));
    assert_eq!(record(&x), record(&y));
}

/// With an uncommitted change, a sync onto a moved branch and a land on a
/// moved branch each go by diff: nothing is listed.
#[test]
fn a_dirty_sync_and_land_on_a_moved_branch_list_nothing() {
    let s = setup();
    let (wc, other) = (s.wc("wc"), s.wc("other"));
    s.ok(false, &wc, &["init"]);
    put_tree(&s, &wc, "main", &base_tree(40));
    s.ok(false, &other, &["init"]);

    let move_main = |file: &str| {
        s.ok(false, &other, &["sync"]);
        write(&other, file, &format!("{file}\n"));
        s.ok(false, &other, &["commit", "-m", file]);
        s.ok(false, &other, &["land", "--ref", "main"]);
    };

    move_main("moved1.txt");
    write(&wc, "src/m0/sub0/f0.rs", "mine\n");
    let files = requests(s.metrics, FILES);
    s.ok(false, &wc, &["sync"]);
    assert_eq!(requests(s.metrics, FILES), files, "sync listed");

    move_main("moved2.txt");
    write(&wc, "src/m1/sub1/f1.rs", "committed\n");
    s.ok(false, &wc, &["commit", "-m", "mine", "src/m1/sub1/f1.rs"]);
    let files = requests(s.metrics, FILES);
    s.ok(false, &wc, &["land", "--ref", "main"]);
    assert_eq!(requests(s.metrics, FILES), files, "dirty land listed");
    assert_eq!(
        fs::read_to_string(wc.join("moved2.txt")).unwrap(),
        "moved2.txt\n"
    );
    assert_eq!(
        fs::read_to_string(wc.join("src/m0/sub0/f0.rs")).unwrap(),
        "mine\n"
    );

    move_main("moved3.txt");
    s.ok(false, &wc, &["restore", "src/m0/sub0/f0.rs"]);
    write(&wc, "src/m2/sub2/f2.rs", "clean land\n");
    s.ok(false, &wc, &["commit", "-m", "clean"]);
    let files = requests(s.metrics, FILES);
    s.ok(false, &wc, &["land", "--ref", "main"]);
    assert_eq!(requests(s.metrics, FILES), files, "clean land listed");
    assert_eq!(
        fs::read_to_string(wc.join("moved3.txt")).unwrap(),
        "moved3.txt\n"
    );
}

/// Random trees and moves, sparse sometimes: the copy by diff ends as the
/// copy that lists, a sparse one never asks for a diff, and a whole one
/// moves by diff more often than not.
#[test]
fn random_moves_on_a_real_server_match_the_listing() {
    let cases: u64 = std::env::var("LEEP_E2E_SWITCH_CASES")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(12);
    let s = setup();
    let builder = s.wc("builder");
    s.ok(false, &builder, &["init"]);
    let names = [
        "a",
        "x",
        "x/y",
        "x/z/w",
        "d/e",
        "d/f",
        "d/g/h",
        "q/r/s/t",
        "q/r",
        "top.rs",
        "deep/1/2/3/f",
    ];
    let mut rng = 0x2545_f491_4f6c_dd1du64;
    let mut next = move || {
        rng ^= rng >> 12;
        rng ^= rng << 25;
        rng ^= rng >> 27;
        rng.wrapping_mul(0x2545_f491_4f6c_dd1d)
    };
    let mut whole = 0;
    let mut by_diff = 0;
    for case in 0..cases {
        let mut trees = Vec::new();
        for _ in 0..2 {
            let mut t: BTreeMap<String, (String, bool)> = BTreeMap::new();
            t.insert("keep.txt".into(), ("always\n".into(), false));
            for n in names {
                let clash = t
                    .keys()
                    .any(|p| p.starts_with(&format!("{n}/")) || n.starts_with(&format!("{p}/")));
                if !clash && next() % 2 == 0 {
                    t.insert(
                        n.to_string(),
                        (format!("{}\n", next() % 3), next() % 5 == 0),
                    );
                }
            }
            trees.push(t);
        }
        let (a, b) = (format!("case{case}/a"), format!("case{case}/b"));
        put_tree(&s, &builder, &a, &trees[0]);
        put_tree(&s, &builder, &b, &trees[1]);
        let sparse = next() % 4 == 0;
        let (x, y) = (s.wc(&format!("c{case}x")), s.wc(&format!("c{case}y")));
        for (listed, wc) in [(false, &x), (true, &y)] {
            let mut init = vec!["init", "--ref", a.as_str()];
            if sparse {
                init.extend(["--prefix", "d"]);
            }
            s.ok(listed, wc, &init);
        }
        let (files, diffs) = (requests(s.metrics, FILES), requests(s.metrics, DIFF));
        let ox = s.run(false, &x, &["switch", &b]);
        let (files_x, diffs_x) = (
            requests(s.metrics, FILES) - files,
            requests(s.metrics, DIFF) - diffs,
        );
        let oy = s.run(true, &y, &["switch", &b]);
        assert_eq!(
            ox.status.code(),
            oy.status.code(),
            "case {case}: {}",
            stderr(&ox)
        );
        assert_eq!(disk(&x), disk(&y), "case {case}");
        assert_eq!(record(&x), record(&y), "case {case}");
        if sparse {
            assert_eq!(diffs_x, 0, "case {case}: a sparse copy asked for a diff");
        } else {
            whole += 1;
            if files_x == 0 {
                by_diff += 1;
            }
        }
    }
    assert!(
        by_diff * 2 >= whole,
        "by diff in {by_diff} of {whole} whole cases"
    );
}
