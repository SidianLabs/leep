//! A land dry run (ADR 0060 section 3): what a land of a changeset onto a
//! ref's head now would answer, without landing it.
//!
//! It runs [`Repo::land_one`], the code each land of a batch runs, on a
//! [`Repo::dry_run`] handle with a [`Staging`] that is dropped, never
//! flushed: the copies, nodes and rows its replay makes stay in memory, and
//! a write the dry run cannot hold fails the check instead of reaching a
//! store. It takes no queue place, batch, lease or rescue, and runs on the
//! server that receives it.

use std::collections::HashMap;

use leep_core::api::LandResponse;
use leep_core::{ChangesetId, Error, LandId, LandKey, Result};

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

impl Repo {
    /// What [`Repo::land_keyed_facts`] would answer for `cs` on
    /// `target_ref`'s head as read now, moving and storing nothing.
    ///
    /// A move is answered as the land answers it, with `attempts: 0`: the
    /// copy it names is the land's on the same head, since a copy takes its
    /// fields from the changeset it copies and its parent from the head,
    /// but it is not stored. So are the merged blobs a conflict's `clean`
    /// names. `facts.before` is always `None`: nothing moved.
    pub async fn land_check_facts(
        &self,
        cs: ChangesetId,
        target_ref: &str,
        create: bool,
        land_id: Option<LandId>,
    ) -> (Result<LandResponse>, LandFacts) {
        let mut facts = LandFacts::default();
        let result = CHECKING
            .scope(
                (),
                self.land_check_inner(cs, target_ref, create, land_id, &mut facts),
            )
            .await;
        let outcome = match &result {
            Ok(LandResponse::Landed { .. }) if facts.moved == Some(false) => "nothing",
            Ok(LandResponse::Landed { .. }) => "landed",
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
        let dry = self.dry_run();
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
        match dry.get_changeset(cs).await {
            Ok(submitted) => facts.submitted = Some(submitted),
            // A keyed land whose original was swept is answered from its
            // record alone, as a land is (ADR 0059 section 5).
            Err(Error::NotFound(_)) if recorded.as_ref().is_ok_and(|r| !r.is_empty()) => {}
            Err(e) => return Err(e),
        }
        dry.learn_ancestry(&[cs]).await;
        let staging = std::sync::Arc::new(Staging::default());
        let staged = staging.repo(&dry);
        let mut origins = crate::land_damaged_origin::Origins::default();
        if let Some(h) = head {
            staged.prefetch_origins(h, &[cs], &mut origins).await;
        }
        let scope: Vec<ChangesetId> = std::iter::once(cs).chain(head).collect();
        let (step, report) = dry
            .land_one(
                &staging,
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
