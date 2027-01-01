//! Working copy layout: `.leep/config.json` (user settings) and
//! `.leep/state.json` (what is materialized on disk).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use leep_core::{ChangesetId, FileKind, Hash, LandId, RepoPath};
use serde::{Deserialize, Serialize};

use crate::error::{CliError, Result, WriteTo};

pub const DIR: &str = ".leep";

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Config {
    pub server: String,
    #[serde(default = "default_ref")]
    pub target_ref: String,
    /// Sparse-checkout roots; empty means the whole repository.
    #[serde(default)]
    pub prefixes: Vec<String>,
    /// Bearer token; lowest precedence after `--token` and `LEEP_TOKEN`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    /// Author of new changesets here, set by `leep config author`; below
    /// `--author` and `LEEP_AUTHOR`, above the user config and git.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    /// Defaults for `leep commit`, edited by hand.
    #[serde(default, skip_serializing_if = "CommitConfig::is_empty")]
    pub commit: CommitConfig,
    /// Set by `leep config land.require-ref`.
    #[serde(default, skip_serializing_if = "LandConfig::is_empty")]
    pub land: LandConfig,
    /// The profile in `.leepprofiles` this copy follows (`--profile`);
    /// `prefixes` holds its paths as of the last move.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    /// Paths added with `--add-prefix` beside the profile's.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra: Vec<String>,
}

/// `land` in `.leep/config.json` and in the user config file.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LandConfig {
    /// Refuse a `leep land` without `--ref`. `None` leaves it to the level
    /// below, so a working copy can turn off what the user config turns on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub require_ref: Option<bool>,
    /// Keys this version does not know, kept when the file is rewritten.
    #[serde(flatten)]
    pub other: serde_json::Map<String, serde_json::Value>,
}

impl LandConfig {
    pub fn is_empty(&self) -> bool {
        self.require_ref.is_none() && self.other.is_empty()
    }
}

/// `commit` in `.leep/config.json`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitConfig {
    /// Trailers every `leep commit` appends to its message, before any
    /// `--trailer`: `"Key: value"` (or `"Key=value"`), for example
    /// `"Co-Authored-By: Claude <noreply@anthropic.com>"`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub trailers: Vec<String>,
}

impl CommitConfig {
    pub fn is_empty(&self) -> bool {
        self.trailers.is_empty()
    }
}

// Manual so the token, or a credential in the server's address, can never
// reach logs through `{:?}`.
impl std::fmt::Debug for Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Config")
            .field("server", &leep_core::redact::url(&self.server))
            .field("target_ref", &self.target_ref)
            .field("prefixes", &self.prefixes)
            .field("token", &self.token.as_ref().map(|_| "<redacted>"))
            .field("author", &self.author)
            .field("commit", &self.commit)
            .field("land", &self.land)
            .finish()
    }
}

/// Pick the token: `--token` flag, then `LEEP_TOKEN`, then the config file.
/// Empty values count as unset.
pub fn resolve_token(
    flag: Option<&str>,
    env: Option<&str>,
    config: Option<&str>,
) -> Option<String> {
    [flag, env, config]
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|t| !t.is_empty())
        .map(str::to_string)
}

fn default_ref() -> String {
    "main".into()
}

/// A materialized file as of the last checkout/commit. `mtime_ns` and `size`
/// let status skip rehashing unchanged files.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileState {
    pub content: Hash,
    pub kind: FileKind,
    pub size: u64,
    pub mtime_ns: i64,
}

impl FileState {
    /// An entry for a file whose bytes on disk are not known to match
    /// `content` (they are rehashed at the next scan): mtime
    /// [`RACY_MTIME_NS`].
    pub fn unverified(content: Hash, kind: FileKind, size: u64) -> Self {
        FileState {
            content,
            kind,
            size,
            mtime_ns: RACY_MTIME_NS,
        }
    }
}

/// One side of a conflicted path, kept so `leep resolve --ours/--theirs`
/// can put it back whole: `file` is `None` where that side deleted it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConflictSide {
    /// The side's name in the conflict markers (`main (landed)`, `yours`,
    /// `ID (merging)`, ...).
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<SideFile>,
}

/// See [`ConflictSide`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SideFile {
    pub content: Hash,
    pub kind: FileKind,
    pub size: u64,
}

/// Both sides of a conflicted path: `ours` is the `<<<<<<<` side of the
/// markers, `theirs` the `>>>>>>>` side.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConflictSides {
    pub ours: ConflictSide,
    pub theirs: ConflictSide,
    /// Present when one side deleted the file and the other changed it
    /// (ADR 0147). Absent for other conflicts, and for one an older leep
    /// recorded; an older leep reading this ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deleted: Option<DeletedConflict>,
}

/// See [`ConflictSides::deleted`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeletedConflict {
    /// The side whose version the operation left at the path (no file when
    /// that side is the delete). `leep resolve` without a side refuses
    /// while the path still holds it.
    pub kept: MarkerSide,
    /// Where the deleting side moved the file, as the server found it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub renamed: Option<leep_core::api::ConflictRename>,
    /// The server's search for `renamed` did not finish.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unsearched: bool,
    /// The file both sides started from, which `leep resolve --into`
    /// merges with. Absent for a conflict an older leep recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<SideFile>,
}

/// A side of the conflict markers: `ours` is `<<<<<<<`, `theirs` is
/// `>>>>>>>`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MarkerSide {
    Ours,
    Theirs,
}

/// A stash entry. The content lives on the server as an ordinary changeset
/// (`leep.snapshot = "stash"`); only this list is local.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stash {
    pub id: ChangesetId,
    /// Base the stashed changes were made against.
    pub base: Option<ChangesetId>,
    pub message: String,
    /// Unix seconds.
    pub timestamp: i64,
}

/// A local commit a switch or checkout moved away from while no branch held
/// it. Only a list to find it again by; the commit is on the server.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeftBehind {
    pub id: ChangesetId,
    /// The ref the working copy targeted then.
    pub target_ref: String,
    /// Unix seconds.
    pub timestamp: i64,
    /// The ref it was made for held it when last asked, as a squash or a
    /// copy (`leep switch` and `status` ask no more). An older client
    /// drops the mark, and the next look asks once again.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub held: bool,
    /// Recorded before the server was asked whether anything still reaches
    /// it, and not answered yet: a failed question, or a switch cut off while
    /// it waited, must not leave a commit recorded nowhere. `leep branch
    /// --left` asks again and settles it. An older client drops the mark,
    /// and lists it as left behind, which it then checks as any other.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unsettled: bool,
}

/// A merge that stopped on conflicts. The base is still the first parent;
/// the next `leep commit` adds `other` as the second.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeState {
    pub other: ChangesetId,
    /// Default message for the merge commit.
    pub message: String,
    /// Paths the merge created that the base lacks, so `--abort` can remove
    /// them (they would otherwise look like the user's new files).
    #[serde(default)]
    pub added: Vec<String>,
    /// Every path the merge writes or removes, recorded before its first
    /// write, with the content it writes there (`None`: removed): the only
    /// changes `--abort` throws away. The content tells a path it wrote from
    /// one it had not reached yet when it was cut off. Absent in a state
    /// written by a leep before it; `--abort` then keeps the edits it
    /// cannot be sure of.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wrote: Option<BTreeMap<String, Option<Hash>>>,
    /// The kind of each file in `wrote`, so that a mode change alone tells
    /// a path it wrote from one it had not reached. A path missing here
    /// (a state from a leep before it) is told by its content alone.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub wrote_kinds: BTreeMap<String, FileKind>,
    /// Uncommitted changes the merge went on with, on paths it does not
    /// write, recorded before its first write: the commit that ends the
    /// merge leaves them out, and they stay uncommitted (ADR 0019). An
    /// older leep ignores the field and would commit them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub kept_aside: Vec<String>,
    /// Paths `leep resolve` settled in this merge, so that a resolve run
    /// again says so instead of that no conflicted file matches. An older
    /// leep ignores it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub resolved: Vec<String>,
}

