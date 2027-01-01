//! One module per command family. Commands return the process exit code.

pub mod agent;
pub mod amend;
pub mod apply;
pub mod auth;
pub mod auth_device;
pub mod bisect;
pub mod branch;
pub mod cache;
pub mod checkout;
pub mod checks;
pub mod clone;
pub mod commit;
pub mod completions;
pub mod config;
pub mod context;
pub mod diff;
pub mod diff_functions;
pub mod env;
pub mod files;
pub mod history;
pub mod init;
pub mod init_keep;
pub mod integrate;
pub mod keygen;
pub mod land;
pub mod land_check;
pub mod log_lines;
pub mod merge;
pub mod note;
pub mod pick;
pub mod rebase;
pub mod reflog;
pub mod reset;
pub mod resolve;
pub mod restack;
pub mod restore;
pub mod review;
pub mod review_range;
pub mod review_request;
pub mod review_show;
pub mod saved;
pub mod search;
pub mod session;
pub mod squash;
pub mod squash_plan;
pub mod stash;
pub mod status;
pub mod upgrade;
pub mod watch;
pub mod workspace;

use leep_core::outln;
use leep_core::ChangesetId;
use serde::Serialize;

use crate::cache::Cache;
use crate::client::Client;
use crate::error::{CliError, ErrorKind, Result};
use crate::state::WorkCopy;

/// `@` in a working copy that has no changeset yet (an empty repository).
fn no_base() -> CliError {
    CliError::user("`@` names nothing yet: this working copy has no base changeset").with_hint(
        "commit something first (`leep commit -m MSG`), or name a ref or id instead of `@`",
    )
}

/// Everything a working-copy command needs.
pub struct Ctx {
    pub wc: WorkCopy,
    pub client: Client,
    pub cache: Cache,
    pub json: bool,
}

/// The refusal while a checkout to `id` is cut off part-way: the command it
/// was part of, and the one line that finishes it.
pub(crate) fn cut_off_checkout(
    id: ChangesetId,
    by: Option<&crate::state::MaterializingFor>,
) -> CliError {
    let short = crate::fmt::short(id);
    let word = log_lines::shell_word;
    match by.map(|b| (b.command.as_str(), b.target_ref.as_deref())) {
        Some(("switch", Some(to))) => CliError::user(format!(
            "a `leep switch {}` was interrupted and the working copy is part-way to {short}",
            word(to)
        ))
        .with_hint(format!(
            "`leep switch {}` finishes it: it writes the rest of the files and moves this \
             working copy to {}; it refuses a file changed since rather than overwrite it",
            word(to),
            crate::fmt::one_line(to)
        )),
        Some(("sync", _)) => CliError::user(format!(
            "a `leep sync` was interrupted and the working copy is part-way to {short}"
        ))
        .with_hint(
            "`leep sync` finishes it; it refuses a file changed since rather than overwrite it",
        ),
        Some(("land", _)) => CliError::user(format!(
            "a `leep land` was interrupted while it moved the working copy to the landed \
             changeset {short}"
        ))
        .with_hint(
            "`leep land` finishes that move and lands nothing again; it refuses a file \
             changed since rather than overwrite it",
        ),
        Some(_) => CliError::user(format!(
            "a checkout of {short} was interrupted and the working copy is part-way there"
        ))
        .with_hint(format!(
            "`leep checkout {id}` finishes it (`--force` to discard changes made since)"
        )),
        // Written by an older leep, which did not say what it was part of.
        None => CliError::user(format!(
            "a checkout of {short} was interrupted and the working copy is part-way \
             there; run `leep checkout {id}` to finish it (`--force` to discard \
             changes made since), or run again the `leep sync` or `leep land` it \
             was part of"
        )),
    }
}

