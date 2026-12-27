//! `leep reflog` and `leep undo` against the in-memory mock server.

mod common;

use std::fs;
use std::path::Path;

use common::Mock;
use leep_cli::cache::Cache;
use leep_cli::commands::branch::{self, BranchArgs};
use leep_cli::commands::commit::{self, CommitArgs};
use leep_cli::commands::init::{self, InitArgs};
use leep_cli::commands::land::{self, LandArgs};
use leep_cli::commands::reflog::{self, ReflogArgs, UndoArgs};
use leep_cli::commands::Ctx;
use leep_cli::fmt::short;
use leep_core::{ChangesetId, RefLogEntry};

fn init_wc(mock: &Mock, dir: &Path, cache: &Path) -> Ctx {
    let args = InitArgs {
        profile: None,
        target_ref: "main".into(),
        prefixes: vec![],
        dir: Some(dir.to_path_buf()),
    };
    init::run(&args, &mock.url, None, false, Cache::new(cache), false)
        .map(|(c, _)| c)
        .unwrap()
}

/// Commit `body` as `f.txt` and land it on the target ref.
fn land_file(ctx: &mut Ctx, body: &str) -> ChangesetId {
    fs::write(ctx.wc.abs("f.txt"), body).unwrap();
    let args = CommitArgs {
        message: vec![body.trim().into()],
        author: Some("tester".into()),
        ..Default::default()
    };
    commit::run(ctx, &args).unwrap();
    assert_eq!(
        land::run(
            ctx,
            &LandArgs {
                target_ref: None,
                create: false,
                check: false,
            }
        )
        .unwrap(),
        0
    );
    ctx.wc.state.base.unwrap()
}

fn ref_of(mock: &Mock, name: &str) -> Option<ChangesetId> {
    mock.data.lock().unwrap().refs.get(name).copied()
}

fn log(mock: &Mock) -> Vec<RefLogEntry> {
    mock.data.lock().unwrap().reflog.clone()
}

fn undo(ctx: &Ctx, name: Option<&str>, to: Option<u64>) -> leep_cli::error::Result<i32> {
    undo_as(ctx, name, to, false)
}

fn undo_as(
    ctx: &Ctx,
    name: Option<&str>,
    to: Option<u64>,
    force: bool,
) -> leep_cli::error::Result<i32> {
    let args = UndoArgs {
        refname: name.map(Into::into),
        to,
        force,
    };
    reflog::undo(&ctx.remote(), &args)
}

#[track_caller]
fn msg(e: leep_cli::error::CliError) -> String {
    assert_eq!(e.exit_code(), 1, "{e}");
    e.to_string()
}

/// The message of an error with the given exit code (ADR 0034).
#[track_caller]
fn exits(code: i32, e: leep_cli::error::CliError) -> String {
    assert_eq!(e.exit_code(), code, "{e}");
    e.to_string()
}

fn setup() -> (Mock, Ctx, tempfile::TempDir, tempfile::TempDir) {
    let mock = Mock::start();
    let (wc, cache) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let ctx = init_wc(&mock, wc.path(), cache.path());
    (mock, ctx, wc, cache)
}

#[test]
fn undo_moves_the_ref_back_and_a_second_undo_redoes() {
    let (mock, mut ctx, _wc, _cache) = setup();
    let first = land_file(&mut ctx, "1\n");
    let second = land_file(&mut ctx, "2\n");
    assert_eq!(ref_of(&mock, "main"), Some(second));

    assert_eq!(undo(&ctx, None, None).unwrap(), 0);
    assert_eq!(ref_of(&mock, "main"), Some(first));
    let entries = log(&mock);
    let e = entries.last().unwrap();
    assert_eq!(
        (e.operation.as_str(), e.old, e.new),
        ("undo", Some(second), Some(first))
    );
    assert_eq!(e.message.as_deref(), Some("undo of 2"));
    assert_eq!(
        ctx.wc.state.base,
        Some(second),
        "the working copy is untouched"
    );

    // The redo is an undo of the undo.
    assert_eq!(undo(&ctx, None, None).unwrap(), 0);
    assert_eq!(ref_of(&mock, "main"), Some(second));
    assert_eq!(log(&mock).len(), 4);

    // And back to the very start: undoing the first land deletes the ref.
    assert_eq!(undo(&ctx, None, Some(1)).unwrap(), 0);
    assert_eq!(ref_of(&mock, "main"), None);
    // Undoing that delete recreates it where it was.
    assert_eq!(undo(&ctx, None, None).unwrap(), 0);
    assert_eq!(ref_of(&mock, "main"), Some(second));
}

