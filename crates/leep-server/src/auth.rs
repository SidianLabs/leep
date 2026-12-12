//! Static bearer-token authentication (ADR 0007).
//!
//! Tokens live in a JSON file as `blake3:<hex>` digests, never plaintext, so a
//! leaked file does not leak credentials. The file is read at startup and
//! again on SIGHUP (ADR 0024).
//!
//! ```json
//! { "tokens": [
//!   { "name": "ci",    "role": "write", "hash": "blake3:<64 hex>" },
//!   { "name": "viewer", "role": "read",  "hash": "blake3:<64 hex>" }
//! ] }
//! ```
//!
//! An entry may also carry request limits (`rate`, `burst`, `concurrency`,
//! `max_body`; ADR 0020), see [`crate::limits`], `expires`, an RFC 3339
//! time after which the token is refused, `"review": false`, which takes
//! a write token out of the reviewers (ADR 0011), `"checks": [...]`, the
//! check names the token may post results for (ADR 0091; absent means none),
//! and `"kind": "human"` or `"agent"` (absent means agent), who holds it:
//! a note written with a human token is trusted as a person's (ADR 0098).

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{FromRequestParts, Request};
use axum::http::request::Parts;
use axum::http::{header, HeaderValue, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::Json;
use leep_core::api::{error_code, ErrorResponse};
use serde::{Deserialize, Serialize};
use subtle::ConstantTimeEq;
use tracing::Instrument;

use crate::limits::{Quota, TokenLimits};
use crate::reload::RuntimeConfig;

const DIGEST_PREFIX: &str = "blake3:";
const TOKEN_BYTES: usize = 32;

/// What a token may do.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    /// GET endpoints, plus `POST /v1/blobs/missing` (a query).
    Read,
    /// Everything.
    Write,
}

impl std::str::FromStr for Role {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s {
            "read" => Ok(Role::Read),
            "write" => Ok(Role::Write),
            _ => Err(format!("unknown role {s:?} (expected read or write)")),
        }
    }
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Role::Read => "read",
            Role::Write => "write",
        }
    }
}

/// Who holds a token: a person or an agent (ADR 0098). Absent from the
/// tokens file means [`TokenKind::Agent`], the least trust.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TokenKind {
    #[default]
    Agent,
    Human,
}

impl std::str::FromStr for TokenKind {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s {
            "agent" => Ok(TokenKind::Agent),
            "human" => Ok(TokenKind::Human),
            _ => Err(format!(
                "unknown token kind {s:?} (expected agent or human)"
            )),
        }
    }
}

impl TokenKind {
    pub fn as_str(self) -> &'static str {
        match self {
            TokenKind::Agent => "agent",
            TokenKind::Human => "human",
        }
    }

    /// The trust tier of a note this token writes.
    pub fn note_trust(self) -> leep_core::coord::NoteTrust {
        match self {
            TokenKind::Agent => leep_core::coord::NoteTrust::Agent,
            TokenKind::Human => leep_core::coord::NoteTrust::Human,
        }
    }
}

/// Who made a request, set by [`require_token`] for the handlers behind it.
/// Handlers that record or filter by identity read it; the name is always the
/// token's, never anything the request says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Principal {
    pub name: String,
    pub role: Role,
    /// The token entry's `author`, for clients to stamp on changesets.
    pub author: Option<String>,
    /// Whether the token may post reviews (`"review": false` says no).
    pub review: bool,
    /// Whether the token may post reviews for a principal it names
    /// (`"review_for": true`, ADR 0063).
    pub review_for: bool,
    /// Check names the token may post results for (ADR 0091), sorted.
    pub checks: Vec<String>,
    /// A person's token or an agent's (ADR 0098).
    pub kind: TokenKind,
}

/// The request's [`Principal`], or `None` when authentication is off.
pub struct MaybePrincipal(pub Option<Principal>);

impl<S: Send + Sync> FromRequestParts<S> for MaybePrincipal {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Self::Rejection> {
        Ok(MaybePrincipal(parts.extensions.get::<Principal>().cloned()))
    }
}

