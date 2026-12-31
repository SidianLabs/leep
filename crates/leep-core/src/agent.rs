//! Delegated agent identities (ADR 0112).
//!
//! A token with the `spawn` grant may create child identities named
//! `<parent>/<name>`, each with a token of its own. Only the token's blake3
//! digest is stored, in the metadata store beside the other coordination
//! tables, so a spawn needs no tokens-file reload. A child's grants are
//! never wider than its parent's: [`narrow`] computes them and refuses,
//! naming the rule, any request for more. Revoking an identity revokes every
//! descendant in the same statement; rows are kept, revoked, as the record
//! of who spawned and who revoked what.

use std::collections::BTreeMap;
use std::sync::Mutex;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::{Error, Result};

/// Longest name segment a spawn may ask for.
pub const MAX_SEGMENT_BYTES: usize = 48;
/// Deepest lineage below a tokens-file root: `root/a/b/...`, at most this
/// many segments after the root.
pub const MAX_DEPTH: usize = 8;
/// Most live (unrevoked, unexpired) children one identity may have.
pub const MAX_LIVE_CHILDREN: u64 = 1024;
/// Most ref patterns or path scopes in one grant.
pub const MAX_SCOPES: usize = 64;
/// Longest ref pattern or path scope.
pub const MAX_SCOPE_BYTES: usize = 512;
/// A spawn without `ttl` lives this long, or as long as its parent if that
/// is shorter.
pub const DEFAULT_TTL_SECS: i64 = 3600;
/// The longest `ttl` a spawn may ask for.
pub const MAX_TTL_SECS: i64 = 30 * 24 * 3600;

/// What an identity may do. Empty `refs` or `paths` mean unrestricted;
/// they are only ever empty on a child whose parent's are.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Grants {
    /// `read` or `write`.
    pub role: String,
    /// Ref patterns the identity may land on, move or attest: an exact ref
    /// name, or a prefix ending in `*` (`review/zen-1-*`). Empty: any ref.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub refs: Vec<String>,
    /// Repository paths (a file, or a directory and everything under it)
    /// the identity's changesets may change. Empty: any path.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub paths: Vec<String>,
    /// Check names it may post results for (ADR 0091), sorted.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub checks: Vec<String>,
    /// Whether it may post reviews (ADR 0011).
    #[serde(default)]
    pub review: bool,
    /// Whether it may spawn children of its own.
    #[serde(default)]
    pub spawn: bool,
    /// Whether it may post reviews on behalf of a principal it names (the
    /// git mirror's GitHub approvals, ADR 0063).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub review_for: bool,
}

impl Grants {
    pub fn is_write(&self) -> bool {
        self.role == "write"
    }

    /// Whether `name` matches one of the ref patterns (any ref when there
    /// are none).
    pub fn ref_allowed(&self, name: &str) -> bool {
        self.refs.is_empty() || self.refs.iter().any(|p| pattern_matches(p, name))
    }

    /// Whether `path` is one of the path scopes or under one (any path
    /// when there are none).
    pub fn path_allowed(&self, path: &str) -> bool {
        self.paths.is_empty() || self.paths.iter().any(|s| path_within(path, s))
    }

    /// The grants both `self` and `other` allow: what a delegated identity
    /// may do now when its root's tokens-file entry has changed since the
    /// spawn. Patterns and scopes keep the narrower of each pair that
    /// overlaps; an empty result where either side was restricted means
    /// "nothing", so it is marked with a pattern no ref or path matches.
    pub fn intersect(&self, other: &Grants) -> Grants {
        let role = if self.is_write() && other.is_write() {
            "write"
        } else {
            "read"
        };
        Grants {
            role: role.to_string(),
            refs: intersect_scopes(&self.refs, &other.refs, pattern_covers),
            paths: intersect_scopes(&self.paths, &other.paths, |a, b| path_within(b, a)),
            checks: self
                .checks
                .iter()
                .filter(|c| other.checks.contains(c))
                .cloned()
                .collect(),
            review: self.review && other.review,
            spawn: self.spawn && other.spawn,
            review_for: self.review_for && other.review_for,
        }
    }
}

/// Matches no ref and no path: what an intersection of two disjoint
/// restricted scopes leaves (a NUL is valid in neither).
pub const NOTHING: &str = "\0";

