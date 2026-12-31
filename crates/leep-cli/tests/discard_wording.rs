//! Commands that throw away uncommitted work name each path they throw
//! away (a bounded list, every path in `--json`), and the refusals before
//! them name only flags the command has.

mod common;

use std::path::Path;
use std::process::{Command, Output};

use common::Mock;
use leep_core::FileKind;

const REG: FileKind = FileKind::Regular;

struct Leep {
    cache: tempfile::TempDir,
}

impl Leep {
    fn new() -> Leep {
        Leep {
            cache: tempfile::tempdir().unwrap(),
        }
    }

    fn run(&self, dir: &Path, args: &[&str]) -> Output {
        let mut c = Command::new(env!("CARGO_BIN_EXE_leep"));
        for (k, _) in std::env::vars() {
            if k.starts_with("LEEP_") {
                c.env_remove(k);
            }
        }
        c.current_dir(dir)
            .env("LEEP_CACHE_DIR", self.cache.path())
            .env("LEEP_AUTHOR", "tester")
            .env("NO_COLOR", "1")
            .args(args)
            .output()
            .unwrap()
    }

    fn ok(&self, dir: &Path, args: &[&str]) -> Output {
        let out = self.run(dir, args);
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        out
    }
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

fn json(o: &Output) -> serde_json::Value {
    serde_json::from_slice(&o.stdout).unwrap()
}

/// A working copy of `main` (a.txt, b.txt, `.leepignore` with `*.log`),
/// with a ref `other` that changes a.txt and adds n.txt and x.log.
fn setup(leep: &Leep, mock: &Mock) -> tempfile::TempDir {
    let base = mock.seed(
        None,
        &[
            ("a.txt", "a\n", REG),
            ("b.txt", "b\n", REG),
            (".leepignore", "*.log\n", REG),
        ],
        &[],
    );
    mock.seed_on(
        "other",
        Some(base),
        &[
            ("a.txt", "a-other\n", REG),
            ("n.txt", "n-other\n", REG),
            ("x.log", "log-other\n", REG),
        ],
        &[],
    );
    let wc = tempfile::tempdir().unwrap();
    leep.ok(wc.path(), &["--server", &mock.url, "init", "."]);
    wc
}

fn write(wc: &Path, path: &str, body: &str) {
    let p = wc.join(path);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, body).unwrap();
}

/// `checkout --force` names the edit, the new file and the ignored file it
/// writes over, and not a new file it leaves alone or an unchanged file.
#[test]
fn a_forced_checkout_names_what_it_discards() {
    let leep = Leep::new();
    let mock = Mock::start();
    let wc = setup(&leep, &mock);
    write(wc.path(), "a.txt", "mine\n");
    write(wc.path(), "n.txt", "my new\n");
    write(wc.path(), "x.log", "my log\n");
    write(wc.path(), "keep.txt", "untouched\n");
    let refused = leep.run(wc.path(), &["checkout", "other"]);
    let hint = text(&refused.stderr);
    assert!(
        hint.contains("`leep checkout --force REV` drops them for good"),
        "{hint}"
    );
    let out = leep.ok(wc.path(), &["checkout", "--force", "other"]);
    let o = text(&out.stdout);
    for p in ["a.txt", "n.txt", "x.log"] {
        assert!(o.contains(&format!("discarded uncommitted {p}\n")), "{o}");
    }
    assert!(!o.contains("keep.txt") && !o.contains("b.txt"), "{o}");
    assert_eq!(
        std::fs::read_to_string(wc.path().join("keep.txt")).unwrap(),
        "untouched\n"
    );

    // `--json` carries the list; nothing discarded is an empty one.
    let out = leep.ok(wc.path(), &["--json", "checkout", "--force", "main"]);
    assert_eq!(json(&out)["discarded"], serde_json::json!([]));
}