/// One line of the tokens file.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TokenEntry {
    pub name: String,
    pub role: Role,
    pub hash: String,
    /// Who changesets made with this token are by, e.g. `Name <email>`.
    /// Clients use it when nothing local names an author.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    /// Requests per second, for reads and writes separately.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate: Option<Quota>,
    /// Requests allowed at once before the rate applies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub burst: Option<f64>,
    /// Requests in flight at once.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub concurrency: Option<Quota>,
    /// Largest request body, in bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_body: Option<Quota>,
    /// When the token stops working: an RFC 3339 time with an offset, such
    /// as `2027-01-31T00:00:00Z`. Absent, it never expires.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires: Option<String>,
    /// Whether a write token may post reviews and its reviews count.
    /// Absent means yes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review: Option<bool>,
    /// Whether the token may post reviews on behalf of a principal it names
    /// (the git mirror's GitHub approvals, ADR 0063). Absent means no.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_for: Option<bool>,
    /// Check names the token may post results for (CI; ADR 0091). Absent
    /// means none: agent tokens must not attest their own changes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checks: Option<Vec<String>>,
    /// Who holds the token, `human` or `agent` (ADR 0098). Absent means
    /// `agent`, the least trust. The file refuses unknown fields, so every
    /// server must understand this one before a file uses it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<TokenKind>,
}

/// How far ahead `leep_tokens_expiring_soon` looks.
pub const EXPIRY_WARNING: Duration = Duration::from_secs(7 * 24 * 3600);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TokenFile {
    #[serde(default)]
    tokens: Vec<TokenEntry>,
    /// Signed tokens: GitHub login and agent delegation (ADR 0117).
    #[serde(default)]
    signed: Option<crate::signed::SignedFile>,
}

struct Known {
    name: String,
    role: Role,
    author: Option<String>,
    digest: [u8; 32],
    limits: TokenLimits,
    expires: Option<jiff::Timestamp>,
    review: bool,
    review_for: bool,
    checks: Vec<String>,
    kind: TokenKind,
}

impl Known {
    fn expired(&self, now: jiff::Timestamp) -> bool {
        self.expires.is_some_and(|e| now >= e)
    }
}

/// Tokens by how soon they expire, for the gauges and the startup log.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ExpiryReport {
    /// Past their `expires`, still in the file.
    pub expired: Vec<String>,
    /// Expiring within [`EXPIRY_WARNING`].
    pub soon: Vec<String>,
}

fn parse_expires(s: &str) -> Result<jiff::Timestamp, String> {
    s.parse().map_err(|_| {
        format!(
            "expires must be an RFC 3339 time with an offset, such as \
             2027-01-31T00:00:00Z, got {s:?}"
        )
    })
}

/// What a reload changed in the token table, by token name. Never holds
/// digests, so it is safe to log.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct AuthChange {
    pub added: Vec<String>,
    pub removed: Vec<String>,
    /// Same name, new digest.
    pub rotated: Vec<String>,
    pub role_changed: Vec<String>,
    pub limits_changed: Vec<String>,
    pub expiry_changed: Vec<String>,
    /// Gained or lost the right to review, or to review for others.
    pub review_changed: Vec<String>,
    /// Gained or lost check names it may post results for.
    pub checks_changed: Vec<String>,
    /// Became a person's token or an agent's (ADR 0098).
    pub kind_changed: Vec<String>,
}

impl AuthChange {
    pub fn is_empty(&self) -> bool {
        *self == AuthChange::default()
    }
}

/// The loaded token table.
pub struct Auth {
    tokens: Vec<Known>,
    signed: Option<crate::signed::Signed>,
}

/// `blake3:<hex>` of a token. Surrounding whitespace is not part of the token.
pub fn hash_token(token: &str) -> String {
    format!(
        "{DIGEST_PREFIX}{}",
        blake3::hash(token.trim().as_bytes()).to_hex()
    )
}

/// A fresh random token (hex) and its tokens-file entry. The token is shown
/// once; only the digest is meant to be stored.
pub fn generate(name: &str, role: Role) -> Result<(String, TokenEntry), String> {
    let mut raw = [0u8; TOKEN_BYTES];
    getrandom::fill(&mut raw).map_err(|e| format!("no system randomness: {e}"))?;
    let token = hex::encode(raw);
    let entry = TokenEntry {
        name: name.to_string(),
        role,
        hash: hash_token(&token),
        author: None,
        rate: None,
        burst: None,
        concurrency: None,
        max_body: None,
        expires: None,
        review: None,
        review_for: None,
        checks: None,
        kind: None,
    };
    Ok((token, entry))
}

