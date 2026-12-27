//! `POST /v1/ref-status` (ADR 0153): what a target ref holds of many refs,
//! for `leep branch --status`. It reads only. Each ref is judged alone, so
//! one that cannot be read answers `not_known` with why and the others
//! still answer. The cheap checks run for every ref first; the file
//! comparison, the costly part, runs after them, so a short time limit
//! costs it first.

use std::collections::HashMap;

use leep_core::api::{
    FileInfo, FilesCompared, Held, HeldState, LastMove, RefRequest, RefStatus, RefStatusResponse,
    MAX_REF_STATUS, REF_STATUS_AHEAD_LIMIT, REF_STATUS_MAX_FILES, REF_STATUS_REQUESTS,
};
use leep_core::review_request::{ReviewRequest, ReviewRequestFilter};
use leep_core::squash_hold::{held_by, judge_squash, Entry, RecentLog, SquashedTip, REVERT_SCAN};
use leep_core::{ChangesetId, Error, Result};
use tokio::time::Instant;

use crate::repo::Repo;

/// One ref-status call.
pub struct RefStatusAsk<'a> {
    pub target: &'a str,
    pub refs: &'a [String],
    /// The caller may learn landed copies (`POST /v1/landed-copies` needs
    /// write access).
    pub copies: bool,
    /// Past this, refs not reached answer `not_checked` and comparisons not
    /// made are left out.
    pub until: Instant,
}

/// What the first pass leaves for the file comparison: a ref nothing
/// holds, with its fork.
struct Open {
    at: usize,
    fork: ChangesetId,
    tip: ChangesetId,
}

/// What one call reads once for all its refs.
struct Shared {
    head: ChangesetId,
    /// Read once: a failed read is kept too, so later refs do not read the
    /// log again only to fail again.
    recent: Option<std::result::Result<RecentLog, String>>,
    requests: HashMap<ChangesetId, ReviewRequest>,
    /// The target line's copy rows read so far: each ref's look for a
    /// landed copy scans the same line, so it reads them once, as a batch
    /// land does.
    origins: crate::land_damaged_origin::Origins,
}

