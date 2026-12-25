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
