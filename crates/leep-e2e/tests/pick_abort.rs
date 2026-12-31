//! What `leep cherry-pick --abort`, `leep revert --abort` and `leep merge
//! --abort` do with the user's own work at a stop: they throw away only
//! what the operation wrote, with the user's edits of those files, and name
//! it; every other change stays as it is, since the base does not move. A
//! write cut off part way is put back from any point, keeping the files it
//! had not reached; a cut-off abort runs again to the end; and a file edited
//! while the abort runs is not written over. A stop recorded by an
//! older leep, which did not record every path it wrote, keeps what it
//! cannot be sure of and says so.
#![cfg(unix)]

mod common;

use std::collections::BTreeMap;
use std::fs;
use std::io::BufRead;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use common::*;

const OPS: [&str; 3] = ["cherry-pick", "revert", "merge"];

struct Setup {
    _tmp: tempfile::TempDir,
    _server: Server,
    client: Client,
    wc: PathBuf,
}

/// `main` has `f.txt` and `g.txt`. `side` changes line 2 of `f.txt` and
/// adds `a_new.txt`; `main` changes line 2 too and adds `a_main.txt`, then
/// changes it again. Returns the setup and the args that stop `op` on a
/// conflict in `f.txt`: the cherry-pick and the merge add `a_new.txt`, the
/// revert removes `a_main.txt`, each before it writes `f.txt`.
fn setup(op: &str) -> (Setup, Vec<String>) {
    let tmp = tempfile::tempdir().unwrap();
    let stores = Stores::sqlite(tmp.path());
    let server = Server::start(&stores, tmp.path());
    let client = Client::new(&server.url, &tmp.path().join("cache"));
    let wc = tmp.path().join("a");
    fs::create_dir(&wc).unwrap();
    client.ok(&wc, &["init"]);
    write(&wc, "f.txt", "1\n2\n3\n");
    write(&wc, "g.txt", "g\n");
    client.ok(&wc, &["commit", "-m", "base"]);
    client.ok(&wc, &["land"]);
    client.ok(&wc, &["switch", "-c", "side"]);
    write(&wc, "f.txt", "1\nside\n3\n");
    write(&wc, "a_new.txt", "side's new\n");
    client.ok(&wc, &["commit", "-m", "side"]);
    client.ok(&wc, &["land", "--ref", "side"]);
    let side = head(&client, &wc, "side");
    client.ok(&wc, &["switch", "main"]);
    write(&wc, "f.txt", "1\nmain\n3\n");
    write(&wc, "a_main.txt", "main's\n");
    client.ok(&wc, &["commit", "-m", "main"]);
    client.ok(&wc, &["land"]);
    let main = head(&client, &wc, "main");
    write(&wc, "f.txt", "1\nmain2\n3\n");
    client.ok(&wc, &["commit", "-m", "main2"]);
    client.ok(&wc, &["land"]);
    let args = match op {
        "cherry-pick" => vec![op.to_string(), side],
        "revert" => vec![op.to_string(), main],
        "merge" => vec![op.to_string(), "side".to_string()],
        _ => unreachable!(),
    };
    (
        Setup {
            _tmp: tmp,
            _server: server,
            client,
            wc,
        },
        args,
    )
}

/// [`setup`], and `op` run to its stop.
fn stopped(op: &str) -> Setup {
    let (s, args) = setup(op);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let out = s.client.run(&s.wc, &args);
    assert_eq!(out.status.code(), Some(5), "{op}: {}", stderr(&out));
    s
}

fn head(client: &Client, wc: &Path, rev: &str) -> String {
    client.json(wc, &["log", "-n", "1", rev])["entries"][0]["id"]
        .as_str()
        .unwrap()
        .to_string()
}

/// Every file of the working copy but `.leep`, with its content.
fn files(wc: &Path) -> BTreeMap<String, String> {
    fs::read_dir(wc)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .map(|e| {
            (
                e.file_name().to_string_lossy().into_owned(),
                fs::read_to_string(e.path()).unwrap(),
            )
        })
        .collect()
}

/// The files of `main` after the setup.
fn main_files() -> BTreeMap<String, String> {
    [
        ("a_main.txt", "main's\n"),
        ("f.txt", "1\nmain2\n3\n"),
        ("g.txt", "g\n"),
    ]
    .into_iter()
    .map(|(p, c)| (p.to_string(), c.to_string()))
    .collect()
}

