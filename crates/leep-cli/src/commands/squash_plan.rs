//! What `leep land --squash` makes, read from the server alone: the base
//! the squash starts from and the changes it holds, or why it must not be
//! made. Nothing here reads or writes a working copy, so a client without
//! one (leep-mcp) makes the squash the CLI makes. What it says along the
//! way goes to `say`, the CLI's stderr.

use std::collections::{BTreeMap, BTreeSet};

use leep_core::api::{DiffEntry, MergeBaseResponse};
use leep_core::{Changeset, ChangesetId, FileChange, RepoPath};

use super::review_range::{landing_range, Range, RANGE_CAP};
use super::Remote;
use crate::client::LogQuery;
use crate::error::{CliError, ErrorKind, Result};
use crate::fmt::{one_line, short};
use crate::held_squash::RevertedSquash;
use crate::overlay::contained_by;
use crate::stacked::sh_word;

/// A squash of `branch`, whose head is `tip`, onto `target`.
#[derive(Clone, Copy)]
pub struct Want<'a> {
    pub branch: &'a str,
    pub tip: ChangesetId,
    pub target: &'a str,
    /// Refuse when `target` has moved past what `branch` holds.
    pub exact: bool,
    /// Start from the plain merge base even when `target` holds part of
    /// `branch` as a squash.
    pub against_old_base: bool,
}

/// What [`plan`] found.
pub enum Plan {
    Squash(Box<Squash>),
    /// A squash would land a changeset that changes nothing.
    Already {
        head: ChangesetId,
        why: Already,
    },
}

/// The squash to make: one changeset on `base` with `changes`.
pub struct Squash {
    /// The target's head the plan read.
    pub head: ChangesetId,
    pub base: ChangesetId,
    pub changes: BTreeMap<RepoPath, FileChange>,
    /// The branch's own changesets, for the trailers and the other refs.
    pub range: Range,
    pub squashes_counted: Option<bool>,
    /// What the target showed it holds of the branch, for a refusal of the
    /// land.
    pub shown: Option<Shown>,
}

/// Why [`plan_why`] refused, for a client that words its own way on (an
/// agent through leep-mcp has no working copy for the CLI's commands). The
/// CLI's words stay in `error`.
pub struct Refusal {
    pub why: Refused,
    pub error: CliError,
}

/// The kinds of [`Refusal`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refused {
    /// The target holds all of the branch as a squash (`squash`, when it is
    /// known): the branch landed before, and the target has changed or
    /// undone some of its files since.
    HeldWhole { squash: Option<ChangesetId> },
    /// The target holds the branch up to `held` as `squash` (each when it
    /// is known): a merge of the target can bring back what the branch has
    /// undone of that part since.
    HeldInPart {
        held: Option<ChangesetId>,
        squash: Option<ChangesetId>,
    },
    /// The branch must take in the target first, by a merge.
    MergeFirst,
    /// Anything else: a missing ref, no shared history, no change, a
    /// failed read.
    Other,
}

impl From<CliError> for Box<Refusal> {
    fn from(error: CliError) -> Self {
        Refused::Other.with(error)
    }
}

impl Refused {
    fn with(self, error: CliError) -> Box<Refusal> {
        Box::new(Refusal { why: self, error })
    }
}

/// Every check a squash needs before it is made, so a refusal leaves
/// nothing behind. The branch's head on the server is checked apart, by
/// [`check_at_branch_head`].
pub fn plan(r: &Remote, say: &dyn Fn(&str), want: &Want) -> Result<Plan> {
    plan_why(r, say, want).map_err(|f| f.error)
}

/// [`plan`], with the kind of a refusal.
pub fn plan_why(
    r: &Remote,
    say: &dyn Fn(&str),
    want: &Want,
) -> std::result::Result<Plan, Box<Refusal>> {
    let Want {
        branch,
        tip,
        target,
        exact,
        against_old_base,
    } = *want;
    let head = r.client.get_ref(target)?.target.ok_or_else(|| {
        CliError::not_found(format!("ref {target} does not exist"))
            .with_hint("`leep refs` lists the refs there are")
    })?;
    let found = r.client.merge_base_counting(&tip, &head)?;
    let base = found.base.ok_or_else(|| {
        CliError::user(format!("{branch} shares no history with {target}"))
            .with_hint("`leep land` takes only work that started from the ref it lands on")
    })?;
    // Before --exact can refuse: a target that moved by landing this very
    // branch has nothing to take from it.
    if base == tip {
        return Ok(Plan::Already {
            head,
            why: Already::InHistory,
        });
    }
    let diff = r.client.diff(Some(&base), &tip, None)?;
    let changed: BTreeSet<RepoPath> = diff.entries.iter().map(|e| e.path.clone()).collect();
    if base != head && !changed.is_empty() && holds(r, head, tip, &changed)? {
        let why = Already::HasFiles(landed_as(r, head, base, tip, &changed)?);
        return Ok(Plan::Already { head, why });
    }
    let shown = match base != head && !against_old_base {
        true => squashed_below(r, say, &found, tip, head, base, branch, target)?,
        false => None,
    };
    let base = fork(r, say, branch, tip, target, head, base, exact, shown)?;
    if diff.entries.is_empty() {
        return Err(
            CliError::nothing_to_do(format!("nothing to land: {branch} changes no file")).into(),
        );
    }
    let range = landing_range(r, tip, target)?;
    Ok(Plan::Squash(Box::new(Squash {
        head,
        base,
        changes: squash_changes(diff.entries),
        range,
        squashes_counted: found.squashes_counted,
        shown,
    })))
}

