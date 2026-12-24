//! `POST /v1/landed-copies`: which local commits a ref already holds as the
//! server's rebased copies, so `leep sync` and `leep rebase` do not replay
//! them again as empty duplicates (ADR 0135).

use leep_core::api::MAX_LANDED_COPIES;
use leep_core::{ChangesetId, Error, Result};

use crate::Repo;

impl Repo {
    /// For each of `ids`, in order, the copy of it in `onto`'s history that
    /// a land of it would find (the same bounded scan, rows the server's
    /// rebase wrote only), or `None`.
    pub async fn landed_copies(
        &self,
        onto: ChangesetId,
        ids: &[ChangesetId],
    ) -> Result<Vec<Option<ChangesetId>>> {
        if ids.len() > MAX_LANDED_COPIES {
            return Err(Error::Invalid(format!(
                "at most {MAX_LANDED_COPIES} changesets per request, not {}",
                ids.len()
            )));
        }
        self.get_changeset(onto).await?;
        let mut origins = crate::land_damaged_origin::Origins::default();
        let mut out = Vec::with_capacity(ids.len());
        for &id in ids {
            // An unknown changeset is a 404 here; `landed_copy` itself
            // takes it for a swept original and scans by rows.
            self.generation(id).await?;
            out.push(self.landed_copy(id, onto, &mut origins).await?);
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use leep_core::api::LandResponse;
    use leep_core::{ChangesetId, Error};

    use crate::tests::{commit, repo};

    fn landed(resp: LandResponse) -> ChangesetId {
        match resp {
            LandResponse::Landed { landed, .. } => landed,
            other => panic!("expected a land: {other:?}"),
        }
    }

    /// The copy a land made is found; a changeset that never landed, and
    /// one that landed as itself, have none.
    #[tokio::test]
    async fn finds_the_copy_a_land_made_and_nothing_else() {
        let r = repo();
        let base = commit(&r, &[], &[("a", Some("a\n"))], "base").await;
        r.land(base, "main").await.unwrap();
        let mine = commit(&r, &[base], &[("m", Some("m\n"))], "mine").await;
        let other = commit(&r, &[base], &[("o", Some("o\n"))], "other").await;
        r.land(other, "main").await.unwrap();
        let copy = landed(r.land(mine, "main").await.unwrap());
        assert_ne!(copy, mine);
        let local = commit(&r, &[mine], &[("l", Some("l\n"))], "local").await;
        let head = r.meta().get_ref("main").await.unwrap().unwrap();
        assert_eq!(
            r.landed_copies(head, &[mine, local, other]).await.unwrap(),
            vec![Some(copy), None, None]
        );
        // Asked about an older head, which lacks the copy.
        assert_eq!(r.landed_copies(other, &[mine]).await.unwrap(), vec![None]);
    }

    /// A changeset that only claims to be a copy does not count.
    #[tokio::test]
    async fn a_claim_alone_is_not_a_copy() {
        let r = repo();
        let base = commit(&r, &[], &[("a", Some("a\n"))], "base").await;
        r.land(base, "main").await.unwrap();
        let mine = commit(&r, &[base], &[("m", Some("m\n"))], "mine").await;
        let mut claim = r.get_changeset(mine).await.unwrap();
        claim.message = "claims to be mine".into();
        claim.extra.insert(
            leep_core::changeset::EXTRA_REBASED_FROM.into(),
            mine.to_string(),
        );
        let claim = r.create_changeset(claim).await.unwrap();
        r.land(claim, "main").await.unwrap();
        let head = r.meta().get_ref("main").await.unwrap().unwrap();
        assert_eq!(r.landed_copies(head, &[mine]).await.unwrap(), vec![None]);
    }

    #[tokio::test]
    async fn too_many_or_an_unknown_head_is_refused() {
        let r = repo();
        let base = commit(&r, &[], &[("a", Some("a\n"))], "base").await;
        let many = vec![base; leep_core::api::MAX_LANDED_COPIES + 1];
        assert!(matches!(
            r.landed_copies(base, &many).await,
            Err(Error::Invalid(_))
        ));
        let unknown = ChangesetId(leep_core::Hash::of_blob(b"nothing"));
        assert!(matches!(
            r.landed_copies(unknown, &[base]).await,
            Err(Error::NotFound(_))
        ));
    }
}