/// The file `op` writes before `f.txt`.
fn first_written(op: &str) -> &'static str {
    if op == "revert" {
        "a_main.txt"
    } else {
        "a_new.txt"
    }
}

#[test]
fn an_abort_keeps_edits_of_files_it_did_not_write_and_names_what_it_discards() {
    for op in OPS {
        let s = stopped(op);
        write(&s.wc, "g.txt", "the user's g\n");
        write(&s.wc, "u.txt", "the user's u\n");
        // A hand resolution of the conflict is the user's; the other file
        // holds only what the operation wrote.
        write(&s.wc, "f.txt", "the user's resolution\n");
        let out = s.client.run(&s.wc, &[op, "--abort"]);
        let all = format!("{}{}", stdout(&out), stderr(&out));
        assert_eq!(out.status.code(), Some(0), "{op}: {all}");
        assert!(all.contains("(1 change discarded: f.txt)"), "{op}: {all}");
        assert!(
            all.contains(&format!(
                "Put back as the base has it, as it held only what the {op} wrote: {}",
                first_written(op)
            )),
            "{op}: {all}"
        );
        assert!(
            all.contains(&format!(
                "Kept as they are, as the {op} did not write them: g.txt, u.txt"
            )),
            "{op}: {all}"
        );
        let mut want = main_files();
        want.insert("g.txt".into(), "the user's g\n".into());
        want.insert("u.txt".into(), "the user's u\n".into());
        assert_eq!(files(&s.wc), want, "{op}");
        let st = s.client.json(&s.wc, &["status"]);
        assert!(
            st.get("picking").is_none() && st.get("merging").is_none(),
            "{op}: {st}"
        );
    }
    // The same in JSON, which lists both.
    let s = stopped("merge");
    write(&s.wc, "g.txt", "the user's g\n");
    write(&s.wc, "f.txt", "the user's resolution\n");
    let doc = s.client.json(&s.wc, &["merge", "--abort"]);
    assert_eq!(doc["discarded"], 1, "{doc}");
    assert_eq!(doc["discarded_paths"], serde_json::json!(["f.txt"]));
    assert_eq!(doc["undone_paths"], serde_json::json!(["a_new.txt"]));
    assert_eq!(doc["kept_paths"], serde_json::json!(["g.txt"]));
    assert_eq!(doc["sure"], true);
    // Nothing of the user's on the files it wrote: nothing discarded.
    let s = stopped("merge");
    let doc = s.client.json(&s.wc, &["merge", "--abort"]);
    assert_eq!(doc["discarded"], 0, "{doc}");
    assert_eq!(
        doc["undone_paths"],
        serde_json::json!(["a_new.txt", "f.txt"])
    );
    assert!(doc.get("saved").is_none(), "{doc}");
}

#[test]
fn a_commit_at_the_stop_ends_it_so_an_abort_removes_nothing() {
    for op in OPS {
        let s = stopped(op);
        write(&s.wc, "f.txt", "1\nresolved\n3\n");
        s.client.ok(&s.wc, &["resolve", "f.txt"]);
        write(&s.wc, "notes.txt", "my notes\n");
        s.client.ok(&s.wc, &["commit", "-m", "resolved, and notes"]);
        let mine = head(&s.client, &s.wc, "@");
        let out = s.client.run(&s.wc, &[op, "--abort"]);
        assert_eq!(out.status.code(), Some(1), "{op}: {}", stderr(&out));
        assert!(
            stderr(&out).contains("in progress"),
            "{op}: {}",
            stderr(&out)
        );
        assert_eq!(head(&s.client, &s.wc, "@"), mine, "{op}");
        assert_eq!(
            fs::read_to_string(s.wc.join("notes.txt")).unwrap(),
            "my notes\n"
        );
    }
}