/// Whether `at` has every path in `changed` as `tip` has it: content, kind
/// and absence. One whole diff of `at` against `tip`, every page of it;
/// a squash pays it once when its target has moved.
fn holds(
    r: &Remote,
    at: ChangesetId,
    tip: ChangesetId,
    changed: &BTreeSet<RepoPath>,
) -> Result<bool> {
    let diff = r.client.diff(Some(&at), &tip, None)?;
    Ok(!diff.entries.iter().any(|e| changed.contains(&e.path)))
}

/// Changesets of the target looked at to name the one that landed a branch.
const NAME_WALK: usize = 200;
/// Of those, the ones that touch the branch's paths that are checked.
const NAME_CHECKS: usize = 8;

/// The changeset on the target that made `changed` what `tip` has: in the
/// log's order from `head` (newest generation first, up to `base` or
/// [`NAME_WALK`] entries), the first that touches them, holds them, and
/// whose first parent does not. A squash landed once, or the copy of the
/// branch's head when it landed commit by commit. `None` when the walk
/// does not find it within its bounds; the caller then names none, never
/// a wrong one. Up to two diffs per changeset checked.
fn landed_as(
    r: &Remote,
    head: ChangesetId,
    base: ChangesetId,
    tip: ChangesetId,
    changed: &BTreeSet<RepoPath>,
) -> Result<Option<ChangesetId>> {
    let log = r.client.log_all(&head, &LogQuery::default(), NAME_WALK)?;
    let touching = log
        .entries
        .iter()
        .take_while(|e| e.id != base)
        .filter(|e| e.changeset.changes.keys().any(|p| changed.contains(p)))
        .take(NAME_CHECKS);
    for e in touching {
        if !holds(r, e.id, tip, changed)? {
            continue;
        }
        match e.changeset.parents.first() {
            Some(p) if holds(r, *p, tip, changed)? => continue,
            _ => return Ok(Some(e.id)),
        }
    }
    Ok(None)
}

/// The changes a squash of the diff from its parent to the branch's head
/// records, where it is made and where it is checked alike.
pub fn squash_changes(entries: Vec<DiffEntry>) -> BTreeMap<RepoPath, FileChange> {
    entries
        .into_iter()
        .map(|e| {
            let change = match e.new {
                Some(f) => FileChange::Modify {
                    content: f.content,
                    kind: f.kind,
                    size: f.size,
                },
                None => FileChange::Delete,
            };
            (e.path, change)
        })
        .collect()
}

/// Why there is nothing to land. The two differ when the target has since
/// changed the branch's files back: then only the second lands again.
pub enum Already {
    /// The branch's head is in the target's history. What the target did
    /// after it, a revert included, stands: a land must not undo it.
    InHistory,
    /// The target has every file the branch changes as its head has it;
    /// the changeset that put them there, when it is found.
    HasFiles(Option<ChangesetId>),
}

/// Store the squash with the claim that it holds `tip` (ADR 0129), so a
/// branch stacked on `tip` merges the target cleanly after it lands. A
/// server that refuses the claim (a squash that would hold too much) or
/// does not know claims still gets the squash, and the user is told what
/// it means: such a branch merges against the squash's parent.
pub fn create_claiming(
    r: &Remote,
    say: &dyn Fn(&str),
    cs: &Changeset,
    tip: ChangesetId,
    branch: &str,
    target: &str,
) -> Result<ChangesetId> {
    // Said under --json too: nothing in the answer says it otherwise.
    let unrecorded = |why: &str| {
        say(&format!(
            "note: {why}, so a branch made on {branch} ({}) that merges {} may lose, \
             without a conflict, a commit of its own that undoes part of {branch}; copy \
             such a branch's own commits onto a new ref from {} instead",
            short(tip),
            target,
            target
        ));
    };
    // A one-commit branch whose squash is that commit (same parent,
    // author, second and message): nothing was squashed, so there is
    // nothing to claim or to warn about.
    if cs.id() == tip {
        return Ok(tip);
    }
    match r.client.create_squash(cs, tip) {
        Ok((id, Some(_))) => Ok(id),
        Ok((id, None)) => {
            unrecorded("the server does not record what a squash holds");
            Ok(id)
        }
        Err(e) if claim_refused(&e) => {
            unrecorded(&format!(
                "the server did not record what the squash holds ({})",
                e.message()
            ));
            r.client.create_changeset(cs)
        }
        Err(e) => Err(e),
    }
}

