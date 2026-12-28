//! A land dry run (ADR 0060 section 3): what a land of a changeset onto a
//! ref's head now would answer, without landing it.
//!
//! It runs [`Repo::land_one`], the code each land of a batch runs, on a
//! [`Repo::dry_run`] handle with a [`Staging`] that is dropped, never
//! flushed: the copies, nodes and rows its replay makes stay in memory, and
//! a write the dry run cannot hold fails the check instead of reaching a
//! store. It takes no queue place, batch, lease or rescue, and runs on the
//! server that receives it.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;

use leep_core::api::LandResponse;
use leep_core::review::NEEDS_REVIEW_MARKER;
use leep_core::{Changeset, ChangesetId, Error, LandId, LandKey, Result};

use crate::land::{land_target_ok, Checked, OneLand, Step, REPLAY_BUDGET};
use crate::land_stage::Staging;
use crate::{LandFacts, Repo};

tokio::task_local! {
    /// Set while a land check runs: the metrics of lands count lands only.
    static CHECKING: ();
}

/// Whether the current task runs a land check.
pub(crate) fn checking() -> bool {
    CHECKING.try_with(|_| ()).is_ok()
}

/// What a land check asked with `conflicts_first` carries through its land.
#[derive(Default)]
struct ConflictsFirst {
    /// The review policy refused because its first blocker waits for an
    /// approval, as it said by [`first_blocker_awaits_approval`].
    awaits: bool,
    /// The refusal a conflicts answer stands in front of.
    refused: Option<Error>,
}

tokio::task_local! {
    /// Set while a land check asked with `conflicts_first` runs (ADR 0060,
    /// amendment of 2026-12-27). Never set for a land, which refuses as
    /// before.
    static CONFLICTS_FIRST: RefCell<ConflictsFirst>;
}

/// Said by a review policy as it refuses a land whose first blocker is a
/// path waiting for an approval, not a rejection: by kind, where the
/// refusal is made, since its words quote paths and `OWNERS` lines. Does
/// nothing outside a land check asked with `conflicts_first`.
pub fn first_blocker_awaits_approval() {
    let _ = CONFLICTS_FIRST.try_with(|c| c.borrow_mut().awaits = true);
}

/// Forget an earlier policy's word, before the policy runs again.
pub(crate) fn clear_awaits() {
    let _ = CONFLICTS_FIRST.try_with(|c| c.borrow_mut().awaits = false);
}

/// Whether a refusal `e` of the current task's land may wait behind the
/// conflicts its replay finds: only in a check asked so, and only when the
/// policy said its first blocker waits for an approval, which is best
/// given to what the conflicts' fix makes. A rejection, an `OWNERS` line
/// or any other policy is answered as before.
pub(crate) fn conflicts_first(e: &Error) -> bool {
    matches!(e, Error::Policy(m) if m.contains(NEEDS_REVIEW_MARKER))
        && CONFLICTS_FIRST
            .try_with(|c| c.borrow().awaits)
            .unwrap_or(false)
}

/// Hold `refused` for the check's answer, which answers conflicts.
pub(crate) fn hold_refusal(refused: Error) {
    let _ = CONFLICTS_FIRST.try_with(|c| c.borrow_mut().refused = Some(refused));
}

/// How a conflicts-first replay went, counted, so a replay that fails or
/// runs out of time, and is then answered with the refusal alone, shows.
pub(crate) fn count_conflicts_first(outcome: &'static str) {
    metrics::counter!("leep_land_check_conflicts_first_total", "outcome" => outcome).increment(1);
}

/// One land check: a dry-run handle on the stores and the staging its
/// replay writes to, which may first hold a squash the check is about
/// (`leep land --squash --check`). Dropped, never flushed.
pub struct LandCheck {
    dry: Repo,
    staging: Arc<Staging>,
    conflicts_first: bool,
}

impl Repo {
    /// A check of lands on this handle's stores and policy.
    pub fn land_check(&self) -> LandCheck {
        LandCheck {
            dry: self.dry_run(),
            staging: Arc::default(),
            conflicts_first: false,
        }
    }