fn parse_digest(s: &str) -> Result<[u8; 32], String> {
    let hex_part = s.strip_prefix(DIGEST_PREFIX).ok_or_else(|| {
        "hash must be `blake3:<64 hex>`; the file must hold digests, not plaintext tokens \
         (see `leep-server hash-token`)"
            .to_string()
    })?;
    let mut out = [0u8; 32];
    if hex_part.len() != 64 || hex::decode_to_slice(hex_part, &mut out).is_err() {
        return Err("hash must be `blake3:` followed by 64 hex digits".into());
    }
    Ok(out)
}

impl Auth {
    /// Parse the JSON tokens file contents.
    pub fn parse(text: &str) -> Result<Auth, String> {
        let file: TokenFile = serde_json::from_str(text).map_err(|e| format!("bad JSON: {e}"))?;
        if file.tokens.is_empty() && file.signed.is_none() {
            return Err("no tokens listed; remove the file to disable authentication".into());
        }
        let signed = file.signed.map(crate::signed::Signed::parse).transpose()?;
        let mut names = HashSet::new();
        let mut tokens = Vec::new();
        for (i, t) in file.tokens.into_iter().enumerate() {
            if t.name.trim().is_empty() {
                return Err(format!("token #{i}: empty name"));
            }
            if !names.insert(t.name.clone()) {
                return Err(format!("duplicate token name {:?}", t.name));
            }
            let digest = parse_digest(&t.hash).map_err(|e| format!("token {:?}: {e}", t.name))?;
            if let Some(a) = &t.author {
                if a.trim().is_empty() || a.contains(['\n', '\r']) {
                    return Err(format!(
                        "token {:?}: author must be one non-empty line",
                        t.name
                    ));
                }
            }
            let limits = TokenLimits {
                rate: t.rate,
                burst: t.burst,
                concurrency: t.concurrency,
                max_body: t.max_body,
            };
            limits
                .validate()
                .map_err(|e| format!("token {:?}: {e}", t.name))?;
            let expires = t
                .expires
                .as_deref()
                .map(parse_expires)
                .transpose()
                .map_err(|e| format!("token {:?}: {e}", t.name))?;
            let mut checks = t.checks.unwrap_or_default();
            for c in &checks {
                leep_core::check::check_name(c).map_err(|e| {
                    format!(
                        "token {:?}: {}",
                        t.name,
                        e.to_string().trim_start_matches("invalid input: ")
                    )
                })?;
            }
            checks.sort();
            checks.dedup();
            if !checks.is_empty() && t.role != Role::Write {
                return Err(format!(
                    "token {:?}: checks needs role write: posting a result is a write",
                    t.name
                ));
            }
            tokens.push(Known {
                name: t.name,
                role: t.role,
                author: t.author,
                digest,
                limits,
                expires,
                review: t.review.unwrap_or(true),
                review_for: t.review_for.unwrap_or(false),
                checks,
                kind: t.kind.unwrap_or_default(),
            });
        }
        Ok(Auth { tokens, signed })
    }