/// Whether the server refused a squash's claim (ADR 0129), which a land
/// goes on without: [`create_claiming`] stores the squash unclaimed.
pub fn claim_refused(e: &CliError) -> bool {
    e.kind() == ErrorKind::User && e.message().contains("squash_of=")
}

/// The branch's head on the server is what was checked and reviewed. Local
/// commits were not, and commits someone else landed there would be dropped.
pub fn check_at_branch_head(r: &Remote, branch: &str, tip: ChangesetId) -> Result<()> {
    let Some(head) = r.client.get_ref(branch)?.target else {
        return Err(CliError::user(format!(
            "{branch} is not on the server yet, so nothing has been checked there"
        ))
        .with_hint(format!("`leep land --ref {branch} --create` lands it")));
    };
    if head == tip {
        return Ok(());
    }
    if contained_by(r, head, tip)? {
        return Err(CliError::user(format!(
            "this working copy has commits that are not on {branch} yet"
        ))
        .with_hint(format!(
            "`leep land --ref {branch}`, run the checks, then squash"
        )));
    }
    Err(CliError::user(format!(
        "{branch} has moved to {}, and this working copy is on {}; squashing would drop what \
         landed there",
        short(head),
        short(tip)
    ))
    .with_hint("`leep sync` brings it in; check the result, then squash"))
}

/// What the target shows it holds of the branch, short of its tip: the
/// evidence a refusal needs to print a restack before a merge.
#[derive(Clone, Copy)]
pub struct Shown {
    held: ChangesetId,
    squash: Option<ChangesetId>,
    /// How the target showed it.
    by: By,
    /// The branch's tip and the target's head the look read.
    tip: ChangesetId,
    at: ChangesetId,
}

/// How the target showed what it holds of a branch.
#[derive(Clone, Copy, PartialEq, Eq)]
enum By {
    /// The server's squash rows.
    Rows,
    /// A changeset of the target with the tree of one of the branch's.
    Tree,
    /// The target has every path one of the branch's commits changed as
    /// that commit has it, with no row or equal tree to say how: a lower
    /// ref squashed after the target moved, on a server without the rows.
    Files,
}

impl Shown {
    /// The branch's changeset the target holds as a squash.
    pub fn held(&self) -> ChangesetId {
        self.held
    }

    /// The squash that holds it, when known.
    pub fn squash(&self) -> Option<ChangesetId> {
        self.squash
    }

    /// What the target held, said as of `at` when the target is at `now`
    /// no longer (the conflict refusal, after a land the server rebased).
    fn said(&self, target: &str, branch: &str, now: ChangesetId) -> String {
        let (t, b, held) = (one_line(target), one_line(branch), short(self.held));
        if self.by == By::Files {
            return match now == self.at {
                true => format!("{t} has {b}'s files as of {held}"),
                false => format!(
                    "{t} had {b}'s files as of {held} when it was at {}",
                    short(self.at)
                ),
            };
        }
        let by = match (self.by, self.squash) {
            (By::Rows, Some(s)) => format!(" ({})", short(s)),
            (_, Some(s)) => format!(" ({} has its tree)", short(s)),
            (_, None) => String::new(),
        };
        if now == self.at {
            format!("{t} holds {b} up to {held} as a squash{by}")
        } else {
            format!(
                "{t} held {b} up to {held} as a squash{by} when it was at {}",
                short(self.at)
            )
        }
    }
}

