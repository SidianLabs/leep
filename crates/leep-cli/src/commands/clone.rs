//! `leep clone URL [DIR]`: `leep init` for a server URL, into a new folder
//! named after it. It downloads every file at the ref; history stays on the
//! server and is read from it when a command needs it.

use std::fs;
use std::path::{Path, PathBuf};

use clap::Args;

use super::init::{head_of, make, Made};
use super::print_json;
use crate::cache::Cache;
use crate::client::Client;
use crate::error::{CliError, ErrorKind, Result};
use crate::fmt::{plural, short};
use leep_core::{outln, ChangesetId};

/// The ref a clone checks out when none is given. A server has no default
/// branch to report (no `/v1` endpoint names one), so this is the name every
/// other command already assumes: `init`, `land` and the API's own default.
pub const DEFAULT_REF: &str = "main";

#[derive(Args, Debug)]
pub struct CloneArgs {
    /// The repository's server URL, as for `--server` (http or https, no
    /// user name or password).
    pub url: String,
    /// Folder to make (default: the last part of the URL's path). It must
    /// not exist yet, or be empty.
    pub dir: Option<PathBuf>,
    /// Ref to check out, and that `land` and `sync` use (default: main).
    #[arg(long = "ref", alias = "branch", short_alias = 'b')]
    pub target_ref: Option<String>,
    /// Download only this path (repeatable), e.g. `--prefix docs`; default is
    /// the whole repository.
    #[arg(long = "prefix")]
    pub prefixes: Vec<String>,
}

/// What every human-readable clone says after it lists what it wrote.
pub const WHAT_IT_HOLDS: &str = "\
History stays on the server: `log`, `show`, `blame`, `commit`, `sync` and
`land` read or write it there, so they need the server. With the server
unreachable, `status`, `diff` of uncommitted changes and `restore` still work.";

/// `token` authenticates the requests and is never written into the clone,
/// not even one given with `--token` (`leep init --token` stores that one).
pub fn run(args: &CloneArgs, token: Option<String>, cache: Cache, json: bool) -> Result<i32> {
    let server = server_url(&args.url)?;
    let dir = match &args.dir {
        Some(d) => d.clone(),
        None => PathBuf::from(repo_name(&server)?),
    };
    let existed = check_dir(&dir)?;
    let client = Client::with_token(&server, token.as_deref()).with_busy_notes(!json);
    // Asked before anything is written, so an unreachable server or a wrong
    // ref leaves the disk as it was.
    let (target_ref, head) = pick_ref(&client, args.target_ref.as_deref())?;
    let fill = |into: &Path| {
        make(
            client,
            &server,
            &target_ref,
            &args.prefixes,
            into,
            None,
            cache.clone(),
            json,
            head,
        )
    };
    let (base, written, root) = if existed {
        let Made { ctx, base, written } = fill(&dir)?;
        (base, written, ctx.wc.root.clone())
    } else {
        clone_new(&dir, fill)?
    };
    cache.register(&root);
    if json {
        print_json(&serde_json::json!({
            "dir": root,
            "server": server,
            "target_ref": target_ref,
            "base": base,
            "written": written,
            "prefixes": args.prefixes,
        }))?;
        return Ok(0);
    }
    match base {
        Some(id) => outln!(
            "Cloned {target_ref} from {server} into {} at {}: downloaded all {} at \
             {target_ref}{}.",
            root.display(),
            short(id),
            plural(written, "file"),
            under(&args.prefixes),
        ),
        None => outln!(
            "Cloned {server} into {}: ref {target_ref} does not exist yet, so there are no \
             files; the first `leep land` there creates it.",
            root.display()
        ),
    }
    outln!("{WHAT_IT_HOLDS}");
    Ok(0)
}

fn under(prefixes: &[String]) -> String {
    if prefixes.is_empty() {
        String::new()
    } else {
        format!(" under {}", prefixes.join(", "))
    }
}

/// `url` as a server URL, refused when it carries a credential, a query or a
/// fragment. The refusal never repeats the URL: it may hold a secret.
pub(crate) fn server_url(url: &str) -> Result<String> {
    let url = url.trim();
    let how = "sign in with `leep auth login --server URL`, or set LEEP_TOKEN; a clone never \
               writes the token to disk";
    let parsed = match reqwest::Url::parse(url) {
        Ok(u) => u,
        // `user@host:path`, as git takes for ssh.
        Err(_) if url.contains('@') => {
            return Err(CliError::user(
                "the URL has a user name in it and is not an http or https URL",
            )
            .with_hint(format!(
                "give the server's https:// URL without it, and {how}"
            )))
        }
        Err(_) => {
            return Err(CliError::user("the URL is not a server URL")
                .with_hint("give the http:// or https:// URL you would pass to --server"))
        }
    };
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(CliError::user(
            "the URL has a user name or password in it; leep clone refuses it",
        )
        .with_hint(format!("remove it from the URL, and {how}")));
    }
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(CliError::user(format!(
            "leep clone reads from a Leep server over http or https, not {}",
            parsed.scheme()
        ))
        .with_hint("give the server's https:// URL; a git repository is cloned with `git clone`"));
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err(
            CliError::user("the URL has a query or fragment; a server URL has neither")
                .with_hint(format!("remove everything from `?` or `#` on, and {how}")),
        );
    }
    Ok(url.trim_end_matches('/').to_string())
}