fn intersect_scopes(
    a: &[String],
    b: &[String],
    covers: impl Fn(&str, &str) -> bool,
) -> Vec<String> {
    if a.is_empty() {
        return b.to_vec();
    }
    if b.is_empty() {
        return a.to_vec();
    }
    let mut out: Vec<String> = Vec::new();
    for x in a {
        for y in b {
            let keep = if covers(x, y) {
                y
            } else if covers(y, x) {
                x
            } else {
                continue;
            };
            if !out.contains(keep) {
                out.push(keep.clone());
            }
        }
    }
    if out.is_empty() {
        out.push(NOTHING.to_string());
    }
    out.sort();
    out
}

/// Whether ref `name` matches `pattern`: equal, or `pattern` ends in `*`
/// and `name` starts with what comes before it.
pub fn pattern_matches(pattern: &str, name: &str) -> bool {
    match pattern.strip_suffix('*') {
        Some(prefix) => name.starts_with(prefix),
        None => pattern == name,
    }
}

/// Whether every ref `child` matches is also matched by `parent`.
pub fn pattern_covers(parent: &str, child: &str) -> bool {
    match (parent.strip_suffix('*'), child.strip_suffix('*')) {
        (Some(p), Some(c)) => c.starts_with(p),
        (Some(p), None) => child.starts_with(p),
        (None, Some(_)) => false,
        (None, None) => parent == child,
    }
}

/// Whether `path` is `scope` or under it. `scope` `""` is the whole tree.
pub fn path_within(path: &str, scope: &str) -> bool {
    scope.is_empty()
        || path == scope
        || (path.len() > scope.len()
            && path.starts_with(scope)
            && path.as_bytes()[scope.len()] == b'/')
}

/// Check one name segment a spawn asks for: `[a-z0-9][a-z0-9-]*`, at most
/// [`MAX_SEGMENT_BYTES`]. No `/`, so lineage is the name's own structure,
/// and no `_` or `%`, so names are never patterns to SQL.
pub fn check_segment(s: &str) -> Result<()> {
    let ok = !s.is_empty()
        && s.len() <= MAX_SEGMENT_BYTES
        && s.bytes()
            .next()
            .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    if ok {
        Ok(())
    } else {
        Err(Error::Invalid(format!(
            "agent name {s:?} must be lowercase letters, digits and '-', start with a letter \
             or digit, and be at most {MAX_SEGMENT_BYTES} bytes"
        )))
    }
}

/// Check a ref pattern: a valid ref name, or a prefix of one followed by a
/// single trailing `*`.
pub fn check_ref_pattern(p: &str) -> Result<()> {
    let body = p.strip_suffix('*').unwrap_or(p);
    let bad = p.len() > MAX_SCOPE_BYTES
        || body.contains('*')
        || p.is_empty()
        || p.chars().any(|c| c.is_control() || c.is_whitespace())
        || (body == p && crate::refname::validate(p).is_err());
    if bad {
        return Err(Error::Invalid(format!(
            "ref pattern {p:?} must be a ref name, or a prefix of one ending in a single '*'"
        )));
    }
    Ok(())
}

/// Check and normalize a path scope (`./a/` is `a`). Grants keep the rule
/// they were written under: `src//a`, `src/./a` and `/src/a` stay refused
/// here, where other declared paths now take them.
pub fn check_path_scope(p: &str) -> Result<String> {
    let n = crate::coord::legacy_normalize_path(p);
    if n.is_empty() || n == "." {
        return Ok(String::new());
    }
    if n.len() > MAX_SCOPE_BYTES || crate::path::RepoPath::new(n.clone()).is_err() {
        return Err(Error::Invalid(format!(
            "path scope {p:?} is not a repository path"
        )));
    }
    Ok(n)
}

/// What a spawn asks for. Absent `role`, `refs` and `paths` inherit the
/// parent's; absent `checks`, `review` and `spawn` grant nothing.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SpawnAsk {
    pub role: Option<String>,
    pub refs: Option<Vec<String>>,
    pub paths: Option<Vec<String>>,
    pub checks: Option<Vec<String>>,
    pub review: Option<bool>,
    pub spawn: Option<bool>,
    pub review_for: Option<bool>,
    /// Seconds from now; [`DEFAULT_TTL_SECS`] when absent.
    pub ttl: Option<i64>,
}

/// The refusal for a spawn that asks for more than its parent has: a
/// [`Error::Policy`] whose text starts with this and names the rule.
pub const WIDEN_MARKER: &str = "spawn would widen grants";

fn widen(rule: &str, detail: String) -> Error {
    Error::Policy(format!("{WIDEN_MARKER} ({rule}): {detail}"))
}

