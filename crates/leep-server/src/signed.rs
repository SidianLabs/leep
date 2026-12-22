//! Signed tokens (ADR 0117): log in with GitHub once, use every server.
//!
//! A signed token is `leep1.<claims>.<signature>`: base64url JSON claims and
//! an Ed25519 signature over `leep1.<claims>`. Every server that has the
//! public key checks it alone, without a shared database, so one login
//! covers every repository an operator runs. Configuration lives in the
//! tokens file's `signed` section and reloads with it on SIGHUP:
//!
//! ```json
//! "signed": {
//!   "keys": { "k1": "<hex public key>" },
//!   "key_id": "k1",
//!   "signing_key_file": "signing.key",
//!   "revoked": ["alice/worker-3", "jti:3f2a…"],
//!   "human_ttl_days": 30,
//!   "github": { "client_id": "Ov23…", "repo": "SidianLabs/leep", "role": "write" }
//! }
//! ```
//!
//! `signing_key_file` (relative to the tokens file) holds the private key
//! as `leep-ed25519-secret:<64 hex>`; a server without it verifies but does
//! not issue. Revoking a name revokes everything delegated under it.
//!
//! Agent identities are signed tokens too (ADR 0119): the claims carry the
//! grants of ADR 0112 (ref patterns, path scopes, checks, `spawn`,
//! `review_for`), so a child spawned once is the same identity, with the
//! same limits, on every server, and no server stores it.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::Extension;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use leep_core::agent::{Grants, SpawnAsk};
use leep_core::api::{
    error_code, AgentTokenRequest, AuthConfigResponse, GithubLoginConfig, GithubLoginRequest,
    IssuedToken,
};
use serde::{Deserialize, Serialize};

use crate::auth::{reject, Principal, Role, TokenKind};
use crate::limits::{LoginGate, LoginLimits};
use crate::reload::RuntimeConfig;

pub const PREFIX: &str = "leep1.";
const SECRET_PREFIX: &str = "leep-ed25519-secret:";
/// Longest an agent token may live, whatever its parent's expiry.
pub const MAX_AGENT_TTL: Duration = Duration::from_secs(30 * 24 * 3600);
/// What `POST /v1/auth/agent` gives a child that names no lifetime.
const DEFAULT_AGENT_TTL: Duration = Duration::from_secs(24 * 3600);

/// The `signed` section of the tokens file, as written.
#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct SignedFile {
    #[serde(default)]
    pub keys: BTreeMap<String, String>,
    #[serde(default)]
    pub key_id: Option<String>,
    #[serde(default)]
    pub signing_key_file: Option<String>,
    #[serde(default)]
    pub revoked: Vec<String>,
    #[serde(default)]
    pub human_ttl_days: Option<u64>,
    #[serde(default)]
    pub github: Option<GithubFile>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GithubFile {
    pub client_id: String,
    /// Who may log in: members of this organization, …
    #[serde(default)]
    pub org: Option<String>,
    /// … people with write access to this repository (`owner/name`), …
    #[serde(default)]
    pub repo: Option<String>,
    /// … or these logins. At least one of the three.
    #[serde(default)]
    pub users: Vec<String>,
    #[serde(default)]
    pub role: Option<Role>,
    /// For tests; default `https://api.github.com`.
    #[serde(default)]
    pub api_url: Option<String>,
    /// Limits on logins; unset ones are [`LoginLimits::default`]'s.
    #[serde(default)]
    pub logins_per_minute: Option<u32>,
    #[serde(default)]
    pub logins_at_once: Option<u32>,
    #[serde(default)]
    pub client_address_header: Option<String>,
    #[serde(default)]
    pub logins_per_minute_per_address: Option<u32>,
}

