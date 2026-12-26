//! In a sparse working copy, `leep status` lists the untracked files
//! outside the prefixes, which `leep commit` leaves out, and `leep commit`
//! says so in one line. Ignore files outside the prefixes are read from
//! the server at the base, so ignored folders beside the prefixes stay out.

mod common;

use std::fs;
use std::path::Path;
use std::process::Output;

use common::Mock;
use leep_cli::cache::Cache;
use leep_cli::commands::checkout::{checkout, CheckoutArgs};
use leep_cli::commands::init::{self, InitArgs};
use leep_cli::commands::Ctx;
use leep_core::FileKind;

const REG: FileKind = FileKind::Regular;

fn wc(mock: &Mock, dir: &Path, cache: &Path, prefixes: &[&str]) -> Ctx {
    let args = InitArgs {
        target_ref: "main".into(),
        prefixes: prefixes.iter().map(|p| p.to_string()).collect(),
        profile: None,
        dir: Some(dir.to_path_buf()),
    };
    init::run(&args, &mock.url, None, false, Cache::new(cache), false)
        .map(|(c, _)| c)
        .unwrap()
}

/// `main` with a root `.gitignore` outside the prefix `in`.
fn seeded() -> Mock {
    let mock = Mock::start();
    mock.seed(
        None,
        &[
            ("in/a.txt", "a\n", REG),
            ("out/b.txt", "b\n", REG),
            (".gitignore", "target/\n*.log\n", REG),
        ],
        &[],
    );
    mock
}

fn leep(root: &Path, cache: &Path, args: &[&str]) -> Output {
    std::process::Command::new(env!("CARGO_BIN_EXE_leep"))
        .current_dir(root)
        .env("LEEP_CACHE_DIR", cache)
        .env_remove("LEEP_TOKEN")
        .env_remove("LEEP_SERVER")
        .args(args)
        .output()
        .unwrap()
}

#[track_caller]
fn json(out: &Output) -> serde_json::Value {
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

fn put(root: &Path, path: &str) {
    let p = root.join(path);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, "x\n").unwrap();
}

fn file_reads(mock: &Mock) -> usize {
    mock.data
        .lock()
        .unwrap()
        .queries
        .iter()
        .filter(|(p, _)| p == "file")
        .count()
}

