//! A command run again after a run cut off once its work was done says
//! that the work is done (exit 6) instead of doing it twice or refusing
//! with advice that would undo it: `leep undo`, `leep tag NAME`, `leep
//! tag -d NAME` and `leep resolve PATH`.

mod common;

use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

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
    fn new(mock: Mock) -> Wc {
        let wc = Wc {
            mock,
            cache: tempfile::tempdir().unwrap(),
            dir: tempfile::tempdir().unwrap(),
        };
        let url = wc.mock.url.clone();
        wc.ok(&["--server", &url, "init", "."]);
        wc
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_leep"));
        for (k, _) in std::env::vars() {
            if k.starts_with("LEEP_") {
                c.env_remove(k);
            }
        }
        c.current_dir(self.dir.path())
            .env("LEEP_CACHE_DIR", self.cache.path())
            .env("LEEP_AUTHOR", "tester")
            .env("NO_COLOR", "1")
            .args(args);
        c
    }

    fn run(&self, args: &[&str]) -> Output {
        self.cmd(args).output().unwrap()
    }

    #[track_caller]
    fn ok(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(out.status.success(), "{args:?}: {}", text(&out.stderr));
        text(&out.stdout)
    }

    /// Run `args` expecting `code`; stderr.
    #[track_caller]
    fn exits(&self, code: i32, args: &[&str]) -> String {
        let out = self.run(args);
        let err = text(&out.stderr);
        assert_eq!(
            out.status.code(),
            Some(code),
            "{args:?}\nstdout: {}\nstderr: {err}",
            text(&out.stdout)
        );
        err
    }

    fn ref_at(&self, name: &str) -> Option<ChangesetId> {
        self.mock.data.lock().unwrap().refs.get(name).copied()
    }

    fn undo_record(&self) -> std::path::PathBuf {
        self.dir.path().join(".leep").join("undo.json")
    }

    /// Start `args`, wait until `name` is at `at` on the server, and kill
    /// the client there: cut off after its write went through, before it
    /// said anything. The mock holds each swap's answer meanwhile.
    fn kill_once_moved(&self, args: &[&str], name: &str, at: Option<ChangesetId>) {
        self.mock.data.lock().unwrap().cas_answer_hold = Some(Duration::from_secs(30));
        let mut child = self
            .cmd(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        while self.ref_at(name) != at {
            assert!(Instant::now() < deadline, "{name} never moved");
            assert!(child.try_wait().unwrap().is_none(), "the client ended");
            std::thread::sleep(Duration::from_millis(10));
        }
        child.kill().unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(text(&out.stdout).is_empty(), "{}", text(&out.stdout));
        self.mock.data.lock().unwrap().cas_answer_hold = None;
    }
}

/// `main` with two seeded changesets: the ref log's entries 1 and 2.
fn two_on_main(principal: Option<&str>) -> (Wc, ChangesetId, ChangesetId) {
    let mock = Mock::start();
    {
        let mut d = mock.data.lock().unwrap();
        match principal {
            Some(p) => d.principal = Some(p.into()),
            None => d.no_tokens = true,
        }
    }
    let first = land(&mock, None, "1\n");
    let second = land(&mock, Some(first), "2\n");
    (Wc::new(mock), first, second)
}

/// A changeset moved onto `main` through its ref log, as a land does.
fn land(mock: &Mock, parent: Option<ChangesetId>, body: &str) -> ChangesetId {
    let id = mock.seed_on("scratch", parent, &[("a.txt", body, R)], &[]);
    mock.data
        .lock()
        .unwrap()
        .set_ref("main", Some(id), "land", None);
    id
}

/// Undo run twice on purpose goes on putting the first one back: the
/// second is a redo, and no record is left behind.
#[test]
fn undo_run_twice_on_purpose_redoes() {
    let (wc, first, second) = two_on_main(None);
    let out = wc.ok(&["undo"]);
    let lines: Vec<&str> = out.lines().collect();
    assert!(lines[0].starts_with("Took back entry 2: land by"), "{out}");
    assert!(lines[1].starts_with("Moved main back: "), "{out}");
    assert!(out.contains("; 1 changeset leaves main"), "{out}");
    assert!(out.contains("To redo: leep undo main --to 3"), "{out}");
    assert_eq!(wc.ref_at("main"), Some(first));
    assert!(!wc.undo_record().exists());
    let out = wc.ok(&["undo"]);
    assert!(out.contains("Took back entry 3: undo by"), "{out}");
    assert!(out.contains("Moved main forward: "), "{out}");
    assert_eq!(wc.ref_at("main"), Some(second));
    assert!(!wc.undo_record().exists());
}