impl Ctx {
    /// Refuse to start something new while a merge, cherry-pick or revert
    /// waits for its commit. Finishing or aborting it is the way out.
    pub fn refuse_in_progress(&self) -> Result<()> {
        self.refuse_restacking()?;
        self.refuse_interrupted()?;
        let state = &self.wc.state;
        if let Some(m) = &state.merge_in_progress {
            return Err(CliError::conflict(format!(
                "a merge of {} is in progress; resolve the conflicts and `leep commit`, \
                 or `leep merge --abort`",
                crate::fmt::short(m.other)
            )));
        }
        if let Some(p) = &state.pick_in_progress {
            let (what, abort) = if p.revert {
                ("revert", "leep revert --abort")
            } else {
                ("cherry-pick", "leep cherry-pick --abort")
            };
            return Err(CliError::conflict(format!(
                "a {what} of {} is in progress; resolve the conflicts and `leep commit`, \
                 or `{abort}`",
                crate::fmt::short(p.from)
            )));
        }
        // A land resolution leaves no files to lose in a full copy, but in
        // a sparse one its changes outside live only in the record, which
        // a sync, stash or move would drop (ADR 0145).
        if let (Some(r), Some(open)) = (&state.resolving, &state.sparse_open) {
            if state.base == Some(r.onto) && !open.outside.is_empty() {
                let tip = r.from.first().map(|t| crate::fmt::short(*t));
                return Err(CliError::conflict(format!(
                    "a land on {} is being resolved here, and {} outside this sparse \
                     checkout belong to it, recorded only until its commit",
                    crate::fmt::one_line(&r.target_ref),
                    crate::fmt::plural(open.outside.len(), "change")
                ))
                .with_hint(match tip {
                    Some(t) => format!(
                        "resolve the conflicts and `leep commit`, or go back to the stack \
                         with `leep reset --hard --force {t}`"
                    ),
                    None => "resolve the conflicts and `leep commit`".to_string(),
                }));
            }
        }
        Ok(())
    }

    /// Refuse while a `leep restack` is stopped here: the base is one of its
    /// copies, which no ref holds yet. Every command that moves the base,
    /// lands, or starts another merge or pick calls this, the forced and
    /// hard ones too; `leep commit` (the resolution) and `resolve` do not.
    pub fn refuse_restacking(&self) -> Result<()> {
        let Some(r) = &self.wc.state.restack else {
            return Ok(());
        };
        let st = &self.wc.state;
        let stopped = format!(
            "a restack of {} as {} is stopped here, on copies no ref holds yet",
            crate::fmt::one_line(&r.branch),
            crate::fmt::one_line(&r.name)
        );
        // Cut off while it wrote files, or while it went back: `--continue`
        // cannot go on from a mix, so only the abort is named.
        if r.aborting.is_some() {
            return Err(
                CliError::conflict(format!("{stopped}, and an abort of it was cut off"))
                    .with_hint("`leep restack --abort` runs the abort again to the end"),
            );
        }
        if st.overlaying.is_some() || st.materializing.is_some() {
            let paths = st
                .overlaying
                .as_ref()
                .map(|o| format!(" {}", crate::fmt::few(&o.paths)))
                .unwrap_or_default();
            return Err(CliError::conflict(format!(
                "{stopped}, and it was cut off while writing{paths}; they may be a mix of \
                 before and after"
            ))
            .with_hint(format!(
                "`leep restack --abort` puts the files back as {} has them, keeps every \
                 other change and gives the restack up; then run `leep restack` again",
                crate::fmt::one_line(&r.branch)
            )));
        }
        // Every copy made: it stopped making the ref (its answer lost, or
        // cut off), and there is no conflict to name.
        if r.publishing() {
            return Err(CliError::conflict(format!(
                "{stopped}: every copy is made, and making {} did not finish",
                crate::fmt::one_line(&r.name)
            ))
            .with_hint(
                "`leep restack --continue` finishes it: it looks at the ref and makes it only \
                 if it is not there; or `leep restack --abort` to go back to where it began",
            ));
        }
        Err(CliError::conflict(stopped).with_hint(
            "resolve any conflicts (`leep commit` records the resolution), then `leep \
             restack --continue`; or `leep restack --abort` to go back to where it began",
        ))
    }

    /// Refuse to record or move history while a bisect has the working copy
    /// on a candidate: a commit there would be made on an old changeset.
    pub fn refuse_bisecting(&self) -> Result<()> {
        if crate::bisect::in_progress(&self.wc.root) {
            return Err(CliError::user(
                "a bisect is in progress and the working copy is on one of its candidates; \
                 `leep bisect reset` ends it",
            )
            .with_hint(
                "`leep bisect reset` returns to the base and target ref the bisect started at",
            ));
        }
        Ok(())
    }

