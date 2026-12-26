//! Named sparse profiles (ADR 0124, "Named sparse profiles"): `--profile`
//! on init, checkout and the list worked out again at each move.

mod common;

use std::fs;

use common::Mock;
use leep_cli::cache::Cache;
use leep_cli::commands::checkout::{checkout, sync, CheckoutArgs, SyncArgs};
use leep_cli::commands::init::{self, InitArgs};
use leep_cli::commands::Ctx;
use leep_cli::error::CliError;
use leep_core::{ChangesetId, FileKind};

const REG: FileKind = FileKind::Regular;

const PROFILES: &str = "\
# the files every build needs
[base]
Cargo.toml
crates/cli/Cargo.toml
crates/store/Cargo.toml

[cli]
@base
crates/cli
docs/CLI.md

[store]
@base
crates/store
";

struct Env {
    mock: Mock,
    cache: tempfile::TempDir,
    dirs: Vec<tempfile::TempDir>,
}

impl Env {
    /// main: a small workspace with `.leepprofiles` as `profiles`.
    fn new(profiles: &str) -> (Env, ChangesetId) {
        let env = Env {
            mock: Mock::start(),
            cache: tempfile::tempdir().unwrap(),
            dirs: Vec::new(),
        };
        let base = env.mock.seed(
            None,
            &[
                (".leepprofiles", profiles, REG),
                (".leepignore", "target\n", REG),
                ("Cargo.toml", "[workspace]\n", REG),
                ("crates/cli/Cargo.toml", "cli\n", REG),
                ("crates/cli/src/lib.rs", "// cli\n", REG),
                ("crates/store/Cargo.toml", "store\n", REG),
                ("crates/store/src/lib.rs", "// store\n", REG),
                ("docs/CLI.md", "cli doc\n", REG),
                ("docs/OTHER.md", "other\n", REG),
            ],
            &[],
        );
        (env, base)
    }

    fn init(&mut self, profile: Option<&str>, prefixes: &[&str]) -> Result<Ctx, CliError> {
        let dir = tempfile::tempdir().unwrap();
        let args = InitArgs {
            target_ref: "main".into(),
            prefixes: prefixes.iter().map(|p| p.to_string()).collect(),
            profile: profile.map(Into::into),
            dir: Some(dir.path().to_path_buf()),
        };
        let made = init::run(
            &args,
            &self.mock.url,
            None,
            false,
            Cache::new(self.cache.path()),
            false,
        )
        .map(|(c, _)| c);
        self.dirs.push(dir);
        made
    }

    /// main moves on with `.leepprofiles` as `text`.
    fn profiles_now(&self, text: &str) -> ChangesetId {
        let head = self.mock.data.lock().unwrap().refs["main"];
        self.mock
            .seed(Some(head), &[(".leepprofiles", text, REG)], &[])
    }
}

fn refused(r: Result<Ctx, CliError>) -> CliError {
    match r {
        Ok(_) => panic!("init went on"),
        Err(e) => e,
    }
}

fn on_disk(ctx: &Ctx, p: &str) -> bool {
    ctx.wc.root.join(p).exists()
}

fn checkout_args(
    profile: Option<&str>,
    full: bool,
    prefixes: &[&str],
    add: &[&str],
) -> CheckoutArgs {
    CheckoutArgs {
        rev: "@".into(),
        prefixes: prefixes.iter().map(|p| p.to_string()).collect(),
        add_prefixes: add.iter().map(|p| p.to_string()).collect(),
        profile: profile.map(Into::into),
        full,
        force: false,
    }
}

