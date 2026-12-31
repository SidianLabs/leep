//! `leep clone` against the real `leep-server`: the clone is a working copy
//! of every file at the ref, its first land works, and once the server is
//! gone the commands that read only the working copy and the local blob
//! cache still work while those that need history fail with exit 3. The
//! list in `leep clone --help`, docs/CLI.md and the clone's own output comes
//! from this test.

mod common;

use std::fs;

use common::*;

#[test]
fn a_clone_downloads_the_files_and_reads_history_from_the_server() {
    let _serial = serial();
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let stores = Stores::sqlite(&root.join("server"));
    let mut server = Server::start(&stores, root);
    let c = Client::new(&server.url, &root.join("cache"));

    // Someone lands two changesets.
    let seed = root.join("seed");
    fs::create_dir_all(&seed).unwrap();
    c.ok(&seed, &["init", "."]);
    write(&seed, "README.md", "hello\n");
    write(&seed, "src/lib.rs", "pub fn one() {}\n");
    c.ok(&seed, &["commit", "-m", "one"]);
    write(&seed, "docs/guide.md", "guide\n");
    c.ok(&seed, &["commit", "-m", "two"]);
    c.ok(&seed, &["land", "--ref", "main"]);

    // Its own blob cache, so what works without the server below is what
    // the clone itself downloaded. The URL is its only server setting.
    let c = Client::new(&server.url, &root.join("clone-cache"));
    let mut cmd = c.cmd(root);
    cmd.env_remove("LEEP_SERVER")
        .args(["--json", "clone", &server.url, "wc"]);
    let out = cmd.output_locked().unwrap();
    assert_ok(&out, "leep clone");
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["written"], 3, "{v}");
    assert_eq!(v["target_ref"], "main");
    let wc = root.join("wc");
    assert_eq!(
        fs::read_to_string(wc.join("docs/guide.md")).unwrap(),
        "guide\n"
    );

    // History is on the server, read when asked.
    let mut cmd = c.cmd(&wc);
    cmd.env_remove("LEEP_SERVER").args(["log"]);
    let log = cmd.output_locked().unwrap();
    assert_ok(&log, "leep log in the clone");
    let log = stdout(&log);
    assert!(log.contains("one") && log.contains("two"), "{log}");

    // The clone lands like any working copy.
    write(&wc, "src/lib.rs", "pub fn one() {}\npub fn two() {}\n");
    // In the clone, with only its own `.leep/config.json` naming the server.
    let leep = |args: &[&str]| {
        let mut cmd = c.cmd(&wc);
        cmd.env_remove("LEEP_SERVER").args(args);
        cmd.output_locked().unwrap()
    };
    assert_ok(&leep(&["commit", "-m", "from the clone"]), "commit");
    assert_ok(&leep(&["land", "--ref", "main"]), "land");

    // Without the server.
    server.kill();
    write(&wc, "README.md", "hello again\n");
    let run = |args: &[&str]| leep(args).status.code();
    assert_eq!(run(&["status"]), Some(0), "status works without the server");
    let diff = leep(&["diff"]);
    assert_eq!(diff.status.code(), Some(0), "{}", stderr(&diff));
    assert!(stdout(&diff).contains("+hello again"));
    assert_eq!(run(&["diff", "--stat"]), Some(0));
    assert_eq!(run(&["restore", "README.md"]), Some(0));
    assert_eq!(
        fs::read_to_string(wc.join("README.md")).unwrap(),
        "hello\n",
        "restore took the base's content from the local cache"
    );
    // Everything that reads or writes history needs the server.
    write(&wc, "README.md", "hello again\n");
    for args in [
        &["log"][..],
        &["show", "@"],
        &["cat", "@", "README.md"],
        &["blame", "README.md"],
        &["commit", "-m", "offline"],
        &["sync"],
        &["land", "--ref", "main"],
    ] {
        assert_eq!(run(args), Some(3), "leep {args:?} without the server");
    }
    // The failed commands left the working copy as it was.
    assert_eq!(
        fs::read_to_string(wc.join("README.md")).unwrap(),
        "hello again\n"
    );
}