/// The folder a clone of `server` makes by default: the last part of its
/// path, as `git clone` names one.
pub(crate) fn repo_name(server: &str) -> Result<String> {
    let path = server
        .split_once("://")
        .map_or(server, |(_, rest)| rest)
        .split_once('/')
        .map_or("", |(_, path)| path);
    let name = path.rsplit('/').find(|s| !s.is_empty()).unwrap_or("");
    let name = name.strip_suffix(".git").unwrap_or(name);
    let usable = !name.is_empty()
        && name != "."
        && name != ".."
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | '+'));
    if usable {
        Ok(name.to_string())
    } else {
        Err(CliError::new(
            ErrorKind::Usage,
            "cannot name a folder after this URL: its path gives no plain name",
        )
        .with_hint("name the folder: `leep clone URL DIR`"))
    }
}

/// Whether `dir` exists (and is empty). A folder with anything in it, or a
/// file, is refused and left as it is.
fn check_dir(dir: &Path) -> Result<bool> {
    match fs::symlink_metadata(dir) {
        Ok(md) if md.is_dir() => {}
        Ok(_) => {
            return Err(
                CliError::user(format!("{} exists and is not a folder", dir.display()))
                    .with_hint("name a new folder: `leep clone URL DIR`"),
            )
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e.into()),
    }
    if fs::read_dir(dir)?.next().is_some() {
        return Err(CliError::user(format!(
            "{} is not empty; leep clone makes a new folder and left this one as it was",
            dir.display()
        ))
        .with_hint(
            "name another folder (`leep clone URL DIR`), or run `leep init --server URL` in \
             this one to keep its files",
        ));
    }
    Ok(true)
}

/// The ref to clone and its head. Without `--ref`, [`DEFAULT_REF`]; when the
/// server has no such ref but has others, the clone stops and names them
/// rather than guess which one is meant. An explicit ref must exist.
fn pick_ref(client: &Client, given: Option<&str>) -> Result<(String, Option<ChangesetId>)> {
    let name = given.unwrap_or(DEFAULT_REF);
    let head = head_of(client, name)?;
    if head.is_some() {
        return Ok((name.to_string(), head));
    }
    let refs = client.refs()?.refs;
    if refs.is_empty() && given.is_none() {
        // A new repository: the clone is empty, and its first land makes `main`.
        return Ok((name.to_string(), None));
    }
    let mut names: Vec<&str> = refs.keys().map(String::as_str).collect();
    // Plain names first: `main`-like refs, not review or agent refs.
    names.sort_by_key(|n| (n.contains('/'), n.len(), *n));
    let shown: Vec<String> = names.iter().take(5).map(|n| format!("`{n}`")).collect();
    let more = names.len().saturating_sub(shown.len());
    let list = if shown.is_empty() {
        "it has no refs".to_string()
    } else if more > 0 {
        format!("it has {} and {more} more (`leep refs`)", shown.join(", "))
    } else {
        format!("it has {}", shown.join(", "))
    };
    let why = match given {
        Some(_) => format!("the server has no ref {name}"),
        None => {
            format!("the server has no ref {name}, the one a clone takes when --ref is not given")
        }
    };
    Err(
        CliError::new(ErrorKind::NotFound, format!("{why}; nothing was made")).with_hint(format!(
            "{list}; clone one with `leep clone URL --ref NAME`"
        )),
    )
}

