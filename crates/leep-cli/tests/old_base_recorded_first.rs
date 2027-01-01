//! A move that leaves a local commit behind (`leep switch`, `leep checkout
//! ID`, `leep sync --no-rebase --discard`) records that commit before it
//! saves the new base: ended just after the move's last save, before the
//! command saved anything else, the copy still names the commit in `leep
//! branch --left`, and the next move says it was left behind.

#![cfg(all(unix, debug_assertions))]

mod common;

use std::os::unix::process::ExitStatusExt;
use std::process::{Command, Output};

use common::Mock;
use leep_core::{ChangesetId, FileKind};

const R: FileKind = FileKind::Regular;

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

struct Wc {
    mock: Mock,
    cache: tempfile::TempDir,
    dir: tempfile::TempDir,
}

impl Wc {
    /// `main` and `feature` on the server; the copy on `main` with one
    /// local commit no ref reaches.
    fn new() -> (Wc, ChangesetId, ChangesetId) {
        Wc::with(&[("a.txt", "a\n", R)], &[("b.txt", "b\n", R)])
    }

    /// As [`Wc::new`], with `base` on `main` and `feature` adding `feat`.
    fn with(
        base: &[(&str, &str, FileKind)],
        feat: &[(&str, &str, FileKind)],
    ) -> (Wc, ChangesetId, ChangesetId) {
        let mock = Mock::start();
        let base = mock.seed(None, base, &[]);
        let feat = mock.seed_on("feature", Some(base), feat, &[]);
        let wc = Wc {
            mock,
            cache: tempfile::tempdir().unwrap(),
            dir: tempfile::tempdir().unwrap(),
        };
        wc.ok(&["--server", &wc.mock.url.clone(), "init", "."]);
        std::fs::write(wc.dir.path().join("a.txt"), "local\n").unwrap();
        let local = wc.ok(&["commit", "-m", "local"]).trim().parse().unwrap();
        (wc, local, feat)
    }