    /// [`LandCheck::facts`] of a fresh check.
    pub async fn land_check_facts(
        &self,
        cs: ChangesetId,
        target_ref: &str,
        create: bool,
        land_id: Option<LandId>,
    ) -> (Result<LandResponse>, LandFacts) {
        self.land_check()
            .facts(cs, target_ref, create, land_id)
            .await
    }
}

impl LandCheck {
    /// Answer a land refused for want of review that would also conflict
    /// with the conflicts, the refusal in [`LandFacts::refused`]
    /// (`conflicts_first` of the request).
    pub fn with_conflicts_first(mut self, on: bool) -> Self {
        self.conflicts_first = on;
        self
    }

    /// The stores as the check sees them, what it staged included: what
    /// the server's scope checks read a staged squash through (ADR 0112).
    pub fn repo(&self) -> Repo {
        self.staging.repo(&self.dry)
    }

    /// Stage `cs` as `POST /v1/changesets?squash_of=tip` by `principal`
    /// would store it: the claim checked (ADR 0129), with its
    /// `squash-of-v1`, `squash-looks-v1` and `created-by-v1` rows, but in
    /// the staging only. The claim's rescue of `tip` is left out: a check
    /// makes nothing reachable. The `squash-held-v1` entries the create
    /// would append are staged too, as plain rows, so any merge base the
    /// check computes reads what it would read after the create.
    /// Under the check's scope, so the create's counters count creates.
    pub async fn stage_squash(
        &self,
        cs: Changeset,
        tip: ChangesetId,
        principal: Option<&str>,
    ) -> Result<ChangesetId> {
        CHECKING
            .scope((), self.stage_squash_inner(cs, tip, principal))
            .await
    }

    async fn stage_squash_inner(
        &self,
        cs: Changeset,
        tip: ChangesetId,
        principal: Option<&str>,
    ) -> Result<ChangesetId> {
        let staged = self.repo();
        let id = cs.id();
        let row = staged.check_squash_claim(&cs, tip).await?;
        // A stored changeset keeps the rows it has, as the create leaves
        // them (ADR 0129).
        if self.dry.meta().get_changeset(&id).await?.is_some() {
            return Ok(id);
        }
        let held = staged.held_rows_for(id, &row).await?;
        let mut rows = vec![crate::squash_of::squash_row(id, &row)];
        if let Some(looks) = staged.looks_of(&row).await? {
            rows.push(crate::squash_of::looks_row(id, &looks));
        }
        if let Some(p) = principal {
            rows.push(crate::review_requests::created_by_row(id, p));
        }
        // The create writes them only if it inserts the changeset, which it
        // would: so here they are written with it, where the check reads.
        staged.store_changeset(cs, true, rows, Vec::new()).await?;
        staged.meta().put_derived_many(&held).await?;
        Ok(id)
    }

    /// What [`Repo::land_keyed_facts`] would answer for `cs` on
    /// `target_ref`'s head as read now, moving and storing nothing.
    ///
    /// A move is answered as the land answers it, with `attempts: 0`: the
    /// copy it names is the land's on the same head, since a copy takes its
    /// fields from the changeset it copies and its parent from the head,
    /// but it is not stored. So are the merged blobs a conflict's `clean`
    /// names. `facts.before` is always `None`: nothing moved.
    pub async fn facts(
        &self,
        cs: ChangesetId,
        target_ref: &str,
        create: bool,
        land_id: Option<LandId>,
    ) -> (Result<LandResponse>, LandFacts) {
        self.facts_by(cs, target_ref, create, land_id, None).await
    }