/// The grants and expiry of a child of `parent` (which expires at
/// `parent_expires`, unix seconds, or never) asked for with `ask` at `now`.
/// Refuses with [`WIDEN_MARKER`] anything wider than the parent.
pub fn narrow(
    parent: &Grants,
    parent_expires: Option<i64>,
    ask: &SpawnAsk,
    now: i64,
) -> Result<(Grants, i64)> {
    let role = ask.role.clone().unwrap_or_else(|| parent.role.clone());
    if role != "read" && role != "write" {
        return Err(Error::Invalid(format!(
            "unknown role {role:?} (expected read or write)"
        )));
    }
    if role == "write" && !parent.is_write() {
        return Err(widen(
            "role",
            "a read identity may not spawn a write one".into(),
        ));
    }
    let refs = match &ask.refs {
        None => parent.refs.clone(),
        Some(r) if r.is_empty() => parent.refs.clone(),
        Some(r) => {
            if r.len() > MAX_SCOPES {
                return Err(Error::Invalid(format!("at most {MAX_SCOPES} ref patterns")));
            }
            for p in r {
                check_ref_pattern(p)?;
                if !parent.refs.is_empty() && !parent.refs.iter().any(|q| pattern_covers(q, p)) {
                    return Err(widen(
                        "refs",
                        format!(
                            "ref pattern {p:?} is not within the parent's {:?}",
                            parent.refs
                        ),
                    ));
                }
            }
            let mut r = r.clone();
            r.sort();
            r.dedup();
            r
        }
    };
    let paths = match &ask.paths {
        None => parent.paths.clone(),
        Some(p) if p.is_empty() => parent.paths.clone(),
        Some(p) => {
            if p.len() > MAX_SCOPES {
                return Err(Error::Invalid(format!("at most {MAX_SCOPES} path scopes")));
            }
            let mut out = Vec::new();
            for s in p {
                let n = check_path_scope(s)?;
                if !parent.paths.is_empty() && !parent.paths.iter().any(|q| path_within(&n, q)) {
                    return Err(widen(
                        "paths",
                        format!("path {s:?} is not within the parent's {:?}", parent.paths),
                    ));
                }
                out.push(n);
            }
            if out.iter().any(String::is_empty) {
                // The whole tree, which only an unrestricted parent reaches.
                out.clear();
            }
            out.sort();
            out.dedup();
            out
        }
    };
    let mut checks = ask.checks.clone().unwrap_or_default();
    for c in &checks {
        crate::check::check_name(c)?;
        if !parent.checks.contains(c) {
            return Err(widen(
                "checks",
                format!("the parent may not post check {c:?}"),
            ));
        }
    }
    checks.sort();
    checks.dedup();
    if !checks.is_empty() && role != "write" {
        return Err(Error::Invalid(
            "checks needs role write: posting a result is a write".into(),
        ));
    }
    let review = ask.review.unwrap_or(false);
    if review && !parent.review {
        return Err(widen("review", "the parent may not review".into()));
    }
    let spawn = ask.spawn.unwrap_or(false);
    if spawn && !parent.spawn {
        return Err(widen("spawn", "the parent may not spawn".into()));
    }
    if spawn && role != "write" {
        return Err(Error::Invalid("spawn needs role write".into()));
    }
    let review_for = ask.review_for.unwrap_or(false);
    if review_for && !parent.review_for {
        return Err(widen(
            "review_for",
            "the parent may not review for others".into(),
        ));
    }
    let ttl = ask.ttl.unwrap_or(DEFAULT_TTL_SECS);
    if ttl <= 0 || ttl > MAX_TTL_SECS {
        return Err(Error::Invalid(format!(
            "ttl must be 1 to {MAX_TTL_SECS} seconds, got {ttl}"
        )));
    }
    let mut expires = now.saturating_add(ttl);
    if let Some(pe) = parent_expires {
        if expires > pe {
            if ask.ttl.is_some() {
                return Err(widen(
                    "expiry",
                    format!(
                        "ttl {ttl}s would outlive the parent, which expires in {}s",
                        pe - now
                    ),
                ));
            }
            // The default only: live as long as the parent.
            expires = pe;
        }
    }
    Ok((
        Grants {
            role,
            refs,
            paths,
            checks,
            review,
            spawn,
            review_for,
        },
        expires,
    ))
}

