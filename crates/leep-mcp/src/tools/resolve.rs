//! `leep_resolve_and_land`: finish a conflicted `leep_commit_and_land` by
//! sending only the conflicting files. The rest of the change is the `clean`
//! map the server returned with the conflict, whose blobs it already holds.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use leep_cli::error::CliError;
use leep_core::api::{Authorship, Conflict, MergeRequest, MAX_MISSING_BLOBS};
use leep_core::changeset::{EXTRA_AGENT_REQUEST_ID, EXTRA_REBASED_FROM};
use leep_core::{Changeset, ChangesetId, FileChange, FileKind, Hash, RepoPath};
use serde::Deserialize;
use serde_json::{json, Value};

use super::commit::{non_empty, timeless, Earlier, Edit, Lander, LOOK_UNTIL};
use super::known::Against;
use super::{parse_args, ToolError, ToolOutput, ToolResult};
use crate::Server;

use leep_core::api::FEATURE_LAND_CLEAN_BLOBS;

/// Conflicts remembered per MCP process; the oldest is forgotten first.
const MAX_REMEMBERED: usize = 64;

/// Each conflict's sides in words: size, kind when not a regular file, or
/// deleted.
fn shapes(conflicts: &[Conflict]) -> BTreeMap<RepoPath, String> {
    let side = |name: &str, f: &Option<leep_core::api::FileInfo>| match f {
        None => format!("{name} deleted"),
        Some(f) if f.kind == FileKind::Regular => format!("{name} {} bytes", f.size),
        Some(f) => format!("{name} {} bytes, {:?}", f.size, f.kind).to_lowercase(),
    };
    // A deleting side that moved the file says where, escaped as the path
    // is, so a path named only here is not resolved as a plain delete.
    let gone =
        |name: &str, c: &Conflict, f: &Option<leep_core::api::FileInfo>| match (f, &c.renamed) {
            (None, Some(r)) => {
                format!("{name} moved to {}", leep_cli::fmt::one_line(r.to.as_str()))
            }
            _ => side(name, f),
        };
    conflicts
        .iter()
        .map(|c| {
            let base = match &c.base {
                None => "no base".to_string(),
                b => side("base", b),
            };
            let words = format!(
                "{base}, {}, {}",
                gone("ours", c, &c.ours),
                gone("theirs", c, &c.theirs)
            );
            (c.path.clone(), words)
        })
        .collect()
}

/// What a conflict report left to finish: everything but the conflicting
/// paths' content.
#[derive(Clone)]
pub(crate) struct PendingConflict {
    pub id: String,
    pub target_ref: String,
    pub onto: ChangesetId,
    /// The changeset that conflicted: its message and `extra` carry over.
    pub changeset: ChangesetId,
    /// Changes relative to `onto` for every path that merged cleanly.
    pub clean: BTreeMap<RepoPath, FileChange>,
    /// Each conflicting path, with the kind the agent's side had (else the
    /// ref's), kept when a resolution does not set `executable`.
    pub conflicts: BTreeMap<RepoPath, Option<FileKind>>,
    /// Each conflicting path's sides, as the refusal that names the paths
    /// still unresolved shows them (`base 120 bytes, ours deleted, ...`).
    pub shapes: BTreeMap<RepoPath, String>,
    /// The request the land belongs to; it keeps naming the land, so a
    /// resolution lands at most once (ADR 0057).
    pub request_id: String,
    pub create: bool,
    /// A conflicted `leep_merge`: `changeset` is the head merged in, and the
    /// resolution is a merge of `onto` and it.
    pub merge: Option<super::merge::MergeFrom>,
}

#[derive(Default)]
pub(crate) struct Conflicts(VecDeque<PendingConflict>, VecDeque<(String, Finished)>);

impl Conflicts {
    /// Remember `c`, replacing an earlier conflict of the same request.
    fn remember(&mut self, c: PendingConflict) {
        self.0
            .retain(|p| p.id != c.id && p.request_id != c.request_id);
        self.0.push_back(c);
        while self.0.len() > MAX_REMEMBERED {
            self.0.pop_front();
        }
    }

    fn forget(&mut self, id: &str) {
        self.0.retain(|p| p.id != id);
    }