#[test]
fn undo_recreates_a_deleted_branch_and_deletes_a_created_one() {
    let (mock, mut ctx, _wc, _cache) = setup();
    let head = land_file(&mut ctx, "1\n");
    let create = BranchArgs {
        name: Some("feature".into()),
        rev: None,
        delete: false,
        force_delete: false,
        left: false,
        status: false,
        target: None,
    };
    branch::branch(&mut ctx, &create).unwrap();
    let delete = BranchArgs {
        name: Some("feature".into()),
        rev: None,
        delete: false,
        force_delete: true,
        left: false,
        status: false,
        target: None,
    };
    branch::branch(&mut ctx, &delete).unwrap();
    assert_eq!(ref_of(&mock, "feature"), None);

    undo(&ctx, Some("feature"), None).unwrap();
    assert_eq!(ref_of(&mock, "feature"), Some(head), "delete undone");
    undo(&ctx, Some("feature"), Some(2)).unwrap();
    assert_eq!(ref_of(&mock, "feature"), None, "create undone");
    // The ref log of `feature` has all four moves; main's is separate.
    assert_eq!(
        mock.data
            .lock()
            .unwrap()
            .reflog
            .iter()
            .filter(|e| e.name == "feature")
            .count(),
        4
    );
}

#[test]
fn undo_refuses_when_there_is_nothing_to_undo_or_the_ref_moved() {
    let (mock, mut ctx, _wc, _cache) = setup();
    // A ref that predates the log has no entries.
    let seeded = mock.seed(None, &[], &[]);
    let e = msg(undo(&ctx, Some("main"), None).unwrap_err());
    assert!(e.contains("no log entries"), "{e}");
    assert_eq!(ref_of(&mock, "main"), Some(seeded));

    let a = land_file(&mut ctx, "a\n");
    let b = land_file(&mut ctx, "b\n");
    assert_ne!(a, b);

    let e = exits(4, undo(&ctx, None, Some(99)).unwrap_err());
    assert!(e.contains("no log entry 99"), "{e}");
    let e = exits(4, undo(&ctx, Some("other"), Some(1)).unwrap_err());
    assert!(e.contains("no log entry 1"), "{e}");

    // Already there: undoing entry 2 twice with --to.
    undo(&ctx, None, Some(2)).unwrap();
    let e = msg(undo(&ctx, None, Some(2)).unwrap_err());
    assert!(e.contains("nothing to undo"), "{e}");

    // A move the log does not describe (here: behind the server's back)
    // makes the default undo stop instead of guessing.
    mock.data.lock().unwrap().refs.insert("main".into(), b);
    let before = log(&mock).len();
    let e = exits(5, undo(&ctx, None, None).unwrap_err());
    assert!(e.contains("moved while undoing"), "{e}");
    assert_eq!(ref_of(&mock, "main"), Some(b));
    assert_eq!(log(&mock).len(), before);
}

#[test]
fn a_policy_refusal_surfaces_and_changes_nothing() {
    let (mock, mut ctx, _wc, _cache) = setup();
    let first = land_file(&mut ctx, "1\n");
    land_file(&mut ctx, "2\n");
    undo(&ctx, None, None).unwrap();
    assert_eq!(ref_of(&mock, "main"), Some(first));

    // The server now protects main, and the history undo would restore
    // is unsigned.
    mock.data
        .lock()
        .unwrap()
        .require_signed
        .insert("main".into());
    let before = log(&mock).len();
    let e = msg(undo(&ctx, None, None).unwrap_err());
    assert!(e.contains("not signed by a trusted key"), "{e}");
    assert_eq!(ref_of(&mock, "main"), Some(first));
    assert_eq!(log(&mock).len(), before);
}

