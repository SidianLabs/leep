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

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::Extension;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use leep_core::api::{
    error_code, AgentTokenRequest, AuthConfigResponse, GithubLoginConfig, GithubLoginRequest,
    IssuedToken,
};
use serde::{Deserialize, Serialize};

use crate::auth::{reject, Principal, Role, TokenKind};
use crate::reload::RuntimeConfig;

pub const PREFIX: &str = "leep1.";
const SECRET_PREFIX: &str = "leep-ed25519-secret:";
/// Longest an agent token may live, whatever its parent's expiry.
pub const MAX_AGENT_TTL: Duration = Duration::from_secs(30 * 24 * 3600);
const DEFAULT_AGENT_TTL: Duration = Duration::from_secs(24 * 3600);
const MAX_DEPTH: usize = 8;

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
    #[serde(default)]
    pub review: bool,
    /// The GitHub login a human token was issued for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gh: Option<String>,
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
                    client_id: g.client_id,
                    org,
                    repo,
                    users,
                    role: g.role.unwrap_or(Role::Write),
                    api_url: g
                        .api_url
                        .unwrap_or_else(|| "https://api.github.com".into())
                        .trim_end_matches('/')
                        .to_string(),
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
                |j| j == c.jti,
            )
        })
    }

    /// Check a presented signed token at `now` (unix seconds). `file_names`
    /// are the tokens file's names: a signed identity may not take one.
    pub fn verify(
        &self,
        token: &str,
        now: i64,
        file_names: &dyn Fn(&str) -> bool,
    ) -> Result<Claims, Refusal> {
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
                format!("authentication required: token expired at {at}; run `leep auth login`"),
            ));
        }
        let root = claims.sub.split('/').next().unwrap_or_default();
        if self.revoked(&claims) || file_names(root) {
            return Err(Refusal(
                error_code::TOKEN_REVOKED,
                "authentication required: this token was revoked; run `leep auth login`".into(),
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
            review: false,
            gh: None,
        }
    }

    /// The child `<parent>/<name>` of a principal, narrower and no longer
    /// lived. `parent_exp` is the parent's expiry (unix seconds), if any.
    pub fn delegate(
        &self,
        parent: &Principal,
        parent_exp: Option<i64>,
        req: &AgentTokenRequest,
        now: i64,
    ) -> Result<Claims, Refusal> {
        let refuse = |m: String| Refusal(error_code::INVALID, m);
        if !valid_segment(&req.name) {
            return Err(refuse(format!(
                "agent name {:?}: one segment of a-z, 0-9 and -, at most 48",
                req.name
            )));
        }
        let sub = format!("{}/{}", parent.name, req.name);
        if sub.split('/').count() > MAX_DEPTH + 1 {
            return Err(refuse(format!(
                "{sub}: at most {MAX_DEPTH} levels of delegation"
            )));
        }
        let role = match req.role.as_deref() {
            None => parent.role,
            Some(r) => r.parse::<Role>().map_err(refuse)?,
        };
        if role == Role::Write && parent.role == Role::Read {
            return Err(Refusal(
                error_code::FORBIDDEN,
                "a read token cannot delegate write".into(),
            ));
        }
        if req.review && !parent.review {
            return Err(Refusal(
                error_code::FORBIDDEN,
                "a token that may not review cannot delegate review".into(),
            ));
        }
        let want = req
            .ttl_secs
            .map(Duration::from_secs)
            .unwrap_or(DEFAULT_AGENT_TTL);
        if want.is_zero() || want > MAX_AGENT_TTL {
            return Err(refuse("ttl_secs must be 1 to 2592000 (30 days)".into()));
        }
        let mut claims = self.new_claims(sub, role, TokenKind::Agent, now, want);
        if let Some(pe) = parent_exp {
            if pe <= now {
                return Err(Refusal(
                    error_code::TOKEN_EXPIRED,
                    "the caller's token has expired".into(),
                ));
            }
            claims.exp = claims.exp.min(pe);
        }
        claims.author = parent.author.clone();
        claims.review = req.review;
        Ok(claims)
    }
}

/// The principal a verified signed token stands for.
pub fn principal(c: &Claims) -> Principal {
    Principal {
        name: c.sub.clone(),
        role: c.role,
        author: c.author.clone(),
        review: c.review,
        review_for: false,
        checks: Vec::new(),
        kind: c.kind,
    }
}

/// The caller's expiry, set by the auth middleware beside the principal.
#[derive(Clone, Copy, Debug)]
pub struct PrincipalExpiry(pub Option<i64>);

