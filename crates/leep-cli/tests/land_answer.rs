//! `leep land` says what the server's answer says about the stack members
//! it left out (`moved`, `skipped`; ADR 0135), against the in-memory mock
//! server: exactly the members it lists, nothing when it lists none, and
//! what main printed before when the server sends neither field.

mod common;

use std::fs;
use std::time::{Duration, Instant};

use common::Mock;
use leep_cli::cache::Cache;
use leep_cli::client::new_land_id;
use leep_cli::commands::commit::{self, CommitArgs};
use leep_cli::commands::init::{self, InitArgs};
use leep_cli::commands::land::{self, LandArgs};
use leep_cli::commands::Ctx;
use leep_cli::error::CliError;
use leep_cli::fmt::short;
use leep_cli::state::PendingLand;
use leep_core::stdout::capture;
use leep_core::{ChangesetId, FileKind};
use serde_json::{json, Value};

struct Wc {
    mock: Mock,
    _dirs: (tempfile::TempDir, tempfile::TempDir),
    ctx: Ctx,
    /// The working copy's commits, oldest first.
    stack: Vec<ChangesetId>,
    /// `main` as another client moved it meanwhile.
    main: ChangesetId,
}

/// `n` local commits on `main`, and `main` moved by another client, so the
/// land is a server rebase.
fn wc(n: usize) -> Wc {
    let mock = Mock::start();
    let base = mock.seed(None, &[("a.txt", "a\n", FileKind::Regular)], &[]);
    let dirs = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let args = InitArgs {
        profile: None,
        target_ref: "main".into(),
        prefixes: vec![],
        dir: Some(dirs.0.path().to_path_buf()),
    };
    let mut ctx = init::run(
        &args,
        &mock.url,
        None,
        false,
        Cache::new(dirs.1.path()),
        false,
    )
    .map(|(c, _)| c)
    .unwrap();
    let mut stack = Vec::new();
    for i in 0..n {
        fs::write(ctx.wc.abs(&format!("f{i}.txt")), format!("{i}\n")).unwrap();
        let args = CommitArgs {
            message: vec![format!("c{i}")],
            author: Some("tester".into()),
            ..Default::default()
        };
        commit::run(&mut ctx, &args).unwrap();
        stack.push(ctx.wc.state.base.unwrap());
    }
    let main = mock.seed(Some(base), &[("o.txt", "o\n", FileKind::Regular)], &[]);
    Wc {
        mock,
        _dirs: dirs,
        ctx,
        stack,
        main,
    }
}

impl Wc {
    fn answer_with(&self, extra: Value) {
        self.mock.data.lock().unwrap().land_extra = Some(extra);
    }

    /// `leep land`, what it printed, and the head it landed at.
    fn land(&mut self, json: bool) -> String {
        self.ctx.json = json;
        let args = LandArgs {
            target_ref: None,
            create: false,
            check: false,
        };
        let (code, out) = capture::output(|| land::run(&mut self.ctx, &args));
        assert_eq!(code.unwrap(), 0, "{out}");
        out
    }

    fn land_json(&mut self) -> Value {
        serde_json::from_str(&self.land(true)).unwrap()
    }
}

fn skip(c: ChangesetId, reason: &str, evidence: ChangesetId) -> Value {
    json!({"changeset": c, "reason": reason, "evidence": evidence})
}

fn assert_absent(text: &str, what: &[&str]) {
    for w in what {
        assert!(!text.contains(w), "{w:?} in {text}");
    }
}

