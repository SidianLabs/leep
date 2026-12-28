//! The body of `POST /v1/submit` (ADR 0150): a small change's files, its
//! changeset and, to land it, its land, in one request. The parts are the
//! bodies the separate requests take, one after the other:
//!
//! - the version byte `0x01`;
//! - the length of the changeset as a big-endian `u32`, then the changeset
//!   as JSON, as `POST /v1/changesets` takes it;
//! - the length of the land as a big-endian `u32`, then the land as JSON
//!   ([`crate::api::SubmitLand`]); length 0 is a change stored and not
//!   landed;
//! - the files, framed as `POST /v1/blobs/upload` takes them
//!   ([`crate::blob_batch::decode_upload`]), to the end of the body.
//!
//! [`decode`] splits the body and checks nothing inside the parts.

use crate::{Error, Result};

/// The one version of the body so far.
pub const VERSION: u8 = 1;

/// Bytes a body has besides its three parts.
pub const OVERHEAD: usize = 1 + 4 + 4;

/// The parts of a body, as sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Parts<'a> {
    pub changeset: &'a [u8],
    /// `None`: store the change, land nothing.
    pub land: Option<&'a [u8]>,
    pub files: &'a [u8],
}

pub fn encode(parts: &Parts) -> Result<Vec<u8>> {
    let len = |b: &[u8]| {
        u32::try_from(b.len())
            .map(u32::to_be_bytes)
            .map_err(|_| Error::Invalid("submit body: a part is too large".into()))
    };
    let land = parts.land.unwrap_or_default();
    let mut out =
        Vec::with_capacity(OVERHEAD + parts.changeset.len() + land.len() + parts.files.len());
    out.push(VERSION);
    for part in [parts.changeset, land] {
        out.extend_from_slice(&len(part)?);
        out.extend_from_slice(part);
    }
    out.extend_from_slice(parts.files);
    Ok(out)
}

/// The parts of `body`. Each length is checked against the bytes left, so a
/// body never makes the reader look past it or allocate.
pub fn decode(body: &[u8]) -> Result<Parts<'_>> {
    let bad = |what: &str| Error::Invalid(format!("submit body: {what}"));
    let (&version, mut rest) = body.split_first().ok_or_else(|| bad("empty"))?;
    if version != VERSION {
        return Err(bad(&format!("unknown version {version}")));
    }
    let mut part = |what: &str| -> Result<&[u8]> {
        let cut = || bad(&format!("cut {what}"));
        let (len, after) = rest.split_first_chunk::<4>().ok_or_else(cut)?;
        let len = u32::from_be_bytes(*len) as usize;
        let (data, after) = after.split_at_checked(len).ok_or_else(cut)?;
        rest = after;
        Ok(data)
    };
    let changeset = part("changeset")?;
    let land = part("land")?;
    Ok(Parts {
        changeset,
        land: (!land.is_empty()).then_some(land),
        files: rest,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The wire format: a client and a server of different builds meet here.
    #[test]
    fn golden_bytes() {
        let parts = Parts {
            changeset: b"{}",
            land: Some(b"[1]"),
            files: &[1, 0, 0, 0, 0, 0],
        };
        let mut want = vec![1, 0, 0, 0, 2];
        want.extend(b"{}");
        want.extend([0, 0, 0, 3]);
        want.extend(b"[1]");
        want.extend([1, 0, 0, 0, 0, 0]);
        let body = encode(&parts).unwrap();
        assert_eq!(body, want);
        assert_eq!(decode(&body).unwrap(), parts);
        assert_eq!(body.len(), OVERHEAD + 2 + 3 + 6);
    }

    #[test]
    fn a_body_without_a_land_and_cut_bodies() {
        let parts = Parts {
            changeset: b"{\"a\":1}",
            land: None,
            files: b"",
        };
        let body = encode(&parts).unwrap();
        assert_eq!(decode(&body).unwrap(), parts);
        for n in 0..body.len() {
            assert!(decode(&body[..n]).is_err(), "cut at {n}");
        }
        assert!(decode(&[2, 0, 0, 0, 0, 0, 0, 0, 0]).is_err(), "version");
        // A length past the end is refused, whatever it claims.
        assert!(decode(&[1, 0xFF, 0xFF, 0xFF, 0xFF, b'x']).is_err());
    }
}