#[test]
fn killed_while_it_writes_an_abort_puts_back_what_it_wrote() {
    for op in OPS {
        let (s, args) = setup(op);
        let mut child = s
            .client
            .cmd(&s.wc)
            .args(&args)
            .env("LEEP_DEBUG_PAUSE_BEFORE_WRITE", "f.txt")
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn_locked()
            .unwrap();
        let err = std::io::BufReader::new(child.stderr.take().unwrap());
        let mut paused = false;
        for l in err.lines().map_while(|l| l.ok()) {
            if l.contains("leep: paused before writing f.txt") {
                child.kill().unwrap();
                paused = true;
                break;
            }
        }
        child.wait().unwrap();
        assert!(paused, "{op}: never paused");
        // The first file is written, f.txt not; other commands refuse and
        // name the abort.
        assert_ne!(files(&s.wc), main_files(), "{op}");
        let out = s.client.run(&s.wc, &["commit", "-m", "x"]);
        assert_eq!(out.status.code(), Some(1), "{op}: {}", stderr(&out));
        assert!(
            stderr(&out).contains(&format!("`leep {op} --abort` puts them back")),
            "{op}: {}",
            stderr(&out)
        );
        // f.txt was not reached, so an edit of it is the user's own.
        write(&s.wc, "g.txt", "the user's g\n");
        write(&s.wc, "f.txt", "the user's f\n");
        let out = s.client.run(&s.wc, &[op, "--abort"]);
        let all = format!("{}{}", stdout(&out), stderr(&out));
        assert_eq!(out.status.code(), Some(0), "{op}: {all}");
        // The first file holds only what the operation wrote: its own.
        assert!(all.contains("(nothing of yours discarded)"), "{op}: {all}");
        assert!(
            all.contains(&format!(
                "Put back as the base has it, as it held only what the {op} wrote: {}",
                first_written(op)
            )),
            "{op}: {all}"
        );
        assert!(
            all.contains(&format!(
                "Kept as they are, as the {op} was cut off before it wrote them or they were \
                 edited since: f.txt"
            )),
            "{op}: {all}"
        );
        assert!(
            all.contains(&format!("as the {op} did not write them: g.txt")),
            "{op}: {all}"
        );
        let mut want = main_files();
        want.insert("g.txt".into(), "the user's g\n".into());
        want.insert("f.txt".into(), "the user's f\n".into());
        assert_eq!(files(&s.wc), want, "{op}");
        let out = s.client.run(&s.wc, &["commit", "-m", "g"]);
        assert!(
            out.status.success(),
            "{op}: the working copy is usable again: {}{}",
            stdout(&out),
            stderr(&out)
        );
    }
}

#[test]
fn an_older_leeps_stop_keeps_what_it_cannot_be_sure_of_and_says_so() {
    let s = stopped("revert");
    // An older leep records no `wrote`.
    let path = s.wc.join(".leep/state.json");
    let mut state: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let pick = state["pick_in_progress"].as_object_mut().unwrap();
    assert!(pick.remove("wrote").is_some(), "{state}");
    fs::write(&path, serde_json::to_vec(&state).unwrap()).unwrap();
    write(&s.wc, "g.txt", "the user's g\n");
    let out = s.client.run(&s.wc, &["revert", "--abort"]);
    let all = format!("{}{}", stdout(&out), stderr(&out));
    assert_eq!(out.status.code(), Some(0), "{all}");
    // f.txt is a conflict, so known to be the revert's; the removal of
    // a_main.txt cannot be told from the user's.
    assert!(all.contains("(1 change discarded: f.txt)"), "{all}");
    assert!(
        all.contains(
            "Kept as they are: a_main.txt, g.txt. This revert was started by an older leep"
        ),
        "{all}"
    );
    assert!(!s.wc.join("a_main.txt").exists());
    assert_eq!(
        fs::read_to_string(s.wc.join("f.txt")).unwrap(),
        "1\nmain2\n3\n"
    );
    s.client.ok(&s.wc, &["restore", "a_main.txt"]);
    assert_eq!(
        fs::read_to_string(s.wc.join("a_main.txt")).unwrap(),
        "main's\n"
    );
}

