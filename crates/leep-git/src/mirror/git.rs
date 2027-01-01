//! The git remote, driven through the system `git` binary so every transport
//! and credential helper git supports (https, ssh, `file://`) works without
//! Leep handling secrets itself.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use gix::ObjectId;

/// `text` with every URL's credential masked, so a remote URL that carries
/// a token never reaches a log line, the status file or a metric. The one
/// redaction the CLI and the server use too ([`leep_core::redact::text`]),
/// with its limits.
pub fn redact(text: &str) -> String {
    leep_core::redact::text(text)
}

/// How a push ended. A rejection is the remote refusing the update (not a
/// fast-forward, or a lease that did not match); anything else that is not
/// `Ok` is a transport or local failure worth retrying.
#[derive(Debug, PartialEq, Eq)]
pub enum PushOutcome {
    Ok,
    Rejected(String),
    /// The remote could not lock the ref: a lock file was left there, not a
    /// refusal ([`lock_left_behind`]). Holds the remote's own words.
    NotUpdated(String),
    Failed(String),
}

/// The remote's words when it could not write `git_ref` because a lock
/// file was left there (a git process that crashed, or one still running).
/// git's status line differs by version (see the test): 2.39 says
/// `(failed to update ref)` for a lock, a race (the ref moved or appeared
/// during the push) and a name clash alike; 2.52 and later say
/// `(reference already exists)` for a lock and for a create that lost a
/// race, and name the other races apart. A lock is what the remote's
/// `cannot lock ref '<ref>': Unable to create '...lock': File exists.` line
/// says, under any of those statuses. Without that line (2.52, for one,
/// sends none) only `(reference already exists)` for a ref the mirror read as
/// existing (`had`) is a lock: for a create it is a race, a refusal.
pub fn lock_left_behind(status: &str, stderr: &str, git_ref: &str, had: bool) -> Option<String> {
    let s = status.trim();
    let s = s.strip_prefix("[remote rejected]").unwrap_or(s).trim();
    let exists = s == "(reference already exists)";
    let lock_status = exists
        || matches!(
            s,
            "(failed to update ref)" | "(failed to update refs)" | "(failed to lock)"
        );
    if !lock_status {
        return None;
    }
    let want = format!("cannot lock ref '{git_ref}': Unable to create '");
    let line = stderr
        .lines()
        .map(|l| l.trim().trim_start_matches("remote:").trim())
        .find(|l| l.contains(&want) && l.ends_with(".lock': File exists."));
    match line {
        Some(l) => Some(l.to_string()),
        None if exists && had => Some(format!(
            "{s} for {git_ref}, which exists there (git's words for a lock file it \
             could not create)"
        )),
        None => None,
    }
}

/// The mirror's local bare repository and the remote it pushes to.
pub struct Remote {
    pub git_dir: PathBuf,
    url: String,
    timeout: Duration,
}

impl Remote {
    pub fn new(git_dir: &Path, url: &str, timeout: Duration) -> Remote {
        Remote {
            git_dir: git_dir.to_path_buf(),
            url: url.to_string(),
            timeout,
        }
    }

    /// The remote URL with any credentials removed.
    pub fn display_url(&self) -> String {
        redact(&self.url)
    }

    fn cmd(&self) -> Command {
        let mut c = Command::new("git");
        c.arg("--git-dir")
            .arg(&self.git_dir)
            // Never wait for a password on a terminal nobody is watching.
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GCM_INTERACTIVE", "never")
            .env("LC_ALL", "C")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        c
    }