#[test]
fn init_with_a_profile_holds_its_paths_and_follows_it() {
    let (mut env, _) = Env::new(PROFILES);
    let ctx = env.init(Some("cli"), &[]).unwrap();
    assert_eq!(ctx.wc.config.profile.as_deref(), Some("cli"));
    assert_eq!(
        ctx.wc.config.prefixes,
        [
            ".leepignore",
            ".leepprofiles",
            "Cargo.toml",
            "crates/cli",
            "crates/store/Cargo.toml",
            "docs/CLI.md"
        ]
    );
    for p in [
        "crates/cli/src/lib.rs",
        "crates/store/Cargo.toml",
        "docs/CLI.md",
    ] {
        assert!(on_disk(&ctx, p), "{p}");
    }
    for p in ["crates/store/src/lib.rs", "docs/OTHER.md"] {
        assert!(!on_disk(&ctx, p), "{p}");
    }
    // Saved: a new process follows it too.
    let saved = fs::read_to_string(ctx.wc.root.join(".leep/config.json")).unwrap();
    assert!(saved.contains("\"profile\": \"cli\""), "{saved}");
}

#[test]
fn init_refuses_an_unknown_profile_or_a_ref_without_the_file() {
    let (mut env, _) = Env::new(PROFILES);
    let e = refused(env.init(Some("nope"), &[]));
    assert!(
        e.to_string().contains("no profile [nope]")
            && e.to_string().contains("[base], [cli], [store]"),
        "{e}"
    );
    let (mut bare, _) = Env::new(PROFILES);
    let head = bare.mock.data.lock().unwrap().refs["main"];
    bare.mock.seed(Some(head), &[], &[".leepprofiles"]);
    let e = refused(bare.init(Some("cli"), &[]));
    assert!(e.to_string().contains("has no .leepprofiles"), "{e}");
    let (mut circle, _) = Env::new("[a]\n@b\n[b]\n@a\n");
    let e = refused(circle.init(Some("a"), &[]));
    assert!(e.to_string().contains("[a] -> [b] -> [a]"), "{e}");
}

#[test]
fn a_move_takes_the_profile_as_the_target_has_it() {
    let (mut env, _) = Env::new(PROFILES);
    let mut ctx = env.init(Some("cli"), &["docs/OTHER.md"]).unwrap();
    assert_eq!(ctx.wc.config.extra, ["docs/OTHER.md"]);
    assert!(on_disk(&ctx, "docs/OTHER.md"));
    // The profile grows: the move writes the new paths.
    env.profiles_now(&PROFILES.replace("docs/CLI.md\n", "docs/CLI.md\ncrates/store\n"));
    assert_eq!(sync(&mut ctx, &SyncArgs::default()).unwrap(), 0);
    assert!(ctx.wc.config.prefixes.contains(&"crates/store".to_string()));
    assert!(on_disk(&ctx, "crates/store/src/lib.rs"));
    // The extra path stays beside it.
    assert!(on_disk(&ctx, "docs/OTHER.md"));
    // It shrinks: the files of the dropped path go.
    env.profiles_now(&PROFILES.replace("docs/CLI.md\n", ""));
    assert_eq!(sync(&mut ctx, &SyncArgs::default()).unwrap(), 0);
    assert!(!on_disk(&ctx, "docs/CLI.md"));
    assert!(!on_disk(&ctx, "crates/store/src/lib.rs"));
    assert!(on_disk(&ctx, "docs/OTHER.md"));
    let saved = fs::read_to_string(ctx.wc.root.join(".leep/config.json")).unwrap();
    assert!(!saved.contains("docs/CLI.md"), "{saved}");
}

#[test]
fn a_profile_gone_or_wrong_at_the_target_keeps_the_last_list() {
    for text in [
        // renamed
        PROFILES.replace("[cli]", "[client]"),
        // a parse error
        format!("{PROFILES}\n../outside\n"),
        // a circle
        PROFILES.replace("[base]\n", "[base]\n@cli\n"),
        // removed
        String::new(),
    ] {
        let (mut env, _) = Env::new(PROFILES);
        let mut ctx = env.init(Some("cli"), &[]).unwrap();
        let before = ctx.wc.config.prefixes.clone();
        let head = if text.is_empty() {
            let head = env.mock.data.lock().unwrap().refs["main"];
            env.mock.seed(Some(head), &[], &[".leepprofiles"])
        } else {
            env.profiles_now(&text)
        };
        assert_eq!(sync(&mut ctx, &SyncArgs::default()).unwrap(), 0, "{text}");
        assert_eq!(ctx.wc.state.base, Some(head));
        assert_eq!(ctx.wc.config.prefixes, before, "{text}");
        assert_eq!(ctx.wc.config.profile.as_deref(), Some("cli"));
        assert!(on_disk(&ctx, "crates/cli/src/lib.rs"));
    }
}