    /// [`LandCheck::facts`] for `principal`, who reads the files a
    /// conflict names as the land names them (ADR 0147).
    pub async fn facts_by(
        &self,
        cs: ChangesetId,
        target_ref: &str,
        create: bool,
        land_id: Option<LandId>,
        principal: Option<&str>,
    ) -> (Result<LandResponse>, LandFacts) {
        let mut facts = LandFacts::default();
        let run = async {
            let result = self
                .land_check_inner(cs, target_ref, create, land_id, &mut facts)
                .await;
            // As the land does once it has answered (ADR 0147).
            Box::pin(
                self.repo()
                    .name_land_renames(cs, target_ref, principal, result),
            )
            .await
        };
        let result = if self.conflicts_first {
            let (result, refused) = CHECKING
                .scope((), async {
                    CONFLICTS_FIRST
                        .scope(RefCell::default(), async {
                            let result = run.await;
                            (result, CONFLICTS_FIRST.with(|c| c.take().refused))
                        })
                        .await
                })
                .await;
            // Only beside the conflicts it stood behind.
            if matches!(result, Ok(LandResponse::Conflicts { .. })) {
                facts.refused = refused;
            }
            result
        } else {
            CHECKING.scope((), run).await
        };
        let outcome = match &result {
            Ok(LandResponse::Landed { .. }) if facts.moved == Some(false) => "nothing",
            Ok(LandResponse::Landed { .. }) => "landed",
            Ok(LandResponse::Conflicts { .. }) if facts.refused.is_some() => "refused_conflicts",
            Ok(LandResponse::Conflicts { .. }) => "conflicts",
            Err(Error::Policy(_)) => "refused",
            Err(_) => "error",
        };
        metrics::counter!("leep_land_check_total", "answer" => outcome).increment(1);
        (result, facts)
    }

    async fn land_check_inner(
        &self,
        cs: ChangesetId,
        target_ref: &str,
        create: bool,
        land_id: Option<LandId>,
        facts: &mut LandFacts,
    ) -> Result<LandResponse> {
        land_target_ok(target_ref)?;
        let dry = &self.dry;
        let staged = self.repo();
        let head = dry.meta().get_ref(target_ref).await?;
        let key = land_id.map(|id| LandKey { id, changeset: cs });
        // After the head, as a batch reads it.
        let recorded = match &key {
            Some(k) => dry
                .meta()
                .find_lands(target_ref, std::slice::from_ref(&k.id))
                .await
                .map(|found| {
                    found
                        .into_iter()
                        .next()
                        .flatten()
                        .map(|r| HashMap::from([(k.id.clone(), r)]))
                        .unwrap_or_default()
                }),
            None => Ok(HashMap::new()),
        };
        match staged.get_changeset(cs).await {
            Ok(c) => facts.session = Some(crate::sessions::session_named(c)),
            // A keyed land whose original was swept is answered from its
            // record alone, as a land is (ADR 0059 section 5).
            Err(Error::NotFound(_)) if recorded.as_ref().is_ok_and(|r| !r.is_empty()) => {}
            Err(e) => return Err(e),
        }
        staged.learn_ancestry(&[cs]).await;
        let mut origins = crate::land_damaged_origin::Origins::default();
        if let Some(h) = head {
            staged.prefetch_origins(h, &[cs], &mut origins).await;
        }
        let scope: Vec<ChangesetId> = std::iter::once(cs).chain(head).collect();
        let (step, report) = dry
            .land_one(
                &self.staging,
                OneLand {
                    cs,
                    create,
                    key: key.as_ref(),
                    repo: &staged,
                    scope: &scope,
                    rescue_from: None,
                },
                head,
                target_ref,
                0,
                &recorded,
                &mut Checked::default(),
                &mut origins,
                None,
                tokio::time::Instant::now() + REPLAY_BUDGET,
            )
            .await;
        let resp = match step? {
            Step::Done(resp) => resp,
            Step::Move(new) => LandResponse::Landed {
                landed: new,
                rebased: new != cs,
                attempts: 0,
            },
        };
        // As a land reports: for a landed answer only.
        if let LandResponse::Landed { .. } = resp {
            facts.moved = report.moved;
            facts.skipped = report.skipped;
        }
        Ok(resp)
    }
}