#[test]
fn reflog_lists_newest_first_filters_by_ref_and_pages() {
    let (mock, mut ctx, _wc, _cache) = setup();
    for i in 0..5 {
        land_file(&mut ctx, &format!("{i}\n"));
    }
    ctx.client
        .cas_ref(
            "dev",
            &leep_core::api::CasRefRequest {
                expected: None,
                new: ref_of(&mock, "main"),
                ..Default::default()
            },
        )
        .unwrap();
    let r = ctx.remote();
    let all = ctx.client.ref_log(None, None, 50).unwrap().entries;
    assert_eq!(all.len(), 6);
    assert_eq!(all[0].name, "dev");
    assert!(all.windows(2).all(|w| w[0].seq > w[1].seq));
    let main = ctx.client.ref_log(Some("main"), None, 50).unwrap().entries;
    assert_eq!(main.len(), 5);
    let page = ctx
        .client
        .ref_log(Some("main"), Some(main[1].seq), 50)
        .unwrap()
        .entries;
    assert_eq!(page, main[2..]);
    for (name, n) in [(None, 3), (Some("main"), 100), (Some("none"), 5)] {
        let args = ReflogArgs {
            refname: name.map(Into::into),
            limit: n,
        };
        assert_eq!(reflog::reflog(&r, &args).unwrap(), 0);
    }
}

/// Act as `who` from now on: whoami answers it and moves record it.
fn as_principal(mock: &Mock, who: &str) {
    mock.data.lock().unwrap().principal = Some(who.into());
}

#[test]
fn undo_takes_back_ones_own_move() {
    let (mock, mut ctx, _wc, _cache) = setup();
    as_principal(&mock, "bob");
    let first = land_file(&mut ctx, "1\n");
    land_file(&mut ctx, "2\n");
    assert_eq!(undo(&ctx, None, None).unwrap(), 0);
    assert_eq!(ref_of(&mock, "main"), Some(first));
    assert_eq!(log(&mock).last().unwrap().actor.as_deref(), Some("bob"));
}

#[test]
fn undo_of_another_principals_move_is_refused_naming_it() {
    let (mock, mut ctx, _wc, _cache) = setup();
    as_principal(&mock, "bob");
    land_file(&mut ctx, "bob\n");
    let bobs = log(&mock).last().unwrap().clone();
    as_principal(&mock, "alice");
    let alices = land_file(&mut ctx, "alice\n");
    as_principal(&mock, "bob");
    let before = log(&mock).len();
    let e = undo(&ctx, None, None).unwrap_err();
    let hint = e.hint().unwrap_or_default().to_string();
    let m = msg(e);
    assert!(
        m.contains("the last move of main is not yours (bob): alice, land at"),
        "{m}"
    );
    assert!(m.contains(&format!("entry {}", bobs.seq + 1)), "{m}");
    assert!(m.contains(&short(alices)), "{m}");
    let bob_id = bobs.new.unwrap().to_string();
    assert!(
        hint.contains(&format!(
            "to take back your own land (entry {}), `leep revert {bob_id}`",
            bobs.seq
        )),
        "{hint}"
    );
    assert!(hint.contains("`leep undo main --force`"), "{hint}");
    // Nothing moved, nothing was logged.
    assert_eq!(ref_of(&mock, "main"), Some(alices));
    assert_eq!(log(&mock).len(), before);
    // --force takes it back all the same.
    assert_eq!(undo_as(&ctx, None, None, true).unwrap(), 0);
    assert_eq!(ref_of(&mock, "main"), bobs.new);
}

#[test]
fn an_agent_and_its_owner_are_two_principals() {
    let (mock, mut ctx, _wc, _cache) = setup();
    as_principal(&mock, "alice/w1");
    land_file(&mut ctx, "agent\n");
    as_principal(&mock, "alice");
    let m = msg(undo(&ctx, None, None).unwrap_err());
    assert!(m.contains("not yours (alice): alice/w1, land"), "{m}");
}