/// A stack longer than the 64 changesets the client follows back: the
/// newest 64 left out, the rest landed. Each named, and the land landed.
#[test]
fn the_newest_64_of_a_longer_stack_left_out_are_each_named() {
    let mut w = wc(70);
    let left: Vec<Value> = w.stack[6..]
        .iter()
        .map(|c| skip(*c, "original_in_history", w.main))
        .collect();
    w.answer_with(json!({"moved": true, "skipped": left}));
    let text = w.land(false);
    assert!(text.contains("Landed "), "{text}");
    assert_eq!(text.matches("Skipped ").count(), 64, "{text}");
    for c in &w.stack[6..] {
        assert!(text.contains(&format!("Skipped {}: main's history", short(*c))));
    }
    assert!(
        text.contains("main's history has no revert of it"),
        "{text}"
    );
    assert_absent(&text, &["Nothing new landed"]);
}

/// The revert lookup after the land fails: the line says it could not
/// look, and claims nothing about a later revert.
#[test]
fn a_failed_revert_lookup_says_it_could_not_look() {
    let mut w = wc(2);
    let top = w.stack[1];
    w.answer_with(json!({
        "moved": true,
        "skipped": [skip(top, "original_in_history", w.main)],
    }));
    w.mock.data.lock().unwrap().log_status = Some(500);
    let text = w.land(false);
    assert!(text.contains("Landed "), "{text}");
    assert!(
        text.contains(&format!(
            "Skipped {}: main's history already has its original {}; whether main reverted it \
             since could not be looked up",
            short(top),
            short(w.main)
        )),
        "{text}"
    );
    assert_absent(&text, &["if that is reverted later", "Nothing new landed"]);
}

/// A server that stops answering after the land holds up its report for
/// a bounded time only: the land is reported, the lookup it could not make
/// is said, and `--json` is still one document with the same fields.
#[test]
fn a_stuck_lookup_after_the_land_does_not_hold_it_up() {
    for json in [false, true] {
        let mut w = wc(2);
        let top = w.stack[1];
        w.answer_with(json!({
            "moved": true,
            "skipped": [skip(top, "original_in_history", w.main)],
        }));
        w.mock.data.lock().unwrap().log_delay = Some(Duration::from_secs(60));
        let started = Instant::now();
        let text = w.land(json);
        let took = started.elapsed();
        // The move reads the log too, for its own 10 s; unbounded, the
        // lookup alone would take 60 s.
        assert!(took < Duration::from_secs(40), "{took:?}");
        if json {
            let v: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(v["status"], "landed", "{v}");
            assert_eq!(v["skipped"][0]["changeset"], json!(top), "{v}");
            assert!(v.get("skipped_reverted_by").is_none(), "{v}");
        } else {
            assert!(text.contains("Landed "), "{text}");
            assert!(
                text.contains("whether main reverted it since could not be looked up"),
                "{text}"
            );
        }
    }
}

/// How the mock fails the ref reads around a land.
#[derive(Clone, Copy, Debug)]
enum RefFault {
    Status(u16),
    Cut,
}

impl Wc {
    fn fail_ref_reads(&self, fault: RefFault) {
        let mut d = self.mock.data.lock().unwrap();
        d.feature_headers = true;
        d.land_ids = true;
        match fault {
            RefFault::Status(s) => d.ref_reads_fail = Some(s),
            RefFault::Cut => d.ref_reads_cut = true,
        }
    }

    fn land_err(&mut self, target: &str, create: bool) -> CliError {
        let args = LandArgs {
            target_ref: Some(target.into()),
            create,
            check: false,
        };
        let (r, _) = capture::output(|| land::run(&mut self.ctx, &args));
        r.unwrap_err()
    }

    fn lands_sent(&self) -> usize {
        let d = self.mock.data.lock().unwrap();
        d.requests.iter().filter(|r| *r == "POST /v1/land").count()
    }
}

const MAY_HAVE: [&str; 3] = [
    "may have been carried out",
    "may or may not have been carried out",
    "land id is kept",
];