    fn cmd(&self) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_leep"));
        for (k, _) in std::env::vars() {
            if k.starts_with("LEEP_") {
                c.env_remove(k);
            }
        }
        c.current_dir(self.dir.path())
            .env("LEEP_CACHE_DIR", self.cache.path())
            .env("LEEP_AUTHOR", "tester")
            .env("NO_COLOR", "1");
        c
    }

    fn run(&self, args: &[&str]) -> Output {
        self.cmd().args(args).output().unwrap()
    }

    fn ok(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(
            out.status.success(),
            "{args:?}: exit {:?}\n{}",
            out.status.code(),
            text(&out.stderr)
        );
        text(&out.stdout)
    }

    /// `leep switch feature`, calling `then` when it is about to write
    /// `at`, and letting it go on after.
    fn run_stopping_at(&self, at: &str, then: impl FnOnce()) -> Output {
        use std::io::{BufRead, BufReader, Write};
        use std::process::Stdio;
        let mut child = self
            .cmd()
            .env("LEEP_DEBUG_WAIT_BEFORE_WRITE", at)
            .args(["switch", "feature"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut err = BufReader::new(child.stderr.take().unwrap());
        let mut seen = String::new();
        loop {
            let mut line = String::new();
            if err.read_line(&mut line).unwrap() == 0 {
                panic!("never got to writing {at}: {seen}");
            }
            seen.push_str(&line);
            if line.contains("waiting before writing") {
                break;
            }
        }
        then();
        child.stdin.take().unwrap().write_all(b"\n").unwrap();
        let mut rest = Vec::new();
        std::io::Read::read_to_end(&mut err, &mut rest).unwrap();
        let mut out = child.wait_with_output().unwrap();
        out.stderr = [seen.into_bytes(), rest].concat();
        out
    }

    /// Run `args` and end it, as a kill would, just after the move's last
    /// save.
    fn ended_after_move(&self, args: &[&str]) {
        self.ended_at(args, "after-move")
    }

    /// Run `args` and end it at the debug point `at`, as a kill would.
    fn ended_at(&self, args: &[&str], at: &str) {
        let out = self
            .cmd()
            .env("LEEP_DEBUG_ABORT_AT", at)
            .args(args)
            .output()
            .unwrap();
        assert_eq!(
            out.status.signal(),
            Some(SIGABRT),
            "{args:?} was not ended: {:?}\n{}",
            out.status,
            text(&out.stderr)
        );
    }

    fn base(&self) -> String {
        let v: serde_json::Value = serde_json::from_str(&self.ok(&["--json", "status"])).unwrap();
        v["base"].as_str().unwrap().to_string()
    }

    fn state(&self) -> serde_json::Value {
        let p = self.dir.path().join(".leep").join("state.json");
        serde_json::from_slice(&std::fs::read(p).unwrap()).unwrap()
    }

    /// The ids in the saved list of commits left behind.
    fn write_state(&self, st: &serde_json::Value) {
        let p = self.dir.path().join(".leep").join("state.json");
        std::fs::write(p, serde_json::to_vec(st).unwrap()).unwrap();
    }

    /// `n` changesets on the server that no ref reaches, put behind the
    /// list of commits left behind as unsettled, for `main`.
    fn earlier(&self, n: usize) -> Vec<ChangesetId> {
        let main = self.mock.data.lock().unwrap().refs["main"];
        let ids: Vec<ChangesetId> = (0..n)
            .map(|i| {
                let name = format!("gone-{i}");
                let body = format!("earlier {i}\n");
                let id = self
                    .mock
                    .seed_on(&name, Some(main), &[("e.txt", body.as_str(), R)], &[]);
                self.mock.data.lock().unwrap().refs.remove(&name);
                id
            })
            .collect();
        let mut st = self.state();
        let list = st["left_behind"].as_array().cloned().unwrap_or_default();
        let mut list: Vec<serde_json::Value> = list;
        for id in &ids {
            list.push(serde_json::json!({
                "id": id.to_string(),
                "target_ref": "main",
                "timestamp": 1,
                "unsettled": true,
            }));
        }
        st["left_behind"] = serde_json::Value::Array(list);
        self.write_state(&st);
        ids
    }

    /// The saved entries as `(id, unsettled)`.
    fn entries(&self) -> Vec<(String, bool)> {
        self.state()["left_behind"]
            .as_array()
            .map(|a| {
                a.iter()
                    .map(|l| {
                        (
                            l["id"].as_str().unwrap().to_string(),
                            l["unsettled"] == true,
                        )
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Requests that named `id`.
    fn asked_about(&self, id: ChangesetId) -> usize {
        let id = id.to_string();
        let d = self.mock.data.lock().unwrap();
        d.request_times
            .iter()
            .filter(|(u, _)| u.contains(&id))
            .count()
    }

    fn recorded(&self) -> Vec<String> {
        self.state()["left_behind"]
            .as_array()
            .map(|a| {
                a.iter()
                    .map(|l| l["id"].as_str().unwrap().to_string())
                    .collect()
            })
            .unwrap_or_default()
    }
}

const SIGABRT: i32 = 6;

/// What every ended move must leave: the move made, and the commit on
/// disk in the list of commits left behind.
fn recorded_after(wc: &Wc, local: ChangesetId, moved_to: ChangesetId) {
    assert_eq!(wc.base(), moved_to.to_string(), "the move itself was made");
    assert!(
        wc.recorded().contains(&local.to_string()),
        "{:?}",
        wc.state()
    );
}

/// `leep status` names the commit.
fn status_names(wc: &Wc, local: ChangesetId) {
    let out = wc.run(&["status"]);
    let all = text(&out.stdout) + &text(&out.stderr);
    assert!(out.status.success(), "{all}");
    assert!(all.contains(&local.to_string()[..12]), "{all}");
}

/// The next move names the commit, once, and settles the record; `leep
/// branch --left` still lists it.
fn next_move_names(wc: &Wc, args: &[&str], local: ChangesetId) {
    let out = wc.run(args);
    let err = text(&out.stderr);
    assert!(out.status.success(), "{args:?}: {err}");
    assert!(
        err.contains(&format!("leep checkout {local}")) && err.contains("on no branch"),
        "{args:?}: {err}"
    );
    let st = wc.state();
    let entry = st["left_behind"]
        .as_array()
        .unwrap()
        .iter()
        .find(|l| l["id"] == local.to_string())
        .cloned()
        .unwrap_or_else(|| panic!("{st}"));
    assert_ne!(entry["unsettled"], true, "{entry}");
    // Said once: a later move names it no more.
    let again = text(&wc.run(args).stderr);
    assert!(!again.contains("on no branch"), "{again}");
    let left = wc.ok(&["branch", "--left"]);
    assert!(left.contains(&format!("leep checkout {local}")), "{left}");
}

#[test]
fn a_switch_ended_after_the_move_names_the_commit_it_left() {
    let (wc, local, feat) = Wc::new();
    wc.ended_after_move(&["switch", "feature"]);
    recorded_after(&wc, local, feat);
    status_names(&wc, local);
    next_move_names(&wc, &["switch", "feature"], local);
    assert_eq!(wc.state()["materializing"], serde_json::Value::Null);
}

#[test]
fn a_checkout_ended_after_the_move_names_the_commit_it_left() {
    let (wc, local, feat) = Wc::new();
    wc.ended_after_move(&["checkout", &feat.to_string()]);
    recorded_after(&wc, local, feat);
    next_move_names(&wc, &["checkout", &feat.to_string()], local);
}

#[test]
fn a_discarding_sync_ended_after_the_move_names_the_commit_it_left() {
    let (wc, local, _) = Wc::new();
    let main = wc.mock.data.lock().unwrap().refs["main"];
    let moved = wc
        .mock
        .seed_on("main", Some(main), &[("c.txt", "c\n", R)], &[]);
    wc.ended_after_move(&["sync", "--no-rebase", "--discard"]);
    recorded_after(&wc, local, moved);
    next_move_names(&wc, &["switch", "main"], local);
}

/// Ended after the server was asked about the commit and before the note
/// was printed: the entry is still unsettled on disk, so status and the
/// next move name it.
#[test]
fn a_move_ended_before_its_note_leaves_the_commit_to_be_named() {
    for checkout in [false, true] {
        let (wc, local, feat) = Wc::new();
        let id = feat.to_string();
        let args: &[&str] = if checkout {
            &["checkout", &id]
        } else {
            &["switch", "feature"]
        };
        wc.ended_at(args, "before-notes");
        recorded_after(&wc, local, feat);
        status_names(&wc, local);
        next_move_names(&wc, args, local);
    }
}

/// A server that stops answering after the move is asked about the move's
/// own commit alone: the earlier unsettled entries wait for the next move,
/// and the switch ends soon.
#[test]
fn a_server_that_stops_answering_is_not_asked_about_earlier_entries() {
    let (wc, local, feat) = Wc::new();
    let earlier = wc.earlier(5);
    // The server stops answering once the move writes its file.
    let started = std::time::Instant::now();
    // Refused requests never reach the request log: each earlier entry
    // has its own refusal, which counts down when it is used.
    const MANY: usize = 100_000;
    let out = wc.run_stopping_at("b.txt", || {
        let mut d = wc.mock.data.lock().unwrap();
        d.busy_on.push((format!("a={local}"), MANY, 3600));
        for id in &earlier {
            d.busy_on.push((format!("a={id}"), MANY, 3600));
        }
        for part in ["/v1/merge-base", "/v1/refs"] {
            d.busy_on.push((part.into(), MANY, 3600));
        }
    });
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert!(started.elapsed() < std::time::Duration::from_secs(20));
    assert_eq!(wc.base(), feat.to_string());
    {
        let d = wc.mock.data.lock().unwrap();
        // The move's own question was sent once, refused, and not again.
        assert_eq!(d.busy_on[0].1, MANY - 1, "{:?}", d.busy_on);
        for (id, (part, left, _)) in earlier.iter().zip(&d.busy_on[1..]) {
            assert_eq!((part.as_str(), *left), (format!("a={id}").as_str(), MANY));
        }
    }
    let mut want = vec![(local.to_string(), true)];
    want.extend(earlier.iter().map(|id| (id.to_string(), true)));
    assert_eq!(wc.entries(), want);

    // Answering again, the next move settles them all and names each.
    wc.mock.data.lock().unwrap().busy_on.clear();
    let err = text(&wc.run(&["switch", "feature"]).stderr);
    for id in earlier.iter().chain([&local]) {
        assert!(err.contains(&format!("leep checkout {id}")), "{err}");
    }
    assert!(
        wc.entries().iter().all(|(_, open)| !open),
        "{:?}",
        wc.entries()
    );
}

/// The questions about earlier entries stop at the first one the server
/// does not answer in time, and share one limit: the rest stay unsettled.
#[test]
fn earlier_questions_stop_at_the_first_without_an_answer() {
    let (wc, local, feat) = Wc::new();
    let earlier = wc.earlier(4);
    wc.mock.data.lock().unwrap().held.push((
        format!("a={}", earlier[0]),
        std::time::Duration::from_secs(30),
    ));
    let started = std::time::Instant::now();
    let out = wc.run(&["switch", "feature"]);
    let err = text(&out.stderr);
    assert!(out.status.success(), "{err}");
    assert!(started.elapsed() < std::time::Duration::from_secs(10));
    assert_eq!(wc.base(), feat.to_string());
    // The move's own commit is settled and named.
    assert!(err.contains(&format!("leep checkout {local}")), "{err}");
    assert_eq!(wc.asked_about(earlier[0]), 1);
    for id in &earlier[1..] {
        assert_eq!(wc.asked_about(*id), 0, "asked about {id}");
    }
    let mut want = vec![(local.to_string(), false)];
    want.extend(earlier.iter().map(|id| (id.to_string(), true)));
    assert_eq!(wc.entries(), want);
}

/// One the server has no changeset for is passed over, not stopped at.
#[test]
fn an_earlier_entry_the_server_does_not_have_is_passed_over() {
    let (wc, _, _) = Wc::new();
    let earlier = wc.earlier(2);
    wc.mock.data.lock().unwrap().changesets.remove(&earlier[0]);
    let err = text(&wc.run(&["switch", "feature"]).stderr);
    assert!(
        err.contains(&format!("leep checkout {}", earlier[1])),
        "{err}"
    );
    let entries = wc.entries();
    assert!(
        entries.contains(&(earlier[0].to_string(), true)),
        "{entries:?}"
    );
    assert!(
        entries.contains(&(earlier[1].to_string(), false)),
        "{entries:?}"
    );
}

/// A move whose write fails after its first state was saved keeps the
/// entry: the copy is part-way, and the run that finishes it names the
/// commit.
#[test]
fn a_move_whose_write_fails_part_way_keeps_the_entry() {
    use std::os::unix::fs::PermissionsExt;
    let (wc, local, feat) = Wc::with(
        &[("a.txt", "a\n", R), ("sub/x.txt", "x\n", R)],
        &[("sub/x.txt", "x2\n", R)],
    );
    let sub = wc.dir.path().join("sub");
    std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o555)).unwrap();
    let out = wc.run(&["switch", "feature"]);
    std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(!out.status.success(), "{}", text(&out.stderr));
    assert_eq!(
        wc.state()["materializing"],
        feat.to_string(),
        "{}",
        wc.state()
    );
    assert_eq!(wc.entries(), [(local.to_string(), true)]);
    status_names(&wc, local);
    next_move_names(&wc, &["switch", "feature"], local);
    assert_eq!(wc.base(), feat.to_string());
}

/// A move refused before it wrote anything leaves the list as it was.
#[test]
fn a_refused_move_records_nothing() {
    let (wc, _, _) = Wc::new();
    let before = wc.state()["left_behind"].clone();
    // An uncommitted edit the move would write over.
    std::fs::write(wc.dir.path().join("b.txt"), "mine\n").unwrap();
    let out = wc.run(&["switch", "feature"]);
    assert!(!out.status.success(), "{}", text(&out.stderr));
    assert_eq!(wc.state()["left_behind"], before);
}