    pub fn from_file(path: &Path) -> Result<Auth, String> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("cannot read tokens file {}: {e}", path.display()))?;
        let mut auth =
            Auth::parse(&text).map_err(|e| format!("tokens file {}: {e}", path.display()))?;
        // The signing key sits beside the tokens file, in the same
        // owner-only directory; a relative path is relative to it.
        if let Some(s) = auth.signed.take() {
            auth.signed = Some(match s.signing_key_file.clone() {
                None => s,
                Some(f) => {
                    let p = path.parent().unwrap_or(Path::new(".")).join(f);
                    let text = std::fs::read_to_string(&p)
                        .map_err(|e| format!("cannot read signing key {}: {e}", p.display()))?;
                    crate::signed::parse_secret(&text)
                        .and_then(|k| s.with_signing_key(k))
                        .map_err(|e| format!("signing key {}: {e}", p.display()))?
                }
            });
        }
        Ok(auth)
    }

    /// Signed-token configuration, when the tokens file has a `signed`
    /// section (ADR 0117).
    pub fn signed(&self) -> Option<&crate::signed::Signed> {
        self.signed.as_ref()
    }

    /// Whether the tokens file names `name`.
    pub fn has_name(&self, name: &str) -> bool {
        self.tokens.iter().any(|k| k.name == name)
    }

    pub fn len(&self) -> usize {
        self.tokens.len()
    }

    pub fn is_empty(&self) -> bool {
        self.tokens.is_empty()
    }

    /// Names of the tokens that may write and review, in file order: the
    /// principals whose reviews count.
    pub fn reviewers(&self) -> Vec<String> {
        self.tokens
            .iter()
            .filter(|k| k.role == Role::Write && k.review)
            .map(|k| k.name.clone())
            .collect()
    }

    /// Every check name some token may post, sorted: with the checks
    /// policy's required names, the names a changeset's results are looked
    /// up by.
    pub fn check_names(&self) -> Vec<String> {
        let mut all: Vec<String> = self
            .tokens
            .iter()
            .flat_map(|k| k.checks.iter().cloned())
            .collect();
        all.sort();
        all.dedup();
        all
    }

    /// Which tokens have expired or expire within [`EXPIRY_WARNING`] of
    /// `now`, each list in file order.
    pub fn expiry_report(&self, now: jiff::Timestamp) -> ExpiryReport {
        let horizon = now + EXPIRY_WARNING;
        let mut r = ExpiryReport::default();
        for k in &self.tokens {
            match k.expires {
                Some(e) if now >= e => r.expired.push(k.name.clone()),
                Some(e) if horizon >= e => r.soon.push(k.name.clone()),
                _ => {}
            }
        }
        r
    }

    /// Each token's own limit fields, in file order; unset ones fall back to
    /// the server-wide defaults.
    pub fn token_limits(&self) -> impl Iterator<Item = (&str, Role, &TokenLimits)> {
        self.tokens
            .iter()
            .map(|k| (k.name.as_str(), k.role, &k.limits))
    }

    /// Feed the table into a config fingerprint, sorted by name. Holds the
    /// digests the file already holds, never a token.
    pub(crate) fn fingerprint_into(&self, c: &mut crate::fingerprint::Canon) {
        let mut all: Vec<&Known> = self.tokens.iter().collect();
        all.sort_by(|a, b| a.name.cmp(&b.name));
        c.section("tokens", all.len());
        for k in &all {
            c.str(&k.name)
                .str(k.role.as_str())
                .bytes(&k.digest)
                .opt_str(k.author.as_deref())
                .opt_quota(k.limits.rate)
                .opt_f64(k.limits.burst)
                .opt_quota(k.limits.concurrency)
                .opt_quota(k.limits.max_body);
        }
        // A section of its own, only when used, so files without the field
        // keep the fingerprint they had before it existed.
        let expiring: Vec<&Known> = all
            .iter()
            .copied()
            .filter(|k| k.expires.is_some())
            .collect();
        if !expiring.is_empty() {
            c.section("token-expiry", expiring.len());
            for k in expiring {
                c.str(&k.name)
                    .opt_str(k.expires.map(|e| e.to_string()).as_deref());
            }
        }
        let barred: Vec<&String> = all.iter().filter(|k| !k.review).map(|k| &k.name).collect();
        if !barred.is_empty() {
            c.set("token-no-review", barred);
        }
        let speakers: Vec<&String> = all
            .iter()
            .filter(|k| k.review_for)
            .map(|k| &k.name)
            .collect();
        if !speakers.is_empty() {
            c.set("token-review-for", speakers);
        }
        let checkers: Vec<&&Known> = all.iter().filter(|k| !k.checks.is_empty()).collect();
        if !checkers.is_empty() {
            c.section("token-checks", checkers.len());
            for k in checkers {
                c.str(&k.name).set("checks", &k.checks);
            }
        }
        let humans: Vec<&String> = all
            .iter()
            .filter(|k| k.kind == TokenKind::Human)
            .map(|k| &k.name)
            .collect();
        if !humans.is_empty() {
            c.set("token-human", humans);
        }
        if let Some(s) = &self.signed {
            s.fingerprint_into(c);
        }
    }

    /// What `newer` changes relative to `self`, each list sorted by name.
    pub fn diff(&self, newer: &Auth) -> AuthChange {
        let old: HashMap<&str, &Known> = self.tokens.iter().map(|k| (k.name.as_str(), k)).collect();
        let new: HashMap<&str, &Known> =
            newer.tokens.iter().map(|k| (k.name.as_str(), k)).collect();
        let mut c = AuthChange::default();
        for (name, k) in &new {
            let Some(o) = old.get(name) else {
                c.added.push(name.to_string());
                continue;
            };
            if o.digest != k.digest {
                c.rotated.push(name.to_string());
            }
            if o.role != k.role {
                c.role_changed.push(name.to_string());
            }
            if o.limits != k.limits {
                c.limits_changed.push(name.to_string());
            }
            if o.expires != k.expires {
                c.expiry_changed.push(name.to_string());
            }
            if o.review != k.review || o.review_for != k.review_for {
                c.review_changed.push(name.to_string());
            }
            if o.checks != k.checks {
                c.checks_changed.push(name.to_string());
            }
            if o.kind != k.kind {
                c.kind_changed.push(name.to_string());
            }
        }
        c.removed = old
            .keys()
            .filter(|n| !new.contains_key(*n))
            .map(|n| n.to_string())
            .collect();
        for list in [
            &mut c.added,
            &mut c.removed,
            &mut c.rotated,
            &mut c.role_changed,
            &mut c.limits_changed,
            &mut c.expiry_changed,
            &mut c.review_changed,
            &mut c.checks_changed,
            &mut c.kind_changed,
        ] {
            list.sort();
        }
        c
    }

    /// Match a presented token. Compares against every entry without early
    /// exit so timing does not reveal which digest matched.
    fn lookup(&self, token: &str) -> Option<&Known> {
        let presented = *blake3::hash(token.as_bytes()).as_bytes();
        let mut found = None;
        for k in &self.tokens {
            if bool::from(k.digest.ct_eq(&presented)) {
                found = Some(k);
            }
        }
        found
    }
}