    /// `p` landed (at `landed`, when the answer named it): forgotten, and
    /// remembered as finished.
    fn finish(&mut self, p: &PendingConflict, landed: Option<String>) {
        self.forget(&p.id);
        self.1.retain(|(id, _)| *id != p.id);
        self.1.push_back((
            p.id.clone(),
            Finished {
                target_ref: p.target_ref.clone(),
                landed,
                merge: p.merge.is_some(),
            },
        ));
        while self.1.len() > MAX_FINISHED {
            self.1.pop_front();
        }
    }

    fn finished(&self, id: &str) -> Option<&Finished> {
        self.1.iter().rev().find(|(i, _)| i == id).map(|e| &e.1)
    }
}

/// How the `conflict_id` of a conflict `leep_merge` reported begins.
pub(crate) const MERGE_ID: &str = "merge-";

/// The most finished conflicts remembered, for a repeat's answer.
const MAX_FINISHED: usize = 256;

/// A conflict this process resolved and landed: a repeat of the call that
/// did it is told where it landed instead of that the conflict is unknown.
#[derive(Clone)]
pub(crate) struct Finished {
    target_ref: String,
    landed: Option<String>,
    merge: bool,
}

/// A stable name for one conflict: the same changeset conflicting at the
/// same head gets the same id, in any process.
pub(crate) fn conflict_id(changeset: &ChangesetId, onto: &ChangesetId) -> String {
    let mut h = blake3::Hasher::new();
    h.update(b"leep-mcp-conflict\0");
    h.update(changeset.to_string().as_bytes());
    h.update(b"\0");
    h.update(onto.to_string().as_bytes());
    hex(&h.finalize().as_bytes()[..8])
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// The request key a land without a `request_id` is named by once it
/// conflicted, so resolving it twice still lands once.
pub(crate) fn conflict_request(changeset: &ChangesetId, onto: &ChangesetId) -> String {
    format!("conflict:{}", conflict_id(changeset, onto))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    conflict_id: Option<String>,
    onto: Option<String>,
    #[serde(default)]
    resolutions: Vec<Edit>,
    message: Option<String>,
    /// Land without the pre-flight check (ADR 0096 amendment).
    #[serde(default)]
    force: bool,
}

impl Server {
    /// Remember a conflict report so `leep_resolve_and_land` can finish it.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn remember_conflict(
        &self,
        target_ref: &str,
        changeset: ChangesetId,
        onto: ChangesetId,
        conflicts: &[Conflict],
        clean: &BTreeMap<RepoPath, FileChange>,
        request_id: &str,
        create: bool,
    ) -> String {
        let id = conflict_id(&changeset, &onto);
        self.conflicts.lock().unwrap().remember(PendingConflict {
            id: id.clone(),
            target_ref: target_ref.to_string(),
            onto,
            changeset,
            clean: clean.clone(),
            conflicts: conflicts
                .iter()
                .map(|c| {
                    let kind = c.theirs.as_ref().or(c.ours.as_ref()).map(|f| f.kind);
                    (c.path.clone(), kind)
                })
                .collect(),
            shapes: shapes(conflicts),
            request_id: request_id.to_string(),
            create,
            merge: None,
        });
        id
    }

    /// Remember a conflicted merge of `theirs` into `target` at `ours`.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn remember_merge_conflict(
        &self,
        target: &str,
        ours: ChangesetId,
        theirs: ChangesetId,
        conflicts: &[Conflict],
        clean: &BTreeMap<RepoPath, FileChange>,
        request_id: &str,
        m: super::merge::MergeFrom,
    ) -> String {
        // Marked, so that a process that no longer knows it can still tell
        // that leep_merge reported it. The request keeps the bare id.
        let id = format!(
            "{MERGE_ID}{}",
            super::merge::merge_conflict_id(&ours, &theirs)
        );
        self.conflicts.lock().unwrap().remember(PendingConflict {
            id: id.clone(),
            target_ref: target.to_string(),
            onto: ours,
            changeset: theirs,
            clean: clean.clone(),
            conflicts: conflicts
                .iter()
                .map(|c| {
                    let kind = c.theirs.as_ref().or(c.ours.as_ref()).map(|f| f.kind);
                    (c.path.clone(), kind)
                })
                .collect(),
            shapes: shapes(conflicts),
            request_id: request_id.to_string(),
            create: false,
            merge: Some(m),
        });
        id
    }

    /// The refusal for resolutions that leave conflicting paths out: the
    /// first of them in path order, as many as a report names, with their
    /// sides, and the count of the rest. Resolving these and calling again
    /// names the next ones, so a report that named only some is finished
    /// without resolving anything blind.
    fn unresolved(&self, pending: &PendingConflict, seen: &BTreeSet<RepoPath>) -> ToolError {
        let open: Vec<&RepoPath> = pending
            .conflicts
            .keys()
            .filter(|p| !seen.contains(*p))
            .collect();
        let named = self.report_limits.named.max(1);
        let mut out = format!(
            "{}: resolutions must give the content (or delete:true) of every conflicting path; {} \
             of the {} have none yet",
            self.landed_nothing(pending),
            open.len(),
            pending.conflicts.len()
        );
        if open.len() > named {
            out.push_str(&format!(", the first {named} in path order:"));
        } else {
            out.push(':');
        }
        for p in open.iter().take(named) {
            let shape = pending.shapes.get(*p).map(String::as_str).unwrap_or("");
            out.push_str(&format!(
                "\n- {} ({shape})",
                leep_cli::fmt::one_line(p.as_str())
            ));
        }
        if open.len() > named {
            out.push_str(&format!(
                "\nand {} more. Call leep_resolve_and_land again with every resolution so far \
                 and these: it lands, or names the next ones. Read a side with leep_read_file \
                 (`ours` at `onto`, `theirs` at the conflict's changeset); a side that moved the \
                 file is read at the path it moved to, and its edit carried there before the old \
                 path is resolved with delete:true.",
                open.len() - named
            ));
        }
        ToolError(out)
    }

    /// The answer to a repeat of a resolution this process landed, by
    /// `conflict_id`: where it landed, and that nothing landed now.
    fn finished_answer(&self, a: &Args) -> Option<ToolOutput> {
        let id = non_empty(a.conflict_id.as_deref())?;
        let conflicts = self.conflicts.lock().unwrap();
        if conflicts.0.iter().any(|p| p.id == id) {
            return None;
        }
        let f = conflicts.finished(id)?;
        let what = if f.merge { "merge" } else { "resolution" };
        let at = f
            .landed
            .as_ref()
            .map(|l| format!(" as {l}"))
            .unwrap_or_default();
        let note = format!(
            "Conflict `{id}` is already resolved: an earlier call of this MCP server landed its \
             {what} on {target}{at}. This call landed nothing, and nothing more is needed for \
             this conflict. To change what landed, read the files on {target} and make the \
             change with leep_commit_and_land, with base set to the revision you read.",
            target = f.target_ref,
        );
        Some(ToolOutput::json(json!({
            "status": "already_landed",
            "conflict_id": id,
            "target_ref": f.target_ref,
            "landed": f.landed,
            "merge": f.merge,
            "note": note,
        })))
    }

    fn find_conflict(&self, a: &Args) -> Result<PendingConflict, ToolError> {
        let gone = |what: String| {
            ToolError(format!(
                "{what} is not remembered by this MCP server: it may have restarted, or the \
                 conflict was resolved or replaced by a newer one. This call landed nothing. An \
                 earlier one for it whose answer was lost may have: first look for its message in \
                 the history of the ref it was for (leep_log with rev set to that ref and fresh: \
                 true), {LOOK_UNTIL}, and make the change again only if it is not there. Then call \
                 leep_commit_and_land again with base set to the conflict's `onto` id and ALL \
                 files you meant to change: the resolved content for the conflicting paths, and \
                 for the other paths the content they should end up with (where `onto` changed \
                 one too, read it there and keep its edits). Keep the same request_id if you had \
                 one. For a conflict leep_merge reported, call leep_merge again with the same \
                 arguments instead."
            ))
        };
        let remembered = self.conflicts.lock().unwrap();
        if let Some(id) = non_empty(a.conflict_id.as_deref()) {
            if let Some(p) = remembered.0.iter().find(|p| p.id == id) {
                return Ok(p.clone());
            }
            // Its kind is in its name: a merge is made again by leep_merge.
            if id.starts_with(MERGE_ID) {
                return Err(ToolError(format!(
                    "conflict `{id}` is not remembered by this MCP server: it may have \
                     restarted, or the conflict was resolved or replaced by a newer one. This \
                     call landed nothing. leep_merge reported it: call leep_merge again with the \
                     same arguments. It reports the conflict again with a conflict_id to resolve, \
                     or says that the merge is done (`merged` or `unchanged`), when an earlier \
                     call landed it."
                )));
            }
            return Err(gone(format!("conflict `{id}`")));
        }
        let Some(onto) = non_empty(a.onto.as_deref()) else {
            return Err(ToolError::new(
                "give conflict_id (from the conflict report) or onto",
            ));
        };
        let onto = onto.to_ascii_lowercase();
        let found: Vec<&PendingConflict> = remembered
            .0
            .iter()
            // A merge's conflict is resolved by its conflict_id only: by `onto`
            // a commit's resolution could land as a merge with the same head.
            .filter(|p| p.merge.is_none())
            .filter(|p| onto.len() >= 4 && p.onto.to_string().starts_with(&onto))
            .collect();
        match found.as_slice() {
            [] => Err(gone(format!("a conflict onto `{onto}`"))),
            [one] => Ok((*one).clone()),
            many => Err(ToolError(format!(
                "several remembered conflicts are onto `{onto}`; give conflict_id, one of: {}",
                many.iter()
                    .map(|p| p.id.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ))),
        }
    }

    /// Make sure the server holds every blob the clean changes name. A land
    /// computes its conflict report in a staged replay that stores what it
    /// wrote only when the ref moves, so the merged text of a path both
    /// sides changed is not stored when the land conflicts. A merge of the
    /// same two changesets is deterministic and stores those blobs. A server
    /// that advertises [`FEATURE_LAND_CLEAN_BLOBS`] stores them itself, and
    /// its `clean` is trusted as it is.
    fn ensure_clean_blobs(&self, p: &PendingConflict) -> Result<(), ToolError> {
        // A server that cannot say is treated as one without the feature:
        // the check below is only extra requests.
        let features = self.client.server_features().unwrap_or_default();
        if features.iter().any(|f| f == FEATURE_LAND_CLEAN_BLOBS) {
            return Ok(());
        }
        let hashes: Vec<Hash> = p
            .clean
            .values()
            .filter_map(|c| match c {
                FileChange::Modify { content, .. } => Some(*content),
                FileChange::Delete => None,
            })
            .collect();
        let missing = self.missing(hashes, p)?;
        if missing.is_empty() {
            return Ok(());
        }
        // Its answer is not used: only the blobs it stores on the way. Should
        // it merge cleanly after all, it stores a merge changeset that no
        // ref names: an orphan that changeset GC (ADR 0059) may reclaim.
        let merge = MergeRequest {
            parents: [p.onto, p.changeset],
            message: "leep-mcp: store merged files of a conflict".into(),
            authorship: Authorship {
                author: self.cfg.author.clone(),
                timestamp: None,
            },
            extra: BTreeMap::new(),
        };
        self.client.merge(&merge).map_err(|e| self.told_of(e, p))?;
        let still: BTreeSet<Hash> = self.missing(missing, p)?.into_iter().collect();
        if still.is_empty() {
            return Ok(());
        }
        let paths: Vec<String> = p
            .clean
            .iter()
            .filter(
                |(_, c)| matches!(c, FileChange::Modify { content, .. } if still.contains(content)),
            )
            .map(|(path, _)| path.to_string())
            .collect();
        Err(ToolError(format!(
            "{}: the server does not hold the merged content of {}. Call leep_commit_and_land \
             with target_ref \"{}\", request_id \"{}\" (it lands at most once under that), base \
             set to {} and ALL files you meant to change, the conflicting ones as resolved.",
            self.landed_nothing(p),
            paths.join(", "),
            p.target_ref,
            p.request_id,
            p.onto
        )))
    }

    fn missing(&self, hashes: Vec<Hash>, p: &PendingConflict) -> Result<Vec<Hash>, ToolError> {
        let mut out = Vec::new();
        for chunk in hashes.chunks(MAX_MISSING_BLOBS) {
            let missing = self.client.missing_blobs(chunk.to_vec());
            out.extend(missing.map_err(|e| self.told_of(e, p))?);
        }
        Ok(out)
    }

    pub(super) fn resolve_and_land(&self, args: Value) -> ToolResult {
        let a: Args = parse_args(args)?;
        if let Some(out) = self.finished_answer(&a) {
            return Ok(out);
        }
        let pending = self.find_conflict(&a)?;
        // A land answered with no conflicting path (a changeset of the stack
        // clashes with the head alone, while the stack merges as a whole)
        // needs nothing resolved: landing `clean` is the answer.
        if a.resolutions.is_empty() && !pending.conflicts.is_empty() {
            return Err(self.unresolved(&pending, &BTreeSet::new()));
        }
        let mut changes = pending.clean.clone();
        let mut blobs: BTreeMap<Hash, Vec<u8>> = BTreeMap::new();
        let mut seen = BTreeSet::new();
        for e in &a.resolutions {
            let path = RepoPath::new(e.path.as_str())
                .map_err(|err| ToolError(format!("bad path `{}`: {err}", e.path)))?;
            if !seen.insert(path.clone()) {
                return Err(ToolError(format!("{}: listed more than once", e.path)));
            }
            let change = match e.change(&mut blobs)? {
                FileChange::Modify {
                    content,
                    size,
                    kind,
                } if e.executable.is_none() => {
                    // Keep the kind the agent's side, the clean change or
                    // the ref had.
                    let kind = match (pending.conflicts.get(&path), changes.get(&path)) {
                        (Some(Some(k)), _) => *k,
                        (_, Some(FileChange::Modify { kind, .. })) => *kind,
                        _ => self
                            .existing_kind(Some(pending.onto), &path)
                            .map_err(|e| self.told_of(e, &pending))?
                            .unwrap_or(kind),
                    };
                    FileChange::Modify {
                        content,
                        kind,
                        size,
                    }
                }
                // Absent at `onto`: for a conflicting path (the ref deleted
                // or moved it) the delete asks for what is there, and for a
                // path of the clean part it takes back the addition; so the
                // path is left out. Any other path is a mistake, named.
                FileChange::Delete
                    if self
                        .existing_kind(Some(pending.onto), &path)
                        .map_err(|e| self.told_of(e, &pending))?
                        .is_none() =>
                {
                    if !pending.conflicts.contains_key(&path) && !changes.contains_key(&path) {
                        return Err(ToolError(format!(
                            "{}: {} is not a file at `onto` {}, so it cannot be deleted; check \
                             the path",
                            self.landed_nothing(&pending),
                            e.path,
                            pending.onto
                        )));
                    }
                    changes.remove(&path);
                    continue;
                }
                other => other,
            };
            changes.insert(path, change);
        }
        if pending.conflicts.keys().any(|p| !seen.contains(p)) {
            return Err(self.unresolved(&pending, &seen));
        }
        // Files added that are no conflict replace those at `onto` whole: one
        // newer there than the client's copy would be undone (`known`).
        let added: BTreeMap<RepoPath, FileChange> = (changes.iter())
            .filter(|(p, _)| seen.contains(*p) && !pending.conflicts.contains_key(*p))
            .map(|(p, c)| (p.clone(), c.clone()))
            .collect();
        if !added.is_empty() {
            let told = |e| self.told_of(e, &pending);
            let files = self.files_at(pending.onto, added.keys()).map_err(told)?;
            let against = Against::Onto {
                conflict_id: &pending.id,
            };
            self.check_unseen(pending.onto, against, &added, &files, false)
                .map_err(told)??;
        }
        // A merge is made even when every path is as `onto` has it: it
        // records that `from` is merged.
        if pending.merge.is_some() {
            return self.land_merge_resolution(
                &pending,
                changes,
                blobs,
                &seen,
                a.message.as_deref(),
                a.force,
            );
        }
        // Every path is as `onto` has it: the ref already holds this
        // resolution, and an empty changeset would land nothing.
        if changes.is_empty() {
            // Unless an earlier call sent another resolution: that one is
            // not taken back by sending nothing now.
            if let Some(out) = self.resolved_otherwise(&pending)? {
                return Ok(out);
            }
            self.conflicts.lock().unwrap().forget(&pending.id);
            let note = format!(
                "Nothing was landed, and nothing needs to be: with these resolutions every \
                 path is as {target} has it at {onto}, so {target} already holds the result. The \
                 conflict is finished; your change is not in {target}, as you resolved it away.",
                target = pending.target_ref,
                onto = pending.onto,
            );
            return Ok(ToolOutput::json(json!({
                "status": "unchanged",
                "onto": pending.onto.to_string(),
                "target_ref": pending.target_ref,
                "note": note,
            })));
        }
        self.upload(blobs).map_err(|e| self.told_of(e, &pending))?;
        self.ensure_clean_blobs(&pending)?;

        let original = self
            .client
            .get_changeset(&pending.changeset)
            .map_err(|e| self.told_of(e, &pending))?
            .changeset;
        let message = non_empty(a.message.as_deref())
            .map(str::to_string)
            .unwrap_or(original.message);
        let mut extra: BTreeMap<String, String> = original
            .extra
            .into_iter()
            .filter(|(k, _)| !k.starts_with("leep."))
            .collect();
        // The land id derives from this key, so the changeset says what it
        // was (`conflict:<id>` for a land that named no request).
        extra.insert(
            EXTRA_AGENT_REQUEST_ID.to_string(),
            pending.request_id.clone(),
        );
        // It replaces the changeset that conflicted, as `leep commit` after
        // a conflicted `leep land` names what it replaces: reviews of that
        // changeset count where the resolution reproduces its change, by the
        // carry rules alone (ADR 0085, 0089), and nowhere else.
        extra.insert(
            EXTRA_REBASED_FROM.to_string(),
            pending.changeset.to_string(),
        );
        let cs = Changeset {
            parents: vec![pending.onto],
            author: self.cfg.author.clone(),
            timestamp: (self.clock)(),
            message,
            changes,
            extra,
        };
        let key = timeless(&cs);
        self.made(cs.id(), &cs.changes);
        let (created, made) = self
            .create_or_reuse(&cs, &key, &pending.target_ref, false)
            .map_err(|e| self.told_of(e, &pending))?;
        let request = pending.request_id.as_str();
        if !request.starts_with("conflict:") {
            self.requests
                .lock()
                .unwrap()
                .insert(request.to_string(), (created, pending.target_ref.clone()));
        }
        // The changeset that lands is not the one that conflicted, which
        // may be the one reviewed: every answer says so.
        let replaced = replaced_note(created, &pending);
        // Stopped, the conflict stays remembered: the same call with
        // `force` lands the changeset just made.
        if let Some(stop) = self.preflight(
            created,
            &pending.target_ref,
            made.then_some(&cs),
            a.force,
            Some(request),
            pending.create,
            Lander::Resolve,
        )? {
            return Ok(with_replaced(stop, &pending, &replaced));
        }
        let out = self
            .land_and_report(
                created,
                &pending.target_ref,
                pending.create,
                cs.changes.len(),
                Some(request),
                Some(&key),
                super::conflicts_first::WayOn::Commit,
            )
            .map_err(|e| ToolError(format!("{}\n\n{replaced}", e.0)))?;
        let field = |k: &str| {
            out.structured
                .as_ref()
                .and_then(|v| v[k].as_str())
                .map(str::to_string)
        };
        match (field("status").as_deref(), field("changeset")) {
            // Landed (now or before): nothing is left to resolve. An
            // earlier call for the same request may have landed another
            // resolution, which the note must name.
            (Some("landed" | "already_landed"), landed) => {
                let at = field("landed");
                self.conflicts.lock().unwrap().finish(&pending, at);
                let note = match landed {
                    Some(l) if l != created.to_string() => earlier_note(&l, created, &pending),
                    _ => replaced,
                };
                Ok(with_replaced(out, &pending, &note))
            }
            // A new conflict replaced this one when it was reported; it
            // stands for the changeset just made.
            (Some("conflict"), _) => {
                Ok(with_replaced(out, &pending, &again_note(created, &pending)))
            }
            _ => Ok(out),
        }
    }

    /// For a call that would land nothing, what became of a land of another
    /// resolution of `p` that an earlier call sent and that was not
    /// answered: `None` when there is none, the answer when it landed, and an
    /// error, which keeps the conflict, while it may still.
    fn resolved_otherwise(&self, p: &PendingConflict) -> Result<Option<ToolOutput>, ToolError> {
        let target = &p.target_ref;
        match self.earlier_land(p.changeset, target, Some(&p.request_id)) {
            Earlier::Answered => Ok(None),
            Earlier::Landed(e) => {
                let at = e.new.map(|c| c.to_string());
                self.conflicts.lock().unwrap().finish(p, at);
                let id = |c: Option<ChangesetId>| c.map(|c| c.to_string());
                let mut out = ToolOutput::json(json!({
                    "status": "already_landed",
                    "changeset": id(e.land_changeset),
                    "landed": id(e.new),
                    "onto": p.onto.to_string(),
                    "target_ref": target,
                    "note": format!(
                        "An earlier call for this conflict landed another resolution on \
                         {target}. With these resolutions every path is as {target} had it at \
                         {}, so this call landed nothing and took nothing back. The conflict is \
                         finished. To undo what landed, make that change with \
                         leep_commit_and_land on {target} as it is now, with a new request_id.",
                        p.onto
                    ),
                }));
                out.is_error = true;
                Ok(Some(out))
            }
            Earlier::Unknown(u) => {
                let sent: Vec<String> = u.sent.iter().map(|id| id.to_string()).collect();
                let log = match u.log_read {
                    true => "does not show it yet",
                    false => "could not be read now",
                };
                Err(ToolError(format!(
                    "this call landed nothing: with these resolutions every path is as {target} \
                     has it at {}. An earlier call sent another resolution (changeset {}) and was \
                     not answered. The log of {target} {log}, so it may have landed, or may \
                     still, and this call cannot take it back. The conflict is still remembered: \
                     repeat this same call to see whether the other landed (leep_reflog, ref \
                     \"{target}\", names it too), {LOOK_UNTIL}. If the log was read and does not \
                     show it by then, it was lost and nothing is left to do.",
                    p.onto,
                    sent.join(" or ")
                )))
            }
        }
    }

    /// What a call that resolves `p` and stopped on its own landed. It asked
    /// nobody what became of a land sent before it.
    fn landed_nothing(&self, p: &PendingConflict) -> &'static str {
        match self.unanswered_request(&p.target_ref, &p.request_id) {
            Some(_) => {
                "this call landed nothing; an earlier try for this conflict was not answered and \
                 may have landed"
            }
            None => "nothing was landed",
        }
    }

    /// [`told`](Self::told) of a resolution of `p`, whose earlier call may
    /// have sent a land that was not answered.
    fn told_of(&self, e: CliError, p: &PendingConflict) -> ToolError {
        self.told(e, p.changeset, &p.target_ref, Some(&p.request_id))
    }

    /// Finish a conflicted `leep_merge`: the merge of `onto` and the head
    /// merged in, with the clean paths and `changes`' resolutions, landed on
    /// the ref. The pre-flight check looks only at the paths the agent
    /// resolved: the rest came in from the other ref, others' work.
    fn land_merge_resolution(
        &self,
        pending: &PendingConflict,
        changes: BTreeMap<RepoPath, FileChange>,
        blobs: BTreeMap<Hash, Vec<u8>>,
        resolved: &BTreeSet<RepoPath>,
        message: Option<&str>,
        force: bool,
    ) -> ToolResult {
        let Some(m) = pending.merge.as_ref() else {
            return Err(ToolError::new("not a merge"));
        };
        let target = pending.target_ref.as_str();
        self.upload(blobs).map_err(|e| self.told_of(e, pending))?;
        let cs = Changeset {
            parents: vec![pending.onto, pending.changeset],
            author: self.cfg.author.clone(),
            timestamp: (self.clock)(),
            message: non_empty(message)
                .map(str::to_string)
                .unwrap_or_else(|| m.message.clone()),
            changes,
            extra: m.extra.clone(),
        };
        let key = timeless(&cs);
        // Only the resolutions: the rest of the merge is `from`'s work,
        // which this client did not read.
        let sent: BTreeMap<RepoPath, FileChange> = (cs.changes.iter())
            .filter(|(p, _)| resolved.contains(*p))
            .map(|(p, c)| (p.clone(), c.clone()))
            .collect();
        self.made(cs.id(), &sent);
        let (created, made) = self
            .create_or_reuse(&cs, &key, target, true)
            .map_err(|e| self.told_of(e, pending))?;
        let request = pending.request_id.as_str();
        if let Some(stop) = self.preflight_paths(
            created,
            target,
            made.then_some(&cs),
            force,
            Some(request),
            false,
            Lander::Resolve,
            Some(resolved),
        )? {
            return Ok(stop);
        }
        let theirs = pending.changeset;
        match self.land_merge(created, pending.onto, theirs, target, request, Some(&cs))? {
            Some(landed) => {
                (self.conflicts.lock().unwrap()).finish(pending, Some(landed.to_string()));
                self.stopped.lock().unwrap().forget(created);
                *self.position.lock().unwrap() = Some((landed, target.to_string()));
                Ok(ToolOutput::json(json!({
                    "status": "merged",
                    "ref": target,
                    "from": m.from,
                    "landed": landed.to_string(),
                    "ours": pending.onto.to_string(),
                    "theirs": pending.changeset.to_string(),
                    "resolved": resolved.iter().map(|p| p.to_string()).collect::<Vec<_>>(),
                })))
            }
            None => {
                self.conflicts.lock().unwrap().forget(&pending.id);
                Err(ToolError(format!(
                    "nothing was merged: {target} moved after the conflict was reported, so this \
                     merge (made on {onto}) cannot land without replaying it, which would flatten \
                     it. The conflict is finished. Call leep_merge again for {target} and {from}, \
                     and resolve the new report.",
                    onto = pending.onto,
                    from = m.from,
                )))
            }
        }
    }
}

