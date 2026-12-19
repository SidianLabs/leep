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

    async fn derive(_: &Repo, _: ChangesetId, _: &Changeset, parents: &[Bytes]) -> Result<Bytes> {
        let mut max = 0;
        for p in parents {
            max = max.max(decode_u64(p)?);
        }
        Ok(Bytes::copy_from_slice(&(max + 1).to_be_bytes()))
    }

    /// A parent's row against its own parents' rows: one changeset read
    /// and one batched row read, for a parent at the bottom edge of a
    /// range (inside it, values were just computed). A read that fails
    /// leaves the check out: the derivation reads what it needs itself,
    /// and reports a failure there.
    async fn check_input(repo: &Repo, parent: ChangesetId, value: &Bytes) -> Result<()> {
        let value = decode_u64(value)?;
        let Ok(Some(cs)) = repo.meta().get_changeset(&parent).await else {
            return Ok(());
        };
        let keys: Vec<_> = cs.parents.iter().map(|p| p.0).collect();
        let rows = if keys.is_empty() {
            Vec::new()
        } else {
            match repo.meta().get_derived_many(Self::NAME, &keys).await {
                Ok(rows) => rows,
                Err(_) => return Ok(()),
            }
        };
        let gens: Vec<Option<u64>> = cs
            .parents
            .iter()
            .zip(rows)
            .map(|(p, row)| {
                repo.cached_generation(*p)
                    .or_else(|| row.and_then(|v| decode_u64(&v).ok()))
            })
            .collect();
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