fn kept(root: &Path) -> Option<serde_json::Value> {
    let bytes = fs::read(root.join(".leep/outside-ignore.json")).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn base(root: &Path, cache: &Path) -> String {
    json(&leep(root, cache, &["--json", "status"]))["base"]
        .as_str()
        .unwrap()
        .to_string()
}

#[test]
fn status_lists_untracked_files_outside_the_prefixes_but_not_ignored_ones() {
    let mock = seeded();
    let (dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let ctx = wc(&mock, dir.path(), cache.path(), &["in"]);
    let root = &ctx.wc.root;
    assert!(!root.join(".gitignore").exists());
    for p in [
        "in/new.txt",
        "top.txt",
        "out/c.txt",
        "out/deep/d.txt",
        "target/debug/big",
        "run.log",
        "nested/.leep/state.json",
        "nested/inner.txt",
    ] {
        put(root, p);
    }
    let v = json(&leep(root, cache.path(), &["--json", "status"]));
    // A folder outside the prefixes is one entry.
    assert_eq!(
        v["untracked_outside"],
        serde_json::json!({"paths": ["out/", "top.txt"], "count": 3}),
        "{v}"
    );
    // The file inside the prefix is an ordinary change.
    assert_eq!(v["changes"][0]["path"], "in/new.txt", "{v}");
    // The base's ignore files were read once each and kept.
    assert_eq!(file_reads(&mock), 2);
    let k = kept(root).unwrap();
    assert_eq!(k["base"], v["base"]);
    assert_eq!(k["files"][".gitignore"], "target/\n*.log\n");
    assert_eq!(k["files"][".leepignore"], serde_json::Value::Null);

    let out = leep(root, cache.path(), &["status"]);
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.contains(
            "untracked outside this sparse checkout's prefixes, which `leep commit` leaves out \
             (`leep checkout @ --add-prefix PATH` takes them in):\n  out/\n  top.txt\n"
        ),
        "{text}"
    );

    // Commit leaves them out, says so in one line on stderr, and asks
    // nothing; the kept files hold for the new base.
    let out = leep(root, cache.path(), &["commit", "-m", "in only"]);
    assert!(out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains(
            "leep commit leaves out 3 untracked files outside this sparse checkout's prefixes \
             (`leep status` lists them; `leep checkout @ --add-prefix PATH` takes them in)\n"
        ),
        "{err}"
    );
    assert_eq!(err.matches("outside").count(), 1, "{err}");
    assert_eq!(
        kept(root).unwrap()["base"].as_str().unwrap(),
        base(root, cache.path())
    );
    assert_eq!(file_reads(&mock), 2);
}

#[test]
fn nothing_outside_asks_nothing() {
    let mock = seeded();
    let (dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let ctx = wc(&mock, dir.path(), cache.path(), &["in"]);
    put(&ctx.wc.root, "in/new.txt");
    let v = json(&leep(&ctx.wc.root, cache.path(), &["--json", "status"]));
    assert!(v.get("untracked_outside").is_none(), "{v}");
    assert_eq!(file_reads(&mock), 0);
    assert!(kept(&ctx.wc.root).is_none());
}

#[test]
fn an_unread_ignore_file_is_said_and_not_kept() {
    let mock = seeded();
    let (dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let ctx = wc(&mock, dir.path(), cache.path(), &["in"]);
    let root = &ctx.wc.root;
    put(root, "target/big");
    mock.data.lock().unwrap().fail_file_reads = true;
    let v = json(&leep(root, cache.path(), &["--json", "status"]));
    assert_eq!(
        v["untracked_outside"],
        serde_json::json!({"paths": ["target/"], "count": 1, "ignore_unread": true}),
        "{v}"
    );
    assert!(kept(root).is_none());
    // A failed read is not followed by the second: a slow server costs
    // one wait, not two.
    assert_eq!(file_reads(&mock), 1);
    let text = String::from_utf8_lossy(&leep(root, cache.path(), &["status"]).stdout).into_owned();
    assert!(
        text.contains(
            "takes them in; the ignore rules there could not be read, so ignored files may show):"
        ),
        "{text}"
    );
    // Once the server answers, they are read and kept.
    mock.data.lock().unwrap().fail_file_reads = false;
    let v = json(&leep(root, cache.path(), &["--json", "status"]));
    assert!(v.get("untracked_outside").is_none(), "{v}");
    assert!(kept(root).is_some());
}

#[test]
fn a_damaged_or_old_cache_is_read_as_absent() {
    let mock = seeded();
    let (dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let ctx = wc(&mock, dir.path(), cache.path(), &["in"]);
    let root = &ctx.wc.root;
    put(root, "target/big");
    for bad in [
        "not json".to_string(),
        r#"{"base":"x","files":{}}"#.to_string(),
        format!(r#"{{"base":"{}","files":{{}}}}"#, "0".repeat(64)),
    ] {
        fs::write(root.join(".leep/outside-ignore.json"), bad).unwrap();
        let v = json(&leep(root, cache.path(), &["--json", "status"]));
        assert!(v.get("untracked_outside").is_none(), "{v}");
        assert_eq!(kept(root).unwrap()["base"].as_str().unwrap(), v["base"]);
    }
}

#[test]
fn an_ignore_file_on_disk_counts_with_the_bases() {
    let mock = seeded();
    let (dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let ctx = wc(&mock, dir.path(), cache.path(), &["in"]);
    let root = &ctx.wc.root;
    put(root, "target/x");
    put(root, "keep.txt");
    fs::write(root.join(".leepignore"), "keep.txt\n").unwrap();
    let v = json(&leep(root, cache.path(), &["--json", "status"]));
    // `.leepignore` is untracked and outside, so it is listed itself.
    assert_eq!(
        v["untracked_outside"]["paths"],
        serde_json::json!([".leepignore"]),
        "{v}"
    );
}

#[test]
fn a_full_copy_has_no_such_list() {
    let mock = seeded();
    let (dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let ctx = wc(&mock, dir.path(), cache.path(), &[]);
    put(&ctx.wc.root, "top.txt");
    let v = json(&leep(&ctx.wc.root, cache.path(), &["--json", "status"]));
    assert!(v.get("untracked_outside").is_none(), "{v}");
    assert!(kept(&ctx.wc.root).is_none());
    assert_eq!(file_reads(&mock), 0);
    let out = leep(&ctx.wc.root, cache.path(), &["commit", "-m", "all"]);
    assert!(!String::from_utf8_lossy(&out.stderr).contains("outside"));
}

#[test]
fn the_list_and_the_walk_are_bounded() {
    let mock = seeded();
    let (dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let ctx = wc(&mock, dir.path(), cache.path(), &["in"]);
    let root = &ctx.wc.root;
    for i in 0..150 {
        put(root, &format!("f{i:03}"));
    }
    let v = json(&leep(root, cache.path(), &["--json", "status"]));
    let o = &v["untracked_outside"];
    assert_eq!(o["paths"].as_array().unwrap().len(), 100, "{o}");
    assert_eq!(o["count"], 150);
    assert_eq!(o["more"], true);
    assert!(o.get("stopped").is_none());
    let text = String::from_utf8_lossy(&leep(root, cache.path(), &["status"]).stdout).into_owned();
    assert!(
        text.contains("  f009\n  150 files in all (`leep --json status` lists up to 100)\n"),
        "{text}"
    );
    assert!(!text.contains("f010"), "{text}");

    // Past the walk's bound it stops and says so.
    fs::create_dir_all(root.join("huge")).unwrap();
    for i in 0..leep_cli::status::OUTSIDE_WALK {
        fs::write(root.join(format!("huge/{i}")), "").unwrap();
    }
    let v = json(&leep(root, cache.path(), &["--json", "status"]));
    assert_eq!(v["untracked_outside"]["stopped"], true, "{v}");
    let text = String::from_utf8_lossy(&leep(root, cache.path(), &["status"]).stdout).into_owned();
    assert!(
        text.contains(" files in all (stopped after 50000 entries)\n"),
        "{text}"
    );
    assert!(text.contains("  at least "), "{text}");
    // Said also when there is nothing to commit inside the prefixes.
    let out = leep(root, cache.path(), &["commit", "-m", "x"]);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("leep commit leaves out at least ") && err.contains("nothing to commit"),
        "{err}"
    );
}

#[test]
fn a_prefix_a_checkout_dropped_leaves_its_untracked_files_listed() {
    let mock = seeded();
    let (dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut ctx = wc(&mock, dir.path(), cache.path(), &["in", "out"]);
    put(&ctx.wc.root, "out/mine.txt");
    // --force drops the prefix with the untracked file in it: the file
    // stays on disk, outside.
    let narrow = CheckoutArgs {
        rev: "@".into(),
        prefixes: vec!["in".into()],
        add_prefixes: vec![],
        profile: None,
        full: false,
        force: true,
    };
    checkout(&mut ctx, &narrow).unwrap();
    let v = json(&leep(&ctx.wc.root, cache.path(), &["--json", "status"]));
    assert_eq!(
        v["untracked_outside"]["paths"],
        serde_json::json!(["out/"]),
        "{v}"
    );
}

#[test]
fn a_linked_ignore_file_is_not_read_as_rules() {
    let mock = Mock::start();
    mock.seed(
        None,
        &[
            ("in/a.txt", "a\n", REG),
            (".gitignore", "target", FileKind::Symlink),
        ],
        &[],
    );
    let (dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let ctx = wc(&mock, dir.path(), cache.path(), &["in"]);
    put(&ctx.wc.root, "target/big");
    let v = json(&leep(&ctx.wc.root, cache.path(), &["--json", "status"]));
    assert_eq!(
        v["untracked_outside"],
        serde_json::json!({"paths": ["target/"], "count": 1, "ignore_unread": true}),
        "{v}"
    );
    // `.leepignore` was asked for all the same.
    assert_eq!(file_reads(&mock), 2);
}

/// On a disk that ignores case, a prefix spelled `in` holds the folder
/// `IN` on disk: its files are inside, not untracked outside. Does its
/// work only where the disk folds case (macOS, Windows).
#[test]
fn a_prefix_spelled_in_another_case_on_disk_is_inside() {
    let mock = seeded();
    let (dir, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let ctx = wc(&mock, dir.path(), cache.path(), &["in"]);
    let root = &ctx.wc.root;
    if !leep_cli::status::folds_case(root) {
        return;
    }
    fs::rename(root.join("in"), root.join("IN-tmp")).unwrap();
    fs::rename(root.join("IN-tmp"), root.join("IN")).unwrap();
    put(root, "top.txt");
    let v = json(&leep(root, cache.path(), &["--json", "status"]));
    assert_eq!(
        v["untracked_outside"]["paths"],
        serde_json::json!(["top.txt"]),
        "{v}"
    );
}