    /// Refuse while a checkout was cut off part-way: the files are a mix of
    /// two changesets, so status and commit would misreport them.
    pub fn refuse_interrupted(&self) -> Result<()> {
        // Cut off during a restack: only its own --abort goes on from there
        // (a checkout is refused while it is stopped).
        let st = &self.wc.state;
        if st.restack.as_ref().is_some_and(|r| r.aborting.is_some())
            || (st.restack.is_some() && (st.overlaying.is_some() || st.materializing.is_some()))
        {
            self.refuse_restacking()?;
        }
        self.refuse_overlaying()?;
        match self.wc.state.materializing {
            Some(id) => Err(cut_off_checkout(
                id,
                self.wc.state.materializing_for.as_ref(),
            )),
            None => Ok(()),
        }
    }

    /// Refuse while a command that writes files over the working copy was
    /// cut off part-way (`overlaying`).
    pub fn refuse_overlaying(&self) -> Result<()> {
        if let Some(o) = &self.wc.state.overlaying {
            // A restack's stop: its own refusal names `leep restack --abort`.
            self.refuse_restacking()?;
            // A merge, pick or revert with nothing to stop on is recorded
            // only with its writes (`clean_op`), and given up the same way.
            let op = self.wc.state.stopped_op().or(self.wc.state.clean_cut_off());
            if let (Some(op), true) = (op, o.aborting) {
                return Err(CliError::user(format!(
                    "an abort of a {op} was cut off while putting back {}",
                    crate::fmt::few(&o.paths)
                ))
                .with_hint(format!(
                    "`leep {op} --abort` runs it again to the end; it keeps any of them \
                     edited since"
                )));
            }
            if let Some(op) = op {
                return Err(CliError::user(format!(
                    "a {op} was cut off while writing {}; they may be a mix of before and after",
                    crate::fmt::few(&o.paths)
                ))
                .with_hint(format!(
                    "`leep {op} --abort` puts them back as the base has them and keeps every \
                     other change (one of them edited since is kept as it is); then run the \
                     {op} again"
                )));
            }
            if let Some(r) = &o.resume {
                return Err(CliError::user(format!(
                    "a `leep {}` was cut off while writing {}: each holds what it held \
                     before or what the {} was writing there",
                    r.by,
                    crate::fmt::few(&o.paths),
                    r.by
                ))
                .with_hint(format!(
                    "`leep {}` run again finishes it and keeps your uncommitted changes; \
                     `leep sync --abort` puts back the base and your changes instead. A file \
                     you changed since is kept with `leep saved` before it is written. Your \
                     changes as they were before it are also on the server as snapshot {} \
                     while the server keeps it (`leep restore --source {} PATH`)",
                    r.by, r.snapshot, r.snapshot
                )));
            }
            let (back, has) = match o.base {
                Some(b) => (b.to_string(), "the base has".to_string()),
                None => {
                    let r = self.wc.config.target_ref.clone();
                    (r.clone(), format!("the head of {r} has"))
                }
            };
            return Err(CliError::user(format!(
                "a command that writes files (merge, rebase, cherry-pick, revert, stash \
                 apply, sync, land or apply) was cut off while writing {}; they may be a \
                 mix of before and after, and a merge or pick it made is not recorded",
                crate::fmt::few(&o.paths)
            ))
            .with_hint(format!(
                "`leep checkout --force {back}` puts every file back as {has} it, \
                 and it also drops every other uncommitted edit in the working copy, \
                 not only these files; it keeps a copy of each first (not of a file over \
                 64 MiB, which it names), which `leep saved` lists and `leep saved restore N` brings back (`leep diff \
                 --stat` lists every file that differs from the base). Files among \
                 these that the base does not have stay; delete them. Then run the \
                 command again"
            )));
        }
        Ok(())
    }

    pub fn require_clean(&self) -> Result<()> {
        self.require_clean_or(None)
    }

    /// What a merge, cherry-pick or revert refuses before it starts: an
    /// operation in progress or cut off, and conflicts. Uncommitted changes
    /// are looked at once the paths it writes are known
    /// ([`crate::overlay::keep_aside`], ADR 0019), with this status.
    pub fn status_for_operation(&self) -> Result<crate::status::Status> {
        self.refuse_in_progress()?;
        let st = crate::status::status(&self.wc)?;
        st.refuse_conflicts()?;
        Ok(st)
    }