/// The ref read before a land with `--create` is not the land: whatever
/// its error, nothing of this run was carried out, so the error is said as
/// it is and no land id is kept.
#[test]
fn a_failed_read_before_a_create_is_not_a_lost_land() {
    for fault in [RefFault::Status(503), RefFault::Status(500), RefFault::Cut] {
        let mut w = wc(1);
        w.fail_ref_reads(fault);
        let e = w.land_err("topic", true);
        assert_eq!(w.lands_sent(), 0, "{fault:?}");
        let said = format!("{e} {}", e.hint().unwrap_or_default());
        assert_absent(&said, &MAY_HAVE);
        assert!(w.ctx.wc.state.pending_land.is_none(), "{fault:?}: {said}");
    }
}

/// The same for the refs read after a land refused for a missing `main`:
/// the land was refused, so nothing was done.
#[test]
fn a_failed_read_after_a_missing_ref_is_not_a_lost_land() {
    for fault in [RefFault::Status(503), RefFault::Cut] {
        let mut w = wc(1);
        w.mock.data.lock().unwrap().refs.remove("main");
        w.fail_ref_reads(fault);
        let e = w.land_err("main", false);
        assert_eq!(w.lands_sent(), 1, "{fault:?}");
        let said = format!("{e} {}", e.hint().unwrap_or_default());
        assert_absent(&said, &MAY_HAVE);
        assert!(w.ctx.wc.state.pending_land.is_none(), "{fault:?}: {said}");
    }
}

/// An id an earlier run left stays through such a read's error, and the
/// hint says so: only the server can say what came of that run's land.
#[test]
fn a_failed_read_keeps_an_id_an_earlier_run_left() {
    for fault in [RefFault::Status(503), RefFault::Cut] {
        let mut w = wc(1);
        let pending = PendingLand {
            changeset: *w.stack.last().unwrap(),
            target_ref: "topic".into(),
            land_id: new_land_id(),
        };
        w.ctx.wc.state.pending_land = Some(pending.clone());
        w.ctx.wc.save_state().unwrap();
        w.fail_ref_reads(fault);
        let e = w.land_err("topic", true);
        assert_eq!(w.lands_sent(), 0, "{fault:?}");
        let hint = e.hint().unwrap_or_default().to_string();
        assert!(hint.contains("land id is kept"), "{fault:?}: {hint}");
        assert_eq!(w.ctx.wc.state.pending_land, Some(pending), "{fault:?}");
    }
}

/// A land again of a stack whose copy is on the ref: nothing moved, and
/// the line says the stack landed before, not that the list is complete.
#[test]
fn a_retry_with_nothing_to_do_says_nothing_new_landed() {
    let mut w = wc(3);
    let top = w.stack[2];
    w.answer_with(json!({
        "moved": false,
        "skipped": [skip(top, "already_landed", w.main)],
    }));
    let text = w.land(false);
    assert!(
        text.contains(&format!(
            "Skipped {}: this stack landed on main before, as {}",
            short(top),
            short(w.main)
        )),
        "{text}"
    );
    assert!(
        text.contains("Nothing new landed: main did not move"),
        "{text}"
    );
    assert_absent(&text, &["Landed ", "already had every commit"]);
}

/// The answer names the stack's earlier copy, which the ref has since
/// passed: the land does not claim the ref stays there, and says that the
/// working copy followed the answer to that copy, as it did before.
#[test]
fn an_earlier_copy_the_ref_has_passed_is_not_called_its_head() {
    let mut w = wc(2);
    let top = w.stack[1];
    let copy = w
        .mock
        .seed(Some(w.main), &[("f1.txt", "1\n", FileKind::Regular)], &[]);
    let head = w
        .mock
        .seed(Some(copy), &[("p.txt", "p\n", FileKind::Regular)], &[]);
    w.mock.data.lock().unwrap().land_fixed = Some(json!({
        "status": "landed",
        "landed": copy,
        "rebased": true,
        "attempts": 1,
        "moved": false,
        "skipped": [skip(top, "already_landed", copy)],
    }));
    let text = w.land(false);
    assert!(
        text.contains(&format!(
            "Skipped {}: this stack landed on main before, as {}",
            short(top),
            short(copy)
        )),
        "{text}"
    );
    assert!(
        text.contains("Nothing new landed: main did not move\n"),
        "{text}"
    );
    assert!(
        text.contains(&format!(
            "This working copy is now on {}, which main already had; `leep sync` brings it to \
             main's head",
            short(copy)
        )),
        "{text}"
    );
    assert_absent(&text, &["Landed ", "stays at", &short(head)]);
    assert_eq!(w.ctx.wc.state.base, Some(copy));
    assert_eq!(w.mock.data.lock().unwrap().refs["main"], head);
}