/// Refuse to squash from the plain base when the target holds part of the
/// branch as a squash: by the server's rows when it counts them, else by
/// an equal tree (see [`crate::stacked`]). Either way the branch's commits
/// that undid part of the squashed branch would lose to it. An equal tree
/// that loses nothing is not refused, and is returned for a later refusal.
#[allow(clippy::too_many_arguments)]
fn squashed_below(
    r: &Remote,
    say: &dyn Fn(&str),
    found: &MergeBaseResponse,
    tip: ChangesetId,
    head: ChangesetId,
    base: ChangesetId,
    branch: &str,
    target: &str,
) -> std::result::Result<Option<Shown>, Box<Refusal>> {
    if let [held] = found.bases.as_slice() {
        if *held != base {
            // Held whole, the branch is the squashed one, not one on it: a
            // merge then leaves nothing to land.
            if *held == tip {
                let by = found
                    .squash
                    .map(|s| format!(" as {}", short(s)))
                    .unwrap_or_default();
                return Err(Refused::HeldWhole {
                    squash: found.squash,
                }
                .with(merge_first(
                    &format!(
                        "{} holds all of {}{by} (a squash), and a squash of {} would start \
                         from before it; `leep merge {}` first",
                        one_line(target),
                        one_line(branch),
                        one_line(branch),
                        sh_word(target)
                    ),
                    target,
                    branch,
                )));
            }
            let shown = Shown {
                held: *held,
                squash: found.squash,
                by: By::Rows,
                tip,
                at: head,
            };
            let why = format!(
                "a squash of {} would start from before {}'s squash of it",
                one_line(branch),
                one_line(target)
            );
            let kind = Refused::HeldInPart {
                held: Some(shown.held),
                squash: shown.squash,
            };
            return Err(kind.with(restack_first(r, say, &why, shown, target, branch, head)));
        }
    }
    let what = format!("squashing {} onto {}", one_line(branch), one_line(target));
    let o = crate::stacked::check(r, tip, head, base, None, true);
    match o {
        crate::stacked::Outcome::Clear => return Ok(None),
        crate::stacked::Outcome::Held { squash, held } => {
            return Ok(Some(Shown {
                held,
                squash: Some(squash),
                by: By::Tree,
                tip,
                at: head,
            }))
        }
        crate::stacked::Outcome::Unchecked(line) => {
            say(&format!("warning: {line}"));
            return Ok(None);
        }
        // The paths it names may come back because the target reverted the
        // squash: then that is said, and what each way does.
        crate::stacked::Outcome::Risk {
            squash,
            held,
            whole: false,
            ..
        } => {
            let shown = Shown {
                held,
                squash: Some(squash),
                by: By::Tree,
                tip,
                at: head,
            };
            let budget = crate::held_squash::Budget::start();
            match crate::held_squash::reverted_squash_of(r, squash, tip, head, budget) {
                Some(RevertedSquash::Failed { .. }) => lookup_failed(say, target, squash),
                Some(rev) => {
                    let why = format!(
                        "a squash of {} would start from before {}'s squash of it",
                        one_line(branch),
                        one_line(target)
                    );
                    let kind = Refused::HeldInPart {
                        held: Some(shown.held),
                        squash: shown.squash,
                    };
                    let e = reverted_refusal(r, &why, shown, &rev, target, branch, head);
                    return Err(kind.with(e));
                }
                None => {}
            }
        }
        _ => {}
    }
    let out = crate::stacked::WayOut::find(r.client, branch, Some(target), head);
    let kind = match &o {
        crate::stacked::Outcome::Risk {
            squash,
            whole: true,
            ..
        } => Refused::HeldWhole {
            squash: Some(*squash),
        },
        crate::stacked::Outcome::Risk { squash, held, .. } => Refused::HeldInPart {
            held: Some(*held),
            squash: Some(*squash),
        },
        crate::stacked::Outcome::Ambiguous => Refused::HeldInPart {
            held: None,
            squash: None,
        },
        _ => Refused::Other,
    };
    Err(kind.with(crate::stacked::refusal(&o, &what, branch, target, &out)))
}

/// The refusal of a squash that the branch must catch up with the target
/// for first: by a restack when the target shows it holds part of the
/// branch (a merge of the target can bring back what the branch undid of
/// that part), else by a merge.
#[allow(clippy::too_many_arguments)]
pub fn way_on(
    r: &Remote,
    say: &dyn Fn(&str),
    why: &str,
    shown: Option<Shown>,
    target: &str,
    branch: &str,
    tip: ChangesetId,
    head: ChangesetId,
) -> CliError {
    way_on_why(r, say, why, shown, target, branch, tip, head).error
}

/// [`way_on`], with its kind. Without evidence from the look the plan
/// made, the files of the branch's own commits are looked at
/// ([`by_files`]) before the merge is named first.
#[allow(clippy::too_many_arguments)]
fn way_on_why(
    r: &Remote,
    say: &dyn Fn(&str),
    why: &str,
    shown: Option<Shown>,
    target: &str,
    branch: &str,
    tip: ChangesetId,
    head: ChangesetId,
) -> Box<Refusal> {
    match shown {
        Some(s) => Refused::HeldInPart {
            held: Some(s.held),
            squash: s.squash,
        }
        .with(restack_first(r, say, why, s, target, branch, head)),
        None => match by_files(r, tip, head) {
            Some(s) => Refused::HeldInPart {
                held: Some(s.held),
                squash: None,
            }
            .with(restack_first(r, say, why, s, target, branch, head)),
            None => Refused::MergeFirst.with(merge_first(why, target, branch)),
        },
    }
}

/// The branch's own commits looked at, its oldest: a lower ref is usually
/// a handful of commits, and this runs only for a refusal.
const FILES_PROBES: usize = 8;