/// Past the bound, one line says how many more, and `--json` has them all.
#[test]
fn a_long_discard_list_is_cut_and_json_has_every_path() {
    let leep = Leep::new();
    let mock = Mock::start();
    let files: Vec<(String, String)> = (0..25)
        .map(|i| (format!("f{i:02}.txt"), "x\n".into()))
        .collect();
    let seeded: Vec<(&str, &str, FileKind)> = files
        .iter()
        .map(|(p, b)| (p.as_str(), b.as_str(), REG))
        .collect();
    mock.seed(None, &seeded, &[]);
    let wc = tempfile::tempdir().unwrap();
    leep.ok(wc.path(), &["--server", &mock.url, "init", "."]);
    for (p, _) in &files {
        write(wc.path(), p, "mine\n");
    }
    let out = leep.ok(wc.path(), &["checkout", "--force", "@"]);
    let o = text(&out.stdout);
    assert_eq!(o.matches("discarded uncommitted ").count(), 20, "{o}");
    assert!(
        o.contains("discarded 5 more files (`--json` lists every path)"),
        "{o}"
    );
    for (p, _) in &files {
        write(wc.path(), p, "mine again\n");
    }
    let out = leep.ok(wc.path(), &["--json", "restore", "."]);
    assert_eq!(json(&out)["discarded"].as_array().unwrap().len(), 25);
}

/// `restore` says which paths lost uncommitted work, and not a deleted
/// file it brings back as committed.
#[test]
fn restore_names_what_it_discards() {
    let leep = Leep::new();
    let mock = Mock::start();
    let wc = setup(&leep, &mock);
    write(wc.path(), "a.txt", "mine\n");
    std::fs::remove_file(wc.path().join("b.txt")).unwrap();
    write(wc.path(), "n.txt", "my new\n");
    let out = leep.ok(wc.path(), &["restore", "--force", "."]);
    let o = text(&out.stdout);
    assert!(o.contains("discarded uncommitted a.txt\n"), "{o}");
    assert!(o.contains("discarded uncommitted n.txt\n"), "{o}");
    assert!(
        o.contains("restored b.txt\n") && !o.contains("discarded uncommitted b.txt"),
        "{o}"
    );

    // From a source: an edit is discarded, a clean file is not.
    write(wc.path(), "a.txt", "mine\n");
    let out = leep.ok(
        wc.path(),
        &["--json", "restore", "--source", "other", "a.txt", "b.txt"],
    );
    assert_eq!(json(&out)["discarded"], serde_json::json!(["a.txt"]));
}

/// A conflicted file that holds only its committed content (as a link the
/// merge cannot mark is left) loses nothing uncommitted when a restore
/// takes the other side: it is not called discarded, nothing is kept, and
/// the restore says it settled the conflict.
#[test]
fn restoring_a_conflict_left_as_committed_discards_nothing_and_settles_it() {
    let leep = Leep::new();
    let mock = Mock::start();
    let wc = setup(&leep, &mock);
    write(wc.path(), "a.txt", "mine\n");
    leep.ok(wc.path(), &["commit", "-m", "mine"]);
    let out = leep.run(wc.path(), &["merge", "other"]);
    assert_eq!(out.status.code(), Some(5), "{}", text(&out.stderr));
    write(wc.path(), "a.txt", "mine\n");
    let out = leep.ok(wc.path(), &["restore", "--source", "other", "a.txt"]);
    let o = text(&out.stdout);
    assert!(
        !o.contains("discarded") && !o.contains("kept a copy"),
        "{o}"
    );
    assert!(o.contains("restored a.txt\n"), "{o}");
    assert!(
        o.contains(
            "This settles the conflict in a.txt, with the version in other; `leep resolve` is \
             not needed for it, and the next commit records the resolution."
        ),
        "{o}"
    );
    assert_eq!(
        std::fs::read_to_string(wc.path().join("a.txt")).unwrap(),
        "a-other\n"
    );
    let out = leep.run(wc.path(), &["resolve", "a.txt"]);
    assert!(!out.status.success());
}

