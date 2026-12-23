//! `leep clone URL [DIR]`, run as the binary against the mock server: the
//! folder it makes, what it refuses without touching anything, exit codes,
//! `--json`, and that a token is used but never written.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use common::{Mock, Tokens};
use leep_core::{FileKind, Hash};

struct Leep {
    home: tempfile::TempDir,
}

impl Leep {
    fn new() -> Leep {
        Leep {
            home: tempfile::tempdir().unwrap(),
        }
    }

    fn cmd(&self, dir: &Path, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_leep"));
        for (k, _) in std::env::vars() {
            if k.starts_with("LEEP_") {
                c.env_remove(k);
            }
        }
        let home = self.home.path();
        c.current_dir(dir)
            .env("HOME", home)
            .env("XDG_CONFIG_HOME", home.join("config"))
            .env("APPDATA", home.join("config"))
            .env("LEEP_CACHE_DIR", home.join("cache"))
            .env("LEEP_AUTHOR", "tester")
            .env("NO_COLOR", "1")
            .args(args);
        c
    }

    fn run(&self, dir: &Path, args: &[&str]) -> Output {
        self.cmd(dir, args).output().unwrap()
    }

    fn ok(&self, dir: &Path, args: &[&str]) -> String {
        let out = self.run(dir, args);
        assert!(out.status.success(), "{args:?}: {}", text(&out.stderr));
        text(&out.stdout)
    }
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

fn seeded() -> Mock {
    let mock = Mock::start();
    mock.seed(
        None,
        &[
            ("README.md", "hi\n", FileKind::Regular),
            ("src/lib.rs", "fn f() {}\n", FileKind::Regular),
            ("docs/a.md", "a\n", FileKind::Regular),
        ],
        &[],
    );
    mock
}

/// Every entry under `dir`, relative, sorted: what a refused clone must
/// leave exactly as it was.
fn listing(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut todo = vec![dir.to_path_buf()];
    while let Some(d) = todo.pop() {
        for e in fs::read_dir(&d).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                todo.push(p.clone());
            }
            out.push(p.strip_prefix(dir).unwrap().to_path_buf());
        }
    }
    out.sort();
    out
}

fn files_containing(dir: &Path, needle: &str) -> Vec<PathBuf> {
    listing(dir)
        .into_iter()
        .filter(|p| {
            fs::read(dir.join(p))
                .is_ok_and(|b| b.windows(needle.len()).any(|w| w == needle.as_bytes()))
        })
        .collect()
}

#[test]
fn a_clone_makes_a_new_folder_with_every_file_and_says_history_stays_on_the_server() {
    let leep = Leep::new();
    let mock = seeded();
    let here = tempfile::tempdir().unwrap();
    let out = leep.ok(here.path(), &["clone", &mock.url, "a/b/wc"]);
    let wc = here.path().join("a/b/wc");
    assert_eq!(
        fs::read_to_string(wc.join("src/lib.rs")).unwrap(),
        "fn f() {}\n"
    );
    assert!(wc.join(".leep").is_dir());
    assert!(out.contains("downloaded all 3 files at main"), "{out}");
    assert!(out.contains("History stays on the server"), "{out}");
    assert!(!out.to_lowercase().contains("offline"), "{out}");
    // The staging folder became `wc`; nothing else is left beside it.
    assert_eq!(listing(&here.path().join("a/b"))[0], PathBuf::from("wc"));
    assert_eq!(fs::read_dir(here.path().join("a/b")).unwrap().count(), 1);
    // A working copy like `leep init` makes: clean, tracking main.
    let status = leep.ok(&wc, &["--json", "status"]);
    let v: serde_json::Value = serde_json::from_str(&status).unwrap();
    assert_eq!(v["changes"], serde_json::json!([]), "{status}");
    let config: serde_json::Value =
        serde_json::from_slice(&fs::read(wc.join(".leep/config.json")).unwrap()).unwrap();
    assert_eq!(config["target_ref"], "main");
    assert_eq!(config["server"], mock.url.as_str());
}