impl Repo {
    /// The ref status `ask` asks for. `NotFound` when the target does not
    /// exist; `Invalid` past [`MAX_REF_STATUS`] refs.
    pub async fn ref_status(&self, ask: RefStatusAsk<'_>) -> Result<RefStatusResponse> {
        if ask.refs.len() > MAX_REF_STATUS {
            return Err(Error::Invalid(format!(
                "at most {MAX_REF_STATUS} refs per request, not {}",
                ask.refs.len()
            )));
        }
        let head = self
            .meta()
            .get_ref(ask.target)
            .await?
            .ok_or_else(|| Error::NotFound(format!("ref {:?}", ask.target)))?;
        let mut complete = true;
        // Under the time limit too: a slow read here must give a partial
        // answer, not a request timeout.
        let requests = if ask.refs.is_empty() {
            Some(HashMap::new())
        } else {
            match tokio::time::timeout_at(ask.until, self.newest_requests()).await {
                Ok(Ok(requests)) => Some(requests),
                Ok(Err(e)) => {
                    tracing::warn!(error = %e, "ref status: review requests not read");
                    None
                }
                Err(_) => {
                    complete = false;
                    None
                }
            }
        };
        let requests_read = requests.is_some();
        let mut shared = Shared {
            head,
            recent: None,
            requests: requests.unwrap_or_default(),
            origins: Default::default(),
        };
        let mut out = Vec::with_capacity(ask.refs.len());
        let mut open = Vec::new();
        for (at, name) in ask.refs.iter().enumerate() {
            // `timeout_at` polls its future before the clock, so a read that
            // never waits would run past the limit without this.
            if Instant::now() >= ask.until {
                complete = false;
                out.push(unchecked(name));
                continue;
            }
            let one = tokio::time::timeout_at(ask.until, self.one_ref(&ask, name, &mut shared));
            match one.await {
                Ok((status, fork)) => {
                    if let Some((fork, tip)) = fork {
                        open.push(Open { at, fork, tip });
                    }
                    out.push(status);
                }
                Err(_) => {
                    complete = false;
                    out.push(unchecked(name));
                }
            }
        }
        for o in open {
            if Instant::now() >= ask.until {
                complete = false;
                out[o.at].cut = true;
                add_why(
                    &mut out[o.at].held,
                    "files not compared within the time limit",
                );
                continue;
            }
            let compared = tokio::time::timeout_at(
                ask.until,
                Repo::under(
                    &[o.tip, o.fork, head],
                    self.compare_files(o.fork, o.tip, head),
                ),
            )
            .await;
            let entry = &mut out[o.at];
            match compared {
                Ok(Ok(Some(files))) => entry.files = Some(files),
                Ok(Ok(None)) => add_why(&mut entry.held, "too many changed files to compare"),
                Ok(Err(e)) => {
                    // The error's text stays in the log: it may name a
                    // database or a path.
                    tracing::warn!(r#ref = %entry.name, error = %e, "ref status: files not compared");
                    add_why(
                        &mut entry.held,
                        "files not compared: a read failed (the server log has the error)",
                    )
                }
                Err(_) => {
                    complete = false;
                    entry.cut = true;
                    add_why(&mut entry.held, "files not compared within the time limit");
                }
            }
        }
        Ok(RefStatusResponse {
            target: ask.target.to_string(),
            head,
            refs: out,
            complete,
            copies_looked_up: ask.copies,
            requests_read,
        })
    }

    /// The first pass for `name`: everything but the file comparison, and
    /// the fork and tip that comparison needs when nothing holds the ref.
    async fn one_ref(
        &self,
        ask: &RefStatusAsk<'_>,
        name: &str,
        shared: &mut Shared,
    ) -> (RefStatus, Option<(ChangesetId, ChangesetId)>) {
        let last_move = self.last_move(name).await;
        let mut status = RefStatus {
            name: name.to_string(),
            head: None,
            held: not_known("no such ref"),
            files: None,
            request: None,
            last_move,
            cut: false,
        };
        let tip = match self.meta().get_ref(name).await {
            Ok(Some(tip)) => tip,
            Ok(None) => return (status, None),
            Err(e) => {
                status.held = unreadable(name, &e);
                return (status, None);
            }
        };
        status.head = Some(tip);
        match self.held(ask, name, tip, shared).await {
            Ok((held, own, fork)) => {
                status.request = own
                    .iter()
                    .filter_map(|id| shared.requests.get(id))
                    .max_by_key(|r| r.id)
                    .map(ref_request);
                status.held = held;
                (status, fork.map(|f| (f, tip)))
            }
            Err(e) => {
                status.held = unreadable(name, &e);
                (status, None)
            }
        }
    }

    /// How the target holds `tip`, the ref's own commits (for its review
    /// request), and the fork when nothing holds it.
    async fn held(
        &self,
        ask: &RefStatusAsk<'_>,
        name: &str,
        tip: ChangesetId,
        shared: &mut Shared,
    ) -> Result<(Held, Vec<ChangesetId>, Option<ChangesetId>)> {
        let head = shared.head;
        if name == ask.target {
            let mut held = plain(HeldState::Ancestor);
            held.ahead = Some(0);
            held.why = Some("the target itself".into());
            return Ok((held, vec![tip], None));
        }
        let found = self.merge_base_counting(tip, head).await?;
        let Some(fork) = found.base else {
            let mut held = not_known(&format!("no common history with {}", ask.target));
            held.ahead = None;
            return Ok((held, vec![tip], None));
        };
        let own = self.own_commits(tip, fork).await?;
        let ahead = (own.len() as u64 <= REF_STATUS_AHEAD_LIMIT).then_some(own.len() as u64);
        let with_ahead = |mut held: Held| {
            held.ahead = ahead;
            held
        };
        if fork == tip {
            // In the history, so held whatever came since; but say so when
            // a revert of the tip itself stands. Only the tip is looked at.
            let mut held = plain(HeldState::Ancestor);
            match judge_squash(self.recent(shared).await?, tip) {
                SquashedTip::Reverted { revert, .. } => {
                    held.revert = Some(revert);
                    held.why = Some("in the history, and reverted since".into());
                }
                SquashedTip::Tangled { .. } => {
                    held.why = Some("in the history, reverted and put back since".into());
                }
                _ => {}
            }
            return Ok((with_ahead(held), own, None));
        }
        let mut whys = Vec::new();
        match held_by(&found, tip) {
            Ok(squash) => {
                let held = match judge_squash(self.recent(shared).await?, squash) {
                    SquashedTip::Holds { squash } => Held {
                        squash: Some(squash),
                        ..plain(HeldState::Squash)
                    },
                    SquashedTip::Reverted { squash, revert } => Held {
                        squash: Some(squash),
                        revert: Some(revert),
                        ..plain(HeldState::Reverted)
                    },
                    SquashedTip::Tangled { squash } => Held {
                        squash: Some(squash),
                        ..not_known("its squash was reverted and put back since")
                    },
                    SquashedTip::TooOld { squash } => Held {
                        squash: Some(squash),
                        ..not_known(&too_old("squash"))
                    },
                    _ => not_known("its squash could not be judged"),
                };
                return Ok((with_ahead(held), own, None));
            }
            Err(SquashedTip::Earlier { base, squash }) => {
                let held = Held {
                    base: Some(base),
                    squash: Some(squash),
                    ..plain(HeldState::Earlier)
                };
                return Ok((with_ahead(held), own, None));
            }
            Err(SquashedTip::NotCounted) => whys.push(
                "squashes not counted: this server's index of them is not complete, or \
                     it could not be read"
                    .to_string(),
            ),
            Err(_) => {}
        }
        if ask.copies {
            let copy = self.landed_copy(tip, head, &mut shared.origins).await?;
            if let Some(copy) = copy {
                // A copy is judged as a squash is: a revert since undoes it.
                let held = match judge_squash(self.recent(shared).await?, copy) {
                    SquashedTip::Holds { squash } => Held {
                        copy: Some(squash),
                        ..plain(HeldState::Copies)
                    },
                    SquashedTip::Reverted { squash, revert } => Held {
                        copy: Some(squash),
                        revert: Some(revert),
                        ..plain(HeldState::Reverted)
                    },
                    SquashedTip::Tangled { squash } => Held {
                        copy: Some(squash),
                        ..not_known("its landed copy was reverted and put back since")
                    },
                    SquashedTip::TooOld { squash } => Held {
                        copy: Some(squash),
                        ..not_known(&too_old("landed copy"))
                    },
                    _ => Held {
                        copy: Some(copy),
                        ..not_known("its landed copy could not be judged")
                    },
                };
                return Ok((with_ahead(held), own, None));
            }
        } else {
            whys.push("copies not looked up: needs write access".to_string());
        }
        let mut held = not_known("nothing shows that it landed");
        for w in whys {
            add_why(&mut held, &w);
        }
        Ok((with_ahead(held), own, Some(fork)))
    }

    /// The target head's recent log, read once per request, whether the
    /// read succeeds or fails. A read the time limit cuts is not kept.
    async fn recent<'s>(&self, shared: &'s mut Shared) -> Result<&'s RecentLog> {
        if shared.recent.is_none() {
            let read = self.recent_log(shared.head).await;
            shared.recent = Some(read.map_err(|e| e.to_string()));
        }
        match shared.recent.as_ref().expect("just read") {
            Ok(log) => Ok(log),
            Err(e) => Err(Error::Storage(format!("the target's recent log: {e}"))),
        }
    }

    /// The ref's own commits, newest first: its first-parent line from `tip`
    /// down to the fork's generation, at most one past
    /// [`REF_STATUS_AHEAD_LIMIT`]. Commits a merge brought in from the
    /// target sit on second parents and are not its own.
    async fn own_commits(&self, tip: ChangesetId, fork: ChangesetId) -> Result<Vec<ChangesetId>> {
        let floor = self.generation(fork).await?;
        let mut out = Vec::new();
        let mut at = tip;
        while at != fork && (out.len() as u64) <= REF_STATUS_AHEAD_LIMIT {
            if self.generation(at).await? <= floor {
                break;
            }
            out.push(at);
            match self.get_changeset(at).await?.parents.first() {
                Some(p) => at = *p,
                None => break,
            }
        }
        Ok(out)
    }

    /// `head`'s last [`REVERT_SCAN`] changesets, as `branch -d` reads them.
    async fn recent_log(&self, head: ChangesetId) -> Result<RecentLog> {
        let log = self.log(head, None, REVERT_SCAN as usize).await?;
        Ok(RecentLog::new(
            log.iter().map(|e| Entry::of(e.id, &e.changeset)).collect(),
        ))
    }

    /// The newest [`REF_STATUS_REQUESTS`] review requests by changeset,
    /// read as stored: a read closes none. Empty where the store keeps none.
    async fn newest_requests(&self) -> Result<HashMap<ChangesetId, ReviewRequest>> {
        if !self.meta().supports_review_requests() {
            return Ok(HashMap::new());
        }
        let filter = ReviewRequestFilter {
            limit: REF_STATUS_REQUESTS,
            ..ReviewRequestFilter::default()
        };
        let mut out: HashMap<ChangesetId, ReviewRequest> = HashMap::new();
        for r in self.meta().list_review_requests(&filter).await? {
            let newer = out.get(&r.changeset).is_none_or(|o| o.id < r.id);
            if newer {
                out.insert(r.changeset, r);
            }
        }
        Ok(out)
    }

    async fn last_move(&self, name: &str) -> Option<LastMove> {
        let entry = self.meta().ref_log(Some(name), None, 1).await.ok()?;
        entry.into_iter().next().map(|e| LastMove {
            actor: e.actor,
            time: e.time,
            operation: e.operation,
        })
    }

    /// Whether `head` has, at every path the ref changed from `fork` to
    /// `tip`, the tip's content. `None` past [`REF_STATUS_MAX_FILES`] paths.
    async fn compare_files(
        &self,
        fork: ChangesetId,
        tip: ChangesetId,
        head: ChangesetId,
    ) -> Result<Option<FilesCompared>> {
        let (fork_tree, tip_tree) = (self.root_tree(fork).await?, self.root_tree(tip).await?);
        let changed = self
            .diff_trees_after(fork_tree, tip_tree, "", None, REF_STATUS_MAX_FILES + 1)
            .await?;
        if changed.len() > REF_STATUS_MAX_FILES {
            return Ok(None);
        }
        let paths: Vec<_> = changed.iter().map(|e| &e.path).collect();
        let there = self.files_at(self.root_tree(head).await?, &paths).await?;
        let key = |f: &FileInfo| (f.content, f.kind);
        let differ = changed
            .iter()
            .filter(|e| {
                let now = there.get(&e.path).and_then(|f| f.as_ref()).map(key);
                e.new.as_ref().map(key) != now
            })
            .count();
        Ok(Some(FilesCompared {
            changed: changed.len() as u64,
            differ: differ as u64,
        }))
    }
}