/// A cherry-pick or revert that stopped on conflicts. The next `leep commit`
/// records the resolved change with `message` as its default.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PickState {
    /// The changeset being picked or reverted.
    pub from: ChangesetId,
    pub message: String,
    #[serde(default)]
    pub revert: bool,
    /// See [`MergeState::added`].
    #[serde(default)]
    pub added: Vec<String>,
    /// See [`MergeState::wrote`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wrote: Option<BTreeMap<String, Option<Hash>>>,
    /// See [`MergeState::wrote_kinds`].
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub wrote_kinds: BTreeMap<String, FileKind>,
    /// See [`MergeState::kept_aside`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub kept_aside: Vec<String>,
    /// For a revert, the inverse changeset it rebased: the commit in a
    /// sparse working copy asks the server about it again (ADR 0145).
    /// Absent from a file an older leep wrote; the commit then makes an
    /// equal one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temp: Option<ChangesetId>,
    /// See [`MergeState::resolved`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub resolved: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct State {
    /// Stays first: a build in a checkout reads it from there
    /// (`leep_core::build::checkout_base`).
    pub base: Option<ChangesetId>,
    pub files: BTreeMap<String, FileState>,
    /// Paths where `leep land` wrote conflict markers.
    #[serde(default)]
    pub conflicts: Vec<String>,
    /// Paths whose conflict had no text merge: the local version was kept,
    /// without markers. They block `commit` and `land` until `leep resolve`
    /// or `leep restore` clears them.
    #[serde(default)]
    pub unresolved: Vec<String>,
    /// The two sides of each path in `conflicts` and `unresolved`, for
    /// `leep resolve --ours/--theirs`. Absent for conflicts recorded by
    /// older clients; entries for settled paths are dropped on save.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub sides: BTreeMap<String, ConflictSides>,
    /// Newest first. Kept in `state.json` so it is saved with the base it
    /// refers to.
    #[serde(default)]
    pub stashes: Vec<Stash>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge_in_progress: Option<MergeState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pick_in_progress: Option<PickState>,
    /// A land sent without a final answer (ADR 0057): running `leep land`
    /// again for the same changeset and ref reuses its id, so the server
    /// answers with the earlier result instead of landing twice.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_land: Option<PendingLand>,
    /// The changeset the last `leep land --squash` made, until it lands:
    /// running the command again uses it instead of making another.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_squash: Option<PendingSquash>,
    /// Set while files are being moved to this changeset and saved before
    /// the first write, so a checkout killed part-way is not mistaken for
    /// local edits: commands refuse until it is run again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub materializing: Option<ChangesetId>,
    /// The command `materializing` is part of, saved with it: a cut-off
    /// switch is then finished by `leep switch REF` (or `leep checkout ID`)
    /// to its ref, not left on the old one with the new files. Absent in a
    /// file an older leep wrote, which also ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub materializing_for: Option<MaterializingFor>,
    /// Set while a merge, rebase, cherry-pick, revert, stash apply, sync,
    /// land or apply writes its files, and saved before the first write: a
    /// process killed part-way leaves files that are a mix of before and
    /// after, and a merge not yet recorded as in progress, so commands
    /// refuse until a `leep checkout --force` puts the files back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overlaying: Option<Overlaying>,
    /// A land that stopped on conflicts and was rebased onto the ref here.
    /// Cleared by a later land that lands and by any checkout.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolving: Option<ResolvingLand>,
    /// The agent session `leep session start` made here (ADR 0095): what
    /// `leep commit` records as `agent.session` and every request sends as
    /// `Leep-Session` when `LEEP_AGENT_SESSION` is not set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    /// The branch the last `leep switch` asked for and did not reach, so the
    /// target is still the old one. In a script that ran on, a plain `leep
    /// land` would land there; it refuses while this is set. Cleared by
    /// whatever settles the target: a switch, a bisect reset, or a land that
    /// names it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed_switch: Option<String>,
    /// The branch whose `leep land --squash` moved this copy to its target.
    /// A plain `leep land` would then land the next work on the target, so
    /// it refuses while this is set. Settled by a switch that succeeds or a
    /// land that names the target; a bisect reset keeps it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub squashed_from: Option<String>,
    /// The ref the last `leep restack` copied from, its tip then, and the
    /// ref it made. While the copy is on the new ref and the old one has
    /// not moved, the two hold the same work, so an overlap notice about
    /// the old one says nothing and is left out of what is shown. Cleared
    /// when either ref is deleted or a branch of either name is made.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restacked_from: Option<RestackedFrom>,
    /// Newest first, for `leep branch --left`; at most [`MAX_LEFT_BEHIND`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub left_behind: Vec<LeftBehind>,
    /// A `leep restack` stopped on a conflict, or about to publish its ref:
    /// `--continue` and `--abort` read it, and other commands refuse while
    /// it is set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restack: Option<RestackState>,
    /// A merge, pick, revert or land resolution open in a sparse working
    /// copy. Kept in the file inside [`Overlaying::sparse`], so that an
    /// older leep stops; [`WorkCopy::open`] and [`WorkCopy::save_state`]
    /// move it in and out.
    #[serde(skip)]
    pub sparse_open: Option<SparseOpen>,
}

impl Config {
    /// Refuse a prefix that names no directory inside the working copy.
    pub fn check_paths(&self) -> Result<()> {
        self.prefixes
            .iter()
            .try_for_each(|p| crate::records::check_prefix("config.json", "prefixes", p))
    }
}

impl State {
    /// Refuse a state that records a path outside the working copy, in any
    /// field: each is a path a command may write, remove or read.
    pub fn check_paths(&self) -> Result<()> {
        use crate::records::check_paths as each;
        const F: &str = "state.json";
        each(F, "files", self.files.keys())?;
        each(F, "conflicts", &self.conflicts)?;
        each(F, "unresolved", &self.unresolved)?;
        each(F, "sides", self.sides.keys())?;
        if let Some(m) = &self.merge_in_progress {
            each(F, "merge_in_progress.added", &m.added)?;
            each(
                F,
                "merge_in_progress.wrote",
                m.wrote.iter().flat_map(|w| w.keys()),
            )?;
            each(F, "merge_in_progress.wrote_kinds", m.wrote_kinds.keys())?;
            each(F, "merge_in_progress.kept_aside", &m.kept_aside)?;
            each(F, "merge_in_progress.resolved", &m.resolved)?;
        }
        if let Some(p) = &self.pick_in_progress {
            each(F, "pick_in_progress.added", &p.added)?;
            each(
                F,
                "pick_in_progress.wrote",
                p.wrote.iter().flat_map(|w| w.keys()),
            )?;
            each(F, "pick_in_progress.wrote_kinds", p.wrote_kinds.keys())?;
            each(F, "pick_in_progress.kept_aside", &p.kept_aside)?;
            each(F, "pick_in_progress.resolved", &p.resolved)?;
        }
        if let Some(o) = &self.overlaying {
            each(F, "overlaying.paths", &o.paths)?;
            each(F, "overlaying.discarded", &o.discarded)?;
            if let Some(c) = &o.clean_op {
                each(F, "overlaying.clean_op.wrote", c.wrote.keys())?;
                each(F, "overlaying.clean_op.wrote_kinds", c.wrote_kinds.keys())?;
            }
        }
        if let Some(r) = &self.restack {
            each(F, "restack.stop_paths", r.stop_paths.keys())?;
            each(F, "restack.stop_kinds", r.stop_kinds.keys())?;
            each(F, "restack.took_ignored", &r.took_ignored)?;
            if let Some(a) = &r.aborting {
                each(F, "restack.aborting.discarded", &a.discarded)?;
            }
        }
        Ok(())
    }

    /// The uncommitted changes the merge, pick or revert in progress went
    /// on with, which the commit that ends it leaves out.
    pub fn kept_aside(&self) -> &[String] {
        match (&self.merge_in_progress, &self.pick_in_progress) {
            (Some(m), _) => &m.kept_aside,
            (None, Some(p)) => &p.kept_aside,
            (None, None) => &[],
        }
    }

    /// Whether a merge, pick, revert or land resolution waits for its commit.
    pub fn open_op(&self) -> bool {
        self.merge_in_progress.is_some()
            || self.pick_in_progress.is_some()
            || self
                .resolving
                .as_ref()
                .is_some_and(|r| self.base == Some(r.onto))
    }

    /// The paths the open merge, pick or revert wrote or removed, else the
    /// conflicted ones: what an older leep's abort of a cut-off write puts
    /// back (see [`Overlaying::sparse`]).
    fn op_wrote(&self) -> Vec<String> {
        let wrote = self
            .merge_in_progress
            .as_ref()
            .and_then(|m| m.wrote.as_ref())
            .or_else(|| {
                self.pick_in_progress
                    .as_ref()
                    .and_then(|p| p.wrote.as_ref())
            });
        match wrote {
            Some(w) => w.keys().cloned().collect(),
            None => self
                .conflicts
                .iter()
                .chain(&self.unresolved)
                .cloned()
                .collect(),
        }
    }

    /// The merge, cherry-pick or revert with nothing to stop on that was
    /// cut off while it wrote ([`Overlaying::clean_op`]), by name.
    pub fn clean_cut_off(&self) -> Option<&'static str> {
        self.overlaying.as_ref()?.clean_op.as_ref().map(CleanOp::op)
    }

    /// The command that gives up what is stopped here: a restack's stop is
    /// recorded as a pick (so a commit records it as one), but only
    /// `leep restack --abort` gives it up.
    pub fn stopped_op(&self) -> Option<&'static str> {
        match (
            &self.restack,
            &self.merge_in_progress,
            &self.pick_in_progress,
        ) {
            (Some(_), _, _) => Some("restack"),
            (None, Some(_), _) => Some("merge"),
            (None, None, Some(p)) if p.revert => Some("revert"),
            (None, None, Some(_)) => Some("cherry-pick"),
            (None, None, None) => None,
        }
    }
}

/// What [`State::restacked_from`] records.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestackedFrom {
    /// The ref the restack made.
    pub branch: String,
    /// The stacked ref it copied the commits of.
    pub from: String,
    /// `from`'s tip when it was copied; `None` from a leep that did not
    /// record it, and then nothing is left out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tip: Option<ChangesetId>,
}

impl RestackedFrom {
    /// Whether the record is about the ref `name`, either side.
    pub fn names(&self, name: &str) -> bool {
        self.branch == name || self.from == name
    }
}

