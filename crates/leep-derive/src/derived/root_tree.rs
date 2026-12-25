use std::sync::Arc;

use async_trait::async_trait;
use bytes::Bytes;
use leep_core::{Changeset, ChangesetId, Hash, Result, TreeNode};

use super::{decode_hash, DerivedKind};
use crate::tree_ops::apply_changes_noting;
use crate::Repo;

/// Root tree hash: `changes` applied to `parents[0]`'s tree. Value: 32 bytes.
pub struct RootTree;

impl RootTree {
    pub(crate) const NAME_STR: &'static str = "root_tree";
}

#[async_trait]
impl DerivedKind for RootTree {
    const NAME: &'static str = Self::NAME_STR;

    async fn derive(
        repo: &Repo,
        _: ChangesetId,
        cs: &Changeset,
        parents: &[Bytes],
    ) -> Result<Bytes> {
        // A parent row that does not decode is computed, not trusted.
        let base: Hash = match (parents.first(), cs.parents.first()) {
            (Some(v), Some(p)) => match decode_hash(v) {
                Ok(h) => h,
                Err(_) => repo.root_tree_past_damage(*p).await?,
            },
            (Some(v), None) => decode_hash(v)?,
            (None, _) => TreeNode::empty_hash(),
        };
        // The parent's tree may be unstored (ADR 0069).
        if let Some(p) = cs.parents.first() {
            repo.note_root(*p, base);
            // Read by a lost node's derivation below, which does not derive
            // root rows again (`Repo::root_for_lazy`).
            repo.remember_root(*p, base);
        }
        // Under the parent alone, whatever the caller reads under: the
        // only tree read here is the parent's, and a scope naming this
        // changeset would send a lost node of it to derive this very row
        // again (ADR 0069).
        let tree = match cs.parents.first() {
            Some(p) => {
                let apply = apply_changes_noting(repo, base, &cs.changes);
                Repo::reading_under_scope(Arc::from([*p]), Box::pin(apply)).await?
            }
            None => apply_changes_noting(repo, base, &cs.changes).await?,
        };
        Ok(Bytes::copy_from_slice(tree.as_bytes()))
    }
}