fn issued(s: &Signed, c: &Claims) -> Response {
    let token = match s.issue(c) {
        Ok(t) => t,
        Err(e) => {
            return reject(
                StatusCode::SERVICE_UNAVAILABLE,
                error_code::LOGIN_UNAVAILABLE,
                &e,
            )
        }
    };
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

async fn gh_get(api: &str, path: &str, token: &str) -> Result<(StatusCode, String), String> {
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
    Ok((status, resp.text().await.unwrap_or_default()))
}

/// `POST /v1/auth/github`, public: a GitHub user token for a Leep token.
pub async fn auth_github(
    cfg: Option<Extension<Arc<RuntimeConfig>>>,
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
    let denied = |m: String| reject(StatusCode::UNAUTHORIZED, error_code::UNAUTHORIZED, &m);
    let user: GhUser = match gh_get(&gh.api_url, "/user", &req.access_token).await {
        Ok((StatusCode::OK, body)) => match serde_json::from_str(&body) {
            Ok(u) => u,
            Err(e) => return denied(format!("unexpected answer from GitHub: {e}")),
        },
        Ok((s, _)) => return denied(format!("GitHub refused the token ({s})")),
        Err(e) => return reject(StatusCode::BAD_GATEWAY, error_code::INTERNAL, &e),
    };
    let login = user.login.to_ascii_lowercase();
    let mut allowed = gh.users.contains(&login);
    if !allowed {
        if let Some(org) = &gh.org {
            let path = format!("/user/memberships/orgs/{org}");
            allowed = match gh_get(&gh.api_url, &path, &req.access_token).await {
                Ok((StatusCode::OK, body)) => serde_json::from_str::<GhMembership>(&body)
                    .map(|m| m.state == "active")
                    .unwrap_or(false),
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
                Ok((StatusCode::OK, body)) => serde_json::from_str::<GhRepo>(&body)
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
    let email = user
        .email
        .unwrap_or_else(|| format!("{}+{}@users.noreply.github.com", user.id, user.login));
    claims.author = Some(format!("{} <{email}>", user.name.unwrap_or(user.login)));
    tracing::info!(name = claims.sub, "github login");
    metrics::counter!("leep_signed_tokens_issued_total", "via" => "github").increment(1);
    issued(signed, &claims)
}

/// `POST /v1/auth/agent`: delegate a child token to an agent.
pub async fn auth_agent(
    cfg: Option<Extension<Arc<RuntimeConfig>>>,
    who: Option<Extension<Principal>>,
    exp: Option<Extension<PrincipalExpiry>>,
    Json(req): Json<AgentTokenRequest>,
) -> Response {
    let Some(Extension(parent)) = who else {
        return reject(
            StatusCode::UNAUTHORIZED,
            error_code::UNAUTHORIZED,
            "authentication required to delegate",
        );
    };
    let Some(signed) = cfg
        .as_ref()
        .and_then(|Extension(c)| c.auth.as_ref())
        .and_then(|a| a.signed())
        .filter(|s| s.can_issue())
    else {
        return reject(
            StatusCode::NOT_FOUND,
            error_code::LOGIN_UNAVAILABLE,
            "this server does not issue signed tokens",
        );
    };
    let parent_exp = exp.and_then(|Extension(PrincipalExpiry(e))| e);
    let claims = match signed.delegate(&parent, parent_exp, &req, now_secs()) {
        Ok(c) => c,
        Err(Refusal(code, m)) => {
            let status = match code {
                error_code::FORBIDDEN => StatusCode::FORBIDDEN,
                error_code::TOKEN_EXPIRED => StatusCode::UNAUTHORIZED,
                _ => StatusCode::UNPROCESSABLE_ENTITY,
            };
            return reject(status, code, &m);
        }
    };
    tracing::info!(
        parent = parent.name,
        name = claims.sub,
        "agent token delegated"
    );
    metrics::counter!("leep_signed_tokens_issued_total", "via" => "delegate").increment(1);
    issued(signed, &claims)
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

    fn none(_: &str) -> bool {
        false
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
        (s.issue(&c).unwrap(), c)
    }

    #[test]
    fn a_signed_token_round_trips_and_tampering_fails() {
        let s = setup(&[]);
        let (t, c) = human(&s, "alice", 1000);
        assert_eq!(s.verify(&t, 1001, &none).unwrap(), c);
        // Flip a claim byte: the signature no longer matches.
        let mut forged = t.clone().into_bytes();
        let i = PREFIX.len() + 3;
        forged[i] = if forged[i] == b'A' { b'B' } else { b'A' };
        let forged = String::from_utf8(forged).unwrap();
        assert_eq!(
            s.verify(&forged, 1001, &none).unwrap_err().0,
            error_code::UNAUTHORIZED
        );
        // Another server's key does not verify it.
        assert!(setup(&[]).verify(&t, 1001, &none).is_err());
        assert!(s.verify("leep1.garbage", 1001, &none).is_err());
    }

    #[test]
    fn expiry_revocation_and_file_names_are_enforced() {
        let s = setup(&["alice/bad", "bob"]);
        let (t, c) = human(&s, "alice", 1000);
        assert_eq!(
            s.verify(&t, c.exp, &none).unwrap_err().0,
            error_code::TOKEN_EXPIRED
        );
        let p = principal(&c);
        let req = |n: &str| AgentTokenRequest {
            name: n.into(),
            ..Default::default()
        };
        let bad = s
            .issue(&s.delegate(&p, Some(c.exp), &req("bad"), 1000).unwrap())
            .unwrap();
        assert_eq!(
            s.verify(&bad, 1001, &none).unwrap_err().0,
            error_code::TOKEN_REVOKED
        );
        let ok = s
            .issue(&s.delegate(&p, Some(c.exp), &req("badge"), 1000).unwrap())
            .unwrap();
        assert!(
            s.verify(&ok, 1001, &none).is_ok(),
            "alice/bad does not revoke alice/badge"
        );
        let (bob, _) = human(&s, "bob", 1000);
        assert_eq!(
            s.verify(&bob, 1001, &none).unwrap_err().0,
            error_code::TOKEN_REVOKED
        );
        // A tokens-file name always wins over a signed identity.
        assert_eq!(
            s.verify(&t, 1001, &|n| n == "alice").unwrap_err().0,
            error_code::TOKEN_REVOKED
        );
    }

    #[test]
    fn delegation_only_narrows() {
        let s = setup(&[]);
        let (_, c) = human(&s, "alice", 1000);
        let p = principal(&c);
        let child = s
            .delegate(
                &p,
                Some(c.exp),
                &AgentTokenRequest {
                    name: "w1".into(),
                    ..Default::default()
                },
                1000,
            )
            .unwrap();
        assert_eq!(child.sub, "alice/w1");
        assert_eq!(child.kind, TokenKind::Agent);
        assert_eq!(child.exp, 1000 + 24 * 3600);
        assert_eq!(child.author, c.author);
        // Never outlives the parent.
        let late = s
            .delegate(
                &p,
                Some(2000),
                &AgentTokenRequest {
                    name: "w2".into(),
                    ttl_secs: Some(99_999),
                    ..Default::default()
                },
                1000,
            )
            .unwrap();
        assert_eq!(late.exp, 2000);
        // A read child cannot make a write grandchild or a reviewer.
        let reader = principal(
            &s.delegate(
                &p,
                None,
                &AgentTokenRequest {
                    name: "r".into(),
                    role: Some("read".into()),
                    ..Default::default()
                },
                1000,
            )
            .unwrap(),
        );
        let e = s.delegate(
            &reader,
            None,
            &AgentTokenRequest {
                name: "x".into(),
                role: Some("write".into()),
                ..Default::default()
            },
            1000,
        );
        assert_eq!(e.unwrap_err().0, error_code::FORBIDDEN);
        let e = s.delegate(
            &reader,
            None,
            &AgentTokenRequest {
                name: "x".into(),
                review: true,
                ..Default::default()
            },
            1000,
        );
        assert_eq!(e.unwrap_err().0, error_code::FORBIDDEN);
        for bad in ["", "Upper", "a/b", "-x", &"a".repeat(49)] {
            let e = s.delegate(
                &p,
                None,
                &AgentTokenRequest {
                    name: bad.into(),
                    ..Default::default()
                },
                1000,
            );
            assert_eq!(e.unwrap_err().0, error_code::INVALID, "{bad:?}");
        }
        let mut deep = p.clone();
        for i in 0..MAX_DEPTH {
            deep = principal(
                &s.delegate(
                    &deep,
                    None,
                    &AgentTokenRequest {
                        name: format!("l{i}"),
                        ..Default::default()
                    },
                    1000,
                )
                .unwrap(),
            );
        }
        let e = s.delegate(
            &deep,
            None,
            &AgentTokenRequest {
                name: "one-more".into(),
                ..Default::default()
            },
            1000,
        );
        assert_eq!(e.unwrap_err().0, error_code::INVALID);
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