#[test]
fn undo_to_an_entry_looks_at_every_move_it_takes_back() {
    let (mock, mut ctx, _wc, _cache) = setup();
    as_principal(&mock, "bob");
    let first = land_file(&mut ctx, "1\n");
    land_file(&mut ctx, "2\n");
    as_principal(&mock, "alice");
    land_file(&mut ctx, "3\n");
    as_principal(&mock, "carol");
    land_file(&mut ctx, "4\n");
    as_principal(&mock, "bob");
    let top = ref_of(&mock, "main");
    // Back to before entry 2: takes back 2 (bob), 3 (alice), 4 (carol).
    let m = msg(undo(&ctx, None, Some(2)).unwrap_err());
    assert!(
        m.contains(
            "undo --to 2 takes back every move of main since, and 2 of them are not yours (bob)"
        ),
        "{m}"
    );
    assert!(
        m.contains("\n  carol, land at") && m.contains("\n  alice, land at"),
        "{m}"
    );
    assert_eq!(ref_of(&mock, "main"), top);
    // Only one's own moves: goes on.
    as_principal(&mock, "carol");
    assert_eq!(undo(&ctx, None, Some(4)).unwrap(), 0);
    // With --force, all of them.
    as_principal(&mock, "bob");
    assert_eq!(undo_as(&ctx, None, Some(2), true).unwrap(), 0);
    assert_eq!(ref_of(&mock, "main"), Some(first));
    // The redo is bob's own undo: no force needed.
    let redo = log(&mock).last().unwrap().seq;
    assert_eq!(undo(&ctx, None, Some(redo)).unwrap(), 0);
}

#[test]
fn undo_of_another_principals_delete_or_create_is_refused() {
    let (mock, mut ctx, _wc, _cache) = setup();
    as_principal(&mock, "bob");
    let tip = land_file(&mut ctx, "1\n");
    let args = |force_delete: bool| BranchArgs {
        name: Some("feature".into()),
        rev: None,
        delete: false,
        force_delete,
        left: false,
        status: false,
        target: None,
    };
    as_principal(&mock, "alice");
    branch::branch(&mut ctx, &args(false)).unwrap();
    as_principal(&mock, "bob");
    let m = msg(undo(&ctx, Some("feature"), None).unwrap_err());
    assert!(m.contains("alice, cas at") && m.contains("- -> "), "{m}");
    assert_eq!(ref_of(&mock, "feature"), Some(tip));
    as_principal(&mock, "alice");
    branch::branch(&mut ctx, &args(true)).unwrap();
    as_principal(&mock, "bob");
    let m = msg(undo(&ctx, Some("feature"), None).unwrap_err());
    assert!(m.contains("alice, cas at") && m.contains(" -> -)"), "{m}");
    assert_eq!(ref_of(&mock, "feature"), None);
    assert_eq!(undo_as(&ctx, Some("feature"), None, true).unwrap(), 0);
    assert_eq!(ref_of(&mock, "feature"), Some(tip));
}

#[test]
fn without_tokens_undo_cannot_tell_moves_apart_and_goes_on() {
    let (mock, mut ctx, _wc, _cache) = setup();
    mock.data.lock().unwrap().no_tokens = true;
    let first = land_file(&mut ctx, "1\n");
    land_file(&mut ctx, "2\n");
    assert_eq!(log(&mock).last().unwrap().actor, None);
    assert_eq!(undo(&ctx, None, None).unwrap(), 0);
    assert_eq!(ref_of(&mock, "main"), Some(first));
    // A move recorded with an actor, before tokens were turned off, is
    // someone's: refused.
    assert_eq!(undo(&ctx, None, None).unwrap(), 0);
    mock.data.lock().unwrap().reflog.last_mut().unwrap().actor = Some("alice".into());
    let m = msg(undo(&ctx, None, None).unwrap_err());
    assert!(
        m.contains("(you have no principal on this server): alice, undo at")
            && m.contains("has no tokens"),
        "{m}"
    );
}