/// Cut off after its write went through, undo run again says the entry is
/// already taken back and does nothing (exit 6), with the redo line; on a
/// server without tokens it says it cannot tell for certain whose undo
/// that was. Only then does a third undo redo.
#[test]
fn undo_cut_off_after_its_write_says_so_when_run_again() {
    let (wc, first, second) = two_on_main(None);
    wc.kill_once_moved(&["undo"], "main", Some(first));
    assert!(wc.undo_record().exists(), "no record kept");
    let err = wc.exits(6, &["undo"]);
    assert!(
        err.contains("entry 2 of main is already taken back (entry 3); nothing was done"),
        "{err}"
    );
    assert!(
        err.contains("To take back that undo (a redo): `leep undo main --to 3`"),
        "{err}"
    );
    assert!(
        err.contains("another client's undo of the same entry"),
        "{err}"
    );
    assert_eq!(wc.ref_at("main"), Some(first));
    assert!(!wc.undo_record().exists());
    // Asked once more, it is an undo of the undo.
    let out = wc.ok(&["undo"]);
    assert!(out.contains("Moved main forward: "), "{out}");
    assert_eq!(wc.ref_at("main"), Some(second));
}

/// The same with tokens: the undo entry is the caller's own, so nothing
/// is said about telling it apart. `--json` gives the same answer.
#[test]
fn undo_cut_off_with_tokens_is_told_apart_and_json_says_the_same() {
    let (wc, first, _) = two_on_main(Some("bob"));
    wc.kill_once_moved(&["--json", "undo"], "main", Some(first));
    let out = wc.run(&["--json", "undo"]);
    assert_eq!(out.status.code(), Some(6), "{}", text(&out.stderr));
    let both = format!("{}{}", text(&out.stdout), text(&out.stderr));
    assert!(both.contains("nothing_to_do"), "{both}");
    assert!(
        both.contains("entry 2 of main is already taken back (entry 3)"),
        "{both}"
    );
    assert!(!both.contains("another client's undo"), "{both}");
    assert_eq!(wc.ref_at("main"), Some(first));
}

/// A fault on the run again too: its read fails, it says so (exit 3) and
/// keeps the record, so the next run still knows.
#[test]
fn undo_run_again_with_a_fault_keeps_the_record() {
    let (wc, first, _) = two_on_main(None);
    wc.kill_once_moved(&["undo"], "main", Some(first));
    wc.mock.data.lock().unwrap().fail_reflog = 1;
    wc.exits(3, &["undo"]);
    assert!(wc.undo_record().exists(), "the record went with the fault");
    assert_eq!(wc.ref_at("main"), Some(first));
    let err = wc.exits(6, &["undo"]);
    assert!(err.contains("already taken back (entry 3)"), "{err}");
}

/// Something else moved the ref after the cut-off undo: the record says
/// nothing then, and undo goes on as any undo.
#[test]
fn undo_after_another_move_goes_on_as_any_undo() {
    let (wc, first, second) = two_on_main(None);
    wc.kill_once_moved(&["undo"], "main", Some(first));
    let third = land(&wc.mock, Some(first), "3\n");
    let out = wc.ok(&["undo"]);
    assert!(out.contains("Took back entry 4: land"), "{out}");
    assert_eq!(wc.ref_at("main"), Some(first));
    assert_ne!(Some(third), Some(second));
    assert!(!wc.undo_record().exists());
}

/// Someone else's undo of the same entry is not taken for this one: the
/// cut-off undo was never carried out, another principal took the entry
/// back, and undo run again goes on as any undo, which refuses to take
/// back their move.
#[test]
fn another_principals_undo_of_the_same_entry_is_not_taken_for_ours() {
    let (wc, first, _) = two_on_main(Some("bob"));
    // Bob's undo: recorded, sent, not carried out, answer unsure.
    wc.mock.data.lock().unwrap().fail_cas_leep = 1;
    wc.exits(3, &["undo"]);
    assert!(wc.undo_record().exists());
    // Alice takes the same entry back.
    {
        let mut d = wc.mock.data.lock().unwrap();
        d.principal = Some("alice".into());
        d.set_ref("main", Some(first), "undo", Some("undo of 2".into()));
        d.principal = Some("bob".into());
    }
    let err = wc.exits(1, &["undo"]);
    assert!(err.contains("alice"), "{err}");
    assert!(!err.contains("already taken back"), "{err}");
    assert!(!wc.undo_record().exists());
    assert_eq!(wc.ref_at("main"), Some(first));
}