/// The abort of an older leep's stop fills in `wrote` before its first
/// write; killed there and run again, it is still not sure and says so.
#[test]
fn an_older_leeps_stop_stays_unsure_when_its_abort_runs_again() {
    for json in [false, true] {
        let s = stopped("revert");
        let path = s.wc.join(".leep/state.json");
        let mut state: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        let pick = state["pick_in_progress"].as_object_mut().unwrap();
        assert!(pick.remove("wrote").is_some(), "{state}");
        fs::write(&path, serde_json::to_vec(&state).unwrap()).unwrap();
        write(&s.wc, "g.txt", "the user's g\n");
        killed_at(
            &s,
            &["revert", "--abort"],
            ("LEEP_DEBUG_PAUSE_BEFORE_WRITE", "f.txt"),
            "leep: paused before writing f.txt",
        );
        let args: &[&str] = if json {
            &["--json", "revert", "--abort"]
        } else {
            &["revert", "--abort"]
        };
        let out = s.client.run(&s.wc, args);
        let all = format!("{}{}", stdout(&out), stderr(&out));
        assert_eq!(out.status.code(), Some(0), "{all}");
        if json {
            let d: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
            assert_eq!(d["sure"], false, "{d}");
            assert_eq!(d["discarded_paths"], serde_json::json!(["f.txt"]), "{d}");
            assert_eq!(
                d["kept_paths"],
                serde_json::json!(["a_main.txt", "g.txt"]),
                "{d}"
            );
        } else {
            assert!(
                all.contains("This revert was started by an older leep"),
                "{all}"
            );
        }
    }
}

/// Run `args` with `env` set, and kill it once it prints `line` on stderr.
fn killed_at(s: &Setup, args: &[&str], env: (&str, &str), line: &str) {
    let mut child = s
        .client
        .cmd(&s.wc)
        .args(args)
        .env(env.0, env.1)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn_locked()
        .unwrap();
    let err = std::io::BufReader::new(child.stderr.take().unwrap());
    let mut paused = false;
    for l in err.lines().map_while(|l| l.ok()) {
        if l.contains(line) {
            child.kill().unwrap();
            paused = true;
            break;
        }
    }
    child.wait().unwrap();
    assert!(paused, "{args:?}: never printed {line}");
}

#[test]
fn a_killed_abort_is_refused_by_other_commands_and_runs_again_to_the_end() {
    for op in OPS {
        let s = stopped(op);
        write(&s.wc, "g.txt", "the user's g\n");
        // The abort writes the first file, then f.txt.
        killed_at(
            &s,
            &[op, "--abort"],
            ("LEEP_DEBUG_PAUSE_BEFORE_WRITE", "f.txt"),
            "leep: paused before writing f.txt",
        );
        let out = s.client.run(&s.wc, &["commit", "-m", "x"]);
        assert_eq!(out.status.code(), Some(1), "{op}: {}", stderr(&out));
        assert!(
            stderr(&out).contains(&format!("an abort of a {op} was cut off"))
                && stderr(&out).contains(&format!("`leep {op} --abort` runs it again")),
            "{op}: {}",
            stderr(&out)
        );
        let out = s.client.run(&s.wc, &[op, "--abort"]);
        let all = format!("{}{}", stdout(&out), stderr(&out));
        assert_eq!(out.status.code(), Some(0), "{op}: {all}");
        // The rerun names what the killed run put back too: the
        // operation's own writes, nothing of the user's.
        let first = first_written(op);
        assert!(all.contains("(nothing of yours discarded)"), "{op}: {all}");
        assert!(
            all.contains(&format!(
                "Put back as the base has it, as it held only what the {op} wrote: {first}, f.txt"
            )),
            "{op}: {all}"
        );
        let mut want = main_files();
        want.insert("g.txt".into(), "the user's g\n".into());
        assert_eq!(files(&s.wc), want, "{op}");
        s.client.ok(&s.wc, &["commit", "-m", "g"]);
    }
}