/// The lineage of `name`, root first: `a/b/c` gives `a`, `a/b`, `a/b/c`.
/// Tokens-file names may not hold `/`, so the first segment is the root.
pub fn lineage(name: &str) -> Vec<String> {
    let mut out: Vec<String> = name
        .match_indices('/')
        .map(|(i, _)| name[..i].to_string())
        .collect();
    out.push(name.to_string());
    out
}

/// Whether `a` is `b`, or an ancestor or a descendant of it.
pub fn same_line(a: &str, b: &str) -> bool {
    a == b || is_descendant(a, b) || is_descendant(b, a)
}

/// Whether `name` is strictly below `ancestor`.
pub fn is_descendant(name: &str, ancestor: &str) -> bool {
    name.len() > ancestor.len()
        && name.starts_with(ancestor)
        && name.as_bytes()[ancestor.len()] == b'/'
}

/// One delegated identity, as stored.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Identity {
    /// The full name, `root/.../self`.
    pub name: String,
    /// The identity that spawned it, and the actor of the spawn.
    pub parent: String,
    /// The tokens-file entry at the top of its lineage.
    pub root: String,
    pub grants: Grants,
    /// Who changesets made with it are by, inherited from the parent.
    pub author: Option<String>,
    /// The GitHub login of the person or bot it stands for, if any, for
    /// the git mirror to map logins to identities (ADR 0114).
    pub github: Option<String>,
    pub created: i64,
    /// Unix seconds; every delegated identity expires.
    pub expires: i64,
    pub revoked: Option<i64>,
    /// Who revoked it: itself or an ancestor, the actor of the revoke.
    pub revoked_by: Option<String>,
}

impl Identity {
    pub fn live(&self, now: i64) -> bool {
        self.revoked.is_none() && now < self.expires
    }
}

/// A spawn to store: the identity and its token's blake3 digest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewIdentity {
    pub identity: Identity,
    pub digest: [u8; 32],
}

/// Check a GitHub login: 1 to 39 ASCII letters, digits and single `-`,
/// not at either end.
pub fn check_github_login(s: &str) -> Result<()> {
    let ok = !s.is_empty()
        && s.len() <= 39
        && !s.starts_with('-')
        && !s.ends_with('-')
        && !s.contains("--")
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
    if ok {
        Ok(())
    } else {
        Err(Error::Invalid(format!("{s:?} is not a GitHub login")))
    }
}

/// The refusal for a parent that already has [`MAX_LIVE_CHILDREN`] live.
pub const TOO_MANY_CHILDREN_MARKER: &str = "too many live child identities";
/// The refusal for a name taken before, by a live or a dead identity.
pub const NAME_TAKEN_MARKER: &str = "agent name already used";

/// Storage for delegated identities (ADR 0112). Rows are never deleted:
/// revoked and expired ones are the record of the spawn and the revoke.
#[async_trait]
pub trait IdentityStore: Send + Sync {
    /// Store a new identity, in one transaction that counts the parent's
    /// live children at `identity.created` (refusing past
    /// [`MAX_LIVE_CHILDREN`] with [`TOO_MANY_CHILDREN_MARKER`], as
    /// `Error::Policy`). A name or a digest stored before, live or not, is
    /// `Error::Stale` with [`NAME_TAKEN_MARKER`] (names are never reused, so
    /// the same request does not help again); nothing is stored then.
    async fn create_identity(&self, new: &NewIdentity) -> Result<Identity>;

    /// The identity whose token digest is `digest`, with the stored digest
    /// for the caller to compare in constant time. An index lookup.
    async fn identity_by_digest(&self, digest: &[u8; 32]) -> Result<Option<(Identity, [u8; 32])>>;

    async fn get_identity(&self, name: &str) -> Result<Option<Identity>>;

