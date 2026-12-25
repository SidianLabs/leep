use async_trait::async_trait;
use bytes::Bytes;
use leep_core::{Changeset, ChangesetId, Error, Result};

use super::{decode_u64, DerivedKind};
use crate::Repo;

/// `1 + max(parent generations)`; roots are 1. Value: 8 big-endian bytes.
pub struct Generation;

#[async_trait]
impl DerivedKind for Generation {
    const NAME: &'static str = "generation";

    /// A parent row that does not decode is computed from its own parents
    /// ([`Repo::generation`]), so the row stored here is the true one.
    async fn derive(
        repo: &Repo,
        _: ChangesetId,
        cs: &Changeset,
        parents: &[Bytes],
    ) -> Result<Bytes> {
        let mut max = 0;
        for (p, v) in cs.parents.iter().zip(parents) {
            let g = match decode_u64(v) {
                Ok(g) => g,
                Err(_) => repo.generation(*p).await?,
            };
            max = max.max(g);
        }
        Ok(Bytes::copy_from_slice(&(max + 1).to_be_bytes()))
    }

    /// A parent's row against its own parents' rows, for a parent at the
    /// bottom edge of a range (inside it, values were just computed): its
    /// parents from the ancestry cache or one changeset read, and their
    /// generations from the cache or one batched row read, made only for
    /// those the cache lacks. A read that fails leaves the check out: the
    /// derivation reads what it needs itself, and reports a failure there.
    async fn check_input(repo: &Repo, parent: ChangesetId, value: &Bytes) -> Result<()> {
        // One that does not decode is computed in `derive` instead.
        let Ok(value) = decode_u64(value) else {
            return Ok(());
        };
        let parents: Vec<ChangesetId> = match repo.cached_parents(parent) {
            Some(p) => p.to_vec(),
            None => match repo.meta().get_changeset(&parent).await {
                Ok(Some(cs)) => cs.parents,
                _ => return Ok(()),
            },
        };
        let mut gens: Vec<Option<u64>> =
            parents.iter().map(|p| repo.cached_generation(*p)).collect();
        let unknown: Vec<_> = parents
            .iter()
            .zip(&gens)
            .filter(|(_, g)| g.is_none())
            .map(|(p, _)| p.0)
            .collect();
        if !unknown.is_empty() {
            let Ok(rows) = repo.meta().get_derived_many(Self::NAME, &unknown).await else {
                return Ok(());
            };
            let mut rows = rows.into_iter();
            for g in gens.iter_mut().filter(|g| g.is_none()) {
                *g = rows.next().flatten().and_then(|v| decode_u64(&v).ok());
            }
        }
        check_parent(parent, value, &gens)
    }
}

/// Whether `value`, the stored generation of `parent`, follows from its
/// parents' generations `grandparents` (in order; `None` for one not
/// known, which leaves the check out: it would need a derivation of its
/// own). A row that decodes but breaks the rule is refused: every
/// generation, skiplist and ancestry answer derived from it would be
/// wrong without a word.
pub(crate) fn check_parent(
    parent: ChangesetId,
    value: u64,
    grandparents: &[Option<u64>],
) -> Result<()> {
    let mut max = 0u64;
    for g in grandparents {
        match g {
            Some(g) => max = max.max(*g),
            None => return Ok(()),
        }
    }
    let want = max.saturating_add(1);
    if value == want {
        return Ok(());
    }
    metrics::counter!("leep_generation_input_mismatches_total").increment(1);
    tracing::error!(%parent, stored = value, want, "a generation row breaks its rule");
    Err(Error::Storage(format!(
        "the generation row of {parent} holds {value}, but its parents' rows make it {want}; \
         a row derived from it would be wrong too, so nothing is derived from it. \
         `leep-server verify` names the rows that disagree and \
         `leep-server repair rederive --kind generation` writes them again"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use leep_core::Hash;

    #[test]
    fn a_parent_row_must_follow_from_its_own_parents() {
        let p = ChangesetId(Hash([7; 32]));
        assert!(check_parent(p, 1, &[]).is_ok(), "a root is 1");
        assert!(check_parent(p, 2, &[]).is_err());
        assert!(check_parent(p, 0, &[]).is_err());
        assert!(check_parent(p, 5, &[Some(4), Some(2)]).is_ok());
        assert!(check_parent(p, 4, &[Some(4), Some(2)]).is_err());
        assert!(check_parent(p, 9, &[Some(4)]).is_err());
        assert!(
            check_parent(p, 9, &[Some(4), None]).is_ok(),
            "an unknown parent leaves the check out"
        );
        let e = check_parent(p, 9, &[Some(4)]).unwrap_err().to_string();
        assert!(e.contains("repair rederive --kind generation"), "{e}");
    }
}