/// See [`State::restack`]. An older leep that rewrites `state.json` drops
/// it; the working copy's target then still names no ref the server takes
/// ([`RestackState::stopped_target`]), so a plain land or sync from there
/// fails instead of landing a part of the copies.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestackState {
    /// The stacked branch and its tip when the restack began.
    pub branch: String,
    pub branch_tip: ChangesetId,
    /// What the copies go onto, as typed, and its head then.
    pub target: String,
    pub target_head: ChangesetId,
    /// The ref the restack makes.
    pub name: String,
    /// Commits still to copy, oldest first; while stopped, the first is the
    /// one whose conflict is being resolved.
    pub left: Vec<ChangesetId>,
    /// Copies made so far, oldest first: original and copy.
    pub copied: Vec<(ChangesetId, ChangesetId)>,
    /// Where the copies made so far end (`target_head` before the first).
    pub onto: ChangesetId,
    /// Lines saying what was left out, printed when it ends.
    #[serde(default)]
    pub notes: Vec<String>,
    /// Set once every copy is made: the changeset `name` is created at.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publish: Option<ChangesetId>,
    /// What the run took as already on the target, for its JSON.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub taken: Option<Taken>,
    /// The target's revert of the squash the run took as holding the lower
    /// ref's commits, as `leep merge` gives it in `reverted_squash`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reverted_squash: Option<serde_json::Value>,
    /// The paths the current stop writes, each with the content it writes
    /// there (`None`: it removes the path), saved before its first write.
    /// A path is the stop's to throw away only once the stop was written
    /// (`pick_in_progress`) or the path holds what the stop writes; with the
    /// conflicting commit's paths, these are the only ones `--continue`
    /// commits.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub stop_paths: BTreeMap<String, Option<Hash>>,
    /// The kind of each file in `stop_paths`; a path missing here (a state
    /// from a leep before it) is told by its content alone.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub stop_kinds: BTreeMap<String, FileKind>,
    /// Copies that hold a resolution, oldest first: `--abort` names them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub resolved: Vec<ChangesetId>,
    /// Set by `--abort` in one save before its first write: from then on
    /// `--continue` refuses, and `--abort` runs again to the end with what
    /// it found the first time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aborting: Option<Aborting>,
    /// Paths an ignore rule matches that a resolution `--continue`
    /// committed took in, for its output.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub took_ignored: Vec<String>,
}

impl RestackState {
    /// Every copy is made and the run was making its ref: stopped there,
    /// it has no conflict.
    pub fn publishing(&self) -> bool {
        self.publish.is_some() && self.left.is_empty() && self.aborting.is_none()
    }
}

/// See [`RestackState::aborting`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Aborting {
    /// The commits made while stopped, oldest first, and the newest that
    /// holds them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub kept: Vec<ChangesetId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kept_tip: Option<ChangesetId>,
    /// The paths it throws away.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub discarded: Vec<String>,
    /// The branch's head on the server then (`None`: deleted).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch_head: Option<ChangesetId>,
    /// Whether the new ref was already made, before a cut-off.
    #[serde(default)]
    pub made: bool,
}

/// See [`RestackState::taken`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Taken {
    /// The newest commit of the branch taken as on the target.
    pub held: ChangesetId,
    /// How many of the branch's commits that takes.
    pub count: usize,
    /// How `held` was found.
    pub how: String,
    /// Whether the target shows it.
    pub confirmed: bool,
    /// `--force` took it although the target shows another.
    #[serde(default)]
    pub forced: bool,
    /// The commits taken, newest first, when nothing confirms them or
    /// `--force` took them; else empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ids: Vec<ChangesetId>,
}

impl RestackState {
    /// The working copy's target while a restack is stopped: not a valid
    /// ref name (it holds `:`), so `land`, `sync` and `switch` of any leep,
    /// including one that does not know restacks, are refused by the
    /// server rather than moving a ref to a part of the copies.
    pub fn stopped_target(&self) -> String {
        format!("restack:{}", self.name)
    }
}

/// What a checkout under way (`materializing`) was run for.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MaterializingFor {
    /// `switch`, `sync`, `land` or `checkout`.
    pub command: String,
    /// For `switch`: the ref it moves the working copy to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_ref: Option<String>,
}

/// The files an interrupted overlay was writing (`overlaying`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Overlaying {
    /// The base the working copy was on before it.
    pub base: Option<ChangesetId>,
    /// The paths it writes or removes.
    pub paths: Vec<String>,
    /// Set by the `--abort` of a merge, cherry-pick or revert while it puts
    /// those paths back, so that a cut-off abort is named as one.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub aborting: bool,
    /// With `aborting`: every path the abort throws away, saved before its
    /// first write, so that a run after a cut-off names what the earlier
    /// run already put back.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub discarded: Vec<String>,
    /// With `aborting`: the stop was recorded by an older leep, without
    /// `wrote`, which the abort fills in; a rerun stays as unsure.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unsure: bool,
    /// Set only in the file, never in memory: this entry is no cut-off but
    /// the record of a merge, pick, revert or land resolution open in a
    /// sparse working copy ([`State::sparse_open`]). It stands here so that
    /// an older leep, which cannot carry the changes outside the prefixes,
    /// takes it for a write cut off and goes no further than an abort.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sparse: Option<SparseOpen>,
    /// Set by a `sync` or a `land` that carries uncommitted changes: where
    /// the write was going, so that running either again finishes it, and
    /// `sync --abort` goes back. An older leep ignores it and refuses as
    /// before; a state without it is refused as before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume: Option<Resume>,
    /// Set by a merge, cherry-pick or revert with nothing to stop on (clean,
    /// or a fast-forward) before its first write, and kept by a cut-off
    /// `--abort` of it: its `--abort` then puts back these paths alone and
    /// keeps every other uncommitted change, which such an operation goes
    /// on with (ADR 0019). An older leep ignores it and refuses as before,
    /// naming `leep checkout --force`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clean_op: Option<CleanOp>,
}

/// What [`Overlaying::clean_op`] records.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CleanOp {
    /// `merge`, `cherry-pick` or `revert`.
    pub by: String,
    /// What it writes to each path (`None`: removes it), as
    /// [`MergeState::wrote`]: a path that holds something else was not
    /// reached or was edited since, and its `--abort` keeps it.
    pub wrote: BTreeMap<String, Option<Hash>>,
    /// See [`MergeState::wrote_kinds`].
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub wrote_kinds: BTreeMap<String, FileKind>,
}

impl CleanOp {
    /// Its name as the commands spell it.
    pub fn op(&self) -> &'static str {
        match self.by.as_str() {
            "merge" => "merge",
            "revert" => "revert",
            _ => "cherry-pick",
        }
    }
}

/// What a cut-off `sync` or `land` was writing: the snapshot of the
/// uncommitted changes it carried (what each listed path held before) and
/// the base it was carrying them onto, whose plan says what each was to
/// hold after. Recorded before the first write.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Resume {
    /// `sync` or `land`.
    pub by: String,
    /// The new base.
    pub to: ChangesetId,
    /// The uncommitted changes, stored on the server.
    pub snapshot: ChangesetId,
    /// The ref the conflict markers name, so the rerun writes the same text.
    pub labels: String,
}

/// A merge, cherry-pick, revert or land resolution open in a sparse
/// working copy. The clean changes outside its prefixes are never written
/// to disk; its commit asks the server for them again (ADR 0145), so
/// nothing here decides what is committed.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SparseOpen {
    /// The prefixes it started with: the commit refuses if they changed, as
    /// a path now inside was never written and would read as deleted.
    pub prefixes: Vec<String>,
    /// The clean changes outside them when it started, `A`, `M` or `D` by
    /// path: what status and diff show. The commit records what the server
    /// answers then, and says so if that differs.
    #[serde(default)]
    pub outside: BTreeMap<String, String>,
}

/// Commits left behind that are remembered.
pub const MAX_LEFT_BEHIND: usize = 50;

/// See [`State::resolving`]. The commit made on `onto` records `from` as
/// `leep.rebased_from`, so the server can tell which reviewed changesets it
/// replaces; the server checks content and treats the ids only as a hint.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvingLand {
    /// The changesets the land tried to add, newest first.
    pub from: Vec<ChangesetId>,
    pub target_ref: String,
    /// The head the conflicts were against: the working copy's base after
    /// the local rebase.
    pub onto: ChangesetId,
    /// The replaced changeset's message when `from` is one changeset: the
    /// resolution commit's default message. Absent in files written before
    /// it existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

impl ResolvingLand {
    /// The `leep.rebased_from` value: the ids joined with commas.
    pub fn rebased_from(&self) -> String {
        self.from
            .iter()
            .map(|id| id.to_string())
            .collect::<Vec<_>>()
            .join(",")
    }
}

/// See [`State::pending_land`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingLand {
    pub changeset: ChangesetId,
    pub target_ref: String,
    pub land_id: LandId,
}

/// See [`State::pending_squash`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingSquash {
    pub changeset: ChangesetId,
    /// The branch's head it has the tree of.
    pub tip: ChangesetId,
    /// Its parent: the target's head when it was made.
    pub onto: ChangesetId,
    pub target_ref: String,
}

#[derive(Debug)]
pub struct WorkCopy {
    pub root: PathBuf,
    pub config: Config,
    pub state: State,
}

/// Normalize a user-supplied prefix: strip slashes, validate; `""` = root.
pub fn normalize_prefix(p: &str) -> Result<String> {
    let t = p.trim_start_matches("./").trim_matches('/');
    if t.is_empty() || t == "." {
        return Ok(String::new());
    }
    RepoPath::new(t)?;
    Ok(t.to_string())
}

/// Write `bytes` to `path` via a temp file and rename.
pub fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    atomic_write_mode(path, bytes, false)
}

/// Like [`atomic_write`]; `private` creates the file owner-only (0600 on unix)
/// before any bytes are written, so a secret is never briefly world-readable.
///
/// The temp file's bytes are synced before the rename: otherwise a crash or
/// power loss soon after can leave the new name on an empty or partly
/// written file, and `.leep/state.json` or `config.json` unreadable. The
/// folder is not synced, so such a crash may still leave the old file. A
/// file system that cannot sync (some network drives refuse it) writes
/// without, as before ([`sync_unsupported`]); any other failure of the sync
/// fails the write and leaves the old file.
pub fn atomic_write_mode(path: &Path, bytes: &[u8], private: bool) -> Result<()> {
    write_replacing(path, bytes, private, true)
}

/// [`atomic_write`] for a file that only saves work (a record of what was
/// shown, a cache): losing it costs a repeat, so its bytes are not synced.
pub fn atomic_write_cache(path: &Path, bytes: &[u8]) -> Result<()> {
    write_replacing(path, bytes, false, false)
}