/// A conflicted file with markers holds work of the merge's: restoring it
/// discards that, and settles the conflict with the base version.
#[test]
fn restoring_a_marked_conflict_discards_the_markers_and_settles_it() {
    let leep = Leep::new();
    let mock = Mock::start();
    let wc = setup(&leep, &mock);
    write(wc.path(), "a.txt", "mine\n");
    leep.ok(wc.path(), &["commit", "-m", "mine"]);
    assert_eq!(
        leep.run(wc.path(), &["merge", "other"]).status.code(),
        Some(5)
    );
    let out = leep.ok(wc.path(), &["--json", "restore", "a.txt"]);
    let v = json(&out);
    assert_eq!(v["discarded"], serde_json::json!(["a.txt"]));
    assert_eq!(v["settled"], serde_json::json!(["a.txt"]));
    assert_eq!(
        std::fs::read_to_string(wc.path().join("a.txt")).unwrap(),
        "mine\n"
    );
}

/// `resolve --theirs` names a conflicted file edited by hand, which it
/// replaces; not one that already holds the side taken.
#[test]
fn resolve_names_a_hand_edit_it_replaces() {
    let leep = Leep::new();
    let mock = Mock::start();
    let wc = setup(&leep, &mock);
    write(wc.path(), "a.txt", "mine\n");
    leep.ok(wc.path(), &["commit", "-m", "mine"]);
    let out = leep.run(wc.path(), &["merge", "other"]);
    assert_eq!(out.status.code(), Some(5), "{}", text(&out.stderr));
    write(wc.path(), "a.txt", "half resolved\n");
    let out = leep.ok(wc.path(), &["--json", "resolve", "--theirs", "a.txt"]);
    assert_eq!(json(&out)["discarded"], serde_json::json!(["a.txt"]));
    assert_eq!(
        std::fs::read_to_string(wc.path().join("a.txt")).unwrap(),
        "a-other\n"
    );
}

#[test]
fn resolve_says_nothing_when_the_file_holds_the_side_taken() {
    let leep = Leep::new();
    let mock = Mock::start();
    let wc = setup(&leep, &mock);
    write(wc.path(), "a.txt", "mine\n");
    leep.ok(wc.path(), &["commit", "-m", "mine"]);
    assert_eq!(
        leep.run(wc.path(), &["merge", "other"]).status.code(),
        Some(5)
    );
    write(wc.path(), "a.txt", "a-other\n");
    let out = leep.ok(wc.path(), &["resolve", "--theirs", "a.txt"]);
    assert!(
        !text(&out.stdout).contains("discarded"),
        "{}",
        text(&out.stdout)
    );
}

/// A refusal names `--force` only where the command has it.
#[test]
fn refusals_name_only_flags_the_command_has() {
    let leep = Leep::new();
    let mock = Mock::start();
    let wc = setup(&leep, &mock);
    write(wc.path(), "a.txt", "mine\n");
    for args in [
        &["switch", "other"][..],
        &["merge", "other"],
        &["rebase", "other"],
    ] {
        let out = leep.run(wc.path(), args);
        assert_ne!(out.status.code(), Some(0), "{args:?}");
        let err = text(&out.stderr);
        assert!(
            err.contains("`leep stash` sets them aside"),
            "{args:?}: {err}"
        );
        assert!(!err.contains("--force"), "{args:?}: {err}");
    }
    let err = text(&leep.run(wc.path(), &["sync", "--no-rebase"]).stderr);
    assert!(
        err.contains("`leep sync` without --no-rebase carries them over"),
        "{err}"
    );
    let err = text(&leep.run(wc.path(), &["reset", "--hard", "@"]).stderr);
    assert!(
        err.contains("`leep reset --hard --force REV` discards them for good"),
        "{err}"
    );

    // `init` over a file of the user's: no flag to name.
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "a.txt", "mine\n");
    let out = leep.run(dir.path(), &["--server", &mock.url, "init", "."]);
    let err = text(&out.stderr);
    assert!(
        err.contains("untracked file a.txt would be overwritten"),
        "{err}"
    );
    assert!(
        err.contains("move it out of the way") && !err.contains("--force"),
        "{err}"
    );

    // `checkout` over an ignored file, which status does not see: it names
    // its own flag.
    std::fs::remove_file(wc.path().join("a.txt")).unwrap();
    leep.ok(wc.path(), &["restore", "a.txt"]);
    write(wc.path(), "x.log", "my log\n");
    let err = text(&leep.run(wc.path(), &["checkout", "other"]).stderr);
    assert!(
        err.contains("untracked file x.log would be overwritten"),
        "{err}"
    );
    assert!(
        err.contains("`leep checkout --force REV` overwrites it for good"),
        "{err}"
    );
}

