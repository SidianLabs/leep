//! A signature covers a changeset id, so leep signs only an id it computed
//! itself, or one whose content it fetched, hashed and compared with what
//! it asked for: not the server's answer, and not an id a record names.

mod common;

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use common::Mock;
use leep_core::FileKind;
use serde_json::{json, Value};

struct Wc {
    mock: Mock,
    cache: tempfile::TempDir,
    top: tempfile::TempDir,
    main: leep_core::ChangesetId,
}

impl Wc {
    fn new() -> Wc {
        let mock = Mock::start();
        let main = mock.seed(None, &[("a.txt", "a\n", FileKind::Regular)], &[]);
        mock.seed_on(
            "side",
            Some(main),
            &[("b.txt", "b\n", FileKind::Regular)],
            &[],
        );
        let w = Wc {
            mock,
            cache: tempfile::tempdir().unwrap(),
            top: tempfile::tempdir().unwrap(),
            main,
        };
        fs::create_dir(w.dir()).unwrap();
        ok(w.run(&["--server", &w.mock.url.clone(), "init", "."]));
        ok(w.run(&["keygen", "--out", w.key().to_str().unwrap(), "--name", "t"]));
        w
    }

    fn dir(&self) -> PathBuf {
        self.top.path().join("wc")
    }

    fn key(&self) -> PathBuf {
        self.top.path().join("t.key")
    }

    fn run(&self, args: &[&str]) -> Output {
        let mut c = Command::new(env!("CARGO_BIN_EXE_leep"));
        for (k, _) in std::env::vars() {
            if k.starts_with("LEEP_") {
                c.env_remove(k);
            }
        }
        c.current_dir(self.dir())
            .env("LEEP_CACHE_DIR", self.cache.path())
            .env("LEEP_AUTHOR", "tester")
            .env("NO_COLOR", "1")
            .args(args)
            .output()
            .unwrap()
    }

    fn base(&self) -> String {
        let st: Value =
            serde_json::from_slice(&fs::read(self.dir().join(".leep/state.json")).unwrap())
                .unwrap();
        st["base"].as_str().unwrap().to_string()
    }

    /// The first parent of `id`, as the mock holds it.
    fn parent_of(&self, id: &str) -> String {
        let d = self.mock.data.lock().unwrap();
        d.changesets[&id.parse().unwrap()].parents[0].to_string()
    }

    /// Land requests the mock received.
    fn lands(&self) -> usize {
        let d = self.mock.data.lock().unwrap();
        d.requests.iter().filter(|r| *r == "POST /v1/land").count()
    }

    fn signed(&self) -> usize {
        self.mock.data.lock().unwrap().signatures.len()
    }

    /// Reads of every changeset made from now on serve other content.
    fn reword_what_is_made_next(&self) {
        let mut d = self.mock.data.lock().unwrap();
        let known: HashSet<_> = d.changesets.keys().copied().collect();
        d.reword_new_reads = Some(known);
    }

    fn refused(&self, args: &[&str]) -> String {
        let out = self.run(args);
        let err = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(!out.status.success(), "{args:?} went ahead: {err}");
        assert!(err.contains("nothing was signed"), "{args:?}: {err}");
        assert_eq!(self.signed(), 0, "{args:?} signed");
        err
    }
}

