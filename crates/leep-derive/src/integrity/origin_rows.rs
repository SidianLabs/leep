//! `leep-server repair rebased-origin`: rewrite `rebased-origin-v1` rows
//! that do not decode from their copies' `leep.rebased_from`.
//!
//! The row cannot be recomputed from history (only the server's rebase
//! writes it), but its value is known: a copy's id hashes its
//! `leep.rebased_from`, which the rebase set to the same original it wrote
//! in the row, and the row's key, which survives the damage, says the
//! changeset is a server copy. A row that decodes is never touched, even
//! one that disagrees with its copy (`verify` reports that): its value may
//! be what keeps an original from the sweep (ADR 0059 root 3), and
//! rewriting it could let one be deleted. Rewriting a row that does not
//! decode only lets the chain go on, so the sweep keeps more, not less.

use leep_core::changeset::EXTRA_REBASED_FROM;
use leep_core::{ChangesetId, Hash, Result};
use serde::Serialize;

use crate::signatures::REBASED_ORIGIN_KIND;
use crate::Repo;

const PAGE: usize = 1000;

/// What [`repair_rebased_origins`] found and did.
#[derive(Debug, Default, Serialize)]
pub struct OriginRepairReport {
    pub examined: u64,
    /// Rows that decode, left alone.
    pub decoded: u64,
    /// Rows that did not decode and were rewritten (in a dry run: would be).
    pub rewritten: u64,
    /// Rows that do not decode and could not be rewritten, with why.
    pub failed: Vec<OriginRowFailure>,
    pub dry_run: bool,
}

#[derive(Debug, Serialize)]
pub struct OriginRowFailure {
    pub copy: ChangesetId,
    pub why: String,
}

/// Rewrite every `rebased-origin-v1` row that does not decode from its
/// copy's claim, by compare-and-swap against the damaged bytes, so a row a
/// server wrote meanwhile is not overwritten. Safe beside servers and to
/// repeat.
pub async fn repair_rebased_origins(repo: &Repo, dry_run: bool) -> Result<OriginRepairReport> {
    let mut report = OriginRepairReport {
        dry_run,
        ..Default::default()
    };
    let mut after: Option<Hash> = None;
    loop {
        let page = repo
            .meta()
            .list_derived(REBASED_ORIGIN_KIND, after, PAGE)
            .await?;
        let Some((last, _)) = page.last() else {
            break;
        };
        after = Some(*last);
        for (key, value) in page {
            report.examined += 1;
            if value.len() == 32 {
                report.decoded += 1;
                continue;
            }
            let copy = ChangesetId(key);
            let fail = |why: String| OriginRowFailure { copy, why };
            let Some(cs) = repo.meta().get_changeset(&copy).await? else {
                report
                    .failed
                    .push(fail("the copy is not stored".to_string()));
                continue;
            };
            let claim = cs.extra.get(EXTRA_REBASED_FROM).map(String::as_str);
            let Some(origin) = claim.and_then(|c| c.trim().parse::<ChangesetId>().ok()) else {
                report.failed.push(fail(format!(
                    "the copy's {EXTRA_REBASED_FROM} is {}, not one changeset id",
                    claim.map_or("absent".to_string(), |c| format!("{c:?}"))
                )));
                continue;
            };
            if !dry_run {
                let new = bytes::Bytes::copy_from_slice(&origin.0 .0);
                let swapped = repo
                    .meta()
                    .cas_derived(REBASED_ORIGIN_KIND, &key, Some(&value), new)
                    .await?;
                if !swapped {
                    // Written meanwhile: whatever is there now is checked by
                    // the next run or by `verify`.
                    report.failed.push(fail(
                        "the row changed while it was being repaired; run again".to_string(),
                    ));
                    continue;
                }
            }
            report.rewritten += 1;
        }
    }
    Ok(report)
}