#[test]
fn checkout_chooses_a_profile_full_or_plain_prefixes() {
    let (mut env, _) = Env::new(PROFILES);
    let mut ctx = env.init(Some("cli"), &[]).unwrap();
    checkout(&mut ctx, &checkout_args(Some("store"), false, &[], &[])).unwrap();
    assert_eq!(ctx.wc.config.profile.as_deref(), Some("store"));
    assert!(on_disk(&ctx, "crates/store/src/lib.rs"));
    assert!(!on_disk(&ctx, "crates/cli/src/lib.rs"));
    // --add-prefix with a profile: kept beside it.
    checkout(&mut ctx, &checkout_args(None, false, &[], &["docs"])).unwrap();
    assert_eq!(ctx.wc.config.extra, ["docs"]);
    assert!(on_disk(&ctx, "docs/OTHER.md"));
    // An unknown profile is refused, and nothing changes.
    let before = ctx.wc.config.clone();
    let e = checkout(&mut ctx, &checkout_args(Some("nope"), false, &[], &[])).unwrap_err();
    assert!(e.to_string().contains("no profile [nope]"), "{e}");
    assert!(ctx.wc.config == before);
    // --prefix: a plain list, no profile.
    checkout(&mut ctx, &checkout_args(None, false, &["docs"], &[])).unwrap();
    assert_eq!(ctx.wc.config.profile, None);
    assert!(ctx.wc.config.extra.is_empty());
    assert!(!on_disk(&ctx, "crates/store/src/lib.rs"));
    // --full: everything.
    checkout(&mut ctx, &checkout_args(Some("cli"), false, &[], &[])).unwrap();
    checkout(&mut ctx, &checkout_args(None, true, &[], &[])).unwrap();
    assert!(ctx.wc.config.prefixes.is_empty() && ctx.wc.config.profile.is_none());
    assert!(on_disk(&ctx, "crates/store/src/lib.rs"));
    // A full copy follows no profile at a move.
    env.profiles_now(&PROFILES.replace("crates/cli\n", ""));
    assert_eq!(sync(&mut ctx, &SyncArgs::default()).unwrap(), 0);
    assert!(ctx.wc.config.prefixes.is_empty());
}

/// The config on disk when the first file is written (into the folder
/// [`watch`] named), read by the checkout's hook.
fn config_at_first_write(f: impl FnOnce()) -> serde_json::Value {
    use std::cell::RefCell;
    use std::rc::Rc;
    let seen: Rc<RefCell<Option<serde_json::Value>>> = Rc::default();
    let s = seen.clone();
    let _hook = leep_cli::materialize::test_hook::set(move |_| {
        if s.borrow().is_some() {
            return;
        }
        let at = ROOT.with(|r| r.borrow().clone()).unwrap();
        let text = fs::read_to_string(at.join(".leep/config.json")).unwrap();
        *s.borrow_mut() = Some(serde_json::from_str(&text).unwrap());
    });
    f();
    let got = seen.borrow_mut().take();
    got.expect("nothing was written")
}

thread_local! {
    static ROOT: std::cell::RefCell<Option<std::path::PathBuf>> = const { std::cell::RefCell::new(None) };
}

fn watch(root: &std::path::Path) {
    ROOT.with(|r| *r.borrow_mut() = Some(root.to_path_buf()));
}