#[test]
fn an_edit_made_while_the_abort_runs_is_not_written_over() {
    for op in OPS {
        let s = stopped(op);
        let mut child = s
            .client
            .cmd(&s.wc)
            .args([op, "--abort"])
            .env("LEEP_DEBUG_WAIT_BEFORE_WRITE", "f.txt")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn_locked()
            .unwrap();
        let mut err = std::io::BufReader::new(child.stderr.take().unwrap());
        let mut line = String::new();
        while err.read_line(&mut line).unwrap() > 0 {
            if line.contains("leep: waiting before writing f.txt") {
                break;
            }
            line.clear();
        }
        assert!(line.contains("waiting"), "{op}: never waited");
        write(&s.wc, "f.txt", "the user's f\n");
        {
            use std::io::Write;
            let mut stdin = child.stdin.take().unwrap();
            stdin.write_all(b"\n").unwrap();
        }
        let mut rest = String::new();
        std::io::Read::read_to_string(&mut err, &mut rest).unwrap();
        let out = child.wait().unwrap();
        assert_eq!(out.code(), Some(1), "{op}: {rest}");
        assert!(
            rest.contains("f.txt changed since it was looked at; it was not written over"),
            "{op}: {rest}"
        );
        assert_eq!(
            fs::read_to_string(s.wc.join("f.txt")).unwrap(),
            "the user's f\n"
        );
        // Run again, it keeps the edit and finishes.
        let out = s.client.run(&s.wc, &[op, "--abort"]);
        let all = format!("{}{}", stdout(&out), stderr(&out));
        assert_eq!(out.status.code(), Some(0), "{op}: {all}");
        assert!(all.contains("edited since: f.txt"), "{op}: {all}");
        let mut want = main_files();
        want.insert("f.txt".into(), "the user's f\n".into());
        assert_eq!(files(&s.wc), want, "{op}");
    }
}

#[test]
fn a_file_it_created_goes_even_where_an_ignore_rule_hides_it() {
    for op in ["cherry-pick", "merge"] {
        let s = stopped(op);
        write(&s.wc, ".gitignore", "a_new.txt\n");
        let out = s.client.run(&s.wc, &[op, "--abort"]);
        let all = format!("{}{}", stdout(&out), stderr(&out));
        assert_eq!(out.status.code(), Some(0), "{op}: {all}");
        // Both hold only what the operation wrote: put back, not discarded.
        assert!(all.contains("(nothing of yours discarded)"), "{op}: {all}");
        assert!(
            all.contains(&format!(
                "Put back as the base has it, as it held only what the {op} wrote: a_new.txt, \
                 f.txt"
            )),
            "{op}: {all}"
        );
        let mut want = main_files();
        want.insert(".gitignore".into(), "a_new.txt\n".into());
        assert_eq!(files(&s.wc), want, "{op}");
    }
}

#[test]
fn a_commit_names_a_file_it_created_where_an_ignore_rule_matches() {
    for op in ["cherry-pick", "merge"] {
        let s = stopped(op);
        write(&s.wc, ".gitignore", "a_new.txt\n");
        write(&s.wc, "f.txt", "1\nresolved\n3\n");
        s.client.ok(&s.wc, &["resolve", "f.txt"]);
        let out = s.client.run(&s.wc, &["--json", "commit", "-m", "resolved"]);
        assert_eq!(out.status.code(), Some(0), "{op}: {}", stderr(&out));
        let note: Vec<String> = stderr(&out)
            .lines()
            .filter(|l| l.contains("ignore rule"))
            .map(str::to_string)
            .collect();
        assert_eq!(
            note,
            [format!(
                "note: this commit takes in a_new.txt, which an ignore rule matches: the {op} added it"
            )],
            "{op}"
        );
        let doc: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
        assert_eq!(
            doc["ignored_paths"],
            serde_json::json!(["a_new.txt"]),
            "{op}"
        );
        let id = doc["id"].as_str().unwrap();
        let shown = s.client.ok(&s.wc, &["cat", id, "a_new.txt"]);
        assert_eq!(shown, "side's new\n", "{op}");
        // A commit that takes in no such file says nothing and adds no field.
        write(&s.wc, "g.txt", "g2\n");
        let out = s.client.run(&s.wc, &["--json", "commit", "-m", "g"]);
        assert_eq!(out.status.code(), Some(0), "{op}: {}", stderr(&out));
        assert!(
            !stderr(&out).contains("ignore rule"),
            "{op}: {}",
            stderr(&out)
        );
        let doc: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
        assert!(doc.get("ignored_paths").is_none(), "{op}: {doc}");
    }
}