/// `sync --no-rebase --discard` remembers the commit it leaves, as a switch
/// does, so `branch --left` lists it.
#[test]
fn a_discarding_sync_is_listed_by_branch_left() {
    let leep = Leep::new();
    let mock = Mock::start();
    let wc = setup(&leep, &mock);
    write(wc.path(), "c.txt", "c\n");
    leep.ok(wc.path(), &["commit", "-m", "local only"]);
    let id = json(&leep.ok(wc.path(), &["--json", "log", "-n", "1"]))["entries"][0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let out = leep.ok(wc.path(), &["sync", "--no-rebase", "--discard"]);
    let err = text(&out.stderr);
    assert!(err.contains("(`leep branch --left` lists it)"), "{err}");
    let left = text(&leep.ok(wc.path(), &["branch", "--left"]).stdout);
    assert!(left.contains(&format!("leep checkout {id}")), "{left}");
}

/// A forced checkout that fails after its first write names what it had
/// already thrown away, and only that, on stderr and in the `--json`
/// error: the next run cannot see it.
#[cfg(unix)]
#[test]
fn a_forced_checkout_that_fails_part_way_names_what_went() {
    use std::os::unix::fs::PermissionsExt;
    let leep = Leep::new();
    let mock = Mock::start();
    let base = mock.seed(None, &[("a.txt", "a\n", REG), ("d/x.txt", "x\n", REG)], &[]);
    mock.seed_on(
        "other",
        Some(base),
        &[("a.txt", "a-other\n", REG), ("d/x.txt", "x-other\n", REG)],
        &[],
    );
    let wc = tempfile::tempdir().unwrap();
    leep.ok(wc.path(), &["--server", &mock.url, "init", "."]);
    write(wc.path(), "a.txt", "mine\n");
    write(wc.path(), "d/x.txt", "mine too\n");
    // d/ takes no new file: the write of d/x.txt, after a.txt, fails.
    let d = wc.path().join("d");
    std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o555)).unwrap();
    if std::fs::write(d.join("probe"), "").is_ok() {
        eprintln!("skipped: d/ is still writable (running as root?)");
        return;
    }
    let out = leep.run(wc.path(), &["--json", "checkout", "--force", "other"]);
    std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(!out.status.success(), "{}", text(&out.stdout));
    let err = text(&out.stderr);
    assert!(err.contains("discarded uncommitted a.txt\n"), "{err}");
    assert!(!err.contains("discarded uncommitted d/x.txt"), "{err}");
    let doc = json(&out);
    assert_eq!(
        doc["error"]["discarded"],
        serde_json::json!(["a.txt"]),
        "{doc}"
    );
    assert_eq!(
        std::fs::read_to_string(wc.path().join("a.txt")).unwrap(),
        "a-other\n"
    );
    assert_eq!(
        std::fs::read_to_string(wc.path().join("d/x.txt")).unwrap(),
        "mine too\n"
    );
}

/// A file that holds the bytes written but loses its executable bit to
/// the write is named, by a forced checkout over an untracked file and by
/// `resolve` over a hand-resolved one.
#[cfg(unix)]
#[test]
fn a_mode_the_write_takes_away_is_named() {
    use std::os::unix::fs::PermissionsExt;
    let exec = |p: &Path| {
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755)).unwrap();
    };
    let leep = Leep::new();
    let mock = Mock::start();
    let wc = setup(&leep, &mock);
    write(wc.path(), "n.txt", "n-other\n");
    exec(&wc.path().join("n.txt"));
    let out = leep.ok(wc.path(), &["--json", "checkout", "--force", "other"]);
    assert_eq!(json(&out)["discarded"], serde_json::json!(["n.txt"]));

    let leep = Leep::new();
    let mock = Mock::start();
    let wc = setup(&leep, &mock);
    write(wc.path(), "a.txt", "mine\n");
    leep.ok(wc.path(), &["commit", "-m", "mine"]);
    assert_eq!(
        leep.run(wc.path(), &["merge", "other"]).status.code(),
        Some(5)
    );
    write(wc.path(), "a.txt", "a-other\n");
    exec(&wc.path().join("a.txt"));
    let out = leep.ok(wc.path(), &["--json", "resolve", "--theirs", "a.txt"]);
    assert_eq!(json(&out)["discarded"], serde_json::json!(["a.txt"]));
}