    /// [`Ctx::require_clean`] for a command with its own way past the
    /// refusal (`checkout --force`), which the hint then names. Only such a
    /// command names one: the others have no flag that drops the changes.
    pub fn require_clean_or(&self, way: Option<&str>) -> Result<()> {
        self.refuse_in_progress()?;
        let st = crate::status::status(&self.wc)?;
        st.refuse_conflicts()?;
        if st.is_clean() {
            return Ok(());
        }
        let hint = match way {
            Some(w) => format!(
                "`leep status` lists them; `leep commit -m MSG` records them, `leep stash` \
                 sets them aside, or {w}"
            ),
            None => "`leep status` lists them; `leep commit -m MSG` records them, or \
                     `leep stash` sets them aside"
                .to_string(),
        };
        Err(CliError::user(
            "working copy has uncommitted changes, and this command would overwrite them",
        )
        .with_hint(hint))
    }

    pub fn remote(&self) -> Remote<'_> {
        Remote {
            client: &self.client,
            cache: &self.cache,
            base: self.wc.state.base,
            target_ref: &self.wc.config.target_ref,
            json: self.json,
        }
    }
}

/// A revision as a read asks for it (see [`Remote::head`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Head {
    Id(ChangesetId),
    /// `sent` is what the server is asked to resolve: `rev` with `@`
    /// replaced by the working copy's base.
    Rev {
        sent: String,
        rev: String,
    },
}

/// The hint for a git-style `HEAD` revision, which Leep spells `@`:
/// `suffix` is what followed it (`~1`, `^`, `~3`), kept in the example.
pub(crate) fn head_hint(suffix: &str) -> String {
    match suffix {
        "" | "~1" | "^" => "Leep has no HEAD: `@` is the working copy's base, and `@~1` \
                            (or `@^`) its parent"
            .to_string(),
        _ => format!("Leep has no HEAD: `@` is the working copy's base, so use `@{suffix}`"),
    }
}

/// What read-only server queries need; works without a working copy.
pub struct Remote<'a> {
    pub client: &'a Client,
    pub cache: &'a Cache,
    pub base: Option<ChangesetId>,
    pub target_ref: &'a str,
    pub json: bool,
}

impl Remote<'_> {
    /// `@` = working copy base; 64-hex = id; otherwise a ref or tag name,
    /// then a short id of 4 or more hex digits (ADR 0035). A ref wins over a
    /// short id that spells the same. Any of them may carry git-style `~N` /
    /// `^N` suffixes, which the server walks (ADR 0064); `@` is replaced by
    /// its id before the suffix is sent.
    pub fn resolve(&self, rev: &str) -> Result<ChangesetId> {
        let (base, suffix) = leep_core::revision::split(rev);
        if base == "@" {
            let id = self.base.ok_or_else(no_base)?;
            if suffix.is_empty() {
                return Ok(id);
            }
            return self.client.resolve(&format!("{id}{suffix}"));
        }
        if rev.len() == 64 {
            if let Ok(id) = rev.parse::<ChangesetId>() {
                return Ok(id);
            }
        }
        match self.client.resolve_rev(rev) {
            Ok((id, _)) => Ok(id),
            Err(e) if e.kind() == ErrorKind::NotFound && base == "HEAD" => {
                Err(e.with_hint(head_hint(suffix)))
            }
            Err(e) if e.kind() == ErrorKind::NotFound && suffix.is_empty() => Err(e.with_hint(
                "`leep refs` lists branches and tags, `leep log` shows changeset ids; \
                 a short id needs at least 4 hex digits",
            )),
            Err(e) => Err(e),
        }
    }

    /// What to ask the server for in place of resolving `rev` first: the
    /// id when it is known here, else the revision, which a server since
    /// ADR 0082 resolves in the same request. `None` is
    /// [`Remote::resolve_default`]'s default.
    pub fn head(&self, rev: Option<&str>) -> Result<Head> {
        let rev = match (rev, self.base) {
            (Some(r), _) => r,
            (None, Some(b)) => return Ok(Head::Id(b)),
            (None, None) => self.target_ref,
        };
        let (base, suffix) = leep_core::revision::split(rev);
        if base == "@" {
            let id = self.base.ok_or_else(no_base)?;
            if suffix.is_empty() {
                return Ok(Head::Id(id));
            }
            return Ok(Head::Rev {
                sent: format!("{id}{suffix}"),
                rev: rev.to_string(),
            });
        }
        if rev.len() == 64 {
            if let Ok(id) = rev.parse::<ChangesetId>() {
                return Ok(Head::Id(id));
            }
        }
        Ok(Head::Rev {
            sent: rev.to_string(),
            rev: rev.to_string(),
        })
    }

    /// `ask` of `head`: of its id, or of the revision itself. If the server
    /// refuses the revision (400 from a server before ADR 0082, which takes
    /// only ids, or 404 for a short id or a typo), the revision is resolved
    /// as [`Remote::resolve`] does, with its hints, and asked again by id.
    pub fn ask<T>(&self, head: &Head, ask: impl Fn(&str) -> Result<T>) -> Result<T> {
        match head {
            Head::Id(id) => ask(&id.to_string()),
            Head::Rev { sent, rev } => match ask(sent) {
                Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::User) => {
                    ask(&self.resolve(rev)?.to_string())
                }
                r => r,
            },
        }
    }

    /// Default revision: the working copy base, else the target ref.
    pub fn resolve_default(&self, rev: Option<&str>) -> Result<ChangesetId> {
        match rev {
            Some(r) => self.resolve(r),
            None => match self.base {
                Some(b) => Ok(b),
                None => self.resolve(self.target_ref),
            },
        }
    }
}