fn ok(out: Output) -> String {
    assert!(
        out.status.success(),
        "exit {:?}\nstdout: {}\nstderr: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn edit(dir: &Path, name: &str, body: &str) {
    fs::write(dir.join(name), body).unwrap();
}

#[test]
fn commit_signs_only_the_id_of_what_it_sent() {
    let w = Wc::new();
    edit(&w.dir(), "a.txt", "a2\n");
    w.mock.data.lock().unwrap().create_answer = Some(w.main);
    let key = w.key();
    w.refused(&["commit", "-m", "x", "--sign", key.to_str().unwrap()]);
    // An honest answer is signed.
    w.mock.data.lock().unwrap().create_answer = None;
    ok(w.run(&["commit", "-m", "x", "--sign", key.to_str().unwrap()]));
    assert_eq!(w.signed(), 1);
}

#[test]
fn amend_signs_only_the_id_of_what_it_sent() {
    let w = Wc::new();
    edit(&w.dir(), "a.txt", "a2\n");
    ok(w.run(&["commit", "-m", "x"]));
    w.mock.data.lock().unwrap().create_answer = Some(w.main);
    let key = w.key();
    w.refused(&["amend", "-m", "y", "--sign", key.to_str().unwrap()]);
}

#[test]
fn merge_signs_only_what_it_fetched_and_hashed() {
    let w = Wc::new();
    // A commit of its own, so the merge makes a changeset.
    edit(&w.dir(), "c.txt", "c\n");
    ok(w.run(&["commit", "-m", "c"]));
    w.reword_what_is_made_next();
    let key = w.key();
    w.refused(&["merge", "side", "--sign", key.to_str().unwrap()]);
}

#[test]
fn cherry_pick_signs_only_what_it_fetched_and_hashed() {
    let w = Wc::new();
    let side = w.mock.data.lock().unwrap().refs["side"].to_string();
    edit(&w.dir(), "c.txt", "c\n");
    ok(w.run(&["commit", "-m", "c"]));
    w.reword_what_is_made_next();
    let key = w.key();
    w.refused(&["cherry-pick", &side, "--sign", key.to_str().unwrap()]);
}

/// A revert's inverse is made by leep, so it must have the id leep computed.
#[test]
fn revert_signs_only_from_the_inverse_it_sent() {
    let w = Wc::new();
    edit(&w.dir(), "c.txt", "c\n");
    ok(w.run(&["commit", "-m", "c"]));
    let rebases = w.mock.data.lock().unwrap().rebases.len();
    w.mock.data.lock().unwrap().create_answer = Some(w.main);
    let key = w.key();
    let main = w.main.to_string();
    let err = w.refused(&["revert", &main, "--sign", key.to_str().unwrap()]);
    // Refused for the inverse itself, before the server copies anything.
    assert!(err.contains("for the changeset leep sent"), "{err}");
    assert_eq!(w.mock.data.lock().unwrap().rebases.len(), rebases);
}

/// How a dishonest server changes a copy before storing it.
type Tamper = fn(&mut leep_core::Changeset);

/// The copy a cherry-pick or revert gets must keep the author, time and
/// message of what it copies, name it, and change no other path.
#[test]
fn a_copy_must_keep_what_it_copies() {
    let tampers: [(&str, Tamper); 6] = [
        ("author", |c| c.author.push_str(" (someone else)")),
        ("time", |c| c.timestamp += 1),
        ("name", |c| {
            c.extra.remove(leep_core::changeset::EXTRA_REBASED_FROM);
        }),
        ("added key", |c| {
            c.extra.insert("x.added".into(), "y".into());
        }),
        ("agent value", |c| {
            c.extra.insert("agent.model".into(), "another model".into());
        }),
        ("path", |c| {
            c.changes.insert(
                leep_core::RepoPath::new("a.txt").unwrap(),
                leep_core::FileChange::Delete,
            );
        }),
    ];
    for (what, tamper) in tampers {
        for revert in [false, true] {
            let w = Wc::new();
            let side = w.mock.data.lock().unwrap().refs["side"].to_string();
            edit(&w.dir(), "c.txt", "c\n");
            ok(w.run(&["commit", "-m", "c"]));
            if revert {
                // c, below this commit, is reverted by a copy.
                edit(&w.dir(), "d.txt", "d\n");
                ok(w.run(&["commit", "-m", "d"]));
            }
            w.mock.data.lock().unwrap().copy_tamper = Some(tamper);
            let key = w.key();
            let key = key.to_str().unwrap();
            let (verb, rev) = if revert {
                let base = w.base();
                ("revert", w.parent_of(&base))
            } else {
                ("cherry-pick", side)
            };
            let out = w.run(&[verb, &rev, "--sign", key]);
            let err = String::from_utf8_lossy(&out.stderr).into_owned();
            assert!(!out.status.success(), "{what} {verb} went ahead: {err}");
            assert!(err.contains("nothing was signed"), "{what} {verb}: {err}");
            assert_eq!(w.signed(), 0, "{what} {verb}");
        }
    }
}

/// The merge the server made must keep the time and the metadata leep sent.
#[test]
fn a_merge_must_keep_the_time_and_metadata_sent() {
    let tampers: [(&str, Tamper); 3] = [
        ("time", |c| c.timestamp += 1),
        ("added key", |c| {
            c.extra.insert("x.added".into(), "y".into());
        }),
        ("agent value", |c| {
            c.extra.insert("agent.model".into(), "another model".into());
        }),
    ];
    for (what, tamper) in tampers {
        let w = Wc::new();
        edit(&w.dir(), "c.txt", "c\n");
        ok(w.run(&["commit", "-m", "c"]));
        w.mock.data.lock().unwrap().merge_tamper = Some(tamper);
        let key = w.key();
        let out = w.run(&[
            "merge",
            "side",
            "--agent-model",
            "a model",
            "--sign",
            key.to_str().unwrap(),
        ]);
        let err = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(!out.status.success(), "{what} went ahead: {err}");
        assert!(err.contains("nothing was signed"), "{what}: {err}");
        assert_eq!(w.signed(), 0, "{what}");
    }
    // Untouched, it is signed.
    let w = Wc::new();
    edit(&w.dir(), "c.txt", "c\n");
    ok(w.run(&["commit", "-m", "c"]));
    let key = w.key();
    ok(w.run(&[
        "merge",
        "side",
        "--agent-model",
        "a model",
        "--sign",
        key.to_str().unwrap(),
    ]));
    assert_eq!(w.signed(), 1);
}

/// Honest picks and reverts are signed, a fast-forward pick too.
#[test]
fn honest_picks_and_reverts_are_signed() {
    let w = Wc::new();
    let side = w.mock.data.lock().unwrap().refs["side"].to_string();
    let key = w.key();
    let key = key.to_str().unwrap();
    // side sits on the base: the pick is side itself.
    ok(w.run(&["cherry-pick", &side, "--sign", key]));
    assert_eq!(w.signed(), 1);
    edit(&w.dir(), "c.txt", "c\n");
    ok(w.run(&["commit", "-m", "c"]));
    ok(w.run(&["revert", &side, "--sign", key]));
    assert_eq!(w.signed(), 2);
}

/// A squash whose land got no answer is sent again with --sign only with
/// the author and message of the first try: else nothing is signed or
/// landed, and the record stays for the run that gives them.
#[test]
fn a_squash_sent_again_is_signed_only_with_its_own_author_and_message() {
    let w = Wc::new();
    ok(w.run(&["switch", "-c", "feature"]));
    edit(&w.dir(), "a.txt", "feature\n");
    ok(w.run(&["commit", "-m", "f"]));
    ok(w.run(&["land", "--ref", "feature", "--create"]));
    let key = w.key();
    let key = key.to_str().unwrap();
    {
        let mut d = w.mock.data.lock().unwrap();
        d.land_ids = true;
        d.lose_land_answers = 4;
    }
    let squash = |extra: &[&str]| {
        let mut args = vec!["land", "--squash", "--ref", "main", "--sign", key];
        args.extend_from_slice(extra);
        w.run(&args)
    };
    let out = squash(&["-m", "first"]);
    assert_eq!(
        out.status.code(),
        Some(3),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let signed = w.signed();
    let pending = |w: &Wc| {
        let st: Value =
            serde_json::from_slice(&fs::read(w.dir().join(".leep/state.json")).unwrap()).unwrap();
        st["pending_squash"].clone()
    };
    let recorded = pending(&w);
    assert!(!recorded.is_null());
    for (extra, what) in [
        (&["-m", "second"][..], "message"),
        (
            &["-m", "first", "--author", "someone else <s@example.com>"],
            "author",
        ),
    ] {
        let lands = w.lands();
        let out = squash(extra);
        let err = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(!out.status.success(), "{what}: {err}");
        assert!(err.contains("was not signed or landed"), "{what}: {err}");
        assert!(err.contains(&format!("its {what}")), "{what}: {err}");
        assert_eq!(w.signed(), signed, "{what}");
        assert_eq!(w.lands(), lands, "{what}");
        assert_eq!(pending(&w), recorded, "{what}");
    }
    let out = squash(&["-m", "first"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A squash whose earlier land got no answer is sent again, by the id
/// recorded in state.json. That id is signed only if it holds the
/// branch's changes on the recorded parent.
#[test]
fn a_squash_recorded_in_the_folder_is_checked_before_it_is_signed() {
    let w = Wc::new();
    ok(w.run(&["switch", "-c", "feature"]));
    edit(&w.dir(), "a.txt", "feature\n");
    ok(w.run(&["commit", "-m", "f"]));
    ok(w.run(&["land", "--ref", "feature", "--create"]));
    let st_path = w.dir().join(".leep/state.json");
    let mut st: Value = serde_json::from_slice(&fs::read(&st_path).unwrap()).unwrap();
    let tip = st["base"].clone();
    // The record names main itself, a changeset that is not the squash.
    st["pending_squash"] = json!({
        "changeset": w.main, "tip": tip, "onto": w.main, "target_ref": "main",
    });
    st["pending_land"] = json!({
        "changeset": w.main, "target_ref": "main",
        "land_id": "00112233445566778899aabbccddeeff",
    });
    fs::write(&st_path, serde_json::to_vec(&st).unwrap()).unwrap();
    let key = w.key();
    w.refused(&[
        "land",
        "--squash",
        "--ref",
        "main",
        "-m",
        "s",
        "--sign",
        key.to_str().unwrap(),
    ]);
}
