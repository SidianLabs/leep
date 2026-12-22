//! Per-directory `OWNERS` files (ADR 0011).
//!
//! One owner name per line (a token name), `#` starts a comment, blank lines
//! are ignored and a line `noparent` stops inheritance from ancestor
//! directories. The owners of a path are the union over its directory and
//! every ancestor up to the first `noparent` or the root.
//!
//! A line `carry identical` or `carry merged` says how review verdicts carry
//! to a re-committed change of the directory's files (ADR 0092).
//! `carry identical` keeps carrying to identical changes only, never to a
//! rebase or union (ADR 0089). On the owners walk the strictest line wins:
//! `carry identical` in any file, else the nearest `carry merged`, so a
//! subdirectory can tighten its ancestors' rule, never loosen it. It can
//! only make carrying stricter than the server's other rules, never looser.
//!
//! Owners are always read from a tree the caller names (the target ref's
//! head), never from the change being judged, so a change cannot grant itself
//! ownership. A path no file covers has no owners.

use std::collections::{BTreeSet, HashMap};

use leep_core::review::OWNERS_FILE;
use leep_core::{ChangesetId, Error, FileChange, FileKind, Hash, RepoPath, Result};

use crate::Repo;

/// Largest `OWNERS` file read, in bytes.
const MAX_OWNERS_BYTES: u64 = 1024 * 1024;

/// How verdicts carry to the files under an `OWNERS` file that says so
/// (ADR 0092).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum CarryDirective {
    /// `carry identical`: only an identical change carries a verdict.
    Identical,
    /// `carry merged`: the server's rebase and unions carry too, where the
    /// ref and the policy file allow them (the default).
    Merged,
}

impl CarryDirective {
    /// The line that states it.
    pub fn line(self) -> &'static str {
        match self {
            CarryDirective::Identical => "carry identical",
            CarryDirective::Merged => "carry merged",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OwnersFile {
    pub owners: BTreeSet<String>,
    pub noparent: bool,
    /// The file's `carry` line; with both, `carry identical`, the stricter.
    pub carry: Option<CarryDirective>,
    /// Lines whose first word is `carry`, in any ASCII case, that are no
    /// exact directive (`carry identically`, `Carry identical`), as written
    /// after trimming. Never owner names: a typo must not silently leave
    /// the directory on the default rule while naming a principal nobody
    /// is.
    pub unknown: Vec<String>,
    /// Lines shaped like CODEOWNERS rules (`* alice bob`, `/docs/ @team`,
    /// a lone `*`), as written after trimming. They stay names, as they
    /// always were, so reading a file never loosens who owns what; a land
    /// that writes one is refused instead, since no principal has such a
    /// name and the directory could never be approved.
    pub patterns: Vec<String>,
}

/// Whether `line`, read as an owner name, is a CODEOWNERS-style rule: a
/// path pattern followed by owners (`* alice bob`, `*.rs alice`,
/// `/docs/ @team`), `@handles` beside other words, or a lone `*`. A
/// name of several words (`ci bot`) is none of these.
fn pattern_shaped(line: &str) -> bool {
    let words: Vec<&str> = line.split_whitespace().collect();
    match words[..] {
        ["*"] => true,
        [first, _, ..] => {
            first.contains(['*', '?', '['])
                || first.starts_with('/')
                || words.iter().any(|w| w.starts_with('@'))
        }
        _ => false,
    }
}

/// An `OWNERS` line a land onto a review-protected ref refuses, each as
/// `path: "line"`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BadOwnersLine {
    /// Starts with `carry` but is no directive (ADR 0092).
    Carry(String),
    /// Shaped like a CODEOWNERS rule ([`OwnersFile::patterns`]).
    Pattern(String),
}

/// Parse the text of one `OWNERS` file. Never fails: a line is a name unless
/// it is blank, a comment, `noparent`, a `carry` directive or another line
/// whose first word is `carry` in any ASCII case (kept in `unknown`).
pub fn parse_owners(text: &str) -> OwnersFile {
    let mut f = OwnersFile::default();
    for line in text.trim_start_matches('\u{feff}').lines() {
        let line = line.split('#').next().unwrap_or("").trim();
        match line {
            "" => {}
            "noparent" => f.noparent = true,
            "carry identical" => f.carry = Some(CarryDirective::Identical),
            "carry merged" => {
                f.carry.get_or_insert(CarryDirective::Merged);
            }
            line if line
                .split_whitespace()
                .next()
                .is_some_and(|w| w.eq_ignore_ascii_case("carry")) =>
            {
                f.unknown.push(line.to_string());
            }
            name => {
                if pattern_shaped(name) {
                    f.patterns.push(name.to_string());
                }
                f.owners.insert(name.to_string());
            }
        }
    }
    f
}

/// Directories of `path` from the deepest up to the root (`""`).
fn ancestor_dirs(path: &RepoPath) -> Vec<&str> {
    let mut dirs = Vec::new();
    let mut cur = path.parent();
    while let Some(d) = cur {
        dirs.push(d);
        cur = d.rsplit_once('/').map(|(p, _)| p);
    }
    dirs.push("");
    dirs
}

/// Resolves owners against one tree, reading each directory's file once.
pub struct OwnersResolver<'a> {
    repo: &'a Repo,
    /// The head and its root: each read is under the head (ADR 0069).
    tree: Option<(ChangesetId, Hash)>,
    files: HashMap<String, Option<OwnersFile>>,
}