#[test]
fn the_new_list_is_saved_before_the_first_file_is_written() {
    let (mut env, _) = Env::new(PROFILES);
    let mut ctx = env.init(Some("cli"), &[]).unwrap();
    watch(&ctx.wc.root);
    // A move whose profile grew.
    env.profiles_now(&PROFILES.replace("docs/CLI.md\n", "docs/CLI.md\ncrates/store\n"));
    let saved = config_at_first_write(|| {
        sync(&mut ctx, &SyncArgs::default()).unwrap();
    });
    assert!(
        saved["prefixes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p == "crates/store"),
        "{saved}"
    );
    // --prefix: a plain list.
    let saved = config_at_first_write(|| {
        checkout(&mut ctx, &checkout_args(None, false, &["docs"], &[])).unwrap();
    });
    assert_eq!(saved["prefixes"], serde_json::json!(["docs"]), "{saved}");
    assert!(saved.get("profile").is_none(), "{saved}");
    // checkout --profile.
    let saved = config_at_first_write(|| {
        checkout(&mut ctx, &checkout_args(Some("store"), false, &[], &[])).unwrap();
    });
    assert_eq!(saved["profile"], "store", "{saved}");
    // --add-prefix while following it.
    let saved = config_at_first_write(|| {
        checkout(&mut ctx, &checkout_args(None, false, &[], &["crates/cli"])).unwrap();
    });
    assert_eq!(saved["extra"], serde_json::json!(["crates/cli"]), "{saved}");
    // Only the sparse fields: the rest is as on disk.
    assert_eq!(saved["target_ref"], "main", "{saved}");
}

#[test]
fn init_saves_its_profile_before_the_first_file_is_written() {
    let (mut env, _) = Env::new(PROFILES);
    let dir = tempfile::tempdir().unwrap();
    watch(dir.path());
    let args = InitArgs {
        target_ref: "main".into(),
        prefixes: vec!["docs/OTHER.md".into()],
        profile: Some("cli".into()),
        dir: Some(dir.path().to_path_buf()),
    };
    let saved = config_at_first_write(|| {
        init::run(
            &args,
            &env.mock.url,
            None,
            false,
            Cache::new(env.cache.path()),
            false,
        )
        .unwrap();
    });
    assert_eq!(saved["profile"], "cli", "{saved}");
    assert_eq!(
        saved["extra"],
        serde_json::json!(["docs/OTHER.md"]),
        "{saved}"
    );
    env.dirs.push(dir);
}

/// `leep ARGS` in `dir`, through the real binary: (exit code, stderr).
fn leep(env: &Env, dir: &std::path::Path, args: &[&str]) -> (i32, String) {
    let mut c = std::process::Command::new(env!("CARGO_BIN_EXE_leep"));
    for (k, _) in std::env::vars() {
        if k.starts_with("LEEP_") {
            c.env_remove(k);
        }
    }
    let out = c
        .current_dir(dir)
        .env("LEEP_CACHE_DIR", env.cache.path())
        .env("LEEP_AUTHOR", "tester")
        .env("NO_COLOR", "1")
        .args(args)
        .output()
        .unwrap();
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn a_new_profile_keeps_the_paths_added_beside_the_old_one() {
    let (mut env, _) = Env::new(PROFILES);
    let mut ctx = env.init(Some("cli"), &["docs/OTHER.md"]).unwrap();
    checkout(
        &mut ctx,
        &checkout_args(Some("store"), false, &[], &["docs/CLI.md"]),
    )
    .unwrap();
    assert_eq!(ctx.wc.config.extra, ["docs/OTHER.md", "docs/CLI.md"]);
    assert!(on_disk(&ctx, "docs/OTHER.md") && on_disk(&ctx, "docs/CLI.md"));
    assert!(on_disk(&ctx, "crates/store/src/lib.rs"));
    assert!(!on_disk(&ctx, "crates/cli/src/lib.rs"));
    // --prefix and --full let them go.
    checkout(&mut ctx, &checkout_args(None, true, &[], &[])).unwrap();
    assert!(ctx.wc.config.extra.is_empty());
}

#[test]
fn a_drop_names_the_untracked_files_it_leaves_and_a_refusal_says_nothing() {
    let (mut env, base) = Env::new(PROFILES);
    // A tracked file in an ignored folder: an untracked copy of it is in
    // the way without making the working copy unclean.
    let kept = "crates/cli/target/keep.txt";
    env.mock.seed(Some(base), &[(kept, "kept\n", REG)], &[]);
    let ctx = env.init(Some("cli"), &[]).unwrap();
    let root = ctx.wc.root.clone();
    drop(ctx);
    // Build output: ignored, so the checkout goes on, and left there.
    fs::create_dir_all(root.join("crates/cli/target/debug")).unwrap();
    for f in ["a.o", "b.o", "debug/c.o", "debug/d.o"] {
        fs::write(root.join("crates/cli/target").join(f), "o\n").unwrap();
    }
    // The user's own drop is said, with what stays behind.
    let (code, err) = leep(&env, &root, &["checkout", "@", "--profile", "store"]);
    assert_eq!(code, 0, "{err}");
    assert!(
        err.contains(
            "this checkout drops crates/cli, docs/CLI.md; 4 untracked files are left there: \
             crates/cli/target/a.o, crates/cli/target/b.o, crates/cli/target/debug/c.o, …"
        ),
        "{err}"
    );
    assert!(
        err.contains("this checkout adds crates/store: 1 file"),
        "{err}"
    );
    // A checkout refused before writing says nothing of adds or drops.
    fs::write(root.join(kept), "in the way\n").unwrap();
    let (code, err) = leep(&env, &root, &["checkout", "@", "--profile", "cli"]);
    assert_ne!(code, 0, "{err}");
    assert!(err.contains("keep.txt"), "{err}");
    assert!(!err.contains("adds") && !err.contains("drops"), "{err}");
    // A followed profile's drop is said too.
    fs::remove_file(root.join(kept)).unwrap();
    let (code, err) = leep(&env, &root, &["checkout", "@", "--profile", "cli"]);
    assert_eq!(code, 0, "{err}");
    env.profiles_now(&PROFILES.replace("docs/CLI.md\n", ""));
    let (code, err) = leep(&env, &root, &["sync"]);
    assert_eq!(code, 0, "{err}");
    assert!(
        err.contains("] at ") && err.contains("drops docs/CLI.md"),
        "{err}"
    );
    assert!(!err.contains("untracked"), "{err}");
}

#[test]
fn a_profile_file_over_the_limit_is_refused_unread() {
    let big = format!("{PROFILES}{}", "# padding\n".repeat(7 * 1024));
    assert!(big.len() > leep_cli::profiles::MAX_BYTES);
    let (mut env, _) = Env::new(&big);
    let e = refused(env.init(Some("cli"), &[]));
    assert!(e.to_string().contains("more than the 65536 bytes"), "{e}");
    // A copy that follows it keeps its list at a move.
    let (mut env, _) = Env::new(PROFILES);
    let mut ctx = env.init(Some("cli"), &[]).unwrap();
    let before = ctx.wc.config.prefixes.clone();
    env.profiles_now(&big);
    assert_eq!(sync(&mut ctx, &SyncArgs::default()).unwrap(), 0);
    assert_eq!(ctx.wc.config.prefixes, before);
}

const GROWN: &str = "\
[base]
Cargo.toml
crates/cli/Cargo.toml
crates/store/Cargo.toml

[cli]
@base
crates/cli
crates/store
docs/CLI.md

[store]
@base
crates/store
";

fn prefixes(ctx: &Ctx) -> Vec<String> {
    let text = fs::read_to_string(ctx.wc.root.join(".leep/config.json")).unwrap();
    let v: serde_json::Value = serde_json::from_str(&text).unwrap();
    serde_json::from_value(v["prefixes"].clone()).unwrap()
}

#[test]
fn bisect_follows_the_profile_at_each_step_and_back() {
    use leep_cli::commands::bisect::{self, BadArgs, BisectCmd, StartArgs};
    let (mut env, b0) = Env::new(PROFILES);
    let c1 = env
        .mock
        .seed(Some(b0), &[("crates/cli/src/lib.rs", "// 1\n", REG)], &[]);
    let c2 = env
        .mock
        .seed(Some(c1), &[(".leepprofiles", GROWN, REG)], &[]);
    let c3 = env
        .mock
        .seed(Some(c2), &[("crates/cli/src/lib.rs", "// 3\n", REG)], &[]);
    let mut ctx = env.init(Some("cli"), &[]).unwrap();
    assert_eq!(ctx.wc.state.base, Some(c3));
    assert!(on_disk(&ctx, "crates/store/src/lib.rs"));
    let start = StartArgs {
        bad: Some(c3.to_string()),
        good: vec![b0.to_string()],
    };
    bisect::run(&mut ctx, &BisectCmd::Start(start)).unwrap();
    // Marked bad until it stands on c1, before the profile grew.
    for _ in 0..2 {
        if ctx.wc.state.base == Some(c1) {
            break;
        }
        bisect::run(&mut ctx, &BisectCmd::Bad(BadArgs { rev: None })).unwrap();
    }
    assert_eq!(ctx.wc.state.base, Some(c1));
    assert!(!prefixes(&ctx).contains(&"crates/store".to_string()));
    assert!(!on_disk(&ctx, "crates/store/src/lib.rs"));
    assert!(on_disk(&ctx, "crates/cli/src/lib.rs"));
    bisect::run(&mut ctx, &BisectCmd::Reset).unwrap();
    assert_eq!(ctx.wc.state.base, Some(c3));
    assert!(prefixes(&ctx).contains(&"crates/store".to_string()));
    assert!(on_disk(&ctx, "crates/store/src/lib.rs"));
}

#[test]
fn restack_takes_the_profile_as_its_new_tip_has_it() {
    use leep_cli::commands::restack::{self, RestackArgs};
    let (mut env, o) = Env::new(PROFILES);
    env.mock.data.lock().unwrap().land_ids = true;
    let lib = "crates/cli/src/lib.rs";
    let a1 = env
        .mock
        .seed_as("review/a", "A1", Some(o), &[(lib, "// a\n", REG)], &[]);
    let s = env
        .mock
        .seed_as("main", "A squash", Some(o), &[(lib, "// a\n", REG)], &[]);
    env.mock
        .seed_as("main", "M", Some(s), &[(".leepprofiles", GROWN, REG)], &[]);
    env.mock.seed_as(
        "review/b",
        "B1",
        Some(a1),
        &[("crates/cli/src/b.rs", "// b\n", REG)],
        &[],
    );
    let dir = tempfile::tempdir().unwrap();
    let args = InitArgs {
        target_ref: "review/b".into(),
        prefixes: Vec::new(),
        profile: Some("cli".into()),
        dir: Some(dir.path().to_path_buf()),
    };
    let (mut ctx, _) = init::run(
        &args,
        &env.mock.url,
        None,
        false,
        Cache::new(env.cache.path()),
        false,
    )
    .unwrap();
    assert!(!on_disk(&ctx, "crates/store/src/lib.rs"));
    let r = RestackArgs {
        onto: None,
        name: None,
        after: None,
        force: false,
        dry_run: false,
        go_on: false,
        abort: false,
        discard_unkept: false,
    };
    assert_eq!(restack::run(&mut ctx, &r).unwrap(), 0);
    assert_eq!(ctx.wc.config.target_ref, "review/b-2");
    assert!(prefixes(&ctx).contains(&"crates/store".to_string()));
    assert!(on_disk(&ctx, "crates/store/src/lib.rs"));
    assert!(on_disk(&ctx, "crates/cli/src/b.rs"));
    assert!(ctx.wc.state.materializing.is_none());
    env.dirs.push(dir);
}

#[test]
fn a_plain_checkout_follows_the_profile_to_its_revision() {
    let (mut env, b0) = Env::new(PROFILES);
    let c1 = env.profiles_now(GROWN);
    let mut ctx = env.init(Some("cli"), &[]).unwrap();
    assert!(on_disk(&ctx, "crates/store/src/lib.rs"));
    let mut back = checkout_args(None, false, &[], &[]);
    back.rev = b0.to_string();
    checkout(&mut ctx, &back).unwrap();
    assert!(!ctx.wc.config.prefixes.contains(&"crates/store".to_string()));
    assert!(!on_disk(&ctx, "crates/store/src/lib.rs"));
    // --add-prefix at another revision takes the profile as it has it.
    let mut add = checkout_args(None, false, &[], &["docs/OTHER.md"]);
    add.rev = c1.to_string();
    checkout(&mut ctx, &add).unwrap();
    assert!(on_disk(&ctx, "crates/store/src/lib.rs"));
    assert!(on_disk(&ctx, "docs/OTHER.md"));
    assert_eq!(ctx.wc.config.extra, ["docs/OTHER.md"]);
}

#[test]
fn a_merge_stopped_on_a_conflict_commits_when_the_other_side_changed_the_profiles() {
    use leep_cli::commands::commit::{self, CommitArgs};
    use leep_cli::commands::merge::{self, MergeArgs};
    let (mut env, b0) = Env::new(PROFILES);
    let mut ctx = env.init(Some("cli"), &[]).unwrap();
    let lib = "crates/cli/src/lib.rs";
    fs::write(ctx.wc.abs(lib), "// mine\n").unwrap();
    let mine = CommitArgs {
        message: vec!["mine".into()],
        author: Some("tester".into()),
        ..Default::default()
    };
    commit::run(&mut ctx, &mine).unwrap();
    // The other side: the same file, the profile grown, and a file outside.
    let theirs = env.mock.seed(
        Some(b0),
        &[
            (lib, "// theirs\n", REG),
            (".leepprofiles", GROWN, REG),
            ("docs/OTHER.md", "other, changed\n", REG),
        ],
        &[],
    );
    let args = MergeArgs {
        rev: Some(theirs.to_string()),
        author: Some("tester".into()),
        ..Default::default()
    };
    assert_eq!(merge::run(&mut ctx, &args).unwrap(), 5);
    // Not followed in the middle of the merge.
    assert!(!ctx.wc.config.prefixes.contains(&"crates/store".to_string()));
    assert_eq!(
        fs::read_to_string(ctx.wc.abs(".leepprofiles")).unwrap(),
        GROWN
    );
    fs::write(ctx.wc.abs(lib), "// both\n").unwrap();
    let end = CommitArgs {
        author: Some("tester".into()),
        ..Default::default()
    };
    commit::run(&mut ctx, &end).unwrap();
    let merged = ctx.wc.state.base.unwrap();
    let text = |p: &str| {
        let d = env.mock.data.lock().unwrap();
        let f = d.files[&merged].get(p).cloned().unwrap();
        String::from_utf8(d.blobs[&f.content].clone()).unwrap()
    };
    assert_eq!(text(lib), "// both\n");
    assert_eq!(text(".leepprofiles"), GROWN);
    assert_eq!(text("docs/OTHER.md"), "other, changed\n");
    // The next move takes the grown profile.
    checkout(&mut ctx, &checkout_args(None, false, &[], &[])).unwrap();
    assert!(ctx.wc.config.prefixes.contains(&"crates/store".to_string()));
    assert!(on_disk(&ctx, "crates/store/src/lib.rs"));
    assert!(!on_disk(&ctx, "docs/OTHER.md"));
}

#[test]
fn add_prefix_where_the_profile_is_wrong_warns_once_if_it_goes_on() {
    let (mut env, b0) = Env::new(PROFILES);
    let ctx = env.init(Some("cli"), &[]).unwrap();
    let root = ctx.wc.root.clone();
    let before = ctx.wc.config.prefixes.clone();
    let kept = "crates/store/target/keep.txt";
    let c1 = env.mock.seed(
        Some(b0),
        &[(".leepprofiles", "[other]\nx\n", REG), (kept, "k\n", REG)],
        &[],
    );
    drop(ctx);
    // Refused on a file in the way: no warning.
    fs::create_dir_all(root.join("crates/store/target")).unwrap();
    fs::write(root.join(kept), "mine\n").unwrap();
    let rev = c1.to_string();
    let (code, err) = leep(
        &env,
        &root,
        &["checkout", &rev, "--add-prefix", "crates/store"],
    );
    assert_ne!(code, 0, "{err}");
    assert!(!err.contains("not followed"), "{err}");
    // Goes on: said once, and the list is the last one with the new path.
    fs::remove_file(root.join(kept)).unwrap();
    let (code, err) = leep(
        &env,
        &root,
        &["checkout", &rev, "--add-prefix", "crates/store"],
    );
    assert_eq!(code, 0, "{err}");
    assert_eq!(err.matches("not followed").count(), 1, "{err}");
    assert!(
        err.contains("warning: profile [cli] is not followed at"),
        "{err}"
    );
    assert!(err.contains("there is no profile [cli]"), "{err}");
    let mut want = before;
    want.push("crates/store".into());
    let ctx = Ctx {
        wc: leep_cli::state::WorkCopy::open(&root).unwrap(),
        client: leep_cli::client::Client::new(&env.mock.url),
        cache: Cache::new(env.cache.path()),
        json: false,
    };
    assert_eq!(prefixes(&ctx), want);
    assert_eq!(ctx.wc.config.extra, ["crates/store"]);
    assert!(on_disk(&ctx, "crates/store/src/lib.rs"));
}

/// A checkout whose save of the materializing mark fails keeps the old
/// list, in memory and on disk: nothing says a run is under way.
#[cfg(unix)]
#[test]
fn a_failed_save_of_the_mark_keeps_the_old_list() {
    use std::os::unix::fs::PermissionsExt;
    let (mut env, _) = Env::new(PROFILES);
    let mut ctx = env.init(Some("cli"), &[]).unwrap();
    let before = ctx.wc.config.clone();
    let on_disk_before = fs::read(ctx.wc.root.join(".leep/config.json")).unwrap();
    let dot = ctx.wc.root.join(".leep");
    fs::set_permissions(&dot, fs::Permissions::from_mode(0o555)).unwrap();
    // Root writes anyway: nothing to test there.
    if fs::write(dot.join("probe"), b"").is_ok() {
        fs::set_permissions(&dot, fs::Permissions::from_mode(0o755)).unwrap();
        return;
    }
    let r = checkout(&mut ctx, &checkout_args(Some("store"), false, &[], &[]));
    fs::set_permissions(&dot, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(r.is_err());
    assert_eq!(ctx.wc.state.materializing, None);
    assert!(ctx.wc.config == before);
    assert_eq!(fs::read(dot.join("config.json")).unwrap(), on_disk_before);
    // Nothing was written: the old profile's files are all there.
    assert!(on_disk(&ctx, "crates/cli/src/lib.rs"));
    assert!(!on_disk(&ctx, "crates/store/src/lib.rs"));
}

/// `leep clone --profile` holds and follows the profile as `init` does,
/// with `--prefix` paths beside it; an unknown profile is refused before
/// anything is written.
#[test]
fn clone_with_a_profile_holds_its_paths_and_follows_it() {
    let (env, _) = Env::new(PROFILES);
    let top = tempfile::tempdir().unwrap();
    let (code, err) = leep(
        &env,
        top.path(),
        &[
            "clone",
            &env.mock.url,
            "wc",
            "--profile",
            "store",
            "--prefix",
            "docs/OTHER.md",
        ],
    );
    assert_eq!(code, 0, "{err}");
    let root = top.path().join("wc");
    for p in [
        "crates/store/src/lib.rs",
        "crates/cli/Cargo.toml",
        "docs/OTHER.md",
    ] {
        assert!(root.join(p).exists(), "{p}");
    }
    for p in ["crates/cli/src/lib.rs", "docs/CLI.md"] {
        assert!(!root.join(p).exists(), "{p}");
    }
    let saved: serde_json::Value =
        serde_json::from_slice(&fs::read(root.join(".leep/config.json")).unwrap()).unwrap();
    assert_eq!(saved["profile"], "store");
    assert_eq!(saved["extra"], serde_json::json!(["docs/OTHER.md"]));

    let (code, err) = leep(
        &env,
        top.path(),
        &["clone", &env.mock.url, "nope", "--profile", "nope"],
    );
    assert_ne!(code, 0);
    assert!(err.contains("no profile [nope]"), "{err}");
    assert!(!top.path().join("nope").exists());
}