fn write_replacing(path: &Path, bytes: &[u8], private: bool, durable: bool) -> Result<()> {
    use std::io::Write;
    let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
    // A leftover temp file would keep its old, possibly wider mode, and
    // one that is a link would be written through: the temp file is always
    // a new one (`create_new` follows no link).
    let _ = fs::remove_file(&tmp);
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    if private {
        std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    }
    #[cfg(not(unix))]
    let _ = private;
    // A full disk names the file: "no space left" alone says not what for.
    let named = |e: std::io::Error| CliError::from(e).writing(path, WriteTo::Own);
    if durable && crate::changes::fail_write(path) {
        return Err(named(std::io::ErrorKind::StorageFull.into()));
    }
    opts.open(&tmp)
        .and_then(|mut f| {
            f.write_all(bytes)?;
            if durable {
                match f.sync_all() {
                    Err(e) if sync_unsupported(&e) => {}
                    other => other?,
                }
                #[cfg(test)]
                writes::record(writes::Step::Synced, &tmp);
            }
            Ok(())
        })
        .map_err(|e| {
            let _ = fs::remove_file(&tmp);
            named(e)
        })?;
    #[cfg(test)]
    writes::record(writes::Step::Renamed, &tmp);
    fs::rename(&tmp, path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        named(e)
    })?;
    // A cache file only saves work; a record is a change.
    if durable {
        crate::changes::changed();
    }
    Ok(())
}

/// Whether `path` is readable and writable by its owner alone (always so
/// where there are no such permissions).
fn owner_only(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::symlink_metadata(path).is_ok_and(|m| m.permissions().mode() & 0o077 == 0)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        true
    }
}

/// Whether a failed sync means the file system cannot sync at all, so the
/// write goes on unsynced, as it did before writes were synced. On macOS std
/// asks for `F_FULLFSYNC` alone, which some network file systems refuse. A
/// full disk or an I/O error is no such answer.
fn sync_unsupported(e: &std::io::Error) -> bool {
    use std::io::ErrorKind;
    if matches!(e.kind(), ErrorKind::Unsupported | ErrorKind::InvalidInput) {
        return true;
    }
    #[cfg(unix)]
    if let Some(code) = e.raw_os_error() {
        return [
            libc::ENOTSUP,
            libc::EOPNOTSUPP,
            libc::ENOSYS,
            libc::EINVAL,
            libc::ENOTTY,
        ]
        .contains(&code);
    }
    false
}

/// What [`write_replacing`] did to each temp file, in order, for the tests.
#[cfg(test)]
pub(crate) mod writes {
    use std::path::{Path, PathBuf};

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) enum Step {
        Synced,
        Renamed,
    }

    thread_local! {
        static STEPS: std::cell::RefCell<Vec<(Step, PathBuf)>> =
            const { std::cell::RefCell::new(Vec::new()) };
    }

    pub(crate) fn record(step: Step, tmp: &Path) {
        STEPS.with(|s| s.borrow_mut().push((step, tmp.to_path_buf())));
    }

    /// The steps recorded on this thread since the last call.
    pub(crate) fn take() -> Vec<(Step, PathBuf)> {
        STEPS.with(|s| std::mem::take(&mut *s.borrow_mut()))
    }
}

/// The `mtime_ns` of an entry whose cached hash must not be trusted: no
/// file has it, so the next scan reads and hashes the file again.
pub const RACY_MTIME_NS: i64 = i64::MIN;

thread_local! {
    /// See [`pin_fs_clock`].
    static PINNED_NOW: std::cell::RefCell<Vec<i64>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Restores the real filesystem clock on drop; see [`pin_fs_clock`].
#[doc(hidden)]
pub struct PinnedFsClock(());

impl Drop for PinnedFsClock {
    fn drop(&mut self) {
        PINNED_NOW.with(|p| p.borrow_mut().clear());
    }
}

/// For tests, on this thread: the "now" each [`WorkCopy::save_state`] reads,
/// in order, the last one repeating, instead of stamping `.leep/clock`.
/// Which side of a timestamp tick a save falls on depends on the
/// filesystem's granularity (multigrain kernels hand out fine timestamps
/// after a stat), so tests pin it to fail the same way everywhere:
/// `i64::MIN + 1` puts every recorded file in the save's tick, `i64::MAX`
/// puts the save long after all of them.
#[doc(hidden)]
pub fn pin_fs_clock(nows: &[i64]) -> PinnedFsClock {
    PINNED_NOW.with(|p| *p.borrow_mut() = nows.iter().rev().copied().collect());
    PinnedFsClock(())
}

fn pinned_now() -> Option<i64> {
    PINNED_NOW.with(|p| {
        let mut p = p.borrow_mut();
        if p.len() > 1 {
            p.pop()
        } else {
            p.last().copied()
        }
    })
}

/// The filesystem's current time, as the mtime of a file written now in
/// `dir`. `None` if it cannot be written or read; callers then trust nothing
/// less than they did before.
fn fs_now_ns(dir: &Path) -> Option<i64> {
    if let Some(now) = pinned_now() {
        return Some(now);
    }
    let stamp = dir.join("clock");
    let f = crate::records::open_nofollow(
        &stamp,
        fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true),
    )
    .ok()?;
    let md = f.metadata().ok()?;
    let ns = crate::status::mtime_ns(&md);
    (ns != 0).then_some(ns)
}

/// An entry recorded in the same timestamp tick as `now` (or later, with a
/// clock set ahead): an edit after this point could leave mtime and size
/// unchanged.
fn is_racy(f: &FileState, now: i64) -> bool {
    f.mtime_ns != RACY_MTIME_NS && f.mtime_ns >= now
}

/// Mark racily clean entries ([`is_racy`]) so they are rehashed next time.
fn smudge_racy(files: &mut BTreeMap<String, FileState>, now: i64) {
    for f in files.values_mut() {
        if is_racy(f, now) {
            f.mtime_ns = RACY_MTIME_NS;
        }
    }
}

/// Whether a path component names a control directory once the filesystem
/// has normalized it: case-insensitively, ignoring the code points HFS+
/// drops and the trailing dots and spaces Windows drops, and including the
/// 8.3 short names Windows gives such directories (`LEEP~1`, or `LEEP~2`
/// and on where another name took the first).
pub(crate) fn reserved_name(component: &str) -> bool {
    let ignorable = |c: &char| {
        matches!(
            c,
            '\u{200b}'..='\u{200f}'
                | '\u{202a}'..='\u{202e}'
                | '\u{2060}'..='\u{2064}'
                | '\u{206a}'..='\u{206f}'
                | '\u{feff}'
        )
    };
    let folded: String = component
        .chars()
        .filter(|c| !ignorable(c))
        .collect::<String>()
        .trim_end_matches(['.', ' '])
        .to_lowercase();
    let short = |base: &str| {
        folded
            .strip_prefix(base)
            .and_then(|n| n.strip_prefix('~'))
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
    };
    matches!(folded.as_str(), ".leep" | ".git") || short("leep") || short("git")
}

/// Names Windows maps to devices whatever the extension.
pub(crate) fn windows_device(component: &str) -> bool {
    let stem = component.split('.').next().unwrap_or("").trim_end();
    let stem = stem.to_ascii_lowercase();
    matches!(
        stem.as_str(),
        "con" | "prn" | "aux" | "nul" | "conin$" | "conout$"
    ) || ((stem.starts_with("com") || stem.starts_with("lpt"))
        && stem.len() == 4
        && stem.as_bytes()[3].is_ascii_digit()
        && stem.as_bytes()[3] != b'0')
}

/// Refuse a repository path the CLI must never write: one with a component
/// that names `.leep` (whose `config.json` holds the server URL and token)
/// or `.git` (whose hooks run as the user), in any spelling the filesystem
/// treats as the same name. With `windows`, also components that Windows
/// reads as a path separator, a drive or a device. The server allows these
/// names, so the check is here, where files are written.
pub fn check_repo_path(path: &str, windows: bool) -> Result<()> {
    for c in path.split('/') {
        let bad = if reserved_name(c) {
            Some("names a control directory")
        } else if windows && c.contains(['\\', ':']) {
            Some("contains a character Windows reads as a separator or drive")
        } else if windows && windows_device(c) {
            Some("is a Windows device name")
        } else {
            None
        };
        if let Some(why) = bad {
            return Err(CliError::server(format!(
                "refusing to write repository path {path:?}: component {c:?} {why}"
            ))
            .retryable(false));
        }
    }
    Ok(())
}

/// Whether a folder on the way from `root` to the repository path `path`
/// is a link. A part missing, or a file, ends the look: nothing is below it.
pub fn linked_parent(root: &Path, path: &str) -> bool {
    let mut dir = root.to_path_buf();
    let mut parts = path.split('/').peekable();
    while let Some(part) = parts.next() {
        if parts.peek().is_none() {
            break;
        }
        dir.push(part);
        match fs::symlink_metadata(&dir) {
            Ok(md) if md.file_type().is_symlink() => return true,
            Ok(md) if md.is_dir() => {}
            _ => return false,
        }
    }
    false
}