impl<'a> OwnersResolver<'a> {
    /// Owners as of `head`'s tree; with no head nothing has owners.
    pub async fn new(repo: &'a Repo, head: Option<ChangesetId>) -> Result<Self> {
        let tree = match head {
            Some(h) => Some((h, repo.root_tree(h).await?)),
            None => None,
        };
        Ok(OwnersResolver {
            repo,
            tree,
            files: HashMap::new(),
        })
    }

    async fn file_in(&mut self, dir: &str) -> Result<Option<&OwnersFile>> {
        if !self.files.contains_key(dir) {
            let parsed = self.read(dir).await?;
            self.files.insert(dir.to_string(), parsed);
        }
        Ok(self.files[dir].as_ref())
    }

    async fn read(&self, dir: &str) -> Result<Option<OwnersFile>> {
        let Some((head, tree)) = self.tree else {
            return Ok(None);
        };
        let name = if dir.is_empty() {
            OWNERS_FILE.to_string()
        } else {
            format!("{dir}/{OWNERS_FILE}")
        };
        let path = RepoPath::new(name.clone())?;
        let Some(info) = Repo::under(&[head], Box::pin(self.repo.file_at(tree, &path))).await?
        else {
            return Ok(None);
        };
        // A symlink's content is its target, not a list of owners.
        if info.kind == FileKind::Symlink {
            return Ok(None);
        }
        if info.size > MAX_OWNERS_BYTES {
            return Err(Error::Invalid(format!(
                "{name} is {} bytes; the limit is {MAX_OWNERS_BYTES}",
                info.size
            )));
        }
        let data = self
            .repo
            .read_content(&info.content)
            .await?
            .ok_or_else(|| Error::Storage(format!("blob {} missing for {name}", info.content)))?;
        Ok(Some(parse_owners(&String::from_utf8_lossy(&data))))
    }

    /// Owners of `path`, sorted; empty when no `OWNERS` file covers it.
    pub async fn owners_of(&mut self, path: &RepoPath) -> Result<BTreeSet<String>> {
        let mut owners = BTreeSet::new();
        for dir in ancestor_dirs(path) {
            if let Some(f) = self.file_in(dir).await? {
                owners.extend(f.owners.iter().cloned());
                if f.noparent {
                    break;
                }
            }
        }
        Ok(owners)
    }

    /// The `OWNERS` files whose names make up [`Self::owners_of`] for
    /// `path`, deepest first: those on the walk up to the first `noparent`
    /// that name an owner. Lets a refusal say which rule matched.
    pub async fn owners_files_of(&mut self, path: &RepoPath) -> Result<Vec<String>> {
        let mut files = Vec::new();
        for dir in ancestor_dirs(path) {
            if let Some(f) = self.file_in(dir).await? {
                if !f.owners.is_empty() {
                    files.push(if dir.is_empty() {
                        OWNERS_FILE.to_string()
                    } else {
                        format!("{dir}/{OWNERS_FILE}")
                    });
                }
                if f.noparent {
                    break;
                }
            }
        }
        Ok(files)
    }

    /// The `carry` directive for `path` and the `OWNERS` file that states
    /// it, the strictest on the owners walk (deepest first, up to the first
    /// `noparent` or the root): `carry identical` anywhere on the walk wins,
    /// named by the deepest file saying it, so a subdirectory can tighten
    /// its ancestors' rule but never loosen it; otherwise the nearest
    /// `carry merged`. `None` when no file on the walk has a `carry` line.
    pub async fn carry_of(&mut self, path: &RepoPath) -> Result<Option<(CarryDirective, String)>> {
        let mut merged = None;
        for dir in ancestor_dirs(path) {
            if let Some(f) = self.file_in(dir).await? {
                let file = || {
                    if dir.is_empty() {
                        OWNERS_FILE.to_string()
                    } else {
                        format!("{dir}/{OWNERS_FILE}")
                    }
                };
                match f.carry {
                    Some(CarryDirective::Identical) => {
                        return Ok(Some((CarryDirective::Identical, file())));
                    }
                    Some(CarryDirective::Merged) if merged.is_none() => {
                        merged = Some((CarryDirective::Merged, file()));
                    }
                    _ => {}
                }
                if f.noparent {
                    break;
                }
            }
        }
        Ok(merged)
    }
}