/// `restore` lists what it discards sorted, though it removes new files
/// before it writes the others.
#[test]
fn restore_lists_what_it_discards_sorted() {
    let leep = Leep::new();
    let mock = Mock::start();
    let wc = setup(&leep, &mock);
    write(wc.path(), "a.txt", "mine\n");
    write(wc.path(), "z-new.txt", "new\n");
    write(wc.path(), "0-new.txt", "new\n");
    write(wc.path(), "b.txt", "mine\n");
    let out = leep.ok(wc.path(), &["--json", "restore", "--force", "."]);
    assert_eq!(
        json(&out)["discarded"],
        serde_json::json!(["0-new.txt", "a.txt", "b.txt", "z-new.txt"])
    );
}

/// `init` into a folder with a file in the way says only to move it:
/// there is no working copy to commit it in yet.
#[test]
fn a_file_in_the_way_of_init_is_only_to_be_moved() {
    let leep = Leep::new();
    let mock = Mock::start();
    mock.seed(None, &[("a.txt", "a\n", REG)], &[]);
    let wc = tempfile::tempdir().unwrap();
    write(wc.path(), "a.txt", "mine\n");
    let out = leep.run(wc.path(), &["--server", &mock.url, "init", "."]);
    assert!(!out.status.success());
    let err = text(&out.stderr);
    assert!(
        err.contains("untracked file a.txt would be overwritten"),
        "{err}"
    );
    assert!(
        err.contains("move it out of the way, then run the command again"),
        "{err}"
    );
    assert!(!err.contains("commit"), "{err}");
}

/// `leep ARGS` in `dir`, stopped just before it writes `at` (a debug
/// build's wait) while `between` runs: its exit, stdout and stderr.
#[cfg(debug_assertions)]
fn run_waiting(
    leep: &Leep,
    dir: &Path,
    args: &[&str],
    at: &str,
    between: impl FnOnce(),
) -> (bool, String, String) {
    use std::io::{BufRead, BufReader, Read, Write};
    let mut c = Command::new(env!("CARGO_BIN_EXE_leep"));
    for (k, _) in std::env::vars() {
        if k.starts_with("LEEP_") {
            c.env_remove(k);
        }
    }
    let mut child = c
        .current_dir(dir)
        .env("LEEP_CACHE_DIR", leep.cache.path())
        .env("LEEP_AUTHOR", "tester")
        .env("NO_COLOR", "1")
        .env("LEEP_DEBUG_WAIT_BEFORE_WRITE", at)
        .args(args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut err = BufReader::new(child.stderr.take().unwrap());
    let mut line = String::new();
    while !line.contains(&format!("waiting before writing {at}")) {
        line.clear();
        assert!(
            err.read_line(&mut line).unwrap() > 0,
            "it never got to {at}"
        );
    }
    between();
    writeln!(child.stdin.take().unwrap()).unwrap();
    let mut rest = String::new();
    err.read_to_string(&mut rest).unwrap();
    let mut out = String::new();
    child
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut out)
        .unwrap();
    (child.wait().unwrap().success(), out, rest)
}