/// The one hint for a working copy at `root` whose records cannot be read
/// (a bad or missing state.json or config.json, a `.leep` that is no
/// folder), the same from every command: what is safe, and the steps that
/// keep the edited files without taking back what others landed since.
/// The fresh copy starts at the base the files were edited from when
/// state.json still names a whole one; without it, files others changed
/// would look like edits, so only the edited files are to be copied.
pub fn damaged_hint(root: &Path) -> String {
    let config = WorkCopy::recorded_config(root);
    let word = |s: &str| shell_word(s);
    let server = config
        .as_ref()
        .and_then(|c| word(&leep_core::redact::without_credentials(&c.server)));
    let target = config.as_ref().and_then(|c| word(&c.target_ref));
    let mut paths = String::new();
    if let Some(c) = &config {
        let (profile, prefixes) = match &c.profile {
            Some(p) => (word(p), &c.extra),
            None => (None, &c.prefixes),
        };
        if let Some(p) = profile {
            paths.push_str(&format!(" --profile {p}"));
        }
        for p in prefixes.iter().filter_map(|p| word(p)) {
            paths.push_str(&format!(" --prefix {p}"));
        }
    }
    let name = root
        .file_name()
        .map_or("copy".into(), |n| n.to_string_lossy().into_owned());
    let fresh = root.with_file_name(format!("{name}-fresh"));
    let here = word(&root.display().to_string()).unwrap_or_else(|| "THIS-FOLDER".into());
    let there = word(&fresh.display().to_string()).unwrap_or_else(|| "NEW-FOLDER".into());
    let fill = match (&server, &target) {
        (Some(_), Some(_)) => "",
        _ => " (fill in URL and REF: the server and the ref this folder was a working copy of)",
    };
    let server = server.unwrap_or_else(|| "URL".into());
    let target = target.unwrap_or_else(|| "REF".into());
    let init = format!("`leep init --server {server} --ref {target}{paths} {there}`{fill}");
    // A copied file replaces the server's whole; where someone changed it
    // since, only the diff shows their lines going.
    let diff = "before committing, look at `leep diff`: lines it takes out that you did not \
                touch are someone else's change since; put your edits into their version by \
                hand instead";
    let tail = format!(
        "Meanwhile, to ask the server alone, run the command from outside the working copy \
         with --server {server}"
    );
    // A cut-off `--keep-files` run left the records this way: running it
    // again finishes it, or says why it cannot.
    let rerun = if crate::commands::init_keep::cut_off_in(root) {
        format!(
            "A `leep init --keep-files` here was cut off before it finished; running it again \
             finishes it: `leep init --keep-files {here}` (it says why if it cannot). \
             Otherwise:\n"
        )
    } else {
        String::new()
    };
    let recipe = match WorkCopy::recorded_base(root) {
        Some(base) => format!(
            "leep changed none of the files here. To go on with your edits without taking back \
             what others landed since:\n  \
             1. make a working copy in a new folder: {init}\n  \
             2. in it, before copying anything, move it to the base these files were edited \
             from: `leep reset --hard {base}` (if the server does not have that id, the base is \
             not known: copy only the files you edited in place of step 3 and, {diff})\n  \
             3. copy this folder's files over it, all but .leep: `rsync -a --exclude=.leep \
             {here}/ {there}/`\n  \
             4. there, `leep status` shows your edits as changes (a file you deleted here comes \
             back; delete it again): commit them, `leep sync` brings in what landed on {target} \
             since, and `leep land` lands them\n\
             Shorter, when the server has that base and {target}'s history holds it (a commit \
             not landed yet is not): here, `leep init --keep-files --server {server} --ref \
             {target} {here}` makes this folder a working copy at that base without writing any \
             file, keeping the old records in .leep; it refuses, saying why, otherwise.\n\
             An unfinished merge or pick is not carried over. {tail}"
        ),
        None => format!(
            "leep changed none of the files here. The base these files were edited from is not \
             known, so a file someone changed on the server since would look like your edit, \
             and committing it would take their change back out. To go on with your edits:\n  \
             1. make a working copy in a new folder: {init}\n  \
             2. copy into it only the files you edited\n  \
             3. there, {diff}\n  \
             4. commit, and `leep land` lands them\n\
             An unfinished merge or pick, and commits not landed yet, are not carried over. \
             {tail}"
        ),
    };
    format!("{rerun}{recipe}")
}

/// `s` as one shell word to paste, quoted where it needs it; `None` for a
/// value with a control character, which no pasted command should carry.
pub fn shell_word(s: &str) -> Option<String> {
    if s.is_empty() || s.chars().any(char::is_control) {
        return None;
    }
    let safe = s.chars().all(|c| {
        c.is_ascii_alphanumeric()
            || matches!(c, '/' | '.' | '_' | '-' | ':' | '@' | '+' | '=' | ',')
            || (cfg!(windows) && c == '\\')
    });
    Some(if safe {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', r"'\''"))
    })
}

/// The `"base"` state.json starts with, from a file that may be cut off:
/// only a whole id with its closing quote, nothing guessed.
fn leading_base(text: &str) -> Option<ChangesetId> {
    let rest = text.trim_start().strip_prefix('{')?.trim_start();
    let rest = rest.strip_prefix("\"base\"")?.trim_start();
    let rest = rest.strip_prefix(':')?.trim_start().strip_prefix('"')?;
    let (id, after) = rest.split_at_checked(64)?;
    if !after.starts_with('"') || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    id.parse().ok()
}

/// The base state.json bytes name: from the whole file, or from a cut-off
/// one only as the whole id it starts with.
pub fn base_of_state(bytes: &[u8]) -> Option<ChangesetId> {
    match serde_json::from_slice::<State>(bytes) {
        Ok(state) => state.base,
        Err(_) => leading_base(&String::from_utf8_lossy(bytes)),
    }
}

/// Refuse to make a working copy where `root/.leep` is there in any form:
/// asked before any request, so no server is asked about a folder that
/// cannot become one.
pub fn refuse_existing(root: &Path) -> Result<()> {
    if root.join(DIR).symlink_metadata().is_err() {
        return Ok(());
    }
    let err = CliError::user(format!("{} is already a leep working copy", root.display()));
    let hint = match WorkCopy::open(root) {
        Ok(wc) => wc.unfinished_hint(),
        Err(_) => Some(damaged_hint(root)),
    };
    Err(match hint {
        Some(h) => err.with_hint(h),
        None => err,
    })
}

impl WorkCopy {
    /// The paths `leep status` marks conflicted: every unresolved one, and
    /// each with markers recorded that still has a marker line. A file
    /// whose markers were removed by hand, or that was deleted, is not one.
    pub fn conflicted_paths(&self) -> std::collections::BTreeSet<&str> {
        let s = &self.state;
        s.unresolved
            .iter()
            .chain(
                s.conflicts
                    .iter()
                    .filter(|p| crate::status::still_conflicted(self, p)),
            )
            .map(String::as_str)
            .collect()
    }

    /// `conflicted_count` in an exit 5 answer: how many paths
    /// [`conflicted_paths`](Self::conflicted_paths) holds.
    pub fn conflicted_count(&self) -> usize {
        self.conflicted_paths().len()
    }

    pub fn init(root: &Path, config: Config) -> Result<Self> {
        refuse_existing(root)?;
        let dir = root.join(DIR);
        fs::create_dir_all(&dir)?;
        let mut wc = WorkCopy {
            root: root.to_path_buf(),
            config,
            state: State::default(),
        };
        wc.save_config()?;
        wc.save_state()?;
        Ok(wc)
    }

    /// How to finish a working copy whose first checkout never happened or
    /// was cut off, as an `init` or `clone` killed part way leaves it.
    pub fn unfinished_hint(&self) -> Option<String> {
        let at = self.root.display();
        if let Some(id) = self.state.materializing {
            return Some(format!(
                "a checkout of {} there was cut off; `leep checkout {id}` in {at} finishes it",
                crate::fmt::short(id)
            ));
        }
        (self.state.base.is_none() && self.state.files.is_empty()).then(|| {
            format!(
                "nothing is checked out there yet, as when a `leep init` or `leep clone` \
                 stopped before writing any file; `leep sync` in {at} checks out the head \
                 of {}, if it has one",
                self.config.target_ref
            )
        })
    }

    /// The config a working copy at `root` records, if it can still be
    /// read when the rest of it cannot, under the checks [`Self::open`]
    /// makes: none from a `.leep` that is a link, or that names a path
    /// outside the folder.
    pub fn recorded_config(root: &Path) -> Option<Config> {
        crate::records::check_dir(root).ok()?;
        Self::config_in(&root.join(DIR))
    }

    /// The config the records in folder `dir` hold (a `.leep`, or the old
    /// records `leep init --keep-files` moved aside), checked as
    /// [`Self::recorded_config`] checks it.
    pub fn config_in(dir: &Path) -> Option<Config> {
        let bytes = crate::records::read_plain(&dir.join("config.json"), None).ok()?;
        let config: Config = serde_json::from_slice(&bytes).ok()?;
        config.check_paths().ok()?;
        Some(config)
    }

    /// The base a working copy at `root` records, from a state.json that
    /// may be cut off: only a whole id (it is the file's first field).
    pub fn recorded_base(root: &Path) -> Option<ChangesetId> {
        crate::records::check_dir(root).ok()?;
        let bytes = crate::records::read_plain(&root.join(DIR).join("state.json"), None).ok()?;
        base_of_state(&bytes)
    }

    /// Find the working copy containing `start` by walking up to a `.leep`.
    /// One that is no folder (a stray file, a dangling link) is passed by,
    /// so it cannot hide a working copy above it, and named only when
    /// there is none.
    pub fn discover(start: &Path) -> Result<Self> {
        let start = crate::paths::canonical(start)?;
        let mut stray = None;
        for dir in start.ancestors() {
            let leep = dir.join(DIR);
            if leep.is_dir() {
                return Self::open(dir);
            }
            if stray.is_none() && leep.symlink_metadata().is_ok() {
                stray = Some(dir);
            }
        }
        if let Some(dir) = stray {
            return Err(CliError::user(format!(
                "{} is not a folder, so this is no working copy that can be read",
                dir.join(DIR).display()
            ))
            .with_hint(damaged_hint(dir)));
        }
        Err(CliError::user(
            "not a leep working copy (no .leep found here or in any parent directory)",
        )
        .with_hint(
            "cd into a working copy, or make one: `leep init --server URL --ref main DIR` \
             (docs/QUICKSTART.md)",
        ))
    }