/// Mutating requests need `write`. `POST /v1/blobs/missing` and `POST
/// /v1/context` (ADR 0097) are queries, so a read token may call them.
pub(crate) fn needs_write(method: &Method, path: &str) -> bool {
    match *method {
        Method::GET | Method::HEAD => false,
        Method::POST => path != "/v1/blobs/missing" && path != "/v1/context",
        _ => true,
    }
}

/// An [`ErrorResponse`] refusal; `code` is one of `error_code`, named by
/// the caller so no refusal is left to a status default.
pub(crate) fn reject(status: StatusCode, code: &str, msg: &str) -> Response {
    let body = ErrorResponse::new(msg.to_string()).with_code(code);
    let mut resp = (status, Json(body)).into_response();
    if status == StatusCode::UNAUTHORIZED {
        resp.headers_mut()
            .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
    }
    resp
}

fn bearer(req: &Request) -> Option<&str> {
    let v = req.headers().get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, rest) = v.split_once(' ')?;
    scheme
        .eq_ignore_ascii_case("bearer")
        .then(|| rest.trim())
        .filter(|t| !t.is_empty())
}

/// Axum middleware enforcing [`Auth`]; `GET /v1/health` and `GET /v1/ready` stay public. Uses the
/// config snapshot the request started with, so a token revoked mid-request
/// does not change that request's answer, and the next request sees it.
pub async fn require_token(mut req: Request, next: Next) -> Response {
    if crate::is_probe(req.method(), req.uri().path())
        || crate::is_public_auth(req.method(), req.uri().path())
    {
        return next.run(req).await;
    }
    let Some(config) = req.extensions().get::<Arc<RuntimeConfig>>().cloned() else {
        // Layered without the snapshot middleware: refuse rather than serve open.
        return reject(
            StatusCode::INTERNAL_SERVER_ERROR,
            error_code::INTERNAL,
            "server misconfigured",
        );
    };
    let Some(auth) = &config.auth else {
        return next.run(req).await;
    };
    if let Some(t) = bearer(&req).filter(|t| t.starts_with(crate::signed::PREFIX)) {
        let Some(signed) = auth.signed() else {
            return reject(
                StatusCode::UNAUTHORIZED,
                error_code::UNAUTHORIZED,
                "authentication required: this server does not accept signed tokens",
            );
        };
        let claims =
            match signed.verify(t, jiff::Timestamp::now().as_second(), &|n| auth.has_name(n)) {
                Ok(c) => c,
                Err(crate::signed::Refusal(code, msg)) => {
                    return reject(StatusCode::UNAUTHORIZED, code, &msg)
                }
            };
        if claims.role == Role::Read && needs_write(req.method(), req.uri().path()) {
            return reject(
                StatusCode::FORBIDDEN,
                error_code::FORBIDDEN,
                "token lacks write access",
            );
        }
        let span = tracing::debug_span!("auth", token = claims.sub, role = claims.role.as_str());
        req.extensions_mut()
            .insert(crate::signed::PrincipalExpiry(Some(claims.exp)));
        req.extensions_mut()
            .insert(crate::signed::principal(&claims));
        return next.run(req).instrument(span).await;
    }
    let Some(known) = bearer(&req).and_then(|t| auth.lookup(t)) else {
        return reject(
            StatusCode::UNAUTHORIZED,
            error_code::UNAUTHORIZED,
            "authentication required: missing or invalid bearer token",
        );
    };
    if known.expired(jiff::Timestamp::now()) {
        let at = known.expires.map(|e| e.to_string()).unwrap_or_default();
        tracing::debug!(token = known.name, expires = %at, "expired token refused");
        metrics::counter!("leep_token_expired_requests_total", "token" => known.name.clone())
            .increment(1);
        return reject(
            StatusCode::UNAUTHORIZED,
            error_code::TOKEN_EXPIRED,
            &format!("authentication required: token expired at {at}; ask for a new one"),
        );
    }
    let Known {
        name,
        role,
        author,
        review,
        review_for,
        checks,
        kind,
        ..
    } = known;
    let role = *role;
    if role == Role::Read && needs_write(req.method(), req.uri().path()) {
        tracing::debug!(token = name, "read token refused on a mutating request");
        return reject(
            StatusCode::FORBIDDEN,
            error_code::FORBIDDEN,
            "token lacks write access",
        );
    }
    let span = tracing::debug_span!("auth", token = name, role = role.as_str());
    req.extensions_mut().insert(crate::signed::PrincipalExpiry(
        known.expires.map(|e| e.as_second()),
    ));
    req.extensions_mut().insert(Principal {
        name: name.to_string(),
        role,
        author: author.clone(),
        review: *review,
        review_for: *review_for,
        checks: checks.clone(),
        kind: *kind,
    });
    next.run(req).instrument(span).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn digest_round_trip() {
        let (token, entry) = generate("ci", Role::Write).unwrap();
        assert_eq!(token.len(), 64);
        let text = serde_json::json!({ "tokens": [entry] }).to_string();
        let auth = Auth::parse(&text).unwrap();
        let k = auth.lookup(&token).unwrap();
        assert_eq!((k.name.as_str(), k.role), ("ci", Role::Write));
        assert!(auth.lookup("nope").is_none());
    }

    #[test]
    fn expires_is_parsed_checked_and_reported() {
        let parse = |entries: serde_json::Value| {
            Auth::parse(&serde_json::json!({ "tokens": entries }).to_string())
        };
        let now: jiff::Timestamp = "2026-10-21T12:00:00Z".parse().unwrap();
        let a = parse(serde_json::json!([
            { "name": "never", "role": "write", "hash": hash_token("1") },
            { "name": "gone", "role": "write", "hash": hash_token("2"), "expires": "2026-10-21T12:00:00Z" },
            { "name": "soon", "role": "read", "hash": hash_token("3"), "expires": "2026-10-28T13:00:00+01:00" },
            { "name": "later", "role": "write", "hash": hash_token("4"), "expires": "2026-10-28T12:00:01Z" },
        ]))
        .unwrap();
        let r = a.expiry_report(now);
        assert_eq!(r.expired, ["gone"]);
        assert_eq!(r.soon, ["soon"]);
        assert!(a.lookup("2").unwrap().expired(now));
        assert!(!a.lookup("3").unwrap().expired(now));
        assert!(!a.lookup("1").unwrap().expired(now));

        for bad in ["2027-01-31", "2027-01-31T00:00:00", "tomorrow", ""] {
            let e = parse(serde_json::json!([
                { "name": "x", "role": "write", "hash": hash_token("1"), "expires": bad },
            ]))
            .err()
            .expect(bad);
            assert!(
                e.contains("token \"x\"") && e.contains("RFC 3339"),
                "{bad:?}: {e}"
            );
        }
    }

    #[test]
    fn reviewers_are_the_write_tokens() {
        let text = serde_json::json!({ "tokens": [
            { "name": "ci", "role": "write", "hash": hash_token("a") },
            { "name": "viewer", "role": "read", "hash": hash_token("b") },
            { "name": "alice", "role": "write", "hash": hash_token("c") },
        ]})
        .to_string();
        assert_eq!(Auth::parse(&text).unwrap().reviewers(), ["ci", "alice"]);
    }

    #[test]
    fn review_for_defaults_to_false_and_changes_the_fingerprint() {
        let parse = |extra: &str| {
            Auth::parse(&format!(
                r#"{{ "tokens": [{{ "name": "m", "role": "write", "hash": "{}" {extra} }}] }}"#,
                hash_token("m")
            ))
            .unwrap()
        };
        let (plain, mirror) = (parse(""), parse(r#", "review_for": true"#));
        assert!(!plain.lookup("m").unwrap().review_for);
        assert!(mirror.lookup("m").unwrap().review_for);
        assert_eq!(plain.diff(&mirror).review_changed, ["m"]);
        let print = |a: &Auth| {
            let mut c = crate::fingerprint::Canon::new();
            a.fingerprint_into(&mut c);
            c.finish()
        };
        assert_ne!(print(&plain), print(&mirror));
    }

    #[test]
    fn tokens_with_review_false_are_not_reviewers() {
        let text = serde_json::json!({ "tokens": [
            { "name": "agent-1", "role": "write", "hash": hash_token("a"), "review": false },
            { "name": "alice", "role": "write", "hash": hash_token("b"), "review": true },
            { "name": "bob", "role": "write", "hash": hash_token("c") },
        ]})
        .to_string();
        let a = Auth::parse(&text).unwrap();
        assert_eq!(a.reviewers(), ["alice", "bob"]);
        assert!(!a.lookup("a").unwrap().review);
        assert!(a.lookup("c").unwrap().review);
        let bad =
            r#"{ "tokens": [{ "name": "x", "role": "write", "hash": "HASH", "review": "no" }] }"#
                .replace("HASH", &hash_token("a"));
        assert!(Auth::parse(&bad).is_err());
    }

    #[test]
    fn checks_are_validated_need_write_and_change_the_fingerprint() {
        let parse = |extra: &str, role: &str| {
            Auth::parse(&format!(
                r#"{{ "tokens": [{{ "name": "ci", "role": "{role}", "hash": "{}" {extra} }}] }}"#,
                hash_token("ci")
            ))
        };
        let plain = parse("", "write").unwrap();
        let ci = parse(r#", "checks": ["test", "clippy", "test"]"#, "write").unwrap();
        assert!(plain.lookup("ci").unwrap().checks.is_empty());
        assert_eq!(ci.lookup("ci").unwrap().checks, ["clippy", "test"]);
        assert_eq!(ci.check_names(), ["clippy", "test"]);
        assert_eq!(plain.diff(&ci).checks_changed, ["ci"]);
        let print = |a: &Auth| {
            let mut c = crate::fingerprint::Canon::new();
            a.fingerprint_into(&mut c);
            c.finish()
        };
        assert_ne!(print(&plain), print(&ci));
        let e = parse(r#", "checks": ["Bad name"]"#, "write").err().unwrap();
        assert!(e.contains("bad check name"), "{e}");
        let e = parse(r#", "checks": ["test"]"#, "read").err().unwrap();
        assert!(e.contains("needs role write"), "{e}");
    }

    /// `kind` (ADR 0098): absent is `agent`; `human` marks a person; any
    /// other value refuses the file; a change shows in the diff and the
    /// fingerprint, and a file without it keeps the fingerprint it had.
    #[test]
    fn kind_defaults_to_agent_and_changes_the_fingerprint() {
        let parse = |extra: &str| {
            Auth::parse(&format!(
                r#"{{ "tokens": [{{ "name": "h", "role": "write", "hash": "{}" {extra} }}] }}"#,
                hash_token("h")
            ))
        };
        let plain = parse("").unwrap();
        let agent = parse(r#", "kind": "agent""#).unwrap();
        let human = parse(r#", "kind": "human""#).unwrap();
        assert_eq!(plain.lookup("h").unwrap().kind, TokenKind::Agent);
        assert_eq!(agent.lookup("h").unwrap().kind, TokenKind::Agent);
        assert_eq!(human.lookup("h").unwrap().kind, TokenKind::Human);
        assert!(parse(r#", "kind": "robot""#).is_err());
        assert!(parse(r#", "kind": "Human""#).is_err());
        assert_eq!(plain.diff(&human).kind_changed, ["h"]);
        assert!(plain.diff(&agent).is_empty());
        let print = |a: &Auth| {
            let mut c = crate::fingerprint::Canon::new();
            a.fingerprint_into(&mut c);
            c.finish()
        };
        assert_ne!(print(&plain), print(&human));
        assert_eq!(print(&plain), print(&agent));
        assert_eq!(
            TokenKind::Human.note_trust(),
            leep_core::coord::NoteTrust::Human
        );
        // The entry `gen-token` writes says nothing of the kind unless asked.
        let (_, e) = generate("x", Role::Write).unwrap();
        assert!(!serde_json::to_string(&e).unwrap().contains("kind"));
    }

    #[test]
    fn write_classification() {
        assert!(!needs_write(&Method::GET, "/v1/refs"));
        assert!(!needs_write(&Method::GET, "/v1/search/main"));
        assert!(!needs_write(&Method::POST, "/v1/blobs/missing"));
        assert!(!needs_write(&Method::POST, "/v1/context"));
        assert!(needs_write(&Method::POST, "/v1/land"));
        assert!(needs_write(&Method::POST, "/v1/changesets/abc/signatures"));
        assert!(needs_write(&Method::POST, "/v1/changesets/abc/reviews"));
        assert!(!needs_write(&Method::GET, "/v1/changesets/abc/reviews"));
        assert!(!needs_write(
            &Method::GET,
            "/v1/changesets/abc/review-status"
        ));
        assert!(!needs_write(&Method::GET, "/v1/changesets/abc/signatures"));
        assert!(needs_write(&Method::PUT, "/v1/blobs/x"));
        assert!(needs_write(&Method::DELETE, "/v1/refs/main"));
    }

    #[test]
    fn diff_names_what_changed_and_nothing_else() {
        let parse = |entries: serde_json::Value| {
            Auth::parse(&serde_json::json!({ "tokens": entries }).to_string()).unwrap()
        };
        let old = parse(serde_json::json!([
            { "name": "same", "role": "write", "hash": hash_token("1") },
            { "name": "rotated", "role": "write", "hash": hash_token("2") },
            { "name": "promoted", "role": "read", "hash": hash_token("3") },
            { "name": "throttled", "role": "write", "hash": hash_token("4") },
            { "name": "gone", "role": "write", "hash": hash_token("5") },
            { "name": "same2", "role": "write", "hash": hash_token("7") },
            { "name": "agent", "role": "write", "hash": hash_token("8") },
        ]));
        let new = parse(serde_json::json!([
            { "name": "same", "role": "write", "hash": hash_token("1") },
            { "name": "rotated", "role": "write", "hash": hash_token("2b") },
            { "name": "promoted", "role": "write", "hash": hash_token("3") },
            { "name": "throttled", "role": "write", "hash": hash_token("4"), "rate": 2 },
            { "name": "fresh", "role": "read", "hash": hash_token("6") },
            { "name": "same2", "role": "write", "hash": hash_token("7"), "expires": "2030-01-01T00:00:00Z" },
            { "name": "agent", "role": "write", "hash": hash_token("8"), "review": false },
        ]));
        assert!(old.diff(&old).is_empty());
        let c = old.diff(&new);
        assert_eq!(c.added, ["fresh"]);
        assert_eq!(c.removed, ["gone"]);
        assert_eq!(c.rotated, ["rotated"]);
        assert_eq!(c.role_changed, ["promoted"]);
        assert_eq!(c.limits_changed, ["throttled"]);
        assert_eq!(c.expiry_changed, ["same2"]);
        assert_eq!(c.review_changed, ["agent"]);
    }
}