/// Every file is written, then the state cannot be saved (`.leep` takes
/// no new file): the error still names what the writes threw away.
#[cfg(all(unix, debug_assertions))]
#[test]
fn a_forced_checkout_whose_state_cannot_be_saved_names_what_went() {
    use std::os::unix::fs::PermissionsExt;
    let leep = Leep::new();
    let mock = Mock::start();
    let base = mock.seed(None, &[("a.txt", "a\n", REG), ("b.txt", "b\n", REG)], &[]);
    mock.seed_on(
        "other",
        Some(base),
        &[("a.txt", "a-other\n", REG), ("b.txt", "b-other\n", REG)],
        &[],
    );
    let wc = tempfile::tempdir().unwrap();
    leep.ok(wc.path(), &["--server", &mock.url, "init", "."]);
    write(wc.path(), "a.txt", "mine\n");
    let dot = wc.path().join(".leep");
    let mode = |m| std::fs::set_permissions(&dot, std::fs::Permissions::from_mode(m)).unwrap();
    let (ok, out, err) = run_waiting(
        &leep,
        wc.path(),
        &["--json", "checkout", "--force", "other"],
        "b.txt",
        || mode(0o555),
    );
    let writable = std::fs::write(dot.join("probe"), "").is_ok();
    mode(0o755);
    if writable {
        eprintln!("skipped: .leep is still writable (running as root?)");
        return;
    }
    assert!(!ok, "{out}");
    assert!(err.contains("discarded uncommitted a.txt\n"), "{err}");
    let doc: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(
        doc["error"]["discarded"],
        serde_json::json!(["a.txt"]),
        "{doc}"
    );
    assert_eq!(
        std::fs::read_to_string(wc.path().join("b.txt")).unwrap(),
        "b-other\n"
    );
}

/// A `--prefix` checkout stops part way (a folder takes no new file) and
/// its config cannot be saved either (a folder stands in its place): the
/// run's own error is the one said, with what it threw away.
#[cfg(all(unix, debug_assertions))]
#[test]
fn a_run_that_fails_is_said_before_the_config_that_could_not_be_saved() {
    use std::os::unix::fs::PermissionsExt;
    let leep = Leep::new();
    let mock = Mock::start();
    let base = mock.seed(
        None,
        &[
            ("p/a.txt", "a\n", REG),
            ("p/d/x.txt", "x\n", REG),
            ("q/z.txt", "z\n", REG),
        ],
        &[],
    );
    mock.seed_on(
        "other",
        Some(base),
        &[
            ("p/a.txt", "a-other\n", REG),
            ("p/d/x.txt", "x-other\n", REG),
        ],
        &[],
    );
    let wc = tempfile::tempdir().unwrap();
    leep.ok(wc.path(), &["--server", &mock.url, "init", "."]);
    write(wc.path(), "p/a.txt", "mine\n");
    let d = wc.path().join("p/d");
    let config = wc.path().join(".leep/config.json");
    let aside = wc.path().join("config.aside");
    let (ok, out, err) = run_waiting(
        &leep,
        wc.path(),
        &["--json", "checkout", "--force", "--prefix", "p", "other"],
        "p/d/x.txt",
        || {
            std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o555)).unwrap();
            std::fs::rename(&config, &aside).unwrap();
            std::fs::create_dir(&config).unwrap();
        },
    );
    let writable = std::fs::write(d.join("probe"), "").is_ok();
    std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::remove_dir(&config).unwrap();
    std::fs::rename(&aside, &config).unwrap();
    if writable {
        eprintln!("skipped: p/d is still writable (running as root?)");
        return;
    }
    assert!(!ok, "{out}");
    let doc: serde_json::Value = serde_json::from_str(&out).unwrap();
    let message = doc["error"]["message"].as_str().unwrap_or_default();
    assert!(
        !message.contains("Is a directory"),
        "the config error: {doc}"
    );
    assert_eq!(
        doc["error"]["discarded"],
        serde_json::json!(["p/a.txt"]),
        "{doc}"
    );
    assert!(err.contains("discarded uncommitted p/a.txt\n"), "{err}");
}

/// Makes `dir` take no new file until dropped, even when a test panics,
/// so the temporary folder can be removed. `None` where the mode does not
/// stop a write (running as root): the test then has nothing to show.
#[cfg(unix)]
struct ReadOnly(std::path::PathBuf);