#[test]
fn json_names_the_folder_server_ref_and_base() {
    let leep = Leep::new();
    let mock = seeded();
    let head = *mock.data.lock().unwrap().refs.get("main").unwrap();
    let here = tempfile::tempdir().unwrap();
    let out = leep.ok(
        here.path(),
        &["--json", "clone", &format!("{}/", mock.url), "wc"],
    );
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    let dir = leep_cli::paths::canonical(&here.path().join("wc")).unwrap();
    assert_eq!(v["dir"], dir.to_str().unwrap());
    assert_eq!(v["server"], mock.url.as_str(), "the trailing / is dropped");
    assert_eq!(v["target_ref"], "main");
    assert_eq!(v["base"], head.to_string());
    assert_eq!(v["written"], 3);
    assert_eq!(v["prefixes"], serde_json::json!([]));
}

#[test]
fn ref_branch_and_prefix_choose_what_is_downloaded() {
    let leep = Leep::new();
    let mock = seeded();
    let main = *mock.data.lock().unwrap().refs.get("main").unwrap();
    mock.seed_on(
        "release",
        Some(main),
        &[("docs/b.md", "b\n", FileKind::Regular)],
        &[],
    );
    let here = tempfile::tempdir().unwrap();
    leep.ok(
        here.path(),
        &[
            "clone", &mock.url, "r", "--ref", "release", "--prefix", "docs",
        ],
    );
    let r = here.path().join("r");
    assert!(r.join("docs/b.md").exists() && r.join("docs/a.md").exists());
    assert!(!r.join("README.md").exists() && !r.join("src").exists());
    // `-b`, as `git clone -b` takes a branch.
    leep.ok(here.path(), &["clone", &mock.url, "b", "-b", "release"]);
    assert!(here.path().join("b/docs/b.md").exists());
    let config = fs::read_to_string(here.path().join("b/.leep/config.json")).unwrap();
    assert!(config.contains("\"release\""), "{config}");
}

#[test]
fn an_empty_folder_is_used_and_one_with_anything_in_it_is_left_alone() {
    let leep = Leep::new();
    let mock = seeded();
    let here = tempfile::tempdir().unwrap();
    fs::create_dir(here.path().join("empty")).unwrap();
    leep.ok(here.path(), &["clone", &mock.url, "empty"]);
    assert!(here.path().join("empty/README.md").exists());

    fs::create_dir(here.path().join("full")).unwrap();
    fs::write(here.path().join("full/mine.txt"), "mine\n").unwrap();
    fs::create_dir(here.path().join("hidden")).unwrap();
    fs::write(here.path().join("hidden/.x"), "").unwrap();
    fs::write(here.path().join("file"), "f\n").unwrap();
    let before = listing(here.path());
    for dir in ["full", "hidden", "file"] {
        let out = leep.run(here.path(), &["clone", &mock.url, dir]);
        assert_eq!(out.status.code(), Some(1), "{dir}: {}", text(&out.stderr));
        let err = text(&out.stderr);
        assert!(err.contains("hint: "), "{err}");
    }
    assert_eq!(
        listing(here.path()),
        before,
        "a refused clone touches nothing"
    );
    assert_eq!(
        fs::read_to_string(here.path().join("full/mine.txt")).unwrap(),
        "mine\n"
    );
}

#[test]
fn a_url_with_a_credential_is_refused_unechoed_before_anything_is_made() {
    let leep = Leep::new();
    let mock = seeded();
    let host = mock.url.trim_start_matches("http://");
    let here = tempfile::tempdir().unwrap();
    for url in [
        format!("http://alice:s3cret-tok@{host}/repo"),
        format!("http://s3cret-tok@{host}/repo"),
        format!("http://{host}/repo?token=s3cret-tok"),
    ] {
        for json in [false, true] {
            let mut args = vec!["clone", url.as_str(), "wc"];
            if json {
                args.insert(0, "--json");
            }
            let out = leep.run(here.path(), &args);
            assert_eq!(out.status.code(), Some(1), "{url}");
            let all = format!("{}{}", text(&out.stdout), text(&out.stderr));
            assert!(!all.contains("s3cret") && !all.contains("alice"), "{all}");
            if json {
                let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
                assert_eq!(v["error"]["code"], "user");
            }
        }
    }
    assert_eq!(listing(here.path()), Vec::<PathBuf>::new());
}