/// A lost answer in the same run: the log shows the undo done, so it says
/// so and goes on; the next undo is a redo.
#[test]
fn undo_whose_answer_is_lost_reads_the_log_and_says_which_way_it_went() {
    let (wc, first, second) = two_on_main(Some("bob"));
    wc.mock.data.lock().unwrap().lose_cas_answers = 1;
    let out = wc.run(&["undo"]);
    let (so, se) = (text(&out.stdout), text(&out.stderr));
    assert!(out.status.success(), "{se}");
    assert!(
        se.contains("note: the answer to this undo was lost; main's log shows it done, as entry 3"),
        "{se}"
    );
    assert!(!se.contains("most likely"), "{se}");
    assert!(so.contains("To redo: leep undo main --to 3"), "{so}");
    assert_eq!(wc.ref_at("main"), Some(first));
    assert!(!wc.undo_record().exists());
    wc.ok(&["undo"]);
    assert_eq!(wc.ref_at("main"), Some(second));
}

/// A server that does not answer `whoami` while its log names principals:
/// undo does not know who it is, so an undo entry found where its own would
/// be can be neither told for its own nor for someone else's. A lost answer
/// is said done with the can't-tell words, and a run again after a cut-off
/// one is nothing to do, with the same words.
#[test]
fn without_whoami_an_undo_found_is_not_taken_for_someone_elses() {
    let (wc, first, second) = two_on_main(Some("bob"));
    {
        let mut d = wc.mock.data.lock().unwrap();
        d.no_whoami = true;
        d.lose_cas_answers = 1;
    }
    // Every move is someone else's to a caller that cannot say who it is.
    let out = wc.run(&["undo", "--force"]);
    let se = text(&out.stderr);
    assert!(out.status.success(), "{se}");
    assert!(se.contains("main's log shows it done, as entry 3"), "{se}");
    assert!(se.contains("most likely this undo"), "{se}");
    assert!(!se.contains("not by this one"), "{se}");
    assert_eq!(wc.ref_at("main"), Some(first));
    wc.kill_once_moved(&["undo", "--force"], "main", Some(second));
    let err = wc.exits(6, &["undo", "--force"]);
    assert!(
        err.contains("entry 3 of main is already taken back (entry 4)"),
        "{err}"
    );
    assert!(
        err.contains("the server did not say who this client is"),
        "{err}"
    );
    assert_eq!(wc.ref_at("main"), Some(second));
}

/// Lost and not carried out: it says it may or may not have been done and
/// that running it again here tells; run again, it does it.
#[test]
fn undo_not_done_whose_answer_was_lost_is_done_when_run_again() {
    let (wc, first, _) = two_on_main(None);
    wc.mock.data.lock().unwrap().fail_cas_leep = 1;
    let err = wc.exits(3, &["undo"]);
    assert!(
        err.contains("the undo of entry 2 of main may or may not have been done"),
        "{err}"
    );
    assert!(
        err.contains("`leep undo main` run again here says whether it was done"),
        "{err}"
    );
    let out = wc.ok(&["undo"]);
    assert!(out.contains("Took back entry 2"), "{out}");
    assert_eq!(wc.ref_at("main"), Some(first));
}

/// Outside a working copy there is no record; a lost answer is still read
/// in the same run.
#[test]
fn undo_outside_a_working_copy_reads_a_lost_answer_in_the_same_run() {
    let (wc, first, _) = two_on_main(None);
    wc.mock.data.lock().unwrap().lose_cas_answers = 1;
    let elsewhere = tempfile::tempdir().unwrap();
    let url = wc.mock.url.clone();
    let out = wc
        .cmd(&["--server", &url, "undo", "main"])
        .current_dir(elsewhere.path())
        .output()
        .unwrap();
    let se = text(&out.stderr);
    assert!(out.status.success(), "{se}");
    assert!(se.contains("the answer to this undo was lost"), "{se}");
    assert!(se.contains("most likely this undo"), "{se}");
    assert_eq!(wc.ref_at("main"), Some(first));
    assert_eq!(std::fs::read_dir(elsewhere.path()).unwrap().count(), 0);
}