#[test]
fn a_move_without_an_actor_counts_as_someone_elses() {
    let (mock, mut ctx, _wc, _cache) = setup();
    land_file(&mut ctx, "1\n");
    mock.data.lock().unwrap().reflog.last_mut().unwrap().actor = None;
    let m = msg(undo(&ctx, None, None).unwrap_err());
    assert!(
        m.contains("not yours (mock): no recorded principal, land"),
        "{m}"
    );
}

#[test]
fn undo_to_far_back_stops_reading_and_says_so() {
    let (mock, mut ctx, _wc, _cache) = setup();
    let a = land_file(&mut ctx, "a\n");
    let b = land_file(&mut ctx, "b\n");
    {
        let mut d = mock.data.lock().unwrap();
        for i in 0..10_001 {
            d.set_ref("main", Some(if i % 2 == 0 { a } else { b }), "cas", None);
        }
    }
    let top = ref_of(&mock, "main");
    let e = undo(&ctx, None, Some(1)).unwrap_err();
    let hint = e.hint().unwrap_or_default().to_string();
    let m = msg(e);
    assert!(
        m.contains("moved more than 10000 times after entry 1"),
        "{m}"
    );
    assert!(hint.contains("--to 1 --force"), "{hint}");
    assert_eq!(ref_of(&mock, "main"), top);
}

#[test]
fn undo_says_what_it_took_back_and_which_way() {
    let (mock, mut ctx, _wc, _cache) = setup();
    as_principal(&mock, "bob");
    let first = land_file(&mut ctx, "1\n");
    land_file(&mut ctx, "2\n");
    land_file(&mut ctx, "3\n");
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_leep"))
        .current_dir(&ctx.wc.root)
        .env("LEEP_CACHE_DIR", _cache.path())
        .env_remove("LEEP_TOKEN")
        .env_remove("LEEP_SERVER")
        .args(["--json", "undo", "--to", "2"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["direction"], "back", "{v}");
    assert_eq!(v["leaving"], 2, "{v}");
    assert_eq!(v["forced"], false, "{v}");
    let taken = v["taken_back"].as_array().unwrap();
    assert_eq!(taken.len(), 2, "{v}");
    assert_eq!(taken[0]["actor"], "bob");
    assert_eq!(taken[0]["yours"], true);
    assert_eq!(ref_of(&mock, "main"), Some(first));
    // The redo goes forward, and says so.
    let redo = v["seq"].as_u64().unwrap().to_string();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_leep"))
        .current_dir(&ctx.wc.root)
        .env("LEEP_CACHE_DIR", _cache.path())
        .env_remove("LEEP_TOKEN")
        .env_remove("LEEP_SERVER")
        .args(["undo", "--to", &redo])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("Moved main forward:"), "{text}");
}

/// Run the `leep` binary in the working copy against the mock.
fn leep_bin(ctx: &Ctx, cache: &Path, args: &[&str]) -> std::process::Output {
    std::process::Command::new(env!("CARGO_BIN_EXE_leep"))
        .current_dir(&ctx.wc.root)
        .env("LEEP_CACHE_DIR", cache)
        .env_remove("LEEP_TOKEN")
        .env_remove("LEEP_SERVER")
        .args(args)
        .output()
        .unwrap()
}