    pub fn open(root: &Path) -> Result<Self> {
        crate::records::check_dir(root)?;
        let dir = root.join(DIR);
        let damaged = |m: String| CliError::user(m).with_hint(damaged_hint(root));
        let read = |name: &str| -> Result<Vec<u8>> {
            crate::records::read_plain(&dir.join(name), None)
                .map_err(|e| damaged(format!("cannot read .leep/{name}: {e}")))
        };
        let config: Config = serde_json::from_slice(&read("config.json")?)
            .map_err(|e| damaged(format!("bad .leep/config.json: {e}")))?;
        let mut state: State = serde_json::from_slice(&read("state.json")?)
            .map_err(|e| damaged(format!("bad .leep/state.json: {e}")))?;
        config.check_paths()?;
        state.check_paths()?;
        if state
            .overlaying
            .as_ref()
            .is_some_and(|o| o.sparse.is_some())
        {
            state.sparse_open = state.overlaying.take().and_then(|o| o.sparse);
        }
        if !state.open_op() {
            state.sparse_open = None;
        }
        Ok(WorkCopy {
            root: root.to_path_buf(),
            config,
            state,
        })
    }

    /// Save only the sparse fields of the config (prefixes, profile and
    /// extra paths), leaving the rest as on disk. A materialize run saves
    /// them as it starts writing, so a run cut off part way leaves the list
    /// it needs to finish; a switch's other config changes wait for its
    /// own save.
    pub fn save_sparse_config(&self) -> Result<()> {
        let path = self.root.join(DIR).join("config.json");
        let on_disk = crate::records::read_plain(&path, None)
            .ok()
            .and_then(|b| serde_json::from_slice::<Config>(&b).ok());
        let Some(mut config) = on_disk else {
            return self.save_config();
        };
        if config.prefixes == self.config.prefixes
            && config.profile == self.config.profile
            && config.extra == self.config.extra
        {
            return Ok(());
        }
        config.prefixes = self.config.prefixes.clone();
        config.profile = self.config.profile.clone();
        config.extra = self.config.extra.clone();
        let b = serde_json::to_vec_pretty(&config)?;
        atomic_write_mode(&path, &b, config.token.is_some())
    }

    pub fn save_config(&self) -> Result<()> {
        let b = serde_json::to_vec_pretty(&self.config)?;
        let path = self.root.join(DIR).join("config.json");
        // A switch saves it twice, the second time unchanged: no write, and
        // no sync, for bytes already there. Not for a link, which the write
        // replaces, nor for a token in a file others may read, which the
        // write makes owner-only again.
        let private = self.config.token.is_some();
        if crate::records::read_plain(&path, None).is_ok_and(|on_disk| on_disk == b)
            && (!private || owner_only(&path))
        {
            return Ok(());
        }
        atomic_write_mode(&path, &b, private)
    }

    /// Save the state, first marking "racily clean" entries so the next
    /// status rehashes them (as git does with its index). A file whose
    /// recorded mtime is not older than this save can still be rewritten
    /// within the same timestamp tick, with the same size, and nothing on
    /// disk would tell the two versions apart. "Now" is read from the
    /// filesystem itself, by stamping a file in `.leep`, so the comparison
    /// uses the same clock and granularity as the files' own mtimes.
    ///
    /// The marks go into the state in memory too, not only into the saved
    /// copy. A command that writes files saves more than once (`land` saves
    /// after the checkout it runs, `rebase_locally` after its marker files);
    /// a later save, past the tick, would otherwise write the real mtimes
    /// back and drop the marks, and anything that scans in the same process
    /// would trust them. Every save of the state goes through here.
    pub fn save_state(&mut self) -> Result<()> {
        // For the tests, in debug builds only: `.leep` on a full disk.
        if cfg!(debug_assertions) && std::env::var_os("LEEP_DEBUG_STATE_FULL").is_some() {
            let full = std::io::Error::from(std::io::ErrorKind::StorageFull);
            let path = self.root.join(DIR).join("state.json");
            return Err(CliError::from(full).writing(&path, WriteTo::Own));
        }
        let state = &mut self.state;
        let open: std::collections::HashSet<&String> =
            state.conflicts.iter().chain(&state.unresolved).collect();
        state.sides.retain(|p, _| open.contains(p));
        let dir = self.root.join(DIR);
        if let Some(now) = fs_now_ns(&dir) {
            smudge_racy(&mut self.state.files, now);
        }
        // The record of what a commit must ask for goes with the operation
        // that commit ends; alone, a commit would leave those changes out.
        if self.state.sparse_open.is_some()
            && self.state.overlaying.is_none()
            && !self.state.open_op()
        {
            return Err(CliError::user(
                "internal error: the record of the changes outside this sparse checkout \
                 has no merge, pick or land resolution to go with; nothing was saved",
            ));
        }
        let bytes = match (&self.state.sparse_open, &self.state.overlaying) {
            (Some(open), None) if self.state.open_op() => {
                let mut on_disk = self.state.clone();
                on_disk.overlaying = Some(Overlaying {
                    base: self.state.base,
                    paths: self.state.op_wrote(),
                    aborting: false,
                    discarded: Vec::new(),
                    unsure: false,
                    sparse: Some(open.clone()),
                    resume: None,
                    clean_op: None,
                });
                serde_json::to_vec(&on_disk)?
            }
            _ => serde_json::to_vec(&self.state)?,
        };
        atomic_write(&dir.join("state.json"), &bytes)
    }

    pub fn abs(&self, path: &str) -> PathBuf {
        self.root.join(path)
    }

    /// Where to read the repository file `path`, or `None` when a folder on
    /// the way is a link: what is behind it is outside the working copy, so
    /// the path counts as not there, as the walk treats a link it meets.
    /// The last part may be a link; callers read it as one.
    pub fn abs_for_read(&self, path: &str) -> Option<PathBuf> {
        (!linked_parent(&self.root, path)).then(|| self.root.join(path))
    }

    /// Where to write or remove the repository file `path`, refusing what a
    /// malicious server or repository could use to reach outside the working
    /// copy or into control directories: a reserved name (see
    /// [`check_repo_path`]) or a directory on the way that is a symbolic
    /// link, such as one an earlier write of the same checkout created. Check
    /// right before each write, since earlier writes change the answer.
    pub fn abs_for_write(&self, path: &str) -> Result<PathBuf> {
        self.abs_for_write_past(path, &|_| false)
    }

    /// [`Self::abs_for_write`] for the checks before a command's first
    /// write, which pass a link on the way that the same command removes
    /// (`removed`) before it writes below it; the check right before that
    /// write no longer finds the link.
    pub fn abs_for_write_past(
        &self,
        path: &str,
        removed: &dyn Fn(&str) -> bool,
    ) -> Result<PathBuf> {
        // Checked when the records were read, and again here, where a path
        // from anywhere becomes one on disk.
        if RepoPath::new(path).is_err() {
            return Err(CliError::server(format!(
                "refusing to write {}: it is not a path inside the working copy",
                crate::fmt::one_line(&format!("{path:?}"))
            ))
            .retryable(false));
        }
        check_repo_path(path, cfg!(windows))?;
        let mut dir = self.root.clone();
        let mut done = 0;
        let mut parts = path.split('/').peekable();
        while let Some(part) = parts.next() {
            if parts.peek().is_none() {
                break;
            }
            dir.push(part);
            match fs::symlink_metadata(&dir) {
                Ok(md) if md.file_type().is_symlink() && removed(&path[..done + part.len()]) => {
                    break;
                }
                Ok(md) if md.file_type().is_symlink() => {
                    return Err(CliError::server(format!(
                        "refusing to write {path}: {} is a symbolic link, so the file \
                         would land outside the working copy",
                        dir.strip_prefix(&self.root).unwrap_or(&dir).display()
                    ))
                    .retryable(false));
                }
                Ok(_) => done += part.len() + 1,
                Err(_) => break,
            }
        }
        Ok(self.root.join(path))
    }

    /// Sparse prefixes, with `[""]` (whole repo) when none are configured.
    pub fn prefixes(&self) -> Vec<String> {
        if self.config.prefixes.is_empty() {
            vec![String::new()]
        } else {
            self.config.prefixes.clone()
        }
    }

