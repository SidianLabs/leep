//! Offline verification and repair of a store (ADR 0025): `verify` checks
//! reachability and recomputes derived rows to compare them with what is
//! stored; `repair` overwrites rows that differ, or drops a kind so it derives
//! again on demand. Everything runs against stores opened directly, never
//! through the HTTP API.

pub mod kinds;
mod origin_rows;
pub(crate) mod problems;
pub mod repair;
pub(crate) mod rows;
mod shadow;
mod tree_rows;
pub mod upgrade;
pub mod verify;
mod walk;

#[cfg(test)]
mod tests;

pub use origin_rows::{repair_rebased_origins, OriginRepairReport, OriginRowFailure};
pub use problems::{Problem, Progress, Quiet};
pub use repair::{
    drop_kinds, drop_kinds_holding, rederive, DropReport, RederiveOptions, RederiveReport, Scope,
};
pub use upgrade::{
    plan_upgrade, plan_upgrade_with, replacement_gaps, run_upgrade, CurrentKind, HeldKind,
    IndexStatus, PlanOptions, RetiredKind, ShortKind, UpgradeOptions, UpgradePlan, UpgradeReport,
};
pub use verify::{
    verify, BlameRecompute, KindStats, SignatureCheck, Stats, VerifyOptions, VerifyReport,
    BLAME_RECOMPUTE_BUDGET,
};

/// The search window's live set (retention's default window and skew, at
/// the clock), walked once when first asked: whether a directory filter
/// row that is a patch on a keyframe no longer stored is one a search may
/// still want (then it is wrong, and repaired) or one keyframe expiry left
/// behind (ADR 0109: readers take it as no filter; it is skipped).
#[derive(Default)]
pub(crate) struct LazyLive(Option<crate::search::retention::ContentLive>);

impl LazyLive {
    pub(crate) async fn live(
        &mut self,
        repo: &crate::Repo,
        key: &leep_core::Hash,
    ) -> leep_core::Result<bool> {
        if self.0.is_none() {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs() as i64);
            self.0 = Some(
                repo.content_live(
                    Some(crate::search::retention::DEFAULT_KEEP),
                    crate::search::retention::DEFAULT_SKEW,
                    now,
                )
                .await?,
            );
        }
        Ok(self.0.as_ref().is_some_and(|l| l.live(key)))
    }
}