/// `skipped` absent while the ref moved (the server could not name every
/// member): no member named, nothing said about a list.
#[test]
fn an_absent_list_names_no_member() {
    let mut w = wc(2);
    w.answer_with(json!({"moved": true}));
    let text = w.land(false);
    assert!(text.contains("Landed "), "{text}");
    assert_absent(&text, &["Skipped ", "Nothing new landed"]);
    let mut w = wc(2);
    w.answer_with(json!({"moved": true}));
    let v = w.land_json();
    assert_eq!(v["moved"], true, "{v}");
    assert!(v.get("skipped").is_none(), "{v}");
}

/// A reason this client does not know: a neutral line, and `--json`
/// passes the server's list on as it came.
#[test]
fn an_unknown_reason_gets_a_neutral_line() {
    let mut w = wc(2);
    let top = w.stack[1];
    let list = json!([skip(top, "a_reason_added_later", w.main)]);
    w.answer_with(json!({"moved": true, "skipped": list}));
    let text = w.land(false);
    assert!(
        text.contains(&format!(
            "Skipped {}: the server left it out, for a reason this leep does not know (it names \
             {})",
            short(top),
            short(w.main)
        )),
        "{text}"
    );
    assert_absent(&text, &["already has", "revert"]);
    let mut w = wc(2);
    let top = w.stack[1];
    let list = json!([skip(top, "a_reason_added_later", w.main)]);
    w.answer_with(json!({"moved": true, "skipped": list.clone()}));
    let v = w.land_json();
    assert_eq!(v["skipped"], list, "{v}");
    assert!(v.get("skipped_reverted_by").is_none(), "{v}");
}

/// An older server sends neither field: the land prints what it did
/// before, and `--json` has neither.
#[test]
fn an_older_server_without_the_fields_prints_as_before() {
    let mut w = wc(2);
    let text = w.land(false);
    assert!(text.contains("Landed "), "{text}");
    assert_absent(&text, &["Skipped ", "Nothing new landed"]);
    let mut w = wc(2);
    let v = w.land_json();
    assert_eq!(v["status"], "landed", "{v}");
    assert!(v.get("moved").is_none(), "{v}");
    assert!(v.get("skipped").is_none(), "{v}");
}

/// `--json` keeps the server's fields as they came, and puts a revert it
/// found in a field of its own.
#[test]
fn json_keeps_the_servers_fields_and_names_a_revert_apart() {
    let mut w = wc(1);
    let top = w.stack[0];
    // `r`, on main, reverts `w.main`.
    let r = w
        .mock
        .seed(Some(w.main), &[("o.txt", "", FileKind::Regular)], &[]);
    w.mock
        .data
        .lock()
        .unwrap()
        .changesets
        .get_mut(&r)
        .unwrap()
        .extra
        .insert(
            leep_core::changeset::EXTRA_REVERT_OF.to_string(),
            w.main.to_string(),
        );
    let list = json!([skip(top, "original_in_history", w.main)]);
    w.answer_with(json!({"moved": true, "skipped": list.clone()}));
    let v = w.land_json();
    assert_eq!(v["moved"], true, "{v}");
    assert_eq!(v["skipped"], list, "{v}");
    assert_eq!(
        v["skipped_reverted_by"],
        json!([{"changeset": top, "reverted_by": r}]),
        "{v}"
    );
}