pub fn print_json<T: Serialize>(v: &T) -> Result<()> {
    outln!("{}", serde_json::to_string_pretty(v)?);
    Ok(())
}

/// Print the `--json` answer of a command that ends with `code`. An exit 5
/// answer ends with `conflicted_count`, the paths `wc` records as in
/// conflict now; any other is printed as [`print_json`] does.
pub fn print_answer<T: Serialize>(v: &T, code: i32, wc: &WorkCopy) -> Result<()> {
    let text = serde_json::to_string_pretty(v)?;
    outln!(
        "{}",
        crate::answer::for_exit(text, code, || wc.conflicted_count())
    );
    Ok(())
}

/// The message from repeated `-m`, joined as git does: each value is a
/// paragraph, separated by a blank line, so `-m SUBJECT -m BODY` works.
/// One value is kept as given; with several, trailing whitespace of each is
/// trimmed and empty ones are dropped, so no paragraph break doubles up.
/// `None` when no `-m` was given.
pub fn paragraphs(parts: &[String]) -> Option<String> {
    match parts {
        [] => None,
        [one] => Some(one.clone()),
        _ => Some(
            parts
                .iter()
                .map(|p| p.trim_end())
                .filter(|p| !p.is_empty())
                .collect::<Vec<_>>()
                .join("\n\n"),
        ),
    }
}

/// The message in the file `path` (`-`: stdin), for `-F`. An empty one is
/// refused: the file was meant to hold a message.
pub fn message_file(path: &std::path::Path) -> Result<String> {
    use std::io::Read;
    let (bytes, name) = if path.as_os_str() == "-" {
        let mut b = Vec::new();
        std::io::stdin().read_to_end(&mut b)?;
        (b, "stdin".to_string())
    } else {
        let name = path.display().to_string();
        let b = std::fs::read(path)
            .map_err(|e| CliError::user(format!("cannot read the message file {name}: {e}")))?;
        (b, name)
    };
    let text = String::from_utf8(bytes)
        .map_err(|_| CliError::user(format!("the message in {name} is not UTF-8")))?;
    let text = text.trim_end();
    if text.is_empty() {
        return Err(CliError::user(format!("the message in {name} is empty")));
    }
    Ok(text.to_string())
}

#[cfg(test)]
mod tests {
    use super::paragraphs;

    fn p(parts: &[&str]) -> Option<String> {
        paragraphs(&parts.iter().map(|s| s.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn repeated_messages_become_paragraphs() {
        assert_eq!(p(&[]), None);
        assert_eq!(p(&["only\n"]), Some("only\n".into()));
        assert_eq!(p(&[""]), Some(String::new()));
        assert_eq!(p(&["cli: x", "why"]), Some("cli: x\n\nwhy".into()));
        assert_eq!(
            p(&["cli: x\n", "", "a\nb\n\n", "c"]),
            Some("cli: x\n\na\nb\n\nc".into())
        );
    }
}