/// The newest of the branch's eight oldest own commits (its tip aside)
/// whose every path changed since where the branch left the target the
/// target has as that commit has it: the target holds the branch up to
/// there. That is the last commit of a lower ref the target took as a
/// squash after it had moved, which neither the server's rows nor an
/// equal tree show. Each commit is looked at by itself, so one not held
/// (a line the lower ref changed again later) or without a net change is
/// passed over. The base and the target's side are read from `head`, one
/// merge base and one diff, then one diff per commit, all within the
/// lookups' time limit. A straight line of at most [`RANGE_CAP`] commits
/// only; a merge, a longer branch, a diff too large for one page, a failed
/// read or a spent limit finds nothing, and the refusal names the merge
/// first as before.
fn by_files(r: &Remote, tip: ChangesetId, head: ChangesetId) -> Option<Shown> {
    use std::collections::HashMap;
    let budget = crate::held_squash::Budget::start();
    let base = r
        .client
        .merge_base_once(&tip, &head, false, budget.left()?)
        .ok()?
        .base?;
    let log = r
        .client
        .log_summary_once(&tip, RANGE_CAP + 1, None, budget.left()?)
        .ok()?;
    let parents: HashMap<ChangesetId, &[ChangesetId]> = log
        .entries
        .iter()
        .map(|e| (e.id, e.parents.as_slice()))
        .collect();
    // From the tip down to the base, one parent each.
    let mut line = Vec::new();
    let mut at = tip;
    while at != base {
        let [parent] = parents.get(&at)? else {
            return None;
        };
        line.push(at);
        if line.len() > RANGE_CAP {
            return None;
        }
        at = *parent;
    }
    // Each changed path with what it holds after (None: deleted).
    type Side = BTreeMap<RepoPath, Option<(leep_core::Hash, leep_core::FileKind)>>;
    let page = |from: &ChangesetId, to: &ChangesetId| -> Option<Side> {
        let d = r
            .client
            .diff_page_once(from, to, leep_core::api::MAX_PATHS_LIMIT, budget.left()?)
            .ok()?;
        if d.next.is_some() {
            return None;
        }
        let state = |f: &Option<leep_core::api::FileInfo>| f.as_ref().map(|f| (f.content, f.kind));
        Some(
            d.entries
                .iter()
                .map(|e| (e.path.clone(), state(&e.new)))
                .collect(),
        )
    };
    // What the target changed since the base, the same for every commit.
    let on_target = page(&base, &head)?;
    let mut held = None;
    // Oldest first; the tip, the last, is no candidate (held whole).
    for c in line.iter().skip(1).rev().take(FILES_PROBES) {
        let mine = page(&base, c)?;
        if !mine.is_empty() && mine.iter().all(|(p, f)| on_target.get(p) == Some(f)) {
            held = Some(*c);
        }
    }
    Some(Shown {
        held: held?,
        squash: None,
        by: By::Files,
        tip,
        at: head,
    })
}

/// [`way_on`] with the evidence. Unless the target has reverted the squash
/// since: one log read (and a merge base when a revert is found), only
/// when refusing, within the lookups' time limit.
fn restack_first(
    r: &Remote,
    say: &dyn Fn(&str),
    why: &str,
    shown: Shown,
    target: &str,
    branch: &str,
    head: ChangesetId,
) -> CliError {
    let looked = shown.squash.map(|s| {
        let budget = crate::held_squash::Budget::start();
        (
            s,
            crate::held_squash::reverted_squash_of(r, s, shown.tip, head, budget),
        )
    });
    match looked {
        Some((
            _,
            Some(rev @ (RevertedSquash::Standing { .. } | RevertedSquash::Tangled { .. })),
        )) => return reverted_refusal(r, why, shown, &rev, target, branch, head),
        Some((s, Some(RevertedSquash::Failed { .. }))) => lookup_failed(say, target, s),
        _ => {}
    }
    let out = crate::stacked::WayOut::find(r.client, branch, Some(target), head);
    let (b, t) = (one_line(branch), one_line(target));
    // Without a squash to read it from, the restack must be told where the
    // branch's own commits start.
    let after = match shown.by {
        By::Files => format!(" --after {}", short(shown.held)),
        By::Rows | By::Tree => String::new(),
    };
    CliError::conflict(format!(
        "{why}; {}; nothing landed",
        shown.said(target, branch, head)
    ))
    .with_hint(format!(
        "copy {b}'s own commits after {} onto a new ref from {t}, run the checks there, then \
         squash that one:\n  {}\nor `leep merge {}`, `leep land --ref {}`, run the checks \
         again, then squash",
        short(shown.held),
        crate::stacked::restack_line(&out, &after),
        sh_word(target),
        sh_word(branch)
    ))
}

/// The one line said when the revert lookup did not finish: the refusal
/// then says what it would have said without it.
fn lookup_failed(say: &dyn Fn(&str), target: &str, squash: ChangesetId) {
    say(&format!(
        "warning: could not look up in time whether {} has reverted {} since",
        one_line(target),
        short(squash)
    ));
}

/// The target reverted the squash that held part of the branch: it does
/// not hold it now, and neither way keeps both sides, so both are said.
fn reverted_refusal(
    r: &Remote,
    why: &str,
    shown: Shown,
    reverted: &RevertedSquash,
    target: &str,
    branch: &str,
    head: ChangesetId,
) -> CliError {
    let out = crate::stacked::WayOut::find(r.client, branch, Some(target), head);
    let restack = crate::stacked::restack_line(&out, "");
    let (said, hint) = reverted_text(why, shown, reverted, target, branch, head, &restack);
    CliError::conflict(said).with_hint(hint)
}