impl GithubFile {
    fn login_limits(&self) -> Result<LoginLimits, String> {
        let d = LoginLimits::default();
        let address_header = self
            .client_address_header
            .as_deref()
            .map(|h| {
                h.parse()
                    .map_err(|_| format!("signed.github.client_address_header: bad name {h:?}"))
            })
            .transpose()?;
        if self.logins_per_minute_per_address.is_some() && address_header.is_none() {
            return Err(
                "signed.github.logins_per_minute_per_address needs client_address_header".into(),
            );
        }
        let at_least_one = |what: &str, set: Option<u32>, default: u32| match set {
            Some(0) => Err(format!("signed.github.{what} must be at least 1")),
            n => Ok(n.unwrap_or(default)),
        };
        Ok(LoginLimits {
            per_minute: at_least_one("logins_per_minute", self.logins_per_minute, d.per_minute)?,
            at_once: at_least_one("logins_at_once", self.logins_at_once, d.at_once)?,
            address_header,
            per_minute_per_address: at_least_one(
                "logins_per_minute_per_address",
                self.logins_per_minute_per_address,
                d.per_minute_per_address,
            )?,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Github {
    pub client_id: String,
    pub org: Option<String>,
    pub repo: Option<String>,
    /// Lowercased.
    pub users: Vec<String>,
    pub role: Role,
    pub api_url: String,
    pub login_limits: LoginLimits,
}

/// Parsed and checked signed-token configuration.
pub struct Signed {
    keys: BTreeMap<String, VerifyingKey>,
    key_id: Option<String>,
    signing: Option<SigningKey>,
    pub(crate) signing_key_file: Option<String>,
    revoked: Vec<String>,
    human_ttl: Duration,
    pub github: Option<Github>,
}

/// What a signed token says. Only the server's signature makes it true.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Claims {
    pub kid: String,
    pub sub: String,
    pub role: Role,
    pub kind: TokenKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    /// Unix seconds.
    pub iat: i64,
    pub exp: i64,
    pub jti: String,
    /// The `jti`s of the signed tokens this one descends from, root first,
    /// so that revoking one by id reaches it. Empty for a token with none
    /// above it, and absent on children issued before this claim.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ancestors: Vec<String>,
    #[serde(default)]
    pub review: bool,
    /// The GitHub login a human token was issued for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gh: Option<String>,
    /// The grants beyond `role` and `review` (ADR 0119). Absent on tokens
    /// issued before them, which may spawn and are otherwise unrestricted,
    /// as ADR 0117 issued them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grants: Option<ClaimGrants>,
    /// Whether the lineage's root is a tokens-file entry: a child of a file
    /// token. Such a token works only while that entry exists, has not
    /// expired and may spawn, and never does more than the entry may now.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fr: bool,
}

/// The grants a signed token carries beside `role` and `review`. Empty
/// `refs` or `paths` mean unrestricted.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaimGrants {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub refs: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub checks: Vec<String>,
    #[serde(default)]
    pub spawn: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub review_for: bool,
}

impl Claims {
    /// Every grant the token's claims state, before its root narrows them.
    pub fn grants(&self) -> Grants {
        let g = self.grants.clone().unwrap_or(ClaimGrants {
            spawn: true,
            ..Default::default()
        });
        Grants {
            role: self.role.as_str().to_string(),
            refs: g.refs,
            paths: g.paths,
            checks: g.checks,
            review: self.review,
            spawn: g.spawn,
            review_for: g.review_for,
        }
    }
}

/// A tokens-file entry at the root of a signed lineage, as the file says now.
pub struct FileRoot {
    pub grants: Grants,
    pub expired: bool,
}

/// Why a signed token was refused: an error code and a message.
#[derive(Debug, PartialEq, Eq)]
pub struct Refusal(pub &'static str, pub String);

fn decode_key(hex_str: &str) -> Result<VerifyingKey, String> {
    let bytes: [u8; 32] = hex::decode(hex_str.trim())
        .map_err(|e| format!("bad public key: {e}"))?
        .try_into()
        .map_err(|_| "a public key is 32 bytes (64 hex digits)".to_string())?;
    VerifyingKey::from_bytes(&bytes).map_err(|e| format!("bad public key: {e}"))
}

/// Parse `leep-ed25519-secret:<64 hex>` (the format `leep keygen` writes).
pub fn parse_secret(text: &str) -> Result<SigningKey, String> {
    let hex_seed = text
        .trim()
        .strip_prefix(SECRET_PREFIX)
        .ok_or_else(|| format!("a signing key file starts with {SECRET_PREFIX}"))?;
    let seed: [u8; 32] = hex::decode(hex_seed)
        .map_err(|e| format!("bad signing key: {e}"))?
        .try_into()
        .map_err(|_| "a signing key is 32 bytes (64 hex digits)".to_string())?;
    Ok(SigningKey::from_bytes(&seed))
}

/// A fresh key pair: the secret file's text and the public key's hex.
pub fn generate_key() -> Result<(String, String), String> {
    let mut seed = [0u8; 32];
    getrandom::fill(&mut seed).map_err(|e| format!("no system randomness: {e}"))?;
    let k = SigningKey::from_bytes(&seed);
    Ok((
        format!("{SECRET_PREFIX}{}", hex::encode(seed)),
        hex::encode(k.verifying_key().as_bytes()),
    ))
}

fn valid_segment(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty()
        && b.len() <= 48
        && (b[0].is_ascii_lowercase() || b[0].is_ascii_digit())
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
}

impl Signed {
    pub fn parse(f: SignedFile) -> Result<Signed, String> {
        let mut keys = BTreeMap::new();
        for (id, hex_str) in &f.keys {
            if id.is_empty() || id.contains('.') {
                return Err(format!("signed.keys: bad key id {id:?}"));
            }
            keys.insert(
                id.clone(),
                decode_key(hex_str).map_err(|e| format!("signed.keys.{id}: {e}"))?,
            );
        }
        if keys.is_empty() {
            return Err("signed.keys: list at least one public key".into());
        }
        if let Some(id) = &f.key_id {
            if !keys.contains_key(id) {
                return Err(format!("signed.key_id {id:?} is not in signed.keys"));
            }
        }
        if f.signing_key_file.is_some() && f.key_id.is_none() {
            return Err("signed.signing_key_file needs signed.key_id".into());
        }
        let github = f
            .github
            .map(|g| {
                let login_limits = g.login_limits()?;
                let nonempty = |o: Option<String>| o.filter(|v| !v.trim().is_empty());
                let (org, repo) = (nonempty(g.org), nonempty(g.repo));
                if g.client_id.trim().is_empty() {
                    return Err("signed.github needs client_id".to_string());
                }
                if org.is_none() && repo.is_none() && g.users.is_empty() {
                    return Err(
                        "signed.github needs org, repo or users: who may log in".to_string()
                    );
                }
                if repo.as_ref().is_some_and(|r| r.split('/').count() != 2) {
                    return Err("signed.github.repo is owner/name".to_string());
                }
                let mut users: Vec<String> = g
                    .users
                    .iter()
                    .map(|u| u.trim().to_ascii_lowercase())
                    .collect();
                users.sort();
                users.dedup();
                Ok(Github {
                    client_id: g.client_id.trim().to_string(),
                    org,
                    repo,
                    users,
                    role: g.role.unwrap_or(Role::Write),
                    api_url: g
                        .api_url
                        .unwrap_or_else(|| "https://api.github.com".into())
                        .trim_end_matches('/')
                        .to_string(),
                    login_limits,
                })
            })
            .transpose()?;
        let days = f.human_ttl_days.unwrap_or(30);
        if days == 0 || days > 365 {
            return Err("signed.human_ttl_days must be 1 to 365".into());
        }
        Ok(Signed {
            keys,
            key_id: f.key_id,
            signing: None,
            signing_key_file: f.signing_key_file,
            revoked: f.revoked,
            human_ttl: Duration::from_secs(days * 24 * 3600),
            github,
        })
    }

    /// Attach the private key; it must match `key_id`'s public key.
    pub fn with_signing_key(mut self, key: SigningKey) -> Result<Signed, String> {
        let id = self
            .key_id
            .as_ref()
            .ok_or("a signing key needs signed.key_id")?;
        if self.keys.get(id) != Some(&key.verifying_key()) {
            return Err(format!(
                "the signing key does not match public key {id:?} in signed.keys"
            ));
        }
        self.signing = Some(key);
        Ok(self)
    }

    /// The revoked names and `jti:<id>`s, as the tokens file lists them.
    pub fn revoked_list(&self) -> &[String] {
        &self.revoked
    }

    pub fn can_issue(&self) -> bool {
        self.signing.is_some()
    }

    pub fn human_ttl(&self) -> Duration {
        self.human_ttl
    }

    pub(crate) fn fingerprint_into(&self, c: &mut crate::fingerprint::Canon) {
        c.section("signed", self.keys.len());
        for (id, k) in &self.keys {
            c.str(id).bytes(k.as_bytes());
        }
        c.opt_str(self.key_id.as_deref());
        let mut revoked = self.revoked.clone();
        revoked.sort();
        c.set("signed-revoked", &revoked);
        c.str(&self.human_ttl.as_secs().to_string());
        if let Some(g) = &self.github {
            c.str(&g.client_id)
                .opt_str(g.org.as_deref())
                .opt_str(g.repo.as_deref())
                .set("signed-github-users", &g.users)
                .str(g.role.as_str())
                .str(&g.api_url);
            // Only when set, so configs without them keep their fingerprint.
            if g.login_limits != LoginLimits::default() {
                g.login_limits.fingerprint_into(c);
            }
        }
    }

    /// Sign `claims` with the configured key.
    pub fn issue(&self, claims: &Claims) -> Result<String, String> {
        let key = self
            .signing
            .as_ref()
            .ok_or("this server does not issue tokens")?;
        let payload =
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(claims).map_err(|e| e.to_string())?);
        let signed_part = format!("{PREFIX}{payload}");
        let sig = key.sign(signed_part.as_bytes());
        Ok(format!(
            "{signed_part}.{}",
            URL_SAFE_NO_PAD.encode(sig.to_bytes())
        ))
    }

    fn revoked(&self, c: &Claims) -> bool {
        self.revoked.iter().any(|r| {
            r.strip_prefix("jti:").map_or_else(
                || {
                    c.sub == *r
                        || c.sub
                            .strip_prefix(r.as_str())
                            .is_some_and(|rest| rest.starts_with('/'))
                },
                |j| j == c.jti || c.ancestors.iter().any(|a| a == j),
            )
        })
    }

    /// Check a presented signed token's signature, expiry and the revoked
    /// list at `now` (unix seconds). Whether its root may be a tokens-file
    /// name is [`principal`]'s to decide.
    pub fn verify(&self, token: &str, now: i64) -> Result<Claims, Refusal> {
        let bad = || {
            Refusal(
                error_code::UNAUTHORIZED,
                "authentication required: missing or invalid bearer token".into(),
            )
        };
        let rest = token.strip_prefix(PREFIX).ok_or_else(bad)?;
        let (payload, sig) = rest.split_once('.').ok_or_else(bad)?;
        let claims_bytes = URL_SAFE_NO_PAD.decode(payload).map_err(|_| bad())?;
        let claims: Claims = serde_json::from_slice(&claims_bytes).map_err(|_| bad())?;
        let key = self.keys.get(&claims.kid).ok_or_else(bad)?;
        let sig_bytes: [u8; 64] = URL_SAFE_NO_PAD
            .decode(sig)
            .map_err(|_| bad())?
            .try_into()
            .map_err(|_| bad())?;
        key.verify(
            format!("{PREFIX}{payload}").as_bytes(),
            &Signature::from_bytes(&sig_bytes),
        )
        .map_err(|_| bad())?;
        if now >= claims.exp {
            let at = jiff::Timestamp::from_second(claims.exp)
                .map(|t| t.to_string())
                .unwrap_or_default();
            return Err(Refusal(
                error_code::TOKEN_EXPIRED,
                format!(
                    "authentication required: token expired at {at}; {}",
                    renew_hint(&claims.sub)
                ),
            ));
        }
        if self.revoked(&claims) {
            return Err(Refusal(
                error_code::TOKEN_REVOKED,
                format!(
                    "authentication required: this token was revoked; {}",
                    renew_hint(&claims.sub)
                ),
            ));
        }
        Ok(claims)
    }

    fn new_claims(
        &self,
        sub: String,
        role: Role,
        kind: TokenKind,
        now: i64,
        ttl: Duration,
    ) -> Claims {
        let mut jti = [0u8; 16];
        let _ = getrandom::fill(&mut jti);
        Claims {
            kid: self.key_id.clone().unwrap_or_default(),
            sub,
            role,
            kind,
            author: None,
            iat: now,
            exp: now + ttl.as_secs() as i64,
            jti: hex::encode(jti),
            ancestors: Vec::new(),
            review: false,
            gh: None,
            grants: None,
            fr: false,
        }
    }

    /// The child `<parent>/<name>` of a principal, its grants narrowed
    /// from the parent's by `ask` (ADR 0112's rules, [`leep_core::agent::narrow`]).
    /// `file_rooted` says the parent's lineage starts at a tokens-file
    /// entry. The caller checks the parent's `spawn` grant first.
    pub fn delegate(
        &self,
        parent: &Principal,
        name: &str,
        ask: &SpawnAsk,
        now: i64,
        file_rooted: bool,
    ) -> leep_core::Result<Claims> {
        leep_core::agent::check_segment(name)?;
        if parent.lineage.len() > leep_core::agent::MAX_DEPTH {
            return Err(leep_core::Error::Invalid(format!(
                "{:?} is {} levels below its root; identities nest at most {} deep",
                parent.name,
                parent.lineage.len() - 1,
                leep_core::agent::MAX_DEPTH
            )));
        }
        let (g, exp) = leep_core::agent::narrow(&parent.grants, parent.expires, ask, now)?;
        let role = if g.is_write() {
            Role::Write
        } else {
            Role::Read
        };
        let mut claims = self.new_claims(
            format!("{}/{name}", parent.name),
            role,
            TokenKind::Agent,
            now,
            Duration::ZERO,
        );
        claims.exp = exp;
        claims.author = parent.author.clone();
        claims.review = g.review;
        claims.fr = file_rooted;
        claims.ancestors = parent
            .ancestors
            .iter()
            .chain(&parent.jti)
            .cloned()
            .collect();
        claims.grants = Some(ClaimGrants {
            refs: g.refs,
            paths: g.paths,
            checks: g.checks,
            spawn: g.spawn,
            review_for: g.review_for,
        });
        Ok(claims)
    }
}

/// How the holder of `sub`'s token gets a new one. A spawned identity
/// (`parent/name`, ADR 0112) cannot log itself in: `leep auth login` would
/// sign in as a person, not as it, so it asks its spawner.
pub fn renew_hint(sub: &str) -> String {
    match sub.rsplit_once('/') {
        Some((parent, name)) => format!(
            "{sub} is a spawned identity: ask {parent}, which spawned it, for a new \
             token (`leep agent spawn {name}`)"
        ),
        None => "run `leep auth login`".into(),
    }
}

/// The principal a verified signed token stands for. `root` is the
/// tokens-file entry its first name segment names, if any: a token that is
/// not a file token's child may not take such a name, and one that is
/// works only while the entry may spawn, never doing more than it may now.
pub fn principal(c: &Claims, root: Option<&FileRoot>) -> Result<Principal, Refusal> {
    let root_name = c.sub.split('/').next().unwrap_or_default();
    let revoked = |why: String| {
        let next = if c.sub.contains('/') {
            renew_hint(&c.sub)
        } else {
            "ask for a new token".into()
        };
        Refusal(
            error_code::TOKEN_REVOKED,
            format!("authentication required: {why}; {next}"),
        )
    };
    let mut grants = c.grants();
    match (root, c.fr) {
        (Some(_), false) => {
            return Err(revoked(format!(
                "{root_name:?} is a tokens-file name, which a signed token may not take"
            )))
        }
        (None, true) => {
            return Err(revoked(format!(
                "{:?} descends from {root_name:?}, which is no longer a token",
                c.sub
            )))
        }
        (Some(r), true) => {
            if r.expired {
                return Err(revoked(format!(
                    "{:?} descends from {root_name:?}, whose token expired",
                    c.sub
                )));
            }
            if !r.grants.spawn {
                return Err(revoked(format!(
                    "{:?} descends from {root_name:?}, which may no longer spawn",
                    c.sub
                )));
            }
            grants = grants.intersect(&r.grants);
        }
        (None, false) => {}
    }
    let role = if grants.is_write() {
        Role::Write
    } else {
        Role::Read
    };
    Ok(Principal {
        name: c.sub.clone(),
        role,
        author: c.author.clone(),
        review: grants.review,
        review_for: grants.review_for,
        checks: grants.checks.clone(),
        kind: c.kind,
        lineage: leep_core::agent::lineage(&c.sub),
        expires: Some(c.exp),
        jti: Some(c.jti.clone()),
        ancestors: c.ancestors.clone(),
        grants,
    })
}

fn issued(s: &Signed, c: &Claims) -> Response {
    match s.issue(c) {
        Ok(t) => issued_token(c, t),
        Err(e) => reject(
            StatusCode::SERVICE_UNAVAILABLE,
            error_code::LOGIN_UNAVAILABLE,
            &e,
        ),
    }
}

fn now_secs() -> i64 {
    jiff::Timestamp::now().as_second()
}

/// `GET /v1/auth/config`, public.
pub async fn auth_config(cfg: Option<Extension<Arc<RuntimeConfig>>>) -> Json<AuthConfigResponse> {
    let signed = cfg
        .as_ref()
        .and_then(|Extension(c)| c.auth.as_ref())
        .and_then(|a| a.signed());
    Json(AuthConfigResponse {
        signed: signed.is_some_and(|s| s.can_issue()),
        github: signed
            .filter(|s| s.can_issue())
            .and_then(|s| s.github.as_ref())
            .map(|g| GithubLoginConfig {
                client_id: g.client_id.clone(),
                org: g.org.clone(),
                repo: g.repo.clone(),
            }),
    })
}

#[derive(Deserialize)]
struct GhUser {
    login: String,
    #[serde(default)]
    id: u64,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    email: Option<String>,
}

#[derive(Deserialize)]
struct GhMembership {
    state: String,
}

#[derive(Deserialize)]
struct GhRepo {
    #[serde(default)]
    permissions: Option<GhPermissions>,
}

#[derive(Deserialize)]
struct GhPermissions {
    #[serde(default)]
    admin: bool,
    #[serde(default)]
    push: bool,
}

/// GitHub's answer to a request made with an OAuth app's token names the app
/// in this header.
const GITHUB_APP_HEADER: &str = "x-oauth-client-id";

struct GhAnswer {
    status: StatusCode,
    /// The client id of the app the token was issued to, if GitHub said.
    app: Option<String>,
    body: String,
}

async fn gh_get(api: &str, path: &str, token: &str) -> Result<GhAnswer, String> {
    let resp = reqwest::Client::new()
        .get(format!("{api}{path}"))
        .bearer_auth(token)
        .header("accept", "application/vnd.github+json")
        .header("user-agent", "leep-server")
        .timeout(Duration::from_secs(15))
        .send()
        .await
        .map_err(|e| format!("cannot reach GitHub: {e}"))?;
    let status = StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let app = resp
        .headers()
        .get(GITHUB_APP_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    Ok(GhAnswer {
        status,
        app,
        body: resp.text().await.unwrap_or_default(),
    })
}

/// `POST /v1/auth/github`, public: a GitHub user token for a Leep token.
pub(crate) async fn auth_github(
    cfg: Option<Extension<Arc<RuntimeConfig>>>,
    Extension(gate): Extension<Arc<LoginGate>>,
    headers: HeaderMap,
    Json(req): Json<GithubLoginRequest>,
) -> Response {
    let unavailable = || {
        reject(
            StatusCode::NOT_FOUND,
            error_code::LOGIN_UNAVAILABLE,
            "GitHub login is not configured on this server",
        )
    };
    let Some(Extension(cfg)) = cfg else {
        return unavailable();
    };
    let Some(auth) = cfg.auth.as_ref() else {
        return unavailable();
    };
    let Some(signed) = auth.signed().filter(|s| s.can_issue()) else {
        return unavailable();
    };
    let Some(gh) = signed.github.as_ref() else {
        return unavailable();
    };
    let _held = match gate.enter(&gh.login_limits, &headers) {
        Ok(permit) => permit,
        Err(refused) => return *refused,
    };
    let denied = |m: String| reject(StatusCode::UNAUTHORIZED, error_code::UNAUTHORIZED, &m);
    let user: GhUser = match gh_get(&gh.api_url, "/user", &req.access_token).await {
        Ok(a) if a.status != StatusCode::OK => {
            return denied(format!("GitHub refused the token ({})", a.status))
        }
        Ok(a) if a.app.as_deref() != Some(gh.client_id.as_str()) => {
            return denied(
                "a login needs a GitHub token issued to this server's own GitHub app; \
                 run `leep auth login`"
                    .into(),
            )
        }
        Ok(a) => match serde_json::from_str(&a.body) {
            Ok(u) => u,
            Err(e) => return denied(format!("unexpected answer from GitHub: {e}")),
        },
        Err(e) => return reject(StatusCode::BAD_GATEWAY, error_code::INTERNAL, &e),
    };
    let login = user.login.to_ascii_lowercase();
    let mut allowed = gh.users.contains(&login);
    if !allowed {
        if let Some(org) = &gh.org {
            let path = format!("/user/memberships/orgs/{org}");
            allowed = match gh_get(&gh.api_url, &path, &req.access_token).await {
                Ok(a) if a.status == StatusCode::OK => {
                    serde_json::from_str::<GhMembership>(&a.body)
                        .map(|m| m.state == "active")
                        .unwrap_or(false)
                }
                Ok(_) => false,
                Err(e) => return reject(StatusCode::BAD_GATEWAY, error_code::INTERNAL, &e),
            };
        }
    }
    if !allowed {
        if let Some(repo) = &gh.repo {
            // The repository as this user sees it: `permissions` says what
            // they may do there.
            allowed = match gh_get(&gh.api_url, &format!("/repos/{repo}"), &req.access_token).await
            {
                Ok(a) if a.status == StatusCode::OK => serde_json::from_str::<GhRepo>(&a.body)
                    .map(|r| r.permissions.is_some_and(|p| p.push || p.admin))
                    .unwrap_or(false),
                Ok(_) => false,
                Err(e) => return reject(StatusCode::BAD_GATEWAY, error_code::INTERNAL, &e),
            };
        }
    }
    if !allowed {
        let mut who = Vec::new();
        if let Some(o) = &gh.org {
            who.push(format!("a member of the organization {o}"));
        }
        if let Some(r) = &gh.repo {
            who.push(format!("a collaborator with write access to {r}"));
        }
        if !gh.users.is_empty() {
            who.push("on the operator's list".to_string());
        }
        return reject(
            StatusCode::FORBIDDEN,
            error_code::FORBIDDEN,
            &format!(
                "GitHub user {} may not log in here: not {}",
                user.login,
                who.join(", nor ")
            ),
        );
    }
    let name = user.login.to_ascii_lowercase();
    if !valid_segment(&name) || auth.has_name(&name) {
        return reject(
            StatusCode::CONFLICT,
            error_code::INVALID,
            &format!("{name} is taken by a token in the tokens file; ask the operator"),
        );
    }
    let now = now_secs();
    let mut claims = signed.new_claims(name, gh.role, TokenKind::Human, now, signed.human_ttl());
    claims.review = gh.role == Role::Write;
    claims.gh = Some(user.login.clone());
    // A person may hand narrower identities to the agents they run.
    claims.grants = Some(ClaimGrants {
        spawn: gh.role == Role::Write,
        ..Default::default()
    });
    let email = user
        .email
        .unwrap_or_else(|| format!("{}+{}@users.noreply.github.com", user.id, user.login));
    claims.author = Some(format!("{} <{email}>", user.name.unwrap_or(user.login)));
    tracing::info!(name = claims.sub, "github login");
    metrics::counter!("leep_signed_tokens_issued_total", "via" => "github").increment(1);
    issued(signed, &claims)
}

/// Why a delegation was refused, before or by the narrowing.
pub(crate) enum DelegateRefusal {
    /// No authenticated caller, no signing key, or no `spawn` grant.
    Response(Box<Response>),
    /// The narrowing's own error ([`leep_core::agent::narrow`]).
    Error(leep_core::Error),
}

/// Issue `parent` a child `<parent>/<name>` asked for with `ask` (ADR
/// 0119): the one path both `POST /v1/auth/agent` and `POST /v1/agents`
/// take. `github` is a GitHub login the child stands for (ADR 0114),
/// carried and granting nothing. Answers the claims and the signed token.
pub(crate) fn delegate_for(
    cfg: &RuntimeConfig,
    parent: Option<&Principal>,
    name: &str,
    ask: &SpawnAsk,
    github: Option<String>,
) -> Result<(Claims, String), DelegateRefusal> {
    let refuse =
        |status, code, msg: &str| DelegateRefusal::Response(Box::new(reject(status, code, msg)));
    let Some(auth) = cfg.auth.as_ref() else {
        return Err(refuse(
            StatusCode::UNPROCESSABLE_ENTITY,
            error_code::INVALID,
            "delegated identities need authentication: this server runs without a tokens file",
        ));
    };
    let Some(parent) = parent else {
        return Err(refuse(
            StatusCode::UNAUTHORIZED,
            error_code::UNAUTHORIZED,
            "authentication required to delegate",
        ));
    };
    let Some(signed) = auth.signed().filter(|s| s.can_issue()) else {
        return Err(refuse(
            StatusCode::NOT_FOUND,
            error_code::LOGIN_UNAVAILABLE,
            "this server does not issue signed tokens: its tokens file has no signed section \
             with a signing key (ADR 0117)",
        ));
    };
    if !parent.grants.spawn {
        return Err(refuse(
            StatusCode::FORBIDDEN,
            error_code::FORBIDDEN,
            &format!(
                "{:?} may not spawn identities: its token has no \"spawn\" grant (a tokens-file \
                 entry with \"spawn\": true, a GitHub login with write, or a parent that \
                 granted spawn)",
                parent.name
            ),
        ));
    }
    let root = parent.lineage.first().unwrap_or(&parent.name);
    let mut claims = signed
        .delegate(parent, name, ask, now_secs(), auth.has_name(root))
        .map_err(DelegateRefusal::Error)?;
    claims.gh = github;
    let token = signed.issue(&claims).map_err(|e| {
        DelegateRefusal::Response(Box::new(reject(
            StatusCode::SERVICE_UNAVAILABLE,
            error_code::LOGIN_UNAVAILABLE,
            &e,
        )))
    })?;
    tracing::info!(
        parent = parent.name,
        name = claims.sub,
        "agent token delegated"
    );
    metrics::counter!("leep_signed_tokens_issued_total", "via" => "delegate").increment(1);
    Ok((claims, token))
}

/// `POST /v1/auth/agent`: delegate a child token to an agent. Absent
/// `spawn` inherits the caller's, and the lifetime (a day by default) stops
/// at the caller's expiry, as ADR 0117 issued them.
pub async fn auth_agent(
    axum::extract::State(repo): axum::extract::State<Arc<leep_derive::Repo>>,
    cfg: Option<Extension<Arc<RuntimeConfig>>>,
    who: Option<Extension<Principal>>,
    Json(req): Json<AgentTokenRequest>,
) -> Response {
    let Some(Extension(cfg)) = cfg else {
        return reject(
            StatusCode::NOT_FOUND,
            error_code::LOGIN_UNAVAILABLE,
            "this server does not issue signed tokens",
        );
    };
    let parent = who.map(|Extension(p)| p);
    let want = req
        .ttl_secs
        .map(Duration::from_secs)
        .unwrap_or(DEFAULT_AGENT_TTL);
    if want.is_zero() || want > MAX_AGENT_TTL {
        return reject(
            StatusCode::UNPROCESSABLE_ENTITY,
            error_code::INVALID,
            "ttl_secs must be 1 to 2592000 (30 days)",
        );
    }
    let now = now_secs();
    let mut ttl = want.as_secs() as i64;
    if let Some(pe) = parent.as_ref().and_then(|p| p.expires) {
        ttl = ttl.min(pe - now).max(1);
    }
    let ask = SpawnAsk {
        role: req.role.clone(),
        refs: req.refs.clone(),
        paths: req.paths.clone(),
        checks: req.checks.clone(),
        review: Some(req.review),
        // Inherited only by a writer: spawning is a write.
        spawn: Some(req.spawn.unwrap_or_else(|| {
            parent.as_ref().is_some_and(|p| {
                p.grants.spawn && req.role.as_deref().unwrap_or(p.role.as_str()) == "write"
            })
        })),
        review_for: req.review_for,
        ttl: Some(ttl),
    };
    match delegate_for(&cfg, parent.as_ref(), &req.name, &ask, None) {
        Ok((claims, token)) => {
            let by = parent.as_ref().map(|p| p.name.as_str()).unwrap_or_default();
            repo.agent_event(leep_core::coord::EventKind::AgentSpawned, by, &claims.sub);
            issued_token(&claims, token)
        }
        Err(DelegateRefusal::Response(r)) => *r,
        Err(DelegateRefusal::Error(e)) => {
            let msg = e.to_string();
            let msg = msg.trim_start_matches("invalid input: ");
            // Asking for more than the caller has is forbidden, as ADR 0117
            // answered it; a malformed ask is invalid.
            if matches!(&e, leep_core::Error::Policy(m) if m.starts_with(leep_core::agent::WIDEN_MARKER))
            {
                reject(StatusCode::FORBIDDEN, error_code::FORBIDDEN, msg)
            } else {
                reject(StatusCode::UNPROCESSABLE_ENTITY, error_code::INVALID, msg)
            }
        }
    }
}

fn issued_token(c: &Claims, token: String) -> Response {
    Json(IssuedToken {
        token,
        name: c.sub.clone(),
        role: c.role.as_str().into(),
        kind: c.kind.as_str().into(),
        expires: jiff::Timestamp::from_second(c.exp)
            .map(|t| t.to_string())
            .unwrap_or_default(),
    })
    .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup(revoked: &[&str]) -> Signed {
        let (secret, public) = generate_key().unwrap();
        let s = Signed::parse(SignedFile {
            keys: [("k1".to_string(), public)].into(),
            key_id: Some("k1".into()),
            revoked: revoked.iter().map(|r| r.to_string()).collect(),
            ..Default::default()
        })
        .unwrap();
        s.with_signing_key(parse_secret(&secret).unwrap()).unwrap()
    }

    fn human(s: &Signed, name: &str, now: i64) -> (String, Claims) {
        let mut c = s.new_claims(
            name.into(),
            Role::Write,
            TokenKind::Human,
            now,
            s.human_ttl(),
        );
        c.review = true;
        c.grants = Some(ClaimGrants {
            spawn: true,
            ..Default::default()
        });
        (s.issue(&c).unwrap(), c)
    }

    fn ask(f: impl FnOnce(&mut SpawnAsk)) -> SpawnAsk {
        let mut a = SpawnAsk::default();
        f(&mut a);
        a
    }

    fn p(c: &Claims) -> Principal {
        principal(c, None).unwrap()
    }

    #[test]
    fn a_signed_token_round_trips_and_tampering_fails() {
        let s = setup(&[]);
        let (t, c) = human(&s, "alice", 1000);
        assert_eq!(s.verify(&t, 1001).unwrap(), c);
        // Flip a claim byte: the signature no longer matches.
        let mut forged = t.clone().into_bytes();
        let i = PREFIX.len() + 3;
        forged[i] = if forged[i] == b'A' { b'B' } else { b'A' };
        let forged = String::from_utf8(forged).unwrap();
        assert_eq!(
            s.verify(&forged, 1001).unwrap_err().0,
            error_code::UNAUTHORIZED
        );
        // Another server's key does not verify it.
        assert!(setup(&[]).verify(&t, 1001).is_err());
        assert!(s.verify("leep1.garbage", 1001).is_err());
    }

    /// A token issued before ADR 0119 has no `grants` and no `fr`: it still
    /// verifies, may spawn, and is otherwise unrestricted.
    #[test]
    fn a_token_without_grant_claims_reads_as_before() {
        let s = setup(&[]);
        let legacy = serde_json::json!({
            "kid": "k1", "sub": "alice/w1", "role": "write", "kind": "agent",
            "iat": 1000, "exp": 9000, "jti": "ab", "review": true
        });
        let c: Claims = serde_json::from_value(legacy).unwrap();
        let t = s.issue(&c).unwrap();
        let back = s.verify(&t, 1001).unwrap();
        assert_eq!((back.grants.as_ref(), back.fr), (None, false));
        let who = p(&back);
        assert!(who.grants.spawn && who.review && who.grants.refs.is_empty());
        assert_eq!(who.lineage, ["alice", "alice/w1"]);
        // Re-encoding a legacy token adds no fields.
        let text = serde_json::to_value(&back).unwrap();
        assert!(text.get("grants").is_none() && text.get("fr").is_none());
    }

    #[test]
    fn revoking_an_id_reaches_the_tokens_below_it() {
        let mut s = setup(&[]);
        let (alice, c) = human(&s, "alice", 1000);
        let (other, _) = human(&s, "alice", 1000);
        let below = |parent: &Claims, name: &str| {
            let c = s
                .delegate(&p(parent), name, &SpawnAsk::default(), 1000, false)
                .unwrap();
            (s.issue(&c).unwrap(), c)
        };
        let (w1, c1) = below(&c, "w1");
        let (sub, c2) = below(&c1, "sub");
        let (w2, _) = below(&c, "w2");
        assert!(c.ancestors.is_empty());
        assert_eq!(c2.ancestors, [c.jti.clone(), c1.jti.clone()]);

        s.revoked = vec![format!("jti:{}", c1.jti)];
        let refused = |t: &str| s.verify(t, 1001).err().map(|e| e.0);
        assert_eq!(refused(&w1), Some(error_code::TOKEN_REVOKED));
        assert_eq!(refused(&sub), Some(error_code::TOKEN_REVOKED));
        for t in [&alice, &w2, &other] {
            assert_eq!(refused(t), None);
        }
        s.revoked = vec![format!("jti:{}", c.jti)];
        let refused = |t: &str| s.verify(t, 1001).err().map(|e| e.0);
        for t in [&alice, &w1, &sub, &w2] {
            assert_eq!(refused(t), Some(error_code::TOKEN_REVOKED));
        }
        // Another login of the same name is another token.
        assert_eq!(refused(&other), None);
        // A spawned identity is told to ask its spawner, a person to log in.
        let said = |t: &str, now: i64| s.verify(t, now).err().unwrap().1;
        let w1_said = said(&w1, 1001);
        assert!(w1_said.contains("ask alice, which spawned it"), "{w1_said}");
        assert!(w1_said.contains("`leep agent spawn w1`"), "{w1_said}");
        assert!(said(&sub, 1001).contains("ask alice/w1"));
        assert!(said(&alice, 1001).contains("run `leep auth login`"));
        let expired = said(&w2, i64::MAX / 2);
        assert!(expired.contains("token expired at"), "{expired}");
        assert!(expired.contains("`leep agent spawn w2`"), "{expired}");
    }

    #[test]
    fn revoking_the_root_reaches_the_deepest_child() {
        let mut s = setup(&[]);
        let (_, root) = human(&s, "alice", 1000);
        let spawns = SpawnAsk {
            spawn: Some(true),
            ..SpawnAsk::default()
        };
        let mut c = root.clone();
        for i in 0..leep_core::agent::MAX_DEPTH {
            c = s
                .delegate(&p(&c), &format!("l{i}"), &spawns, 1000, false)
                .unwrap();
        }
        assert_eq!(c.ancestors.len(), leep_core::agent::MAX_DEPTH);
        assert_eq!(c.ancestors[0], root.jti);
        let deepest = s.issue(&c).unwrap();
        assert!(s.verify(&deepest, 1001).is_ok());
        s.revoked = vec![format!("jti:{}", root.jti)];
        let refused = s.verify(&deepest, 1001).err().map(|e| e.0);
        assert_eq!(refused, Some(error_code::TOKEN_REVOKED));
    }

    /// What a server from before `ancestors` issues.
    #[test]
    fn a_child_without_the_claim_is_reached_by_name_only() {
        let mut s = setup(&[]);
        let (_, c) = human(&s, "alice", 1000);
        let mut child = s
            .delegate(&p(&c), "w1", &SpawnAsk::default(), 1000, false)
            .unwrap();
        child.ancestors.clear();
        let token = s.issue(&child).unwrap();
        s.revoked = vec![format!("jti:{}", c.jti)];
        assert!(s.verify(&token, 1001).is_ok());
        s.revoked = vec!["alice".into()];
        let refused = s.verify(&token, 1001).err().map(|e| e.0);
        assert_eq!(refused, Some(error_code::TOKEN_REVOKED));
    }

    /// Servers from before `ancestors` read the claims with this type.
    #[test]
    fn the_ancestors_claim_is_optional_both_ways() {
        #[derive(Deserialize)]
        #[allow(dead_code)]
        struct Before {
            kid: String,
            sub: String,
            role: Role,
            kind: TokenKind,
            #[serde(default)]
            author: Option<String>,
            iat: i64,
            exp: i64,
            jti: String,
            #[serde(default)]
            review: bool,
            #[serde(default)]
            gh: Option<String>,
            #[serde(default)]
            grants: Option<ClaimGrants>,
            #[serde(default)]
            fr: bool,
        }
        let s = setup(&[]);
        let (_, c) = human(&s, "alice", 1000);
        let child = s
            .delegate(&p(&c), "w1", &SpawnAsk::default(), 1000, false)
            .unwrap();
        let text = serde_json::to_string(&child).unwrap();
        assert!(text.contains("\"ancestors\""), "{text}");
        let before: Before = serde_json::from_str(&text).unwrap();
        assert_eq!((before.sub, before.jti), (child.sub, child.jti));
        // A token with nothing above it is written as it always was, and
        // one without the claim has no ancestors.
        let text = serde_json::to_string(&c).unwrap();
        assert!(!text.contains("ancestors"), "{text}");
        let back = s.verify(&s.issue(&c).unwrap(), 1001).unwrap();
        assert!(back.ancestors.is_empty());
    }

    #[test]
    fn expiry_revocation_and_file_names_are_enforced() {
        let s = setup(&["alice/bad", "bob"]);
        let (t, c) = human(&s, "alice", 1000);
        assert_eq!(
            s.verify(&t, c.exp).unwrap_err().0,
            error_code::TOKEN_EXPIRED
        );
        let parent = p(&c);
        let issue = |n: &str| {
            s.issue(
                &s.delegate(&parent, n, &SpawnAsk::default(), 1000, false)
                    .unwrap(),
            )
            .unwrap()
        };
        assert_eq!(
            s.verify(&issue("bad"), 1001).unwrap_err().0,
            error_code::TOKEN_REVOKED
        );
        assert!(
            s.verify(&issue("badge"), 1001).is_ok(),
            "alice/bad does not revoke alice/badge"
        );
        let (bob, _) = human(&s, "bob", 1000);
        assert_eq!(
            s.verify(&bob, 1001).unwrap_err().0,
            error_code::TOKEN_REVOKED
        );
        // A tokens-file name always wins over a signed identity that is not
        // its child.
        let root = FileRoot {
            grants: parent.grants.clone(),
            expired: false,
        };
        assert_eq!(
            principal(&c, Some(&root)).unwrap_err().0,
            error_code::TOKEN_REVOKED
        );
    }

    /// A review's index row names the token it was posted with: a
    /// tokens-file entry as listed, and any signed token by its id, a
    /// login's as much as a spawned agent's (ADR 0128).
    #[test]
    fn a_review_records_the_token_it_was_posted_with() {
        use leep_core::review_index::Posted;
        let s = setup(&[]);
        let (_, login) = human(&s, "alice", 1000);
        let child = s
            .delegate(&p(&login), "w1", &SpawnAsk::default(), 1000, false)
            .unwrap();
        assert_eq!(
            p(&login).posted(),
            Posted::Signed {
                jti: login.jti.clone(),
                expires: login.exp,
                ancestors: Vec::new(),
            }
        );
        assert_eq!(
            p(&child).posted(),
            Posted::Signed {
                jti: child.jti.clone(),
                expires: child.exp,
                ancestors: vec![login.jti.clone()],
            }
        );
        let mut file = p(&login);
        (file.jti, file.expires) = (None, None);
        assert_eq!(file.posted(), Posted::Listed);
        let mut odd = p(&child);
        odd.expires = None;
        assert_eq!(odd.posted(), Posted::Unknown);
    }

    /// A child of a tokens-file entry carries `fr`, works while the entry
    /// may spawn, and is narrowed by what the entry may do now.
    #[test]
    fn a_file_rooted_child_follows_its_root() {
        let s = setup(&[]);
        let orch = Principal {
            name: "orch".into(),
            role: Role::Write,
            author: Some("O <o@x>".into()),
            review: true,
            review_for: false,
            checks: vec!["test".into()],
            kind: TokenKind::Agent,
            grants: Grants {
                role: "write".into(),
                checks: vec!["test".into()],
                review: true,
                spawn: true,
                ..Default::default()
            },
            expires: None,
            lineage: vec!["orch".into()],
            jti: None,
            ancestors: Vec::new(),
        };
        let c = s
            .delegate(
                &orch,
                "w1",
                &ask(|a| {
                    a.checks = Some(vec!["test".into()]);
                    a.review = Some(true);
                    a.refs = Some(vec!["review/*".into()]);
                }),
                1000,
                true,
            )
            .unwrap();
        assert!(c.fr);
        assert_eq!(c.exp, 1000 + leep_core::agent::DEFAULT_TTL_SECS);
        assert_eq!(c.author.as_deref(), Some("O <o@x>"));
        let root = |spawn: bool, review: bool, expired: bool| FileRoot {
            grants: Grants {
                spawn,
                review,
                ..orch.grants.clone()
            },
            expired,
        };
        let who = principal(&c, Some(&root(true, true, false))).unwrap();
        assert_eq!(who.grants.refs, ["review/*"]);
        assert!(who.review && who.checks == ["test"]);
        // The root narrowed since: so is the child.
        assert!(
            !principal(&c, Some(&root(true, false, false)))
                .unwrap()
                .review
        );
        for (r, why) in [
            (Some(root(false, true, false)), "may no longer spawn"),
            (Some(root(true, true, true)), "expired"),
            (None, "no longer a token"),
        ] {
            let e = principal(&c, r.as_ref()).unwrap_err();
            assert_eq!(e.0, error_code::TOKEN_REVOKED);
            assert!(e.1.contains(why), "{}", e.1);
        }
    }

    #[test]
    fn delegation_only_narrows() {
        let s = setup(&[]);
        let (_, c) = human(&s, "alice", 1000);
        let parent = p(&c);
        let child = s
            .delegate(&parent, "w1", &SpawnAsk::default(), 1000, false)
            .unwrap();
        assert_eq!(child.sub, "alice/w1");
        assert_eq!(child.kind, TokenKind::Agent);
        assert_eq!(child.author, c.author);
        assert!(!child.grants.as_ref().unwrap().spawn, "spawn is asked for");
        // A longer ttl than the parent has left is refused, naming expiry.
        let mut short = parent.clone();
        short.expires = Some(2000);
        let e = s
            .delegate(&short, "w2", &ask(|a| a.ttl = Some(99_999)), 1000, false)
            .unwrap_err();
        assert!(e.to_string().contains("(expiry)"), "{e}");
        // A read child cannot make a write grandchild or a reviewer.
        let reader = p(&s
            .delegate(
                &parent,
                "r",
                &ask(|a| {
                    a.role = Some("read".into());
                }),
                1000,
                false,
            )
            .unwrap());
        let mut reader_spawns = reader.clone();
        reader_spawns.grants.spawn = true;
        for (a, rule) in [
            (ask(|a| a.role = Some("write".into())), "(role)"),
            (ask(|a| a.review = Some(true)), "(review)"),
        ] {
            let e = s
                .delegate(&reader_spawns, "x", &a, 1000, false)
                .unwrap_err();
            assert!(e.to_string().contains(rule), "{e}");
        }
        for bad in ["", "Upper", "a/b", "-x", &"a".repeat(49)] {
            assert!(s
                .delegate(&parent, bad, &SpawnAsk::default(), 1000, false)
                .is_err());
        }
        let mut deep = parent.clone();
        for i in 0..leep_core::agent::MAX_DEPTH {
            deep = p(&s
                .delegate(
                    &deep,
                    &format!("l{i}"),
                    &ask(|a| a.spawn = Some(true)),
                    1000,
                    false,
                )
                .unwrap());
        }
        assert!(s
            .delegate(&deep, "one-more", &SpawnAsk::default(), 1000, false)
            .is_err());
    }

    #[test]
    fn config_is_checked() {
        let (secret, public) = generate_key().unwrap();
        let parse = |f: SignedFile| Signed::parse(f).err();
        assert!(parse(SignedFile::default())
            .unwrap()
            .contains("at least one"));
        assert!(parse(SignedFile {
            keys: [("k1".into(), public.clone())].into(),
            key_id: Some("k2".into()),
            ..Default::default()
        })
        .unwrap()
        .contains("not in signed.keys"));
        let other = parse_secret(&generate_key().unwrap().0).unwrap();
        let s = Signed::parse(SignedFile {
            keys: [("k1".into(), public)].into(),
            key_id: Some("k1".into()),
            ..Default::default()
        })
        .unwrap();
        assert!(s.with_signing_key(other).is_err());
        assert!(parse_secret(&secret).is_ok());
        assert!(parse_secret("nope").is_err());
    }
}