/// Make the new folder `dir` with `fill`, working in a hidden folder beside
/// it that becomes `dir` only once complete: a failed or interrupted clone
/// never leaves a half-made `dir`, so running it again works. Parent folders
/// it had to make are removed again on failure.
fn clone_new(
    dir: &Path,
    fill: impl FnOnce(&Path) -> Result<Made>,
) -> Result<(Option<ChangesetId>, usize, PathBuf)> {
    let name = dir
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| *n != "." && *n != "..")
        .ok_or_else(|| {
            CliError::user(format!("{} names no new folder", dir.display()))
                .with_hint("name a new folder: `leep clone URL DIR`")
        })?;
    let parent = match dir.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    };
    let made_parents = missing_ancestors(&parent);
    fs::create_dir_all(&parent)?;
    let stage = parent.join(format!(".{name}.leep-clone-{}", std::process::id()));
    let undo = |stage: &Path| {
        let _ = fs::remove_dir_all(stage);
        for p in &made_parents {
            let _ = fs::remove_dir(p);
        }
    };
    let made = match fill(&stage) {
        Ok(m) => m,
        Err(e) => {
            undo(&stage);
            return Err(e);
        }
    };
    let Made { ctx, base, written } = made;
    let stage_root = ctx.wc.root.clone();
    // Nothing of the working copy is open while its folder moves.
    drop(ctx);
    if let Err(e) = fs::rename(&stage_root, dir) {
        undo(&stage_root);
        return Err(CliError::user(format!(
            "could not move the clone into {}: {e}; nothing was made",
            dir.display()
        )));
    }
    Ok((base, written, crate::paths::canonical(dir)?))
}

/// The ancestors of `dir` that do not exist, deepest first.
fn missing_ancestors(dir: &Path) -> Vec<PathBuf> {
    dir.ancestors()
        .take_while(|p| !p.as_os_str().is_empty() && fs::symlink_metadata(p).is_err())
        .map(Path::to_path_buf)
        .collect()
}

/// The hint for a `git clone` option `leep clone` does not take, by the
/// option as clap reports it (`--depth`, `-n`).
pub fn git_option_hint(arg: &str) -> Option<&'static str> {
    let name = arg.split_once('=').map_or(arg, |(n, _)| n);
    Some(match name {
        "--depth" | "--shallow-since" | "--shallow-exclude" | "--single-branch"
        | "--no-single-branch" | "--filter" | "--no-tags" => {
            "a clone holds no history to trim: it downloads the files at one ref, and history \
             stays on the server. Leave the option out"
        }
        "--bare" | "--mirror" => {
            "there is no local copy of history to make: the server keeps it. Read it without a \
             working copy with `leep --server URL log` (or `show`, `cat`)"
        }
        "--no-checkout" | "-n" => {
            "a clone is its checked-out files. To read without downloading them, run \
             `leep --server URL log` (or `show`, `cat`)"
        }
        "--sparse" => "download part of the tree with `--prefix PATH` (repeatable)",
        "--recurse-submodules" | "--recursive" | "--shallow-submodules" => {
            "Leep has no submodules. Leave the option out"
        }
        "--origin" | "-o" => {
            "there are no remotes: the working copy names its server in `.leep/config.json`"
        }
        "--reference"
        | "--reference-if-able"
        | "--dissociate"
        | "--shared"
        | "-s"
        | "--local"
        | "-l"
        | "--no-hardlinks" => {
            "files come from the server and the local blob cache (LEEP_CACHE_DIR), which every \
             working copy shares already. Leave the option out"
        }
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_folder_is_the_last_part_of_the_path() {
        assert_eq!(repo_name("https://leep.example.com/acme").unwrap(), "acme");
        assert_eq!(repo_name("https://h/org/web-app/").unwrap(), "web-app");
        assert_eq!(repo_name("http://h:8080/x/tools.git").unwrap(), "tools");
        for no_name in [
            "http://127.0.0.1:8080",
            "https://h/",
            "https://h/a%20b",
            "https://h/..",
        ] {
            let e = repo_name(no_name).unwrap_err();
            assert_eq!(e.kind(), ErrorKind::Usage, "{no_name}");
        }
    }

    #[test]
    fn a_url_with_a_credential_is_refused_without_repeating_it() {
        for url in [
            "https://alice:s3cret-tok@h/repo",
            "https://s3cret-tok@h/repo",
            "https://:s3cret-tok@h/repo",
            "alice@h:s3cret-tok/repo",
            "https://h/repo?token=s3cret-tok",
            "https://h/repo#s3cret-tok",
            "h:s3cret-tok/repo",
        ] {
            let e = server_url(url).unwrap_err();
            let shown = format!("{} {}", e.message(), e.hint().unwrap_or(""));
            assert!(!shown.contains("s3cret"), "{url}: {shown}");
            assert!(!shown.contains("alice"), "{url}: {shown}");
            assert_eq!(e.kind(), ErrorKind::User, "{url}");
        }
        assert_eq!(server_url(" https://h/repo/ ").unwrap(), "https://h/repo");
        assert!(server_url("ssh://h/repo").is_err());
        assert!(server_url("h/repo").is_err());
    }

    #[test]
    fn git_only_options_say_what_to_do_instead() {
        for arg in [
            "--depth",
            "--depth=1",
            "--bare",
            "--mirror",
            "-n",
            "--sparse",
        ] {
            assert!(git_option_hint(arg).is_some(), "{arg}");
        }
        assert!(git_option_hint("--prefix").is_none());
    }
}