/// The text of [`reverted_refusal`]: the message and the hint.
fn reverted_text(
    why: &str,
    shown: Shown,
    reverted: &RevertedSquash,
    target: &str,
    branch: &str,
    head: ChangesetId,
    restack: &str,
) -> (String, String) {
    let (b, t, held) = (one_line(branch), one_line(target), short(shown.held));
    let (tw, bw) = (sh_word(target), sh_word(branch));
    let squash = shown.squash.map(short).unwrap_or_default();
    let then = if head == shown.at {
        String::new()
    } else {
        format!(" (when it was at {})", short(shown.at))
    };
    let merge =
        format!("`leep merge {tw}`, `leep land --ref {bw}`, run the checks again, then squash");
    match reverted {
        RevertedSquash::Standing { revert, .. } => (
            format!(
                "{why}; {t} landed {b} up to {held} as a squash ({squash}){then} and reverted \
                 it since ({}); nothing landed",
                short(*revert)
            ),
            format!(
                "a restack copies only {b}'s commits after {held}, so the copies leave out the \
                 changes of that squash:\n  {restack}\n`leep merge {tw}` merges against the old \
                 base and may keep them, and then the squash would land them again: {merge}"
            ),
        ),
        // Reverted and put back, or reverted twice: what the target holds
        // of the squash now is not known here.
        _ => (
            format!(
                "{why}; {t} landed {b} up to {held} as a squash ({squash}){then}, then reverted \
                 it and reverted or repeated that revert; nothing landed"
            ),
            format!(
                "what {t} holds of that squash now is not certain: `leep diff {squash} {tw}` \
                 shows what {t} changed since it. A restack copies only {b}'s commits after \
                 {held}:\n  {restack}\nor {merge}"
            ),
        ),
    }
}

/// [`way_on`] without evidence. A branch started on a review ref that has
/// landed since may still be one: only its owner knows, so it is said.
fn merge_first(why: &str, target: &str, branch: &str) -> CliError {
    let (b, tw, bw) = (one_line(branch), sh_word(target), sh_word(branch));
    CliError::conflict(format!("{why}; nothing landed")).with_hint(format!(
        "`leep merge {tw}`, `leep land --ref {bw}`, run the checks again, then squash. If {b} \
         was started on another review ref that has landed since: `leep restack --onto {tw} \
         --after ID` instead, with ID the last commit of that ref {b} holds"
    ))
}

/// Where the branch left the target: the squash's parent. Its diff from
/// there must be the branch's own changes, so a second, equally new common
/// changeset is refused. The branch then merged the target while the target
/// took an older head of the branch; from that head the diff also has the
/// target's changes, and landing them would bring back any the target has
/// reverted since.
#[allow(clippy::too_many_arguments)]
fn fork(
    r: &Remote,
    say: &dyn Fn(&str),
    branch: &str,
    tip: ChangesetId,
    target: &str,
    head: ChangesetId,
    base: ChangesetId,
    exact: bool,
    shown: Option<Shown>,
) -> std::result::Result<ChangesetId, Box<Refusal>> {
    if base == head {
        return Ok(base);
    }
    if exact {
        let why = format!(
            "{target} has moved to {}, which {branch} does not hold (it has {})",
            short(head),
            short(base)
        );
        return Err(way_on_why(r, say, &why, shown, target, branch, tip, head));
    }
    let range = landing_range(r, tip, target)?;
    let own: BTreeSet<ChangesetId> = range.entries.iter().map(|e| e.id).collect();
    let mut joins = BTreeSet::new();
    for id in &own {
        let info = r.cache.changeset(r.client, id)?;
        joins.extend(info.changeset.parents.iter().copied());
    }
    let mut one_base = !range.truncated;
    for p in joins.difference(&own).filter(|p| **p != base) {
        one_base = one_base && contained_by(r, *p, base)?;
    }
    if one_base {
        return Ok(base);
    }
    let why = if range.truncated {
        format!(
            "{target} has moved to {}, and {branch} has more than {RANGE_CAP} changesets, too \
             many to tell its own changes from {target}'s",
            short(head)
        )
    } else {
        format!(
            "{branch} and {target} have each merged the other, so the changes of {branch} alone \
             cannot be told from {target}'s"
        )
    };
    Err(way_on_why(r, say, &why, shown, target, branch, tip, head))
}

/// After a server rebase: name all three changesets, and say whether what
/// landed has the same files as the squashed branch's head. A rebase onto
/// changes that the squash already holds (a stack's lower ref, landed
/// since) lands the same tree; only a different one needs the checks
/// again. `--exact` is named only where it was not given.
pub fn rebased_text(
    r: &Remote,
    id: ChangesetId,
    landed: ChangesetId,
    target: &str,
    (branch, tip): (&str, ChangesetId),
    exact: bool,
) -> String {
    let client = r.client.for_an_extra();
    let info = |id| r.cache.changeset(&client, &id).ok();
    let (squash, copy, checked) = (info(id), info(landed), info(tip));
    let parent = |info: &Option<leep_core::api::ChangesetInfo>| {
        let p = info
            .as_ref()
            .and_then(|i| i.changeset.parents.first().copied());
        p.map_or_else(|| "an unknown changeset".to_string(), short)
    };
    let same = match (&copy, &checked) {
        (Some(c), Some(t)) => Some(c.root_tree == t.root_tree),
        _ => None,
    };
    let files = files_line(same, (branch, tip), landed, exact);
    format!(
        "note: {target} had moved, so the server rebased the squash from {} onto {}, as \
         {landed}. {files}",
        parent(&squash),
        parent(&copy),
    )
}