#[track_caller]
fn json_of(out: &std::process::Output) -> serde_json::Value {
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

/// Another client moves main back to its first value.
fn move_main_to_first(d: &mut common::Data) {
    let first = d.reflog[0].new;
    d.set_ref("main", first, "cas", None);
}

#[test]
fn undo_to_refuses_a_move_made_while_it_reads_the_log() {
    let (mock, mut ctx, _wc, _cache) = setup();
    as_principal(&mock, "bob");
    let first = land_file(&mut ctx, "1\n");
    land_file(&mut ctx, "2\n");
    land_file(&mut ctx, "3\n");
    mock.data.lock().unwrap().on_reflog = Some(move_main_to_first);
    let e = undo(&ctx, None, Some(2)).unwrap_err();
    assert!(e.is_retryable(), "{e}");
    let m = exits(e.exit_code(), e);
    assert!(m.contains("main moved while undoing it"), "{m}");
    // The other client's move stands, and undo logged nothing.
    assert_eq!(ref_of(&mock, "main"), Some(first));
    assert_eq!(log(&mock).len(), 4);
    assert_eq!(log(&mock).last().unwrap().operation, "cas");
}

#[test]
fn undo_to_with_force_says_whose_moves_it_took_back() {
    let (mock, mut ctx, _wc, cache) = setup();
    as_principal(&mock, "bob");
    let first = land_file(&mut ctx, "1\n");
    land_file(&mut ctx, "2\n");
    as_principal(&mock, "alice");
    land_file(&mut ctx, "3\n");
    as_principal(&mock, "bob");
    let v = json_of(&leep_bin(
        &ctx,
        cache.path(),
        &["--json", "undo", "--to", "2", "--force"],
    ));
    assert_eq!(v["forced"], true, "{v}");
    let taken = v["taken_back"].as_array().unwrap();
    assert_eq!(taken.len(), 2, "{v}");
    assert_eq!(taken[0]["actor"], "alice", "{v}");
    assert_eq!(taken[0]["yours"], false, "{v}");
    assert_eq!(taken[1]["actor"], "bob", "{v}");
    assert_eq!(ref_of(&mock, "main"), Some(first));
    // Text: how many, and how many were someone else's.
    let redo = v["seq"].as_u64().unwrap();
    as_principal(&mock, "carol");
    land_file_on(&mock, &mut ctx, "4\n");
    as_principal(&mock, "bob");
    let to = redo.to_string();
    let out = leep_bin(&ctx, cache.path(), &["undo", "--to", &to, "--force"]);
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.contains(&format!(
            "Took back 2 moves, entries {redo} to {}, 1 of them by someone else",
            redo + 1
        )),
        "{text}"
    );
}

/// [`land_file`] after taking main's head as the base, so it lands
/// wherever main is now.
fn land_file_on(mock: &Mock, ctx: &mut Ctx, body: &str) -> ChangesetId {
    ctx.wc.state.base = ref_of(mock, "main");
    ctx.wc.save_state().unwrap();
    land_file(ctx, body)
}

#[test]
fn undo_to_with_force_past_the_bound_or_a_moving_ref_says_it_did_not_read_all() {
    let (mock, mut ctx, _wc, cache) = setup();
    let a = land_file(&mut ctx, "a\n");
    let b = land_file(&mut ctx, "b\n");
    {
        let mut d = mock.data.lock().unwrap();
        for i in 0..10_001 {
            d.set_ref("main", Some(if i % 2 == 0 { a } else { b }), "cas", None);
        }
    }
    let v = json_of(&leep_bin(
        &ctx,
        cache.path(),
        &["--json", "undo", "--to", "3", "--force"],
    ));
    assert_eq!(v["taken_back"], serde_json::Value::Null, "{v}");
    assert_eq!(v["forced"], true, "{v}");
    assert_eq!(ref_of(&mock, "main"), Some(b));
    let out = leep_bin(&ctx, cache.path(), &["undo", "--to", "4", "--force"]);
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.contains(
            "Took back entry 4 and every move of main after it; undo did not read \
             them all (there are more than 10000), so whose they were is not known"
        ),
        "{text}"
    );
    assert_eq!(ref_of(&mock, "main"), Some(a));

    // A move made while the log is read: --force goes on from where the
    // ref is, and does not claim to know what it took back.
    let (mock, mut ctx, _wc, cache) = setup();
    land_file(&mut ctx, "1\n");
    let second = land_file(&mut ctx, "2\n");
    land_file(&mut ctx, "3\n");
    mock.data.lock().unwrap().on_reflog = Some(move_main_to_first);
    let v = json_of(&leep_bin(
        &ctx,
        cache.path(),
        &["--json", "undo", "--to", "3", "--force"],
    ));
    assert_eq!(v["taken_back"], serde_json::Value::Null, "{v}");
    assert_eq!(v["forced"], true, "{v}");
    assert_eq!(ref_of(&mock, "main"), Some(second));
}

