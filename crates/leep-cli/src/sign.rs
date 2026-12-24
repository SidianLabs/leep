//! Author keys: generation, loading and signing (ADR 0010).
//!
//! The private key file is one line, `leep-ed25519-secret:<64 hex>`, the
//! Ed25519 seed. It is created with mode 0600 and refused on load if other
//! users can read it, like an SSH key.

use std::fs;
use std::io::Write;
use std::path::Path;

use ed25519_dalek::{Signer, SigningKey};
use leep_core::api::AddSignatureRequest;
use leep_core::signature::{format_public_key, key_id, signing_message};
use leep_core::{Changeset, ChangesetId, FileChange, RepoPath};
use std::collections::BTreeMap;

use crate::client::Client;
use crate::error::{CliError, Result};

const SECRET_PREFIX: &str = "leep-ed25519-secret:";

/// An id leep checked before it signs it. Only [`check_made`] and
/// [`check_fetched`] make one, and [`AuthorKey::sign`] takes nothing else,
/// so no command signs an id it took on the server's word.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Checked(ChangesetId);

impl Checked {
    pub fn id(&self) -> ChangesetId {
        self.0
    }

    /// For the key's own tests, which sign made-up ids.
    #[cfg(all(test, unix))]
    fn for_test(id: ChangesetId) -> Checked {
        Checked(id)
    }
}

fn refused(id: ChangesetId, what: &str) -> CliError {
    CliError::server(format!(
        "{} {what}; nothing was signed",
        crate::fmt::short(id)
    ))
    .retryable(false)
}

/// Refuse to sign `answered` unless it is the id of `cs`, the changeset
/// leep sent whole: a signature covers an id, and the server's answer is
/// not taken for it.
pub fn check_made(cs: &Changeset, answered: ChangesetId) -> Result<Checked> {
    let made = cs.id();
    if made == answered {
        return Ok(Checked(made));
    }
    Err(CliError::server(format!(
        "the server answered {} for the changeset leep sent, which is {}; nothing was signed",
        crate::fmt::short(answered),
        crate::fmt::short(made)
    ))
    .retryable(false))
}

/// Refuse unless `cs`, as the server sent it, hashes to `id`.
pub fn check_hash(cs: &Changeset, id: ChangesetId) -> Result<()> {
    if cs.id() == id {
        Ok(())
    } else {
        Err(refused(id, "is not what the server sent for it"))
    }
}

/// What a changeset leep did not make whole (the server merged or copied
/// it, or a record of this folder names it) must hold to be signed.
#[derive(Default)]
pub struct Expected<'a> {
    pub parents: Option<&'a [ChangesetId]>,
    pub author: Option<&'a str>,
    pub timestamp: Option<i64>,
    pub message: Option<&'a str>,
    /// Exactly these changes.
    pub changes: Option<&'a BTreeMap<RepoPath, FileChange>>,
    /// No path that these changes leave alone.
    pub changes_within: Option<&'a BTreeMap<RepoPath, FileChange>>,
    /// Exactly this metadata (`extra`).
    pub extra: Option<&'a BTreeMap<String, String>>,
}

/// Fetch `id`, hash what came back, and refuse to sign unless it is `id`
/// and holds what `want` names. The changeset comes back too.
pub fn check_fetched(
    client: &Client,
    id: ChangesetId,
    want: &Expected,
) -> Result<(Checked, Changeset)> {
    let cs = client.get_changeset(&id)?.changeset;
    check_hash(&cs, id)?;
    let refuse = |what: &str| Err(refused(id, what));
    if want.parents.is_some_and(|p| p != cs.parents.as_slice()) {
        return refuse("does not have the parents asked for");
    }
    if want.author.is_some_and(|a| a != cs.author) {
        return refuse("does not have the author asked for");
    }
    if want.timestamp.is_some_and(|t| t != cs.timestamp) {
        return refuse("does not have the time asked for");
    }
    if want.message.is_some_and(|m| m != cs.message) {
        return refuse("does not have the message asked for");
    }
    if want.changes.is_some_and(|c| *c != cs.changes) {
        return refuse("does not hold the changes of what it squashes");
    }
    if let Some(within) = want.changes_within {
        if let Some(p) = cs.changes.keys().find(|p| !within.contains_key(*p)) {
            return refuse(&format!(
                "changes {}, which what it copies leaves alone",
                crate::fmt::one_line(p.as_str())
            ));
        }
    }
    if want.extra.is_some_and(|e| *e != cs.extra) {
        return refuse("does not have the metadata asked for");
    }
    Ok((Checked(id), cs))
}

