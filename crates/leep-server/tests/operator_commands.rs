//! What an operator sees from one-shot commands run by hand or from cron:
//! exit codes and messages that say what happened and what to change.

use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

/// `leep-server ARGS` in `dir`, with no Leep settings in the environment.
fn command(dir: &Path, args: &[&str]) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_leep-server"));
    c.args(args)
        .current_dir(dir)
        .env_remove("LEEP_META")
        .env_remove("LEEP_BLOBS")
        .env_remove("RUST_LOG");
    c
}

fn run(dir: &Path, args: &[&str]) -> Output {
    command(dir, args).output().unwrap()
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

/// The default stores, empty but present, so commands need no settings.
fn stores(dir: &Path) {
    std::fs::create_dir_all(dir.join("leep-data/blobs")).unwrap();
    let o = run(dir, &["migrate"]);
    assert!(o.status.success(), "{}", stderr(&o));
}

fn snapshots(dir: &Path) -> usize {
    std::fs::read_dir(dir.join("b/snapshots")).map_or(0, |d| d.count())
}

/// A metrics path that cannot be written stops the backup before it does
/// any work, not after it has sealed a snapshot.
#[test]
fn backup_checks_the_metrics_path_first() {
    let d = tempfile::tempdir().unwrap();
    stores(d.path());
    let args = ["backup", "--out", "b", "--metrics-file", "missing/x.prom"];
    let o = run(d.path(), &args);
    assert_eq!(o.status.code(), Some(2), "{}", stderr(&o));
    assert_eq!(snapshots(d.path()), 0, "nothing sealed: {}", stderr(&o));
    let e = stderr(&o);
    assert!(
        e.contains("--metrics-file") && e.contains("nothing was backed up"),
        "{e}"
    );

    std::fs::create_dir(d.path().join("missing")).unwrap();
    let o = run(d.path(), &args);
    assert_eq!(o.status.code(), Some(0), "{}", stderr(&o));
    let left: Vec<_> = std::fs::read_dir(d.path().join("missing"))
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(left, ["x.prom"], "the probe leaves nothing behind");
}

/// The metrics cannot be written after all: the snapshot is sealed, and the
/// exit code, the message and the report say so.
#[test]
fn backup_says_the_snapshot_is_sealed_when_only_its_metrics_failed() {
    let d = tempfile::tempdir().unwrap();
    stores(d.path());
    // A directory in the file's place: the probe beside it succeeds and the
    // rename onto it fails.
    std::fs::create_dir_all(d.path().join("x.prom/full")).unwrap();
    let args = ["backup", "--out", "b", "--metrics-file", "x.prom"];
    let o = run(d.path(), &args);
    assert_eq!(o.status.code(), Some(3), "{}", stderr(&o));
    assert_eq!(snapshots(d.path()), 1);
    assert!(
        stdout(&o).contains("result: sealed and checked"),
        "{}",
        stdout(&o)
    );
    let e = stderr(&o);
    assert!(e.contains("is sealed") && e.contains("x.prom"), "{e}");

    let o = run(
        d.path(),
        &[&args[..], &["--json", "--name", "second"]].concat(),
    );
    assert_eq!(o.status.code(), Some(3), "{}", stderr(&o));
    let v: serde_json::Value = serde_json::from_str(&stdout(&o)).unwrap();
    assert_eq!(
        (&v["ok"], &v["exit_code"]),
        (&true.into(), &3.into()),
        "{v}"
    );
}

/// The cron wrapper writes `leep_gc_unreachable_last_*` (docs/RUNBOOKS.md);
/// node_exporter reports an error when two files carry one metric.
#[test]
fn sweep_metrics_do_not_repeat_the_cron_wrappers() {
    let d = tempfile::tempdir().unwrap();
    stores(d.path());
    let o = run(
        d.path(),
        &[
            "gc",
            "--unreachable",
            "--condemn-only",
            "--metrics-file",
            "m.prom",
        ],
    );
    assert!(o.status.success(), "{}", stderr(&o));
    let m = std::fs::read_to_string(d.path().join("m.prom")).unwrap();
    assert!(m.contains("leep_gc_changesets_condemned 0"), "{m}");
    assert!(!m.contains("leep_gc_unreachable_last_"), "{m}");
}

/// `repack` waits minutes before its cleanup; it says so on stderr.
#[test]
fn repack_says_it_is_waiting() {
    let d = tempfile::tempdir().unwrap();
    stores(d.path());
    let o = run(d.path(), &["repack", "--fence", "1s"]);
    assert!(o.status.success(), "{}", stderr(&o));
    let e = stderr(&o);
    assert!(
        e.contains("waiting 1s") && e.contains("--unsafe-no-fence"),
        "{e}"
    );
    let o = run(d.path(), &["repack", "--fence", "0", "--unsafe-no-fence"]);
    assert!(o.status.success(), "{}", stderr(&o));
    assert!(!stderr(&o).contains("waiting"), "{}", stderr(&o));
}

/// Without settings, and with no store at the default path, the message
/// names the settings, not a path nobody chose.
#[test]
fn commands_name_the_missing_settings() {
    let d = tempfile::tempdir().unwrap();
    for (args, code) in [
        (&["backup", "--out", "b"][..], 2),
        (&["verify"], 2),
        (&["repair", "rederive", "--kind", "generation"], 2),
        (&["upgrade-index"], 2),
        (&["gc"], 1),
        (&["repack"], 1),
    ] {
        let o = run(d.path(), args);
        let e = stderr(&o);
        assert_eq!(o.status.code(), Some(code), "{args:?}: {e}");
        assert!(
            e.contains("LEEP_META and LEEP_BLOBS are not set"),
            "{args:?}: {e}"
        );
    }
    let o = run(d.path(), &["migrate", "--status"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(
        stderr(&o).contains("LEEP_META is not set"),
        "{}",
        stderr(&o)
    );
    // Commands that open no store need no settings.
    let o = run(d.path(), &["gen-token", "--name", "x", "--role", "read"]);
    assert!(o.status.success(), "{}", stderr(&o));
    let o = run(d.path(), &["gen-signing-key", "signing.key"]);
    assert!(o.status.success(), "{}", stderr(&o));
    std::fs::remove_file(d.path().join("signing.key")).unwrap();
    // One of the two given: only the other is named.
    let o = run(d.path(), &["gc", "--meta", "sqlite://m.db?mode=rwc"]);
    let e = stderr(&o);
    assert!(
        e.contains("LEEP_BLOBS is not set") && !e.contains("LEEP_META"),
        "{e}"
    );
    // A path someone did choose is still named.
    let o = run(
        d.path(),
        &[
            "verify",
            "--meta",
            "sqlite://typo.db",
            "--blobs",
            "file://b",
        ],
    );
    let e = stderr(&o);
    assert!(e.contains("typo.db does not exist"), "{e}");
    assert!(
        std::fs::read_dir(d.path()).unwrap().next().is_none(),
        "nothing was created"
    );
}

/// The server itself still starts with neither set, creating ./leep-data.
#[test]
fn the_server_still_starts_without_settings() {
    let d = tempfile::tempdir().unwrap();
    let mut child = command(d.path(), &["--listen", "127.0.0.1:0"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    let db = d.path().join("leep-data/meta.db");
    while !db.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = child.kill();
    let _ = child.wait();
    assert!(db.exists());
}