/// A tag run again where it stands already: nothing to do (exit 6), no
/// advice to delete it. At another changeset it stays refused.
#[test]
fn a_tag_run_again_where_it_stands_is_nothing_to_do() {
    let (wc, first, second) = two_on_main(None);
    wc.ok(&["tag", "v1"]);
    let err = wc.exits(6, &["tag", "v1"]);
    assert!(err.contains("tag v1 already stands at "), "{err}");
    assert!(!err.contains("tag -d"), "{err}");
    let err = wc.exits(1, &["tag", "v1", &first.to_string()]);
    assert!(err.contains("tags never move"), "{err}");
    assert_eq!(wc.ref_at("tags/v1"), Some(second));
    // Cut off once the tag was made, then run again.
    wc.kill_once_moved(&["tag", "v2"], "tags/v2", Some(second));
    let err = wc.exits(6, &["tag", "v2"]);
    assert!(err.contains("tag v2 already stands at "), "{err}");
}

/// Deleting a missing tag: exit 4 as for any name not found, saying it is
/// already deleted or never made. After a cut-off delete the same.
#[test]
fn deleting_a_missing_tag_says_already_deleted_or_never_made() {
    let (wc, _, second) = two_on_main(None);
    let err = wc.exits(4, &["tag", "-d", "v9"]);
    assert!(
        err.contains("tag v9 does not exist: already deleted, or never made"),
        "{err}"
    );
    wc.ok(&["tag", "v1"]);
    assert_eq!(wc.ref_at("tags/v1"), Some(second));
    wc.kill_once_moved(&["tag", "-d", "v1"], "tags/v1", None);
    let err = wc.exits(4, &["tag", "-d", "v1"]);
    assert!(err.contains("already deleted, or never made"), "{err}");
}

/// A merge and a cherry-pick stopped on a conflict in a.txt.
fn conflicted(pick: bool) -> (Wc, ChangesetId) {
    let mock = Mock::start();
    let base = mock.seed(None, &[("a.txt", "a\n", R), ("b.txt", "b\n", R)], &[]);
    let other = mock.seed_on("other", Some(base), &[("a.txt", "theirs\n", R)], &[]);
    mock.seed(Some(base), &[("a.txt", "ours\n", R)], &[]);
    let wc = Wc::new(mock);
    if pick {
        wc.exits(5, &["cherry-pick", &other.to_string()]);
    } else {
        wc.exits(5, &["merge", "other"]);
    }
    (wc, other)
}

/// Resolve run again on a file it already resolved in this merge or pick
/// says so and names `leep commit` (exit 6); a path never in conflict keeps
/// its refusal.
#[test]
fn resolve_run_again_says_the_file_is_already_resolved() {
    for (pick, what) in [(false, "merge"), (true, "cherry-pick")] {
        let (wc, _) = conflicted(pick);
        std::fs::write(wc.dir.path().join("a.txt"), "settled\n").unwrap();
        wc.ok(&["resolve", "a.txt"]);
        let err = wc.exits(6, &["resolve", "a.txt"]);
        assert!(
            err.contains(&format!("a.txt is already resolved in this {what}")),
            "{err}"
        );
        assert!(
            err.contains(&format!("`leep commit` finishes the {what}")),
            "{err}"
        );
        let out = wc.run(&["--json", "resolve", "a.txt"]);
        assert_eq!(out.status.code(), Some(6), "{}", text(&out.stderr));
        let err = wc.exits(1, &["resolve", "b.txt"]);
        assert!(err.contains("no conflicted file matches"), "{err}");
        // The commit that ends it drops the record with the merge.
        wc.ok(&["commit", "-m", "done"]);
        let err = wc.exits(1, &["resolve", "a.txt"]);
        assert!(err.contains("no conflicted file matches"), "{err}");
    }
}

/// What resolve settled is kept in the state, so a run again after one
/// cut off once it saved says so.
#[test]
fn resolve_keeps_what_it_settled_in_the_state() {
    let (wc, _) = conflicted(false);
    std::fs::write(wc.dir.path().join("a.txt"), "settled\n").unwrap();
    wc.ok(&["resolve", "a.txt"]);
    let state = std::fs::read_to_string(wc.dir.path().join(".leep/state.json")).unwrap();
    assert!(state.contains("\"resolved\""), "{state}");
    wc.exits(6, &["resolve", "a.txt"]);
}