    /// Run git with the configured timeout; `(success, stdout, stderr)`, with
    /// credentials redacted from both streams.
    fn run(&self, args: &[&str]) -> Result<(bool, String, String), String> {
        let mut child = self
            .cmd()
            .args(args)
            .spawn()
            .map_err(|e| format!("cannot run git: {e}"))?;
        let mut out = child.stdout.take().expect("piped");
        let mut err = child.stderr.take().expect("piped");
        let reader = std::thread::spawn(move || {
            let mut s = Vec::new();
            let _ = out.read_to_end(&mut s);
            s
        });
        let err_reader = std::thread::spawn(move || {
            let mut s = Vec::new();
            let _ = err.read_to_end(&mut s);
            s
        });
        let deadline = Instant::now() + self.timeout;
        let status = loop {
            match child.try_wait() {
                Ok(Some(s)) => break s,
                Ok(None) if Instant::now() >= deadline => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!(
                        "git {} timed out after {}s",
                        args.first().unwrap_or(&""),
                        self.timeout.as_secs()
                    ));
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(10)),
                Err(e) => return Err(format!("waiting for git: {e}")),
            }
        };
        let stdout = String::from_utf8_lossy(&reader.join().unwrap_or_default()).into_owned();
        let stderr = String::from_utf8_lossy(&err_reader.join().unwrap_or_default()).into_owned();
        Ok((status.success(), redact(&stdout), redact(stderr.trim())))
    }

    /// Current values of `refs`, and of every ref under one of `prefixes`
    /// (each ending in `/`), on the remote. Refs it does not have are absent
    /// from the map.
    pub fn ls_remote(
        &self,
        refs: &[String],
        prefixes: &[String],
    ) -> Result<BTreeMap<String, ObjectId>, String> {
        if refs.is_empty() && prefixes.is_empty() {
            return Ok(BTreeMap::new());
        }
        let globs: Vec<String> = prefixes.iter().map(|p| format!("{p}*")).collect();
        // A tag's `^{}` line, its commit when it is annotated, is listed
        // only when asked for by that name.
        let peeled: Vec<String> = refs
            .iter()
            .filter(|r| r.starts_with("refs/tags/"))
            .map(|r| format!("{r}^{{}}"))
            .collect();
        let mut args = vec!["ls-remote", "--", self.url.as_str()];
        args.extend(refs.iter().map(String::as_str));
        args.extend(peeled.iter().map(String::as_str));
        args.extend(globs.iter().map(String::as_str));
        let (ok, out, err) = self.run(&args)?;
        if !ok {
            return Err(format!(
                "git ls-remote {} failed: {err}",
                self.display_url()
            ));
        }
        parse_ls_remote(&out, refs, prefixes)
    }

    /// Fetch remote refs into `refs/leep-mirror/remote/...` so their commits
    /// are local (for ancestry checks and imports) and stay reachable.
    pub fn fetch(&self, refs: &[String]) -> Result<(), String> {
        if refs.is_empty() {
            return Ok(());
        }
        let specs: Vec<String> = refs
            .iter()
            .map(|r| format!("+{r}:{}", tracking_ref(r)))
            .collect();
        let mut args = vec![
            "fetch",
            "--quiet",
            "--no-tags",
            "--no-write-fetch-head",
            "--",
        ];
        args.push(&self.url);
        args.extend(specs.iter().map(String::as_str));
        let (ok, _, err) = self.run(&args)?;
        if ok {
            Ok(())
        } else {
            Err(format!("git fetch {} failed: {err}", self.display_url()))
        }
    }

    /// Push `new` to `git_ref`, never with a force flag. With `lease`, the
    /// update applies only if the remote ref is exactly that value (or absent
    /// for `Some(None)`), which allows a non-fast-forward update the caller
    /// has decided is safe; without it the remote accepts only a
    /// fast-forward. `new = None` deletes the ref and needs a lease.
    pub fn push(
        &self,
        git_ref: &str,
        new: Option<ObjectId>,
        lease: Option<Option<ObjectId>>,
        had: bool,
    ) -> Result<PushOutcome, String> {
        let spec = match new {
            Some(n) => format!("{n}:{git_ref}"),
            None => format!(":{git_ref}"),
        };
        let lease_arg = lease.map(|l| {
            format!(
                "--force-with-lease={git_ref}:{}",
                l.map(|o| o.to_string()).unwrap_or_default()
            )
        });
        let mut args = vec!["push", "--porcelain", "--no-verify"];
        if let Some(l) = &lease_arg {
            args.push(l);
        }
        args.push("--");
        args.push(&self.url);
        args.push(&spec);
        let (ok, out, err) = self.run(&args)?;
        // Porcelain: "<flag>\t<from>:<to>\t<summary>"; `!` is a rejection.
        let line = out
            .lines()
            .find(|l| l.split('\t').nth(1).is_some_and(|s| s.ends_with(git_ref)));
        Ok(match line {
            Some(l) if l.starts_with('!') => {
                let why = l.split('\t').nth(2).unwrap_or("rejected").to_string();
                match lock_left_behind(&why, &err, git_ref, had) {
                    Some(line) => PushOutcome::NotUpdated(line),
                    None if err.is_empty() => PushOutcome::Rejected(why),
                    None => PushOutcome::Rejected(format!("{why}: {}", last_line(&err))),
                }
            }
            Some(_) if ok => PushOutcome::Ok,
            _ if ok => PushOutcome::Ok,
            _ => PushOutcome::Failed(format!(
                "git push {} failed: {}",
                self.display_url(),
                last_line(&err)
            )),
        })
    }

    /// Is `a` an ancestor of (or equal to) `b`? Both must be local.
    pub fn is_ancestor(&self, a: ObjectId, b: ObjectId) -> Result<bool, String> {
        if a == b {
            return Ok(true);
        }
        let (a, b) = (a.to_string(), b.to_string());
        let mut c = self.cmd();
        let out = c
            .args(["merge-base", "--is-ancestor", &a, &b])
            .output()
            .map_err(|e| format!("cannot run git: {e}"))?;
        match out.status.code() {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => Err(format!(
                "git merge-base --is-ancestor {a} {b} failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )),
        }
    }

    /// Point a local ref at `oid`, so what the mirror wrote stays reachable
    /// if someone runs `git gc` in its repository.
    pub fn update_local_ref(&self, name: &str, oid: ObjectId) -> Result<(), String> {
        let (ok, _, err) = self.run(&["update-ref", name, &oid.to_string()])?;
        if ok {
            Ok(())
        } else {
            Err(format!("git update-ref {name} failed: {err}"))
        }
    }

    /// Remove a local ref (a no-op if it is absent).
    pub fn delete_local_ref(&self, name: &str) -> Result<(), String> {
        let (ok, _, err) = self.run(&["update-ref", "-d", name])?;
        if ok {
            Ok(())
        } else {
            Err(format!("git update-ref -d {name} failed: {err}"))
        }
    }

    /// Pack loose objects when git thinks it is worth it.
    pub fn gc_auto(&self) {
        let _ = self.run(&["gc", "--auto", "--quiet"]);
    }
}

/// Where a fetched remote ref is kept locally.
pub fn tracking_ref(git_ref: &str) -> String {
    format!(
        "refs/leep-mirror/remote/{}",
        git_ref.strip_prefix("refs/").unwrap_or(git_ref)
    )
}

fn last_line(s: &str) -> &str {
    s.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or(s)
}

/// `git ls-remote` output, kept to `refs` and the refs under `prefixes`.
/// An annotated tag is listed twice: the tag object, then its commit on a
/// `^{}` line. The commit is kept, as it is what Leep exports a tag to, so
/// a tag someone made with `git tag -a` on the same commit is in sync.
fn parse_ls_remote(
    out: &str,
    refs: &[String],
    prefixes: &[String],
) -> Result<BTreeMap<String, ObjectId>, String> {
    let mut found = BTreeMap::new();
    let mut peeled = Vec::new();
    for line in out.lines() {
        let Some((sha, name)) = line.split_once('\t') else {
            continue;
        };
        let (name, is_peeled) = match name.strip_suffix("^{}") {
            Some(base) => (base, true),
            None => (name, false),
        };
        // ls-remote matches patterns against the tail of each name.
        if refs.iter().any(|r| r == name) || prefixes.iter().any(|p| name.starts_with(p.as_str())) {
            let oid = ObjectId::from_hex(sha.as_bytes())
                .map_err(|e| format!("bad ls-remote line {line:?}: {e}"))?;
            if is_peeled {
                peeled.push((name.to_string(), oid));
            } else {
                found.insert(name.to_string(), oid);
            }
        }
    }
    for (name, oid) in peeled {
        if name.starts_with("refs/tags/") && found.contains_key(&name) {
            found.insert(name, oid);
        }
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What real git says (`git push --porcelain`, local bare remote) for a
    /// lock file left on the remote and for what is not one: 2.39.5, 2.52.0
    /// and 2.56.1. Each case: status, the remote's line (or none), whether
    /// the ref existed, and whether it is a lock.
    #[test]
    fn only_a_lock_file_left_on_the_remote_is_not_updated() {
        let lock = "remote: error: cannot lock ref 'refs/heads/main': Unable to create \
                    '/srv/r.git/./refs/heads/main.lock': File exists.        \n\
                    remote: \n\
                    remote: Another git process seems to be running in this repository, e.g.\n\
                    error: failed to push some refs to '/srv/r.git'\n";
        let moved = "remote: error: cannot lock ref 'refs/heads/main': is at \
                     683d5af02e2b437e781c6f00ce838dea55a6af7c but expected \
                     71e71c7f5cf2288ac0bea70d7adbdc98dbcbaa47        \n";
        let appeared =
            "remote: error: cannot lock ref 'refs/heads/main': reference already exists\n";
        let clash = "remote: error: cannot lock ref 'refs/heads/main': 'refs/heads/main/x' \
                     exists; cannot create 'refs/heads/main'        \n";
        let none = "error: failed to push some refs to '/srv/r.git'\n";
        let rejected = "[remote rejected] (failed to update ref)";
        let exists = "[remote rejected] (reference already exists)";
        let cases: &[(&str, &str, &str, bool, bool)] = &[
            // 2.39.5: one status for all; the line tells.
            ("2.39 lock, update", rejected, lock, true, true),
            ("2.39 lock, create", rejected, lock, false, true),
            ("2.39 moved", rejected, moved, true, false),
            ("2.39 appeared", rejected, appeared, false, false),
            ("2.39 name clash", rejected, clash, false, false),
            ("2.39 no line", rejected, none, true, false),
            // 2.52.0: no line at all.
            ("2.52 lock, update or delete", exists, none, true, true),
            ("2.52 lock or race, create", exists, none, false, false),
            (
                "2.52 moved",
                "[remote rejected] (incorrect old value provided)",
                none,
                true,
                false,
            ),
            (
                "2.52 name clash",
                "[remote rejected] (refname conflict)",
                none,
                false,
                false,
            ),
            // 2.56.1: the 2.52 statuses and the line again.
            ("2.56 lock, update", exists, lock, true, true),
            ("2.56 lock, create", exists, lock, false, true),
            ("2.56 appeared", exists, appeared, false, false),
            (
                "2.56 moved",
                "[remote rejected] (incorrect old value provided)",
                moved,
                true,
                false,
            ),
            (
                "2.56 name clash",
                "[remote rejected] (refname conflict)",
                clash,
                false,
                false,
            ),
            // A whole transaction that failed.
            (
                "transaction, lock",
                "[remote rejected] (failed to update refs)",
                lock,
                true,
                true,
            ),
            // Refusals, whatever the line says.
            (
                "hook",
                "[remote rejected] (pre-receive hook declined)",
                lock,
                true,
                false,
            ),
            (
                "protected",
                "[remote rejected] (protected branch hook declined)",
                lock,
                true,
                false,
            ),
            (
                "fast-forward",
                "[rejected] (non-fast-forward)",
                lock,
                true,
                false,
            ),
            ("lease", "[rejected] (stale info)", lock, true, false),
            (
                "hook words",
                "[remote rejected] (failed to update ref because a hook said no)",
                lock,
                true,
                false,
            ),
        ];
        for (what, status, err, had, is_lock) in cases {
            let got = lock_left_behind(status, err, "refs/heads/main", *had);
            assert_eq!(got.is_some(), *is_lock, "{what}: {got:?}");
        }
        assert_eq!(
            lock_left_behind(rejected, lock, "refs/heads/main", true).as_deref(),
            Some(
                "error: cannot lock ref 'refs/heads/main': Unable to create \
                 '/srv/r.git/./refs/heads/main.lock': File exists."
            )
        );
        // Another ref's lock is not this ref's.
        assert_eq!(
            lock_left_behind(rejected, lock, "refs/heads/ma", true),
            None
        );
        assert_eq!(lock_left_behind(exists, lock, "refs/heads/ma", false), None);
    }

    /// An annotated tag counts as the commit it names; a lightweight tag and
    /// a branch as listed; refs not asked for are left out.
    #[test]
    fn ls_remote_peels_annotated_tags() {
        let (tag, commit, light, branch) = (
            "1111111111111111111111111111111111111111",
            "2222222222222222222222222222222222222222",
            "3333333333333333333333333333333333333333",
            "4444444444444444444444444444444444444444",
        );
        let out = format!(
            "{branch}\trefs/heads/main\n\
             {tag}\trefs/tags/v1\n\
             {commit}\trefs/tags/v1^{{}}\n\
             {light}\trefs/tags/v2\n\
             {tag}\trefs/tags/other\n\
             {commit}\trefs/tags/other^{{}}\n"
        );
        let refs = ["refs/heads/main", "refs/tags/v1", "refs/tags/v2"].map(String::from);
        let found = parse_ls_remote(&out, &refs, &[]).unwrap();
        let hex = |n: &str| found.get(n).map(|o| o.to_string());
        assert_eq!(hex("refs/heads/main").as_deref(), Some(branch));
        assert_eq!(hex("refs/tags/v1").as_deref(), Some(commit));
        assert_eq!(hex("refs/tags/v2").as_deref(), Some(light));
        assert_eq!(found.len(), 3);
    }

    #[test]
    fn redact_strips_credentials_from_urls() {
        assert_eq!(
            redact("fatal: https://bot:ghp_secret@github.com/o/r.git not found"),
            "fatal: https://***@github.com/o/r.git not found"
        );
        assert_eq!(
            redact("ssh://git@example.com:22/r and https://h/x"),
            "ssh://***@example.com:22/r and https://h/x"
        );
        assert_eq!(redact("file:///var/tmp/r.git"), "file:///var/tmp/r.git");
        assert_eq!(redact("no url here"), "no url here");
        // A raw `/` in a password (malformed, but sent as typed) is still
        // hidden: the one redaction reads to the last `@`.
        let out = redact("push to https://u:PW/X@h/repo failed");
        assert!(!out.contains("PW"), "{out}");
    }

    #[test]
    fn tracking_refs_live_under_the_mirror_namespace() {
        assert_eq!(
            tracking_ref("refs/heads/main"),
            "refs/leep-mirror/remote/heads/main"
        );
        assert_eq!(
            tracking_ref("refs/tags/v1"),
            "refs/leep-mirror/remote/tags/v1"
        );
    }
}