    /// The identities strictly below `ancestor`, by name, at most `limit`,
    /// starting after `after` when given. Revoked and expired ones too.
    async fn list_descendants(
        &self,
        ancestor: &str,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Vec<Identity>>;

    /// Revoke `name` and every descendant not revoked yet, at `at`, by
    /// `by`, as one statement. Answers the names it revoked, sorted.
    async fn revoke_identity(&self, name: &str, by: &str, at: i64) -> Result<Vec<String>>;

    /// Names of the identities live at `now` (not revoked, not expired)
    /// whose stored grants include `review`, sorted, at most `limit`: the
    /// candidates whose reviews may count. The caller still checks each
    /// one's root against the tokens file.
    async fn live_reviewers(&self, now: i64, limit: usize) -> Result<Vec<String>>;
}

/// [`IdentityStore`] in memory.
#[derive(Default)]
pub struct MemoryIdentityStore {
    rows: Mutex<BTreeMap<String, (Identity, [u8; 32])>>,
}

impl MemoryIdentityStore {
    pub fn new() -> Self {
        Self::default()
    }
}

fn check_new(new: &NewIdentity) -> Result<()> {
    let i = &new.identity;
    if !is_descendant(&i.name, &i.parent) || i.name[i.parent.len() + 1..].contains('/') {
        return Err(Error::Invalid(format!(
            "identity {:?} is not a child of {:?}",
            i.name, i.parent
        )));
    }
    if !(i.name == i.root || is_descendant(&i.name, &i.root)) {
        return Err(Error::Invalid(format!(
            "identity {:?} is not below its root {:?}",
            i.name, i.root
        )));
    }
    Ok(())
}

pub fn name_taken(name: &str) -> Error {
    Error::Stale(format!(
        "{NAME_TAKEN_MARKER}: {name:?} was spawned before; names are never reused, so the \
         record of who spawned and revoked it stays: pick another"
    ))
}

pub fn too_many_children(parent: &str) -> Error {
    Error::Policy(format!(
        "{TOO_MANY_CHILDREN_MARKER}: {parent:?} has {MAX_LIVE_CHILDREN} live; revoke some \
         (DELETE /v1/agents/NAME) or let them expire"
    ))
}

#[async_trait]
impl IdentityStore for MemoryIdentityStore {
    async fn create_identity(&self, new: &NewIdentity) -> Result<Identity> {
        check_new(new)?;
        let mut rows = self.rows.lock().unwrap();
        if rows.contains_key(&new.identity.name) || rows.values().any(|(_, d)| *d == new.digest) {
            return Err(name_taken(&new.identity.name));
        }
        let live = rows
            .values()
            .filter(|(i, _)| i.parent == new.identity.parent && i.live(new.identity.created))
            .count() as u64;
        if live >= MAX_LIVE_CHILDREN {
            return Err(too_many_children(&new.identity.parent));
        }
        rows.insert(
            new.identity.name.clone(),
            (new.identity.clone(), new.digest),
        );
        Ok(new.identity.clone())
    }

    async fn identity_by_digest(&self, digest: &[u8; 32]) -> Result<Option<(Identity, [u8; 32])>> {
        Ok(self
            .rows
            .lock()
            .unwrap()
            .values()
            .find(|(_, d)| d == digest)
            .cloned())
    }

    async fn get_identity(&self, name: &str) -> Result<Option<Identity>> {
        Ok(self.rows.lock().unwrap().get(name).map(|(i, _)| i.clone()))
    }