    pub fn in_scope(&self, path: &str) -> bool {
        self.prefixes()
            .iter()
            .any(|p| RepoPath::new(path).is_ok_and(|rp| rp.is_within(p)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pasted_word_is_quoted_and_a_control_character_left_out() {
        assert_eq!(
            shell_word("https://h:8080/r").as_deref(),
            Some("https://h:8080/r")
        );
        assert_eq!(shell_word("a b").as_deref(), Some("'a b'"));
        assert_eq!(shell_word("it's").as_deref(), Some(r"'it'\''s'"));
        assert_eq!(shell_word("x;rm -rf ~").as_deref(), Some("'x;rm -rf ~'"));
        assert_eq!(shell_word("a\nb"), None);
        assert_eq!(shell_word(""), None);
        let back = shell_word(r"C:\w").unwrap();
        assert_eq!(back == r"C:\w", cfg!(windows), "{back}");
    }

    #[test]
    fn only_a_whole_leading_base_is_read_from_a_cut_off_state() {
        let id = "ab".repeat(32);
        let whole = format!("{{\n  \"base\": \"{id}\",\n  \"files\": {{\"a\": {{\"con");
        assert_eq!(
            leading_base(&whole).map(|b| b.to_string()),
            Some(id.clone())
        );
        assert_eq!(leading_base(&format!("{{\"base\":\"{}", &id[..63])), None);
        assert_eq!(leading_base(&format!("{{\"base\":\"{id}")), None);
        assert_eq!(leading_base(&format!("{{\"base\":\"{id}0\"")), None);
        assert_eq!(leading_base("{\"base\":null,"), None);
        assert_eq!(
            leading_base(&format!("{{\"files\":{{}},\"base\":\"{id}\"")),
            None
        );
    }

    /// The state and config are synced before the rename that puts them in
    /// place; a cache is renamed unsynced.
    #[test]
    fn a_state_file_is_synced_before_its_rename() {
        use writes::Step;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        writes::take();
        atomic_write(&path, b"{}").unwrap();
        let steps = writes::take();
        let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
        assert_eq!(
            steps,
            [(Step::Synced, tmp.clone()), (Step::Renamed, tmp.clone())]
        );
        assert_eq!(fs::read(&path).unwrap(), b"{}");
        atomic_write_cache(&path, b"[]").unwrap();
        assert_eq!(writes::take(), [(Step::Renamed, tmp)]);
        assert_eq!(fs::read(&path).unwrap(), b"[]");
    }

    /// "Cannot sync here" lets an unsynced write go on; a full disk or an
    /// I/O error does not.
    #[test]
    fn only_a_sync_the_file_system_cannot_do_is_skipped() {
        use std::io::{Error, ErrorKind};
        assert!(sync_unsupported(&Error::from(ErrorKind::Unsupported)));
        assert!(sync_unsupported(&Error::from(ErrorKind::InvalidInput)));
        assert!(!sync_unsupported(&Error::from(ErrorKind::StorageFull)));
        assert!(!sync_unsupported(&Error::other("i/o")));
        #[cfg(unix)]
        {
            for code in [
                libc::ENOTSUP,
                libc::EOPNOTSUPP,
                libc::ENOSYS,
                libc::EINVAL,
                libc::ENOTTY,
            ] {
                assert!(sync_unsupported(&Error::from_raw_os_error(code)), "{code}");
            }
            for code in [libc::EIO, libc::ENOSPC, libc::EDQUOT, libc::EROFS] {
                assert!(!sync_unsupported(&Error::from_raw_os_error(code)), "{code}");
            }
        }
    }

    /// A config with a token in a file others may read is written again,
    /// owner-only, though its bytes are unchanged; so is one behind a link.
    #[cfg(unix)]
    #[test]
    fn an_unchanged_config_is_still_made_private_and_not_followed() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let mut wc = WorkCopy::init(
            d.path(),
            serde_json::from_str(r#"{"server":"http://127.0.0.1:1"}"#).unwrap(),
        )
        .unwrap();
        wc.config.token = Some("t".into());
        wc.save_config().unwrap();
        let path = d.path().join(DIR).join("config.json");
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&path), 0o600);
        writes::take();
        wc.save_config().unwrap();
        assert_eq!(writes::take(), [], "owner-only and unchanged");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        wc.save_config().unwrap();
        assert_eq!(writes::take().len(), 2);
        assert_eq!(mode(&path), 0o600);

        // A link to a file with the same bytes is replaced by the file
        // (without a token, so only the link decides).
        wc.config.token = None;
        wc.save_config().unwrap();
        let elsewhere = d.path().join("elsewhere.json");
        fs::rename(&path, &elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &path).unwrap();
        wc.save_config().unwrap();
        assert!(!fs::symlink_metadata(&path)
            .unwrap()
            .file_type()
            .is_symlink());
    }

    /// A config saved again unchanged is not written again; a changed one
    /// is, synced.
    #[test]
    fn an_unchanged_config_is_not_written_again() {
        let d = tempfile::tempdir().unwrap();
        let mut wc = WorkCopy::init(
            d.path(),
            serde_json::from_str(r#"{"server":"http://127.0.0.1:1"}"#).unwrap(),
        )
        .unwrap();
        writes::take();
        wc.save_config().unwrap();
        assert_eq!(writes::take(), []);
        wc.config.target_ref = "other".into();
        wc.save_config().unwrap();
        let steps: Vec<writes::Step> = writes::take().into_iter().map(|(s, _)| s).collect();
        assert_eq!(steps, [writes::Step::Synced, writes::Step::Renamed]);
    }

    /// `materializing_for` is optional both ways: a file without it loads,
    /// and a field this version does not know is ignored, as an older CLI
    /// ignores `materializing_for` itself.
    #[test]
    fn the_command_of_a_cut_off_checkout_is_optional() {
        let mut v = serde_json::to_value(State::default()).unwrap();
        v["materializing"] = serde_json::json!("ab".repeat(32));
        let old: State = serde_json::from_value(v).unwrap();
        assert!(old.materializing.is_some() && old.materializing_for.is_none());

        let mut st = old.clone();
        st.materializing_for = Some(MaterializingFor {
            command: "switch".into(),
            target_ref: Some("other".into()),
        });
        let mut v = serde_json::to_value(&st).unwrap();
        assert_eq!(
            v["materializing_for"],
            serde_json::json!({"command": "switch", "target_ref": "other"})
        );
        v["a_field_from_a_newer_cli"] = serde_json::json!({"x": 1});
        let back: State = serde_json::from_value(v).unwrap();
        assert_eq!(back, st);
        assert!(!serde_json::to_string(&old)
            .unwrap()
            .contains("materializing_for"));
    }

    /// A record of changes outside with no operation open is never saved:
    /// a commit after it would leave those changes out.
    #[test]
    fn a_sparse_record_without_its_operation_is_not_saved() {
        let dir = tempfile::tempdir().unwrap();
        let mut wc = WorkCopy::init(
            dir.path(),
            Config {
                server: "http://x".into(),
                target_ref: "main".into(),
                prefixes: vec!["src".into()],
                token: None,
                author: None,
                commit: Default::default(),
                land: Default::default(),
                profile: None,
                extra: Vec::new(),
            },
        )
        .unwrap();
        let base = ChangesetId(Hash::of_blob(b"cs"));
        wc.state.base = Some(base);
        wc.save_state().unwrap();
        let before = fs::read(dir.path().join(DIR).join("state.json")).unwrap();
        wc.state.sparse_open = Some(SparseOpen {
            prefixes: vec!["src".into()],
            outside: [("doc/a.md".to_string(), "M".to_string())].into(),
        });
        let e = wc.save_state().unwrap_err();
        assert!(e.to_string().contains("internal error"), "{e}");
        assert_eq!(
            fs::read(dir.path().join(DIR).join("state.json")).unwrap(),
            before
        );
        // With the land it goes with, it is saved.
        wc.state.resolving = Some(ResolvingLand {
            from: vec![base],
            target_ref: "main".into(),
            onto: base,
            message: None,
        });
        wc.save_state().unwrap();
    }

    #[test]
    fn state_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let mut wc = WorkCopy::init(
            dir.path(),
            Config {
                server: "http://x".into(),
                target_ref: "main".into(),
                prefixes: vec!["src".into()],
                token: None,
                author: None,
                commit: Default::default(),
                land: Default::default(),
                profile: None,
                extra: Vec::new(),
            },
        )
        .unwrap();
        wc.state.base = Some(ChangesetId(Hash::of_blob(b"cs")));
        wc.state.files.insert(
            "src/a.rs".into(),
            FileState {
                content: Hash::of_blob(b"a"),
                kind: FileKind::Executable,
                size: 1,
                mtime_ns: 1_700_000_000_123_456_789,
            },
        );
        wc.state.conflicts.push("src/a.rs".into());
        wc.state.unresolved.push("src/b.bin".into());
        wc.state.stashes.push(Stash {
            id: ChangesetId(Hash::of_blob(b"stash")),
            base: wc.state.base,
            message: "wip".into(),
            timestamp: 5,
        });
        wc.state.merge_in_progress = Some(MergeState {
            other: ChangesetId(Hash::of_blob(b"other")),
            message: "Merge x".into(),
            added: vec!["src/new.rs".into()],
            wrote: None,
            wrote_kinds: Default::default(),
            kept_aside: Vec::new(),
            resolved: Vec::new(),
        });
        wc.state.pick_in_progress = Some(PickState {
            from: ChangesetId(Hash::of_blob(b"from")),
            message: "Revert \"x\"".into(),
            revert: true,
            added: vec![],
            wrote: None,
            wrote_kinds: Default::default(),
            kept_aside: Vec::new(),
            temp: None,
            resolved: Vec::new(),
        });
        wc.save_state().unwrap();
        let back = WorkCopy::open(dir.path()).unwrap();
        assert_eq!(back.state, wc.state);
        assert_eq!(back.config, wc.config);
        assert!(WorkCopy::init(dir.path(), wc.config.clone()).is_err());
    }

    /// Security review 2026-10, S-02.
    #[test]
    fn control_directories_are_never_written_in_any_spelling() {
        for bad in [
            ".leep/config.json",
            "sub/.leep/state.json",
            ".LEEP/config.json",
            ".git/hooks/post-checkout",
            "a/.Git/config",
            ".git./hooks/x",
            ".leep /x",
            ".g\u{200c}it/hooks/x",
            "\u{feff}.leep/x",
            "GIT~1/hooks/x",
            "LEEP~2/config.json",
            "git~12/config",
        ] {
            assert!(check_repo_path(bad, false).is_err(), "{bad:?}");
            assert!(check_repo_path(bad, true).is_err(), "{bad:?}");
        }
        for ok in [
            ".leepignore",
            ".gitignore",
            "a/.github/x",
            "leep/x",
            "x.git",
            "leep~",
            "leep~x",
            "git~1a",
        ] {
            check_repo_path(ok, false).unwrap();
            check_repo_path(ok, true).unwrap();
        }
        // Only Windows reads these as separators, drives or devices.
        for win in [
            "a\\..\\..\\x",
            "C:",
            "a/c:evil",
            "CON",
            "dir/nul.txt",
            "com1.c",
            "LPT9",
        ] {
            check_repo_path(win, false).unwrap();
            assert!(check_repo_path(win, true).is_err(), "{win:?}");
        }
        for ok in ["com0", "console.c", "nullable.rs", "com10"] {
            check_repo_path(ok, true).unwrap();
        }
    }

    /// Whatever passed the checks before, a path that leaves the working
    /// copy is never turned into one to write.
    #[test]
    fn a_write_never_leaves_the_working_copy() {
        let d = tempfile::tempdir().unwrap();
        let wc = WorkCopy::init(
            d.path(),
            serde_json::from_str(r#"{"server":"http://127.0.0.1:1"}"#).unwrap(),
        )
        .unwrap();
        for bad in ["../x", "a/../../x", "/etc/passwd", "", "a//b", "./a"] {
            assert!(wc.abs_for_write(bad).is_err(), "{bad:?}");
        }
        assert_eq!(wc.abs_for_write("a/b").unwrap(), d.path().join("a/b"));
    }

    #[cfg(unix)]
    #[test]
    fn writes_never_go_through_a_symlinked_directory() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let wc = WorkCopy::init(
            dir.path(),
            Config {
                server: "http://x".into(),
                target_ref: "main".into(),
                prefixes: vec![],
                token: None,
                author: None,
                commit: Default::default(),
                land: Default::default(),
                profile: None,
                extra: Vec::new(),
            },
        )
        .unwrap();
        std::os::unix::fs::symlink(outside.path(), dir.path().join("a")).unwrap();
        let e = wc.abs_for_write("a/pwned").unwrap_err().to_string();
        assert!(e.contains("symbolic link"), "{e}");
        assert!(wc.abs_for_write("a/b/c").is_err());
        // The link itself may be replaced, and real directories are fine.
        assert_eq!(wc.abs_for_write("a").unwrap(), dir.path().join("a"));
        fs::create_dir_all(dir.path().join("d/e")).unwrap();
        assert_eq!(wc.abs_for_write("d/e/f").unwrap(), dir.path().join("d/e/f"));
        assert!(wc.abs_for_write("new/dir/f").is_ok());
    }

    /// `author` is optional both ways: a file written before it existed
    /// loads, and a config without one is written without the key, so an
    /// older CLI reads it unchanged.
    #[test]
    fn config_author_is_optional() {
        let old: Config = serde_json::from_str(r#"{"server":"http://x"}"#).unwrap();
        assert_eq!(old.author, None);
        let v = serde_json::to_value(&old).unwrap();
        assert!(v.get("author").is_none(), "{v}");
        let with: Config =
            serde_json::from_str(r#"{"server":"http://x","author":"A <a@x>"}"#).unwrap();
        assert_eq!(with.author.as_deref(), Some("A <a@x>"));
        assert_eq!(serde_json::to_value(&with).unwrap()["author"], "A <a@x>");
    }

    #[test]
    fn token_precedence() {
        let r = resolve_token;
        assert_eq!(r(Some("f"), Some("e"), Some("c")).as_deref(), Some("f"));
        assert_eq!(r(None, Some("e"), Some("c")).as_deref(), Some("e"));
        assert_eq!(r(None, None, Some("c")).as_deref(), Some("c"));
        assert_eq!(r(None, None, None), None);
        // Empty or blank values fall through.
        assert_eq!(r(Some(""), Some(" "), Some("c")).as_deref(), Some("c"));
        assert_eq!(r(Some(" f \n"), None, None).as_deref(), Some("f"));
    }

    /// `{:?}` shows neither the token nor a credential in the address.
    #[test]
    fn config_debug_hides_the_credential_in_the_server() {
        let cfg = Config {
            server: "https://bot:SENTINEL@leep.example/r".into(),
            target_ref: "main".into(),
            prefixes: vec![],
            token: Some("TOKENVALUE".into()),
            author: None,
            commit: Default::default(),
            land: Default::default(),
            profile: None,
            extra: Vec::new(),
        };
        let shown = format!("{cfg:?}");
        assert!(
            !shown.contains("SENTINEL") && !shown.contains("TOKENVALUE"),
            "{shown}"
        );
        assert!(shown.contains("https://***@leep.example/r"), "{shown}");
    }

    #[test]
    fn token_in_config_is_private_and_redacted() {
        let dir = tempfile::tempdir().unwrap();
        let wc = WorkCopy::init(
            dir.path(),
            Config {
                server: "http://x".into(),
                target_ref: "main".into(),
                prefixes: vec![],
                token: Some("s3cret".into()),
                author: None,
                commit: Default::default(),
                land: Default::default(),
                profile: None,
                extra: Vec::new(),
            },
        )
        .unwrap();
        #[cfg(unix)]
        {
            let cfg = dir.path().join(DIR).join("config.json");
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&cfg).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
            // Re-saving keeps it private.
            wc.save_config().unwrap();
            let mode = fs::metadata(&cfg).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        assert!(!format!("{wc:?}").contains("s3cret"));
        assert_eq!(
            WorkCopy::open(dir.path()).unwrap().config.token.as_deref(),
            Some("s3cret")
        );
    }

    #[test]
    fn old_config_without_token_loads() {
        let c: Config = serde_json::from_str(r#"{"server":"http://x"}"#).unwrap();
        assert_eq!(c.token, None);
        let out = serde_json::to_string(&c).unwrap();
        assert!(!out.contains("token"));
    }

    #[test]
    fn state_without_stashes_loads() {
        let old = r#"{"base":null,"files":{},"conflicts":[]}"#;
        let st: State = serde_json::from_str(old).unwrap();
        assert!(st.stashes.is_empty());
        assert!(st.merge_in_progress.is_none() && st.pick_in_progress.is_none());
        let out = serde_json::to_string(&st).unwrap();
        assert!(!out.contains("in_progress"), "unset fields are not written");
        assert!(st.pending_land.is_none() && !out.contains("pending_land"));
        assert!(st.pending_squash.is_none() && !out.contains("pending_squash"));
        assert!(st.materializing.is_none() && !out.contains("materializing"));
    }

    #[test]
    fn a_second_init_says_how_to_finish_the_first() {
        let d = tempfile::tempdir().unwrap();
        let config: Config = serde_json::from_str(r#"{"server":"http://x"}"#).unwrap();
        let mut wc = WorkCopy::init(d.path(), config.clone()).unwrap();
        let hint = |e: CliError| format!("{e:?}");
        let e = hint(WorkCopy::init(d.path(), config.clone()).unwrap_err());
        assert!(
            e.contains("already a leep working copy") && e.contains("`leep sync`"),
            "{e}"
        );

        let id = ChangesetId(Hash::of_blob(b"x"));
        wc.state.materializing = Some(id);
        wc.save_state().unwrap();
        let e = hint(WorkCopy::init(d.path(), config.clone()).unwrap_err());
        assert!(e.contains(&format!("`leep checkout {id}`")), "{e}");

        wc.state.materializing = None;
        wc.state.base = Some(id);
        wc.save_state().unwrap();
        let e = hint(WorkCopy::init(d.path(), config).unwrap_err());
        assert!(e.contains("hint: None"), "{e}");
    }

    #[test]
    fn prefixes() {
        assert_eq!(normalize_prefix("/src/").unwrap(), "src");
        assert_eq!(normalize_prefix("./a/b").unwrap(), "a/b");
        assert_eq!(normalize_prefix(".").unwrap(), "");
        assert!(normalize_prefix("a/../b").is_err());
    }

    /// The sides an older leep records and reads (ADR 0147: test both ways).
    #[derive(Debug, Serialize, Deserialize)]
    struct OlderSides {
        ours: ConflictSide,
        theirs: ConflictSide,
    }

    fn sides_with(deleted: Option<DeletedConflict>) -> ConflictSides {
        let file = SideFile {
            content: Hash::of_blob(b"x\n"),
            kind: FileKind::Regular,
            size: 2,
        };
        ConflictSides {
            ours: ConflictSide {
                label: "yours".into(),
                file: None,
            },
            theirs: ConflictSide {
                label: "0123abcd (merging)".into(),
                file: Some(file),
            },
            deleted,
        }
    }

    #[test]
    fn deleted_sides_are_read_by_an_older_leep() {
        let new = sides_with(Some(DeletedConflict {
            kept: MarkerSide::Ours,
            renamed: Some(leep_core::api::ConflictRename {
                to: leep_core::RepoPath::new("b.txt").unwrap(),
                similarity: 100,
                exact: true,
                also: 1,
            }),
            unsearched: false,
            base: Some(SideFile {
                content: Hash::of_blob(b"base\n"),
                kind: FileKind::Regular,
                size: 5,
            }),
        }));
        let json = serde_json::to_string(&new).unwrap();
        assert!(
            json.contains(r#""deleted":{"kept":"ours","renamed":{"to":"b.txt""#),
            "{json}"
        );
        assert!(!json.contains("unsearched"), "{json}");
        assert!(json.contains(r#""base":{"content":"#), "{json}");
        let old: OlderSides = serde_json::from_str(&json).unwrap();
        assert_eq!(old.ours, new.ours);
        assert_eq!(old.theirs, new.theirs);
        let back: ConflictSides = serde_json::from_str(&json).unwrap();
        assert_eq!(back, new);
    }

    #[test]
    fn sides_an_older_leep_wrote_load_without_deleted() {
        let new = sides_with(None);
        let old = OlderSides {
            ours: new.ours.clone(),
            theirs: new.theirs.clone(),
        };
        let json = serde_json::to_string(&old).unwrap();
        let read: ConflictSides = serde_json::from_str(&json).unwrap();
        assert_eq!(read, new);
        assert_eq!(
            serde_json::to_string(&read).unwrap(),
            json,
            "nothing new is written"
        );
        let unsearched = DeletedConflict {
            kept: MarkerSide::Theirs,
            renamed: None,
            unsearched: true,
            base: None,
        };
        let json = serde_json::to_string(&unsearched).unwrap();
        assert_eq!(json, r#"{"kept":"theirs","unsearched":true}"#);
        // One recorded before `base` existed reads without it.
        let read: DeletedConflict = serde_json::from_str(&json).unwrap();
        assert_eq!(read, unsearched);
    }
}