/// The sentence of [`rebased_text`] on the landed files: `same` says
/// whether they are the tip's (`None`: not known).
fn files_line(
    same: Option<bool>,
    (branch, tip): (&str, ChangesetId),
    landed: ChangesetId,
    exact: bool,
) -> String {
    let refuses = if exact {
        ""
    } else {
        "; `--exact` refuses instead"
    };
    let head = format!("{}, the head of {branch} that was squashed", short(tip));
    match same {
        Some(true) => format!("Its files are the same as those of {head}"),
        Some(false) => format!(
            "Its files differ from those of {head}, so checks made on {} do not cover \
             them{refuses}",
            short(tip)
        ),
        None => format!(
            "Leep could not read whether its files are the same as those of {head} (`leep \
             diff {tip} {landed}` shows it){refuses}"
        ),
    }
}

/// The `Co-Authored-By` trailers of the branch's own commits, oldest first
/// and once each: a squash keeps the credit of everyone who worked on it.
pub fn co_authors(r: &Remote, say: &dyn Fn(&str), range: &Range) -> Result<Vec<String>> {
    if range.truncated {
        say(&format!(
            "warning: more than {RANGE_CAP} changesets; Co-Authored-By trailers of the oldest \
             are not copied"
        ));
    }
    let mut messages = Vec::new();
    for e in range.entries.iter().rev() {
        let info = r.cache.changeset(r.client, &e.id)?;
        messages.push(info.changeset.message);
    }
    Ok(co_author_lines(messages.iter().map(String::as_str)))
}