#[test]
fn a_commit_says_a_file_it_created_was_changed_since_where_an_ignore_rule_matches() {
    for op in ["cherry-pick", "merge"] {
        let s = stopped(op);
        write(&s.wc, ".gitignore", "a_new.txt\n");
        write(&s.wc, "a_new.txt", "the user's own\n");
        write(&s.wc, "f.txt", "1\nresolved\n3\n");
        s.client.ok(&s.wc, &["resolve", "f.txt"]);
        let out = s.client.run(&s.wc, &["--json", "commit", "-m", "resolved"]);
        assert_eq!(out.status.code(), Some(0), "{op}: {}", stderr(&out));
        let note: Vec<String> = stderr(&out)
            .lines()
            .filter(|l| l.contains("ignore rule"))
            .map(str::to_string)
            .collect();
        assert_eq!(
            note,
            [format!(
                "note: this commit takes in a_new.txt, which an ignore rule matches: the {op} \
                 added it, and it was changed since"
            )],
            "{op}"
        );
        let doc: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
        assert_eq!(
            doc["ignored_paths"],
            serde_json::json!(["a_new.txt"]),
            "{op}"
        );
    }
}

#[test]
fn a_commit_names_a_file_a_revert_brought_back_where_an_ignore_rule_matches() {
    let (s, _) = setup("revert");
    fs::remove_file(s.wc.join("g.txt")).unwrap();
    write(&s.wc, "f.txt", "1\ngone\n3\n");
    s.client.ok(&s.wc, &["commit", "-m", "drop g"]);
    s.client.ok(&s.wc, &["land"]);
    let dropped = head(&s.client, &s.wc, "main");
    write(&s.wc, "f.txt", "1\nafter\n3\n");
    write(&s.wc, ".gitignore", "g.txt\n");
    s.client.ok(&s.wc, &["commit", "-m", "after, and ignore g"]);
    s.client.ok(&s.wc, &["land"]);
    let out = s.client.run(&s.wc, &["revert", &dropped]);
    assert_eq!(out.status.code(), Some(5), "{}", stderr(&out));
    write(&s.wc, "f.txt", "1\nresolved\n3\n");
    s.client.ok(&s.wc, &["resolve", "f.txt"]);
    let out = s.client.run(&s.wc, &["--json", "commit"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert!(
        stderr(&out).contains(
            "note: this commit takes in g.txt, which an ignore rule matches: the revert added it"
        ),
        "{}",
        stderr(&out)
    );
    let doc: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(doc["ignored_paths"], serde_json::json!(["g.txt"]));
}

#[test]
fn a_mode_change_made_while_the_abort_runs_is_not_written_over() {
    use std::os::unix::fs::PermissionsExt;
    for op in OPS {
        let s = stopped(op);
        let mut child = s
            .client
            .cmd(&s.wc)
            .args([op, "--abort"])
            .env("LEEP_DEBUG_WAIT_BEFORE_WRITE", "f.txt")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn_locked()
            .unwrap();
        let mut err = std::io::BufReader::new(child.stderr.take().unwrap());
        let mut line = String::new();
        while err.read_line(&mut line).unwrap() > 0 {
            if line.contains("leep: waiting before writing f.txt") {
                break;
            }
            line.clear();
        }
        assert!(line.contains("waiting"), "{op}: never waited");
        let f = s.wc.join("f.txt");
        fs::set_permissions(&f, fs::Permissions::from_mode(0o755)).unwrap();
        {
            use std::io::Write;
            let mut stdin = child.stdin.take().unwrap();
            stdin.write_all(b"\n").unwrap();
        }
        let mut rest = String::new();
        std::io::Read::read_to_string(&mut err, &mut rest).unwrap();
        let out = child.wait().unwrap();
        assert_eq!(out.code(), Some(1), "{op}: {rest}");
        assert!(
            rest.contains("f.txt changed since it was looked at; it was not written over"),
            "{op}: {rest}"
        );
        let mode = fs::metadata(&f).unwrap().permissions().mode();
        assert_ne!(mode & 0o111, 0, "{op}: the mode change is kept");
        // Run again: it is no longer what the operation wrote, so it is kept.
        let out = s.client.run(&s.wc, &[op, "--abort"]);
        let all = format!("{}{}", stdout(&out), stderr(&out));
        assert_eq!(out.status.code(), Some(0), "{op}: {all}");
        assert!(all.contains("edited since: f.txt"), "{op}: {all}");
        let mode = fs::metadata(&f).unwrap().permissions().mode();
        assert_ne!(mode & 0o111, 0, "{op}: {all}");
    }
}