#[test]
fn a_token_is_used_and_never_written_to_disk() {
    let leep = Leep::new();
    let mock = Mock::start_with_auth(Tokens {
        write: "w-tok-7f3a",
        read: "r-tok-7f3a",
    });
    mock.seed(None, &[("a.txt", "a\n", FileKind::Regular)], &[]);
    let here = tempfile::tempdir().unwrap();
    let out = leep.run(here.path(), &["clone", &mock.url, "none"]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
    assert!(!here.path().join("none").exists());

    leep.ok(
        here.path(),
        &["--token", "r-tok-7f3a", "clone", &mock.url, "flag"],
    );
    let out = leep
        .cmd(here.path(), &["clone", &mock.url, "env"])
        .env("LEEP_TOKEN", "w-tok-7f3a")
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    for dir in ["flag", "env"] {
        assert!(here.path().join(dir).join("a.txt").exists());
    }
    assert_eq!(
        files_containing(here.path(), "tok-7f3a"),
        Vec::<PathBuf>::new()
    );
    assert_eq!(
        files_containing(leep.home.path(), "tok-7f3a"),
        Vec::<PathBuf>::new()
    );
}

#[test]
fn git_only_options_are_usage_errors_that_say_what_to_do() {
    let leep = Leep::new();
    let mock = seeded();
    let here = tempfile::tempdir().unwrap();
    for opts in [
        &["--depth", "1"][..],
        &["--depth=1"],
        &["--bare"],
        &["--mirror"],
        &["-n"],
        &["--sparse"],
        &["--single-branch"],
        &["--recurse-submodules"],
    ] {
        let mut args = vec!["clone", mock.url.as_str(), "wc"];
        args.extend_from_slice(opts);
        let out = leep.run(here.path(), &args);
        assert_eq!(out.status.code(), Some(2), "{opts:?}");
        let err = text(&out.stderr);
        let name = opts[0].split('=').next().unwrap();
        assert!(
            err.contains(&format!("leep clone has no {name} option")) && err.contains("hint: "),
            "{err}"
        );
        args.insert(0, "--json");
        let out = leep.run(here.path(), &args);
        assert_eq!(out.status.code(), Some(2));
        let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(v["error"]["code"], "usage", "{opts:?}");
        assert!(v["error"]["hint"].as_str().is_some_and(|h| !h.is_empty()));
    }
    assert_eq!(listing(here.path()), Vec::<PathBuf>::new());
}

#[test]
fn a_missing_ref_makes_nothing_unless_the_server_is_new() {
    let leep = Leep::new();
    let mock = seeded();
    let here = tempfile::tempdir().unwrap();
    let out = leep.run(here.path(), &["clone", &mock.url, "wc", "--ref", "nope"]);
    assert_eq!(out.status.code(), Some(4), "{}", text(&out.stderr));
    let err = text(&out.stderr);
    assert!(
        err.contains("no ref nope") && err.contains("`main`"),
        "{err}"
    );

    // No `main`, other refs: name them rather than guess.
    let other = Mock::start();
    other.seed_on("trunk", None, &[("a", "a\n", FileKind::Regular)], &[]);
    let out = leep.run(here.path(), &["clone", &other.url, "wc"]);
    assert_eq!(out.status.code(), Some(4));
    let err = text(&out.stderr);
    assert!(
        err.contains("--ref is not given") && err.contains("`trunk`"),
        "{err}"
    );
    assert_eq!(listing(here.path()), Vec::<PathBuf>::new());

    // A server with no refs at all: an empty clone, whose first land makes main.
    let new = Mock::start();
    let out = leep.ok(here.path(), &["clone", &new.url, "wc"]);
    assert!(out.contains("does not exist yet"), "{out}");
    assert!(here.path().join("wc/.leep").is_dir());
}

#[test]
fn a_folder_name_comes_from_the_url_path_or_must_be_given() {
    let leep = Leep::new();
    let mock = seeded();
    let here = tempfile::tempdir().unwrap();
    // The mock serves at its root, so its URL has no path to name a folder.
    let out = leep.run(here.path(), &["clone", &mock.url]);
    assert_eq!(out.status.code(), Some(2), "{}", text(&out.stderr));
    assert!(text(&out.stderr).contains("leep clone URL DIR"));
    assert_eq!(listing(here.path()), Vec::<PathBuf>::new());
}

/// A checkout that fails part way leaves no folder (nor the parents it
/// made) and no staging folder, so the same command works once the server
/// does. In a folder that existed and was empty, it leaves it empty.
#[test]
fn a_failed_clone_leaves_nothing_behind_and_can_be_run_again() {
    let leep = Leep::new();
    let mock = seeded();
    let bad = Hash::of_blob(b"fn f() {}\n");
    mock.data.lock().unwrap().corrupt.insert(bad);
    let here = tempfile::tempdir().unwrap();
    let out = leep.run(here.path(), &["clone", &mock.url, "x/y/wc"]);
    assert!(!out.status.success());
    assert_eq!(listing(here.path()), Vec::<PathBuf>::new());

    fs::create_dir(here.path().join("empty")).unwrap();
    let out = leep.run(here.path(), &["clone", &mock.url, "empty"]);
    assert!(!out.status.success());
    assert_eq!(listing(here.path()), vec![PathBuf::from("empty")]);

    mock.data.lock().unwrap().corrupt.remove(&bad);
    leep.ok(here.path(), &["clone", &mock.url, "x/y/wc"]);
    leep.ok(here.path(), &["clone", &mock.url, "empty"]);
    assert!(here.path().join("x/y/wc/src/lib.rs").exists());
    assert!(here.path().join("empty/src/lib.rs").exists());
}

#[test]
fn clone_is_a_command_and_in_the_completions() {
    let leep = Leep::new();
    let here = tempfile::tempdir().unwrap();
    let help = leep.ok(here.path(), &["clone", "--help"]);
    assert!(help.contains("downloads every file"), "{help}");
    assert!(help.contains("History is not copied"), "{help}");
    let script = leep.ok(here.path(), &["completions", "bash"]);
    assert!(script.contains("clone"), "no clone in the bash completions");
}

fn known_working_copies(leep: &Leep, here: &Path) -> Vec<(String, String)> {
    let out = leep.ok(here, &["--json", "cache", "status"]);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    v["working_copies"]
        .as_array()
        .unwrap()
        .iter()
        .map(|w| {
            (
                w["root"].as_str().unwrap().to_string(),
                w["status"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

/// The blob cache knows the finished clone, never its staging folder, and
/// nothing of a clone that failed.
#[test]
fn the_cache_knows_each_finished_clone_once() {
    let leep = Leep::new();
    let mock = seeded();
    let here = tempfile::tempdir().unwrap();
    leep.ok(here.path(), &["clone", &mock.url, "wc"]);
    let wc = leep_cli::paths::canonical(&here.path().join("wc")).unwrap();
    let one = vec![(wc.to_str().unwrap().to_string(), "present".to_string())];
    assert_eq!(known_working_copies(&leep, here.path()), one);

    // A file the cache does not hold yet, which the server garbles.
    let main = *mock.data.lock().unwrap().refs.get("main").unwrap();
    mock.seed(Some(main), &[("new.rs", "new\n", FileKind::Regular)], &[]);
    let bad = Hash::of_blob(b"new\n");
    mock.data.lock().unwrap().corrupt.insert(bad);
    assert!(!leep
        .run(here.path(), &["clone", &mock.url, "new"])
        .status
        .success());
    fs::create_dir(here.path().join("empty")).unwrap();
    assert!(!leep
        .run(here.path(), &["clone", &mock.url, "empty"])
        .status
        .success());
    assert_eq!(known_working_copies(&leep, here.path()), one);

    mock.data.lock().unwrap().corrupt.remove(&bad);
    leep.ok(here.path(), &["clone", &mock.url, "empty"]);
    assert_eq!(known_working_copies(&leep, here.path()).len(), 2);
    assert!(!here.path().join("empty/.leep-clone-incomplete").exists());
}

/// A clone killed while filling an existing empty folder leaves its marker;
/// the next clone names it as an interrupted clone and touches nothing.
#[test]
fn an_interrupted_clone_into_an_empty_folder_is_recognised() {
    let leep = Leep::new();
    let mock = seeded();
    let here = tempfile::tempdir().unwrap();
    let dir = here.path().join("half");
    fs::create_dir_all(dir.join(".leep")).unwrap();
    fs::write(dir.join(".leep-clone-incomplete"), "").unwrap();
    fs::write(dir.join("README.md"), "hi\n").unwrap();
    let before = listing(here.path());
    let out = leep.run(here.path(), &["clone", &mock.url, "half"]);
    assert_eq!(out.status.code(), Some(1));
    let err = text(&out.stderr);
    assert!(err.contains("holds a clone that was interrupted"), "{err}");
    assert!(err.contains("delete the folder"), "{err}");
    assert_eq!(listing(here.path()), before);
}

/// A clone inside another working copy is not refused, but the parent
/// would take its files for new ones, so the clone says so.
#[test]
fn a_clone_inside_a_working_copy_warns_that_the_parent_sees_its_files() {
    let leep = Leep::new();
    let mock = seeded();
    let other = Mock::start();
    let outer = tempfile::tempdir().unwrap();
    leep.ok(outer.path(), &["--server", &other.url, "init", "."]);
    let out = leep.run(outer.path(), &["--json", "clone", &mock.url, "sub"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let root = leep_cli::paths::canonical(outer.path()).unwrap();
    let err = text(&out.stderr);
    assert!(
        err.contains("warning: ") && err.contains(&format!("working copy {}", root.display())),
        "{err}"
    );
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["inside_working_copy"], root.to_str().unwrap());
    // What the warning says: the parent lists the clone's files as new.
    let st: serde_json::Value =
        serde_json::from_str(&leep.ok(outer.path(), &["--json", "status"])).unwrap();
    let paths: Vec<&str> = st["changes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["path"].as_str().unwrap())
        .collect();
    assert!(paths.contains(&"sub/src/lib.rs"), "{paths:?}");
    assert!(
        !paths.iter().any(|p| p.starts_with("sub/.leep")),
        "{paths:?}"
    );

    // Outside any working copy: no warning, and null in --json.
    let here = tempfile::tempdir().unwrap();
    let out = leep.run(here.path(), &["--json", "clone", &mock.url, "wc"]);
    assert!(!text(&out.stderr).contains("warning"));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["inside_working_copy"], serde_json::Value::Null);
}

/// A clone inside a working copy takes none of its lock (`.leep/lock`):
/// it runs while a command there holds the lock, even with no wait at all.
#[test]
fn a_clone_inside_a_busy_working_copy_does_not_wait_on_its_lock() {
    let leep = Leep::new();
    let mock = seeded();
    let slow = Mock::start();
    let main = slow.seed(None, &[("a.txt", "a\n", FileKind::Regular)], &[]);
    slow.seed_on("b", Some(main), &[("a.txt", "b\n", FileKind::Regular)], &[]);
    let outer = tempfile::tempdir().unwrap();
    leep.ok(outer.path(), &["--server", &slow.url, "init", "."]);
    slow.data.lock().unwrap().blob_delay = Some(std::time::Duration::from_secs(3));
    let mut switch = leep
        .cmd(outer.path(), &["switch", "b"])
        .env("LEEP_BLOB_BATCH", "0")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    // The switch holds the lock while it waits on its download.
    let holder = outer.path().join(".leep/lock.holder");
    for _ in 0..200 {
        if holder.exists() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(holder.exists(), "the switch never took the lock");
    let out = leep
        .cmd(outer.path(), &["clone", &mock.url, "sub"])
        .env("LEEP_LOCK_WAIT", "0")
        .output()
        .unwrap();
    let still_held = holder.exists();
    assert!(switch.wait().unwrap().success());
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert!(still_held, "the clone ran while the lock was held");
    assert!(outer.path().join("sub/src/lib.rs").exists());
}