impl Repo {
    /// The first `OWNERS` line `id` writes that a land onto a
    /// review-protected ref refuses, so the land can say which: a line that
    /// starts with `carry` but is no directive (ADR 0092), since a
    /// misspelled `carry identical` would otherwise leave the directory on
    /// the looser default unnoticed, or a CODEOWNERS-style rule, which would
    /// read as one owner name nobody has. A file's `carry` line is named
    /// before its patterns. Reads only the `OWNERS` files `id` adds or
    /// modifies (not symlinks), each at most [`MAX_OWNERS_BYTES`].
    pub async fn bad_owners_line(&self, id: ChangesetId) -> Result<Option<BadOwnersLine>> {
        let cs = self.get_changeset(id).await?;
        for (path, change) in &cs.changes {
            let FileChange::Modify {
                content,
                kind,
                size,
            } = change
            else {
                continue;
            };
            if path.file_name() != OWNERS_FILE || *kind == FileKind::Symlink {
                continue;
            }
            if *size > MAX_OWNERS_BYTES {
                // Refused like the rest of a land check (422), not as a
                // malformed request.
                return Err(Error::Policy(format!(
                    "{path} is {size} bytes; the limit is {MAX_OWNERS_BYTES}"
                )));
            }
            let data = self
                .read_content(content)
                .await?
                .ok_or_else(|| Error::Storage(format!("blob {content} missing for {path}")))?;
            let f = parse_owners(&String::from_utf8_lossy(&data));
            if let Some(line) = f.unknown.into_iter().next() {
                return Ok(Some(BadOwnersLine::Carry(format!("{path}: {line:?}"))));
            }
            if let Some(line) = f.patterns.into_iter().next() {
                return Ok(Some(BadOwnersLine::Pattern(format!("{path}: {line:?}"))));
            }
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(f: &OwnersFile) -> Vec<&str> {
        f.owners.iter().map(String::as_str).collect()
    }

    #[test]
    fn parses_names_comments_blanks_and_noparent() {
        let f = parse_owners(
            "# who reviews this\nalice\n\n  bob  # second\r\n#carol\nnoparent\nalice\n",
        );
        assert_eq!(names(&f), ["alice", "bob"]);
        assert!(f.noparent);
        assert!(!parse_owners("alice\n").noparent);
        assert_eq!(parse_owners(""), OwnersFile::default());
        assert_eq!(names(&parse_owners("\u{feff}dave")), ["dave"]);
    }

    #[test]
    fn noparent_is_a_whole_line() {
        let f = parse_owners("noparent-team\nno parent\n");
        assert!(!f.noparent);
        assert_eq!(names(&f), ["no parent", "noparent-team"]);
    }

    #[test]
    fn names_may_contain_spaces_but_not_hashes() {
        assert_eq!(
            names(&parse_owners("ci bot\nweird#name\n")),
            ["ci bot", "weird"]
        );
    }

    /// CODEOWNERS habits are kept as the names they always read as, so an
    /// existing file never loosens, and listed so a land can refuse them.
    #[test]
    fn codeowners_rules_are_listed_but_names_with_spaces_are_not() {
        let f = parse_owners(
            "* alice bob\n*.rs carol\n/docs/ @team\nalice @bob\n*\nci bot\nalice\n\
             orch/c4\nnoparent # * x\n",
        );
        assert_eq!(
            f.patterns,
            [
                "* alice bob",
                "*.rs carol",
                "/docs/ @team",
                "alice @bob",
                "*"
            ]
        );
        assert!(f.owners.contains("* alice bob") && f.owners.contains("ci bot"));
        assert!(f.noparent);
        assert!(parse_owners("ci bot\nalice\norch/c4\n").patterns.is_empty());
    }

    #[test]
    fn carry_directives_are_whole_lines_and_identical_wins() {
        let f = parse_owners("alice\ncarry identical  # strict\n");
        assert_eq!(names(&f), ["alice"]);
        assert_eq!(f.carry, Some(CarryDirective::Identical));
        assert_eq!(
            parse_owners("carry merged\n").carry,
            Some(CarryDirective::Merged)
        );
        for both in [
            "carry merged\ncarry identical\n",
            "carry identical\ncarry merged\n",
        ] {
            assert_eq!(parse_owners(both).carry, Some(CarryDirective::Identical));
        }
        // Any other line starting with the word `carry` is no name and no
        // directive: a misspelling the land check refuses.
        let f = parse_owners(
            "carry\ncarry identically\ncarry  merged\ncarry\tmerged\ncarrying\n\
             Carry identical\nCARRY merged\n",
        );
        assert_eq!(f.carry, None);
        assert_eq!(names(&f), ["carrying"]);
        assert_eq!(
            f.unknown,
            [
                "carry",
                "carry identically",
                "carry  merged",
                "carry\tmerged",
                "Carry identical",
                "CARRY merged"
            ]
        );
        for d in [CarryDirective::Identical, CarryDirective::Merged] {
            assert_eq!(parse_owners(d.line()).carry, Some(d));
        }
    }

    #[test]
    fn ancestor_dirs_run_deepest_first() {
        let p = RepoPath::new("a/b/c.rs").unwrap();
        assert_eq!(ancestor_dirs(&p), ["a/b", "a", ""]);
        let p = RepoPath::new("top.rs").unwrap();
        assert_eq!(ancestor_dirs(&p), [""]);
    }
}