/// What a resolution's answer says of the changeset it made: a new one on
/// `onto`, not the one that conflicted, which reviews may have approved.
fn replaced_note(created: ChangesetId, p: &PendingConflict) -> String {
    format!(
        "This resolution made changeset {created} on {onto}, a new changeset in place of {old}, \
         which conflicted. Reviews of {old} count for {created} only where it reproduces \
         {old}'s change (ADR 0085, 0089): where {target} requires review, the paths resolved \
         here need a review of {created} (leep_review_status, rev \"{created}\", ref \
         \"{target}\").",
        onto = p.onto,
        old = p.changeset,
        target = p.target_ref,
    )
}

/// [`replaced_note`] for an answer from an earlier land of the same
/// request: `landed` took the place of the changeset that conflicted, and
/// `created` did not land.
fn earlier_note(landed: &str, created: ChangesetId, p: &PendingConflict) -> String {
    format!(
        "An earlier call for this request landed changeset {landed} on {target} in place of \
         {old}, which conflicted. This resolution made changeset {created}, which did not land. \
         Reviews of {old} count for {landed} only where it reproduces {old}'s change (ADR 0085, \
         0089): where {target} requires review, the paths resolved there need a review of \
         {landed} (leep_review_status, rev \"{landed}\", ref \"{target}\").",
        old = p.changeset,
        target = p.target_ref,
    )
}

/// [`replaced_note`] for a resolution that conflicted in turn: the new
/// conflict stands for the changeset it made.
fn again_note(created: ChangesetId, p: &PendingConflict) -> String {
    format!(
        "This resolution made changeset {created} on {onto}, a new changeset in place of {old}, \
         which conflicted. {created} conflicted in turn and did not land: the new conflict_id \
         stands for it, and resolving that makes another changeset in place of {created}. \
         Reviews of {old} count for what lands only where it reproduces {old}'s change (ADR \
         0085, 0089).",
        onto = p.onto,
        old = p.changeset,
    )
}

/// `out` with `replaces` (the changeset that conflicted) and `review_note`;
/// a JSON answer's text is that JSON again, a worded one gets the note.
fn with_replaced(mut out: ToolOutput, p: &PendingConflict, note: &str) -> ToolOutput {
    let json_text = out.text.starts_with('{');
    if let Some(v) = out.structured.as_mut() {
        v["replaces"] = json!(p.changeset.to_string());
        v["review_note"] = json!(note);
        if json_text {
            out.text = serde_json::to_string_pretty(v).unwrap_or_default();
            return out;
        }
    }
    out.text = format!("{}\n\n{note}", out.text);
    out
}