#[cfg(unix)]
impl ReadOnly {
    fn new(dir: &Path) -> Option<ReadOnly> {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        let guard = ReadOnly(dir.to_path_buf());
        if std::fs::write(dir.join("probe"), "").is_ok() {
            eprintln!(
                "skipped: {} is still writable (running as root?)",
                dir.display()
            );
            return None;
        }
        Some(guard)
    }
}

#[cfg(unix)]
impl Drop for ReadOnly {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
    }
}

/// `main` with a.txt and d/x.txt, `other` changing both, and both edited
/// in the working copy.
#[cfg(unix)]
fn two_edited(leep: &Leep, mock: &Mock) -> tempfile::TempDir {
    let base = mock.seed(None, &[("a.txt", "a\n", REG), ("d/x.txt", "x\n", REG)], &[]);
    mock.seed_on(
        "other",
        Some(base),
        &[("a.txt", "a-other\n", REG), ("d/x.txt", "x-other\n", REG)],
        &[],
    );
    let wc = tempfile::tempdir().unwrap();
    leep.ok(wc.path(), &["--server", &mock.url, "init", "."]);
    write(wc.path(), "a.txt", "mine\n");
    write(wc.path(), "d/x.txt", "mine too\n");
    wc
}

/// A run cut off at d/x.txt, after it wrote a.txt, names a.txt and only
/// a.txt, on stderr and in the `--json` error, and leaves d/x.txt as it
/// was.
#[cfg(unix)]
fn assert_cut_off_after_a(wc: &Path, out: &Output) {
    assert!(!out.status.success(), "{}", text(&out.stdout));
    let err = text(&out.stderr);
    assert!(err.contains("discarded uncommitted a.txt\n"), "{err}");
    assert!(!err.contains("discarded uncommitted d/x.txt"), "{err}");
    let doc = json(out);
    assert_eq!(
        doc["error"]["discarded"],
        serde_json::json!(["a.txt"]),
        "{doc}"
    );
    assert_eq!(
        std::fs::read_to_string(wc.join("d/x.txt")).unwrap(),
        "mine too\n"
    );
}

/// `restore` cut off after its first write names what it had already
/// thrown away, and only that.
#[cfg(unix)]
#[test]
fn a_restore_cut_off_names_only_what_it_threw_away() {
    let leep = Leep::new();
    let mock = Mock::start();
    let wc = two_edited(&leep, &mock);
    let Some(ro) = ReadOnly::new(&wc.path().join("d")) else {
        return;
    };
    let out = leep.run(wc.path(), &["--json", "restore", "--force", "."]);
    drop(ro);
    assert_cut_off_after_a(wc.path(), &out);
    assert_eq!(
        std::fs::read_to_string(wc.path().join("a.txt")).unwrap(),
        "a\n"
    );
}

/// `resolve --theirs` cut off after its first write names what it had
/// already thrown away, and only that.
#[cfg(unix)]
#[test]
fn a_resolve_cut_off_names_only_what_it_threw_away() {
    let leep = Leep::new();
    let mock = Mock::start();
    let wc = two_edited(&leep, &mock);
    leep.ok(wc.path(), &["commit", "-m", "mine"]);
    let out = leep.run(wc.path(), &["merge", "other"]);
    assert_eq!(out.status.code(), Some(5), "{}", text(&out.stderr));
    let Some(ro) = ReadOnly::new(&wc.path().join("d")) else {
        return;
    };
    let out = leep.run(
        wc.path(),
        &["--json", "resolve", "--theirs", "a.txt", "d/x.txt"],
    );
    drop(ro);
    // d/x.txt holds the conflict markers the merge wrote.
    assert!(!out.status.success(), "{}", text(&out.stdout));
    let err = text(&out.stderr);
    assert!(err.contains("discarded uncommitted a.txt\n"), "{err}");
    assert!(!err.contains("discarded uncommitted d/x.txt"), "{err}");
    assert_eq!(
        json(&out)["error"]["discarded"],
        serde_json::json!(["a.txt"]),
        "{}",
        text(&out.stdout)
    );
    assert_eq!(
        std::fs::read_to_string(wc.path().join("a.txt")).unwrap(),
        "a-other\n"
    );
}