fn co_author_lines<'a>(messages: impl Iterator<Item = &'a str>) -> Vec<String> {
    let mut seen = BTreeSet::new();
    messages
        .flat_map(|m| m.rsplit("\n\n").next().unwrap_or_default().lines())
        .filter_map(|l| {
            let (k, v) = l.split_once(':')?;
            let v = v.trim();
            let mine = k.trim().eq_ignore_ascii_case("co-authored-by") && !v.is_empty();
            mine.then(|| format!("Co-Authored-By: {v}"))
        })
        .filter(|l| seen.insert(l.to_lowercase()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{co_author_lines, files_line, By, Shown};
    use leep_core::{Changeset, ChangesetId, Hash};

    /// A squash that is the branch's one commit (same parent, author,
    /// second and message, so the same id) is that commit: nothing is sent,
    /// claimed or said. One second later it is a squash of its own, and the
    /// claim is sent (here, to a server that is not there).
    #[test]
    fn a_squash_that_is_its_only_commit_is_not_sent() {
        let dir = tempfile::tempdir().unwrap();
        let client = crate::client::Client::new("http://127.0.0.1:1");
        let cache = crate::cache::Cache::new(dir.path().join("cache"));
        let r = crate::commands::Remote {
            client: &client,
            cache: &cache,
            base: None,
            target_ref: "review/x",
            json: false,
        };
        let said = std::cell::RefCell::new(Vec::new());
        let say = |l: &str| said.borrow_mut().push(l.to_string());
        let commit = Changeset {
            parents: vec![id(1)],
            author: "ada".into(),
            timestamp: 1_700_000_000,
            message: "x: all of it".into(),
            changes: Default::default(),
            extra: Default::default(),
        };
        let tip = commit.id();
        let squash = commit.clone();
        assert_eq!(
            super::create_claiming(&r, &say, &squash, tip, "review/x", "main").unwrap(),
            tip
        );
        assert!(said.borrow().is_empty());
        let later = Changeset {
            timestamp: commit.timestamp + 1,
            ..commit
        };
        assert!(super::create_claiming(&r, &say, &later, tip, "review/x", "main").is_err());
    }

    fn id(n: u8) -> ChangesetId {
        ChangesetId(Hash::of_blob(&[n]))
    }

    #[test]
    fn a_reverted_squash_is_said_by_what_is_known_of_it() {
        use crate::held_squash::RevertedSquash;
        let shown = Shown {
            held: id(1),
            squash: Some(id(2)),
            by: By::Rows,
            tip: id(3),
            at: id(4),
        };
        let short = crate::fmt::short;
        let restack = "leep restack --onto main --as review/b-2";
        let standing = RevertedSquash::Standing {
            squash: id(2),
            revert: id(5),
            squash_subject: None,
            revert_subject: None,
        };
        let (said, hint) =
            super::reverted_text("W", shown, &standing, "main", "review/b", id(4), restack);
        assert!(
            said.contains(&format!("reverted it since ({})", short(id(5)))),
            "{said}"
        );
        assert!(hint.contains("the copies leave out"), "{hint}");
        assert!(hint.contains("would land them again"), "{hint}");
        // Reverted and put back: whether main holds the changes is not known.
        let tangled = RevertedSquash::Tangled {
            squash: id(2),
            squash_subject: None,
        };
        let (said, hint) =
            super::reverted_text("W", shown, &tangled, "main", "review/b", id(4), restack);
        assert!(said.contains("reverted or repeated that revert"), "{said}");
        assert!(hint.contains("is not certain"), "{hint}");
        assert!(
            hint.contains(&format!("`leep diff {} main`", short(id(2)))),
            "{hint}"
        );
        assert!(!hint.contains("land them again"), "{hint}");
        assert!(!hint.contains("leave out"), "{hint}");
        assert!(hint.contains(restack), "{hint}");
    }

    /// Shown by the files alone: the restack is told where the branch's
    /// own commits start, and a lookup that fails finds nothing, so the
    /// refusal names the merge first as before.
    #[test]
    fn files_evidence_names_after_and_fails_open() {
        let dir = tempfile::tempdir().unwrap();
        let client = crate::client::Client::new("http://127.0.0.1:1");
        let cache = crate::cache::Cache::new(dir.path().join("cache"));
        let r = crate::commands::Remote {
            client: &client,
            cache: &cache,
            base: None,
            target_ref: "review/b",
            json: false,
        };
        let say = |_: &str| {};
        assert!(super::by_files(&r, id(3), id(4)).is_none());
        let shown = Shown {
            held: id(1),
            squash: None,
            by: By::Files,
            tip: id(3),
            at: id(4),
        };
        let e = super::restack_first(&r, &say, "W", shown, "main", "review/b", id(4));
        let h = crate::fmt::short(id(1));
        assert!(
            e.message()
                .contains(&format!("main has review/b's files as of {h}")),
            "{}",
            e.message()
        );
        let hint = e.hint().unwrap_or_default();
        assert!(hint.contains(&format!("--after {h}")), "{hint}");
        assert!(hint.contains("or `leep merge main`"), "{hint}");
        let w = super::way_on_why(&r, &say, "W", None, "main", "review/b", id(3), id(4));
        assert_eq!(w.why, super::Refused::MergeFirst);
    }

    #[test]
    fn what_the_target_held_is_said_as_of_the_head_the_look_read() {
        let shown = |by| Shown {
            held: id(1),
            squash: Some(id(2)),
            by,
            tip: id(3),
            at: id(4),
        };
        let (h, s, at) = (
            crate::fmt::short(id(1)),
            crate::fmt::short(id(2)),
            crate::fmt::short(id(4)),
        );
        assert_eq!(
            shown(By::Rows).said("main", "review/b", id(4)),
            format!("main holds review/b up to {h} as a squash ({s})")
        );
        assert_eq!(
            shown(By::Tree).said("main", "review/b", id(4)),
            format!("main holds review/b up to {h} as a squash ({s} has its tree)")
        );
        // The target moved after the look (a land the server rebased).
        assert_eq!(
            shown(By::Rows).said("main", "review/b", id(5)),
            format!("main held review/b up to {h} as a squash ({s}) when it was at {at}")
        );
        // Only the files show it: no squash is named.
        assert_eq!(
            shown(By::Files).said("main", "review/b", id(4)),
            format!("main has review/b's files as of {h}")
        );
        assert_eq!(
            shown(By::Files).said("main", "review/b", id(5)),
            format!("main had review/b's files as of {h} when it was at {at}")
        );
    }

    #[test]
    fn co_authors_are_kept_once_from_trailer_blocks_only() {
        let messages = [
            "a\n\nwhy\n\nRefs: #1\nCo-Authored-By: Ada <a@x>",
            "b\n\nCo-authored-by:  ada <A@x>\nCo-Authored-By: Bo <b@x>",
            "c\n\nCo-Authored-By: Not A Trailer, this is prose\n\nmore",
            "no body",
        ];
        assert_eq!(
            co_author_lines(messages.into_iter()),
            ["Co-Authored-By: Ada <a@x>", "Co-Authored-By: Bo <b@x>"]
        );
    }

    /// `--exact` is named as the way to refuse only where it was not given;
    /// files the same as the tip's ask for nothing.
    #[test]
    fn the_rebased_files_line_names_exact_only_where_it_was_not_given() {
        let (tip, landed) = (
            ChangesetId(Hash::of_blob(b"t")),
            ChangesetId(Hash::of_blob(b"l")),
        );
        let line = |same, exact| files_line(same, ("review/x", tip), landed, exact);
        for exact in [false, true] {
            let same = line(Some(true), exact);
            assert!(
                same.starts_with("Its files are the same as those of "),
                "{same}"
            );
            assert!(
                same.contains("the head of review/x that was squashed"),
                "{same}"
            );
            assert!(!same.contains("--exact"), "{same}");
            for differ in [line(Some(false), exact), line(None, exact)] {
                assert_eq!(
                    differ.contains("`--exact` refuses instead"),
                    !exact,
                    "{differ}"
                );
            }
        }
        assert!(line(Some(false), true).contains("do not cover them"));
        assert!(line(None, true).contains(&format!("`leep diff {tip} {landed}`")));
    }
}