/// `not_known` for a ref a read failed for. The error's text stays in the
/// server log, as an [`Error`] answer's does: it may name a database or a
/// path.
fn unreadable(name: &str, e: &Error) -> Held {
    tracing::warn!(r#ref = %name, error = %e, "ref status: ref not read");
    not_known("could not be read (the server log has the error)")
}

fn too_old(what: &str) -> String {
    format!("its {what} is more than {REVERT_SCAN} changesets back, too far to check for a revert")
}

fn plain(state: HeldState) -> Held {
    Held {
        state,
        squash: None,
        base: None,
        copy: None,
        revert: None,
        ahead: None,
        why: None,
    }
}

fn not_known(why: &str) -> Held {
    Held {
        why: Some(why.to_string()),
        ..plain(HeldState::NotKnown)
    }
}

fn add_why(held: &mut Held, why: &str) {
    held.why = Some(match held.why.take() {
        Some(w) => format!("{w}; {why}"),
        None => why.to_string(),
    });
}

fn unchecked(name: &str) -> RefStatus {
    RefStatus {
        name: name.to_string(),
        head: None,
        held: Held {
            why: Some("not reached within the time limit".into()),
            ..plain(HeldState::NotChecked)
        },
        files: None,
        request: None,
        last_move: None,
        cut: true,
    }
}

fn ref_request(r: &ReviewRequest) -> RefRequest {
    RefRequest {
        id: r.id,
        changeset: r.changeset,
        target_ref: r.target_ref.clone(),
        state: r.state,
        reviewers: r.reviewers.clone(),
        landed_as: r
            .landed_as
            .filter(|_| r.state == leep_core::review_request::ReviewRequestState::Landed),
    }
}

#[cfg(test)]
#[path = "ref_status_tests.rs"]
mod tests;