#[test]
fn the_own_land_hint_names_what_landed_and_each_changeset() {
    let (mock, mut ctx, _wc, _cache) = setup();
    as_principal(&mock, "bob");
    land_file(&mut ctx, "0\n");
    // One land that brings two changesets.
    for body in ["1\n", "2\n"] {
        fs::write(ctx.wc.abs("f.txt"), body).unwrap();
        let args = CommitArgs {
            message: vec![body.trim().into()],
            author: Some("tester".into()),
            ..Default::default()
        };
        commit::run(&mut ctx, &args).unwrap();
    }
    let land_args = LandArgs {
        target_ref: None,
        create: false,
        check: false,
    };
    land::run(&mut ctx, &land_args).unwrap();
    let bobs = {
        let mut d = mock.data.lock().unwrap();
        // What the land asked for, unlike what it put on the ref after a
        // rebase.
        let asked = d.reflog[0].new;
        let e = d.reflog.last_mut().unwrap();
        e.land_changeset = asked;
        e.clone()
    };
    as_principal(&mock, "alice");
    land_file(&mut ctx, "3\n");
    as_principal(&mock, "bob");
    let e = undo(&ctx, None, None).unwrap_err();
    let hint = e.hint().unwrap_or_default().to_string();
    assert!(
        hint.contains(&format!(
            "to take back your own land (entry {}), `leep revert {}` (once per changeset the \
             move brought in) and `leep land`",
            bobs.seq,
            bobs.new.unwrap()
        )),
        "{hint}"
    );
}

#[test]
fn the_own_land_hint_skips_a_land_undone_since() {
    let (mock, mut ctx, _wc, _cache) = setup();
    as_principal(&mock, "bob");
    let zero = land_file(&mut ctx, "0\n");
    land_file(&mut ctx, "1\n");
    land_file(&mut ctx, "2\n");
    assert_eq!(undo(&ctx, None, None).unwrap(), 0);
    as_principal(&mock, "alice");
    mock.data
        .lock()
        .unwrap()
        .set_ref("main", Some(zero), "cas", None);
    as_principal(&mock, "bob");
    let e = undo(&ctx, None, None).unwrap_err();
    let hint = e.hint().unwrap_or_default().to_string();
    assert!(
        hint.starts_with("to take back one change, `leep revert ID`"),
        "{hint}"
    );
    // The same when the server cannot say what is on the ref.
    mock.data.lock().unwrap().fail_merge_base = true;
    let e = undo(&ctx, None, None).unwrap_err();
    let hint = e.hint().unwrap_or_default().to_string();
    assert!(
        hint.starts_with("to take back one change, `leep revert ID`"),
        "{hint}"
    );
}

#[test]
fn undo_leaves_the_direction_out_when_the_server_cannot_say() {
    let (mock, mut ctx, _wc, cache) = setup();
    let first = land_file(&mut ctx, "1\n");
    let second = land_file(&mut ctx, "2\n");
    mock.data.lock().unwrap().fail_merge_base = true;
    let out = leep_bin(&ctx, cache.path(), &["undo"]);
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.contains(&format!(
            "Moved main: {} -> {}",
            short(second),
            short(first)
        )),
        "{text}"
    );
    let v = json_of(&leep_bin(&ctx, cache.path(), &["--json", "undo"]));
    assert_eq!(v["direction"], serde_json::Value::Null, "{v}");
    assert_eq!(ref_of(&mock, "main"), Some(second));
}

#[test]
fn a_server_without_whoami_cannot_tell_and_says_so() {
    let (mock, mut ctx, _wc, _cache) = setup();
    as_principal(&mock, "bob");
    let first = land_file(&mut ctx, "1\n");
    land_file(&mut ctx, "2\n");
    mock.data.lock().unwrap().no_whoami = true;
    let m = msg(undo(&ctx, None, None).unwrap_err());
    assert!(
        m.contains("not yours (this server does not say who you are): bob, land")
            && m.contains(
                "This server does not say who you are (no /v1/whoami), so undo cannot tell"
            ),
        "{m}"
    );
    assert_eq!(undo_as(&ctx, None, None, true).unwrap(), 0);
    assert_eq!(ref_of(&mock, "main"), Some(first));
}