    async fn list_descendants(
        &self,
        ancestor: &str,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Vec<Identity>> {
        Ok(self
            .rows
            .lock()
            .unwrap()
            .values()
            .filter(|(i, _)| is_descendant(&i.name, ancestor))
            .filter(|(i, _)| after.is_none_or(|a| i.name.as_str() > a))
            .take(limit)
            .map(|(i, _)| i.clone())
            .collect())
    }

    async fn live_reviewers(&self, now: i64, limit: usize) -> Result<Vec<String>> {
        Ok(self
            .rows
            .lock()
            .unwrap()
            .values()
            .filter(|(i, _)| i.grants.review && i.live(now))
            .map(|(i, _)| i.name.clone())
            .take(limit)
            .collect())
    }

    async fn revoke_identity(&self, name: &str, by: &str, at: i64) -> Result<Vec<String>> {
        let mut rows = self.rows.lock().unwrap();
        let mut out = Vec::new();
        for (i, _) in rows.values_mut() {
            if (i.name == name || is_descendant(&i.name, name)) && i.revoked.is_none() {
                i.revoked = Some(at);
                i.revoked_by = Some(by.to_string());
                out.push(i.name.clone());
            }
        }
        Ok(out)
    }
}

/// The behaviour every [`IdentityStore`] must have.
pub async fn check_identity_contract(store: &dyn IdentityStore) {
    let grants = Grants {
        role: "write".into(),
        refs: vec!["review/a-*".into()],
        paths: vec!["src".into()],
        checks: vec![],
        review: false,
        spawn: true,
        review_for: true,
    };
    let mk = |name: &str, parent: &str, d: u8, created: i64| NewIdentity {
        identity: Identity {
            name: name.into(),
            parent: parent.into(),
            root: "root".into(),
            grants: grants.clone(),
            author: Some("A <a@x>".into()),
            github: (d == 2).then(|| "octo-cat".into()),
            created,
            expires: created + 100,
            revoked: None,
            revoked_by: None,
        },
        digest: [d; 32],
    };
    let a = store
        .create_identity(&mk("root/a", "root", 1, 10))
        .await
        .unwrap();
    assert_eq!(a.grants, grants);
    store
        .create_identity(&mk("root/a/b", "root/a", 2, 11))
        .await
        .unwrap();
    store
        .create_identity(&mk("root/a/b/c", "root/a/b", 3, 12))
        .await
        .unwrap();
    store
        .create_identity(&mk("root/ab", "root", 4, 13))
        .await
        .unwrap();
    // Not a child of its parent.
    assert!(matches!(
        store.create_identity(&mk("root/x/y", "root", 9, 14)).await,
        Err(Error::Invalid(_))
    ));
    // A name or a digest used before.
    for dup in [mk("root/a", "root", 5, 14), mk("root/z", "root", 1, 14)] {
        let e = store.create_identity(&dup).await.unwrap_err();
        assert!(
            matches!(&e, Error::Stale(m) if m.contains(NAME_TAKEN_MARKER)),
            "{e}"
        );
    }
    let (found, d) = store.identity_by_digest(&[2; 32]).await.unwrap().unwrap();
    assert_eq!((found.name.as_str(), d), ("root/a/b", [2; 32]));
    assert_eq!(found.author.as_deref(), Some("A <a@x>"));
    assert_eq!(found.github.as_deref(), Some("octo-cat"));
    assert!(store.identity_by_digest(&[7; 32]).await.unwrap().is_none());
    let names = |v: Vec<Identity>| v.into_iter().map(|i| i.name).collect::<Vec<_>>();
    // `root/ab` sorts between `root/a/...` rows and is not below `root/a`.
    assert_eq!(
        names(store.list_descendants("root/a", None, 10).await.unwrap()),
        ["root/a/b", "root/a/b/c"]
    );
    assert_eq!(
        names(store.list_descendants("root", None, 10).await.unwrap()),
        ["root/a", "root/a/b", "root/a/b/c", "root/ab"]
    );
    assert_eq!(
        names(
            store
                .list_descendants("root", Some("root/a/b"), 2)
                .await
                .unwrap()
        ),
        ["root/a/b/c", "root/ab"]
    );
    // Live reviewers: none have the grant yet.
    assert!(store.live_reviewers(20, 10).await.unwrap().is_empty());
    let mut rv = mk("root/rv", "root", 6, 15);
    rv.identity.grants.review = true;
    store.create_identity(&rv).await.unwrap();
    assert_eq!(store.live_reviewers(20, 10).await.unwrap(), ["root/rv"]);
    assert!(
        store.live_reviewers(115, 10).await.unwrap().is_empty(),
        "expired"
    );
    // Revoking cascades to descendants only, once.
    let r = store
        .revoke_identity("root/a/b", "root/a", 50)
        .await
        .unwrap();
    assert_eq!(r, ["root/a/b", "root/a/b/c"]);
    assert!(store
        .revoke_identity("root/a/b", "root", 51)
        .await
        .unwrap()
        .is_empty());
    let c = store.get_identity("root/a/b/c").await.unwrap().unwrap();
    assert_eq!(
        (c.revoked, c.revoked_by.as_deref()),
        (Some(50), Some("root/a"))
    );
    assert!(!c.live(20));
    let a = store.get_identity("root/a").await.unwrap().unwrap();
    assert!(a.live(20) && !a.live(110));
    assert!(store.get_identity("root/nope").await.unwrap().is_none());
    // A revoked name stays taken.
    let e = store
        .create_identity(&mk("root/a/b", "root/a", 8, 60))
        .await
        .unwrap_err();
    assert!(matches!(e, Error::Stale(_)), "{e}");
    // Live children are capped; revoked and expired ones do not count.
    let base = 1000;
    for i in 0..MAX_LIVE_CHILDREN {
        let mut n = mk(&format!("root/ab/w{i}"), "root/ab", 0, base);
        n.digest[..8].copy_from_slice(&i.to_le_bytes());
        n.digest[31] = 0xee;
        store.create_identity(&n).await.unwrap();
    }
    let mut over = mk("root/ab/over", "root/ab", 0xfe, base);
    over.digest[0] = 0xfe;
    let e = store.create_identity(&over).await.unwrap_err();
    assert!(
        matches!(&e, Error::Policy(m) if m.contains(TOO_MANY_CHILDREN_MARKER)),
        "{e}"
    );
    store
        .revoke_identity("root/ab/w0", "root/ab", base)
        .await
        .unwrap();
    store.create_identity(&over).await.unwrap();
    // Once they expire, another may be made.
    let mut later = mk("root/ab/later", "root/ab", 0xfd, base + 200);
    later.digest[0] = 0xfd;
    store.create_identity(&later).await.unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn g(role: &str, refs: &[&str], paths: &[&str]) -> Grants {
        Grants {
            role: role.into(),
            refs: refs.iter().map(|s| s.to_string()).collect(),
            paths: paths.iter().map(|s| s.to_string()).collect(),
            checks: vec!["test".into()],
            review: true,
            spawn: true,
            review_for: false,
        }
    }

    #[test]
    fn patterns_and_paths() {
        assert!(pattern_matches("review/a-*", "review/a-x"));
        assert!(pattern_matches("review/a-*", "review/a-"));
        assert!(!pattern_matches("review/a-*", "review/b"));
        assert!(pattern_matches("main", "main") && !pattern_matches("main", "main2"));
        assert!(pattern_covers("review/*", "review/a-*"));
        assert!(pattern_covers("review/*", "review/a"));
        assert!(!pattern_covers("review/a", "review/*"));
        assert!(!pattern_covers("review/a-*", "review/*"));
        assert!(path_within("src/a.rs", "src") && path_within("src", "src"));
        assert!(!path_within("srcx/a.rs", "src") && !path_within("src", "src/a"));
        assert!(path_within("anything", ""));
        for ok in ["main", "review/*", "review/zen-1-*", "*"] {
            check_ref_pattern(ok).unwrap();
        }
        for bad in ["", "re*view", "**", "a b", "review/a\n"] {
            assert!(check_ref_pattern(bad).is_err(), "{bad:?}");
        }
        assert_eq!(check_path_scope("./src/").unwrap(), "src");
        assert_eq!(check_path_scope(".").unwrap(), "");
        assert!(check_path_scope("../x").is_err());
    }

    /// Grants keep the path rule they were written under, though declared
    /// paths elsewhere now drop empty and `.` components.
    #[test]
    fn a_path_scope_takes_only_the_forms_it_took() {
        for bad in ["src//x", "src/./x", "/src/x", "././src"] {
            assert!(check_path_scope(bad).is_err(), "{bad:?}");
            assert!(!crate::coord::normalize_path(bad).is_empty(), "{bad:?}");
        }
        for (ok, n) in [("src/x", "src/x"), (" ./src/x/ ", "src/x"), ("./", "")] {
            assert_eq!(check_path_scope(ok).unwrap(), n, "{ok:?}");
        }
    }

    #[test]
    fn segments() {
        for ok in ["w1", "worker-17", "0"] {
            check_segment(ok).unwrap();
        }
        for bad in ["", "-a", "A", "a/b", "a_b", "a%", &"x".repeat(49)] {
            assert!(check_segment(bad).is_err(), "{bad:?}");
        }
        assert_eq!(lineage("a/b/c"), ["a", "a/b", "a/b/c"]);
        assert_eq!(lineage("a"), ["a"]);
        assert!(same_line("a", "a/b/c") && same_line("a/b/c", "a/b"));
        assert!(!same_line("a/b", "a/c") && !same_line("a/b", "a/bc"));
    }

    #[test]
    fn narrow_inherits_and_defaults_to_least() {
        let p = g("write", &["review/*"], &["src"]);
        let (c, exp) = narrow(&p, None, &SpawnAsk::default(), 100).unwrap();
        assert_eq!(c.role, "write");
        assert_eq!(c.refs, ["review/*"]);
        assert_eq!(c.paths, ["src"]);
        assert!(c.checks.is_empty() && !c.review && !c.spawn);
        assert_eq!(exp, 100 + DEFAULT_TTL_SECS);
        // The default ttl stops at the parent's expiry.
        let (_, exp) = narrow(&p, Some(200), &SpawnAsk::default(), 100).unwrap();
        assert_eq!(exp, 200);
        let ask = SpawnAsk {
            role: Some("read".into()),
            refs: Some(vec!["review/zen-*".into(), "review/x".into()]),
            paths: Some(vec!["./src/a/".into()]),
            checks: Some(vec![]),
            review: Some(true),
            spawn: Some(false),
            review_for: None,
            ttl: Some(50),
        };
        let (c, exp) = narrow(&p, Some(200), &ask, 100).unwrap();
        assert_eq!(c.role, "read");
        assert_eq!(c.refs, ["review/x", "review/zen-*"]);
        assert_eq!(c.paths, ["src/a"]);
        assert!(c.review);
        assert_eq!(exp, 150);
    }

    /// Each way a child could ask for more than its parent is refused, and
    /// the refusal names the rule.
    #[test]
    fn narrow_refuses_every_widening() {
        let p = Grants {
            role: "write".into(),
            refs: vec!["review/a-*".into()],
            paths: vec!["src".into()],
            checks: vec!["test".into()],
            review: false,
            spawn: false,
            review_for: false,
        };
        let ro = Grants {
            role: "read".into(),
            ..p.clone()
        };
        let cases: Vec<(&Grants, SpawnAsk, &str)> = vec![
            (
                &ro,
                SpawnAsk {
                    role: Some("write".into()),
                    ..Default::default()
                },
                "role",
            ),
            (
                &p,
                SpawnAsk {
                    refs: Some(vec!["review/*".into()]),
                    ..Default::default()
                },
                "refs",
            ),
            (
                &p,
                SpawnAsk {
                    refs: Some(vec!["main".into()]),
                    ..Default::default()
                },
                "refs",
            ),
            (
                &p,
                SpawnAsk {
                    paths: Some(vec!["docs".into()]),
                    ..Default::default()
                },
                "paths",
            ),
            (
                &p,
                SpawnAsk {
                    paths: Some(vec![".".into()]),
                    ..Default::default()
                },
                "paths",
            ),
            (
                &p,
                SpawnAsk {
                    checks: Some(vec!["clippy".into()]),
                    ..Default::default()
                },
                "checks",
            ),
            (
                &p,
                SpawnAsk {
                    review: Some(true),
                    ..Default::default()
                },
                "review",
            ),
            (
                &p,
                SpawnAsk {
                    spawn: Some(true),
                    ..Default::default()
                },
                "spawn",
            ),
            (
                &p,
                SpawnAsk {
                    review_for: Some(true),
                    ..Default::default()
                },
                "review_for",
            ),
            (
                &p,
                SpawnAsk {
                    ttl: Some(101),
                    ..Default::default()
                },
                "expiry",
            ),
        ];
        for (parent, ask, rule) in cases {
            let e = narrow(parent, Some(200), &ask, 100).unwrap_err();
            let Error::Policy(m) = &e else {
                panic!("{rule}: {e}")
            };
            assert!(
                m.starts_with(WIDEN_MARKER) && m.contains(&format!("({rule})")),
                "{rule}: {m}"
            );
        }
        for bad in [
            SpawnAsk {
                ttl: Some(0),
                ..Default::default()
            },
            SpawnAsk {
                ttl: Some(MAX_TTL_SECS + 1),
                ..Default::default()
            },
            SpawnAsk {
                role: Some("admin".into()),
                ..Default::default()
            },
            SpawnAsk {
                refs: Some(vec!["a*b".into()]),
                ..Default::default()
            },
        ] {
            assert!(
                matches!(narrow(&p, None, &bad, 100), Err(Error::Invalid(_))),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn intersect_keeps_the_narrower() {
        let a = g("write", &["review/*"], &[]);
        let b = g("read", &["review/a-*", "main"], &["src"]);
        let i = a.intersect(&b);
        assert_eq!(i.role, "read");
        assert_eq!(i.refs, ["review/a-*"]);
        assert_eq!(i.paths, ["src"]);
        let disjoint = g("write", &["main"], &["docs"]).intersect(&g("write", &["dev"], &["src"]));
        assert_eq!(disjoint.refs, [NOTHING]);
        assert!(!disjoint.ref_allowed("main") && !disjoint.ref_allowed("dev"));
        assert!(!disjoint.path_allowed("src/a") && !disjoint.path_allowed("docs"));
        let none = Grants {
            checks: vec![],
            review: false,
            spawn: false,
            ..g("write", &[], &[])
        };
        let i = g("write", &[], &[]).intersect(&none);
        assert!(i.checks.is_empty() && !i.review && !i.spawn);
    }

    #[tokio::test]
    async fn memory_store_keeps_the_contract() {
        check_identity_contract(&MemoryIdentityStore::new()).await;
    }
}