/// A loaded author key.
pub struct AuthorKey(SigningKey);

impl AuthorKey {
    /// A fresh key from system randomness.
    pub fn generate() -> Result<AuthorKey> {
        let mut seed = [0u8; 32];
        getrandom::fill(&mut seed)
            .map_err(|e| CliError::user(format!("no system randomness: {e}")))?;
        Ok(AuthorKey(SigningKey::from_bytes(&seed)))
    }

    /// `ed25519:<hex>`, the form the server's keys file lists.
    pub fn public_key(&self) -> String {
        format_public_key(self.0.verifying_key().as_bytes())
    }

    pub fn key_id(&self) -> String {
        key_id(self.0.verifying_key().as_bytes())
    }

    /// Write the key to `path` with mode 0600, refusing to overwrite.
    pub fn save(&self, path: &Path) -> Result<()> {
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
        let mut f = opts.open(path).map_err(|e| {
            if e.kind() == std::io::ErrorKind::AlreadyExists {
                CliError::user(format!(
                    "{} already exists; refusing to overwrite a key",
                    path.display()
                ))
            } else {
                CliError::user(format!("cannot create {}: {e}", path.display()))
            }
        })?;
        writeln!(f, "{SECRET_PREFIX}{}", hex_seed(&self.0))?;
        Ok(())
    }

    pub fn load(path: &Path) -> Result<AuthorKey> {
        let bad = |why: &str| CliError::user(format!("signing key {}: {why}", path.display()));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(path)
                .map_err(|e| bad(&format!("cannot read: {e}")))?
                .permissions()
                .mode();
            if mode & 0o077 != 0 {
                return Err(bad(&format!(
                    "permissions {:o} are too open; run `chmod 600 {}`",
                    mode & 0o777,
                    path.display()
                )));
            }
        }
        let text = fs::read_to_string(path).map_err(|e| bad(&format!("cannot read: {e}")))?;
        let h = text
            .trim()
            .strip_prefix(SECRET_PREFIX)
            .ok_or_else(|| bad(&format!("expected `{SECRET_PREFIX}<64 hex>`")))?;
        let mut seed = [0u8; 32];
        if h.len() != 64 || hex::decode_to_slice(h, &mut seed).is_err() {
            return Err(bad("expected 64 hex digits after the prefix"));
        }
        Ok(AuthorKey(SigningKey::from_bytes(&seed)))
    }

    /// The request that attests to `id`, which leep checked first.
    pub fn sign(&self, id: &Checked) -> AddSignatureRequest {
        AddSignatureRequest {
            public_key: self.public_key(),
            signature: hex::encode(self.0.sign(&signing_message(&id.0)).to_bytes()),
        }
    }
}

fn hex_seed(k: &SigningKey) -> String {
    hex::encode(k.to_bytes())
}

// Every test needs Unix file modes.
#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use ed25519_dalek::{Signature, VerifyingKey};
    use leep_core::signature::{parse_public_key, parse_signature_hex};
    use leep_core::Hash;

    #[cfg(unix)]
    #[test]
    fn saved_key_is_0600_and_round_trips_through_sign_and_verify() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("author.key");
        let key = AuthorKey::generate().unwrap();
        key.save(&path).unwrap();
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );

        let loaded = AuthorKey::load(&path).unwrap();
        assert_eq!(loaded.public_key(), key.public_key());
        assert_eq!(loaded.key_id().len(), 16);

        let id = ChangesetId(Hash::of_blob(b"cs"));
        let req = loaded.sign(&Checked::for_test(id));
        let vk = VerifyingKey::from_bytes(&parse_public_key(&req.public_key).unwrap()).unwrap();
        let sig = Signature::from_bytes(&parse_signature_hex(&req.signature).unwrap());
        vk.verify_strict(&signing_message(&id), &sig).unwrap();
        // Not valid for another changeset.
        let other = ChangesetId(Hash::of_blob(b"other"));
        assert!(vk.verify_strict(&signing_message(&other), &sig).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn refuses_overwrite_and_open_permissions_and_garbage() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("k");
        AuthorKey::generate().unwrap().save(&path).unwrap();
        let e = AuthorKey::generate().unwrap().save(&path).unwrap_err();
        assert!(e.to_string().contains("refusing to overwrite"), "{e}");

        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        let e = AuthorKey::load(&path).err().unwrap();
        assert!(e.to_string().contains("too open"), "{e}");

        fs::write(&path, "hello\n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let e = AuthorKey::load(&path).err().unwrap();
        assert!(e.to_string().contains("expected"), "{e}");
        assert!(AuthorKey::load(&dir.path().join("missing")).is_err());
    }
}
