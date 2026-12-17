//! Whether landing a changeset would put back what a recent change replaced.
//!
//! The usual cause is an old copy of a file committed on a new base: the land
//! is clean, because nobody else changed the file since, and it silently
//! reverts landed work. The answer is a hint for a warning, never a refusal:
//! most reverts are meant.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use leep_core::api::{Undo, UndoneChange, UndoesResponse};
use leep_core::{ChangesetId, Error, Hash, Result};
use similar::{Algorithm, DiffTag};

use crate::indexing::Freshness;
use crate::sessions::title_of;
use crate::{LogParams, Repo};

/// Files of the land looked at, and changes to each looked back over.
const MAX_PATHS: usize = 100;
const MAX_BACK: usize = 20;
/// Larger files are compared by content only.
const MAX_FILE: u64 = 512 * 1024;
const BUDGET: Duration = Duration::from_secs(2);
const DIFF_TIMEOUT: Duration = Duration::from_millis(100);
/// Shorter lines (braces, blanks) recur everywhere and say nothing.
const MIN_LINE: usize = 8;
/// Fewest lines put back, and the share of the earlier change they must be.
const MIN_LINES: usize = 4;
const MIN_PERCENT: usize = 80;

type Lines = HashMap<String, usize>;

/// The lines a change added to a file and the ones it removed.
#[derive(Default)]
struct Delta {
    added: Lines,
    removed: Lines,
}

impl Delta {
    fn of(old: &str, new: &str) -> Delta {
        let (a, b): (Vec<&str>, Vec<&str>) = (old.lines().collect(), new.lines().collect());
        let deadline = Instant::now().checked_add(DIFF_TIMEOUT);
        let ops = similar::capture_diff_slices_deadline(Algorithm::Myers, &a, &b, deadline);
        let mut d = Delta::default();
        for op in ops {
            let (tag, old, new) = op.as_tag_tuple();
            if tag != DiffTag::Equal {
                count(&mut d.removed, &a[old]);
                count(&mut d.added, &b[new]);
            }
        }
        d
    }

    /// Whether `self` takes back (nearly) all of `earlier`: removes what it
    /// added and restores what it removed.
    fn takes_back(&self, earlier: &Delta) -> bool {
        let gone = common(&self.removed, &earlier.added);
        let back = common(&self.added, &earlier.removed);
        let all: usize = earlier.added.values().chain(earlier.removed.values()).sum();
        (gone > 0 || earlier.added.is_empty())
            && (back > 0 || earlier.removed.is_empty())
            && gone + back >= MIN_LINES
            && (gone + back) * 100 >= all * MIN_PERCENT
    }
}

fn count(into: &mut Lines, lines: &[&str]) {
    for l in lines.iter().map(|l| l.trim()) {
        if l.len() >= MIN_LINE {
            *into.entry(l.to_string()).or_default() += 1;
        }
    }
}

fn common(a: &Lines, b: &Lines) -> usize {
    a.iter()
        .filter_map(|(l, n)| b.get(l).map(|m| n.min(m)))
        .sum()
}

impl Repo {
    /// The files `id` would put back, or nearly, to what they were before a
    /// recent change on `target_ref`, were it landed there.
    pub async fn undoes(
        &self,
        id: ChangesetId,
        target_ref: &str,
        freshness: Freshness,
    ) -> Result<UndoesResponse> {
        let head = self
            .meta()
            .get_ref(target_ref)
            .await?
            .ok_or_else(|| Error::NotFound(format!("ref {target_ref:?}")))?;
        let mut out = UndoesResponse::default();
        let Some(base) = self.merge_base(id, head).await? else {
            return Ok(out);
        };
        // On a branch, taking back one's own last commit is ordinary work:
        // only what `main` holds counts there.
        let since = match self.meta().get_ref("main").await? {
            Some(main) if target_ref != "main" => match self.merge_base(base, main).await? {
                Some(b) => b,
                None => return Ok(out),
            },
            _ => base,
        };
        let stop = Instant::now() + BUDGET;
        let diff = self
            .diff_page(Some(base), id, "", None, Some(MAX_PATHS), None)
            .await?;
        out.truncated = diff.next.is_some();
        for e in diff.entries {
            // A new file puts nothing back; a deletion says so itself.
            let (Some(old), Some(new)) = (e.old, e.new) else {
                continue;
            };
            let params = LogParams {
                path: Some(e.path.as_str().to_string()),
                ..LogParams::default()
            };
            let log = self
                .log_page_indexed(since, &params, MAX_BACK, None, freshness)
                .await?
                .value
                .entries;
            let mine = self.delta(Some((old.content, old.size)), (new.content, new.size));
            let mine = mine.await?;
            let mut passed = Vec::new();
            let mut undone = Vec::new();
            let mut exact = false;
            for info in log {
                if Instant::now() >= stop {
                    out.truncated = true;
                    break;
                }
                let before = match info.changeset.parents.first() {
                    Some(p) => self.file_at(self.root_tree(*p).await?, &e.path).await?,
                    None => None,
                };
                let this = UndoneChange {
                    changeset: info.id,
                    title: title_of(&info.changeset.message),
                };
                if let Some(b) = &before {
                    if (b.content, b.kind) == (new.content, new.kind) {
                        // Everything since is undone with it.
                        passed.push(this);
                        undone = std::mem::take(&mut passed);
                        exact = true;
                        break;
                    }
                }
                let after = self.file_at(info.root_tree, &e.path).await?;
                if let (Some(mine), Some(a)) = (&mine, after) {
                    let before = before.map(|b| (b.content, b.size));
                    let theirs = self.delta(before, (a.content, a.size)).await?;
                    if theirs.is_some_and(|t| mine.takes_back(&t)) {
                        undone.push(this.clone());
                    }
                }
                passed.push(this);
            }
            if !undone.is_empty() {
                out.undoes.push(Undo {
                    path: e.path,
                    exact,
                    changes: undone,
                });
            }
            if out.truncated && Instant::now() >= stop {
                break;
            }
        }
        Ok(out)
    }

    /// What changed between two versions of a file; `None` unless both are
    /// text of a moderate size.
    async fn delta(
        &self,
        old: Option<(Hash, u64)>,
        new: (Hash, u64),
    ) -> Result<Option<Delta>> {
        if old.is_some_and(|o| o.1 > MAX_FILE) || new.1 > MAX_FILE {
            return Ok(None);
        }
        let hashes: Vec<Hash> = old.iter().map(|o| o.0).chain([new.0]).collect();
        let mut texts = Vec::with_capacity(2);
        for bytes in self.read_contents(&hashes).await? {
            match bytes.map(|b| String::from_utf8(b.to_vec())) {
                Some(Ok(t)) if !t.contains('\0') => texts.push(t),
                _ => return Ok(None),
            }
        }
        let new = texts.pop().unwrap_or_default();
        let old = texts.pop().unwrap_or_default();
        tokio::task::spawn_blocking(move || Some(Delta::of(&old, &new)))
            .await
            .map_err(|e| Error::Other(format!("undo diff task failed: {e}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{commit, repo};

    fn body(tag: &str, n: usize) -> String {
        (0..n).map(|i| format!("line {tag} number {i}\n")).collect()
    }

    async fn ask(r: &Repo, id: ChangesetId, on: &str) -> Vec<(String, bool, Vec<ChangesetId>)> {
        let got = r.undoes(id, on, Freshness::Legacy).await.unwrap();
        assert!(!got.truncated);
        got.undoes
            .into_iter()
            .map(|u| {
                let ids = u.changes.iter().map(|c| c.changeset).collect();
                (u.path.to_string(), u.exact, ids)
            })
            .collect()
    }

    /// `main` at: f made, f changed twice, another file changed.
    async fn history(r: &Repo) -> [ChangesetId; 4] {
        let (a, b) = (body("a", 6), body("b", 6));
        let one = commit(r, &[], &[("f", Some(&a)), ("g", Some("g\n"))], "one").await;
        let two = commit(r, &[one], &[("f", Some(&(a.clone() + &b)))], "two\n\nwhy").await;
        let three = commit(r, &[two], &[("f", Some(&(a + &b + "a last line\n")))], "three").await;
        let four = commit(r, &[three], &[("g", Some("g2\n"))], "four").await;
        r.land(four, "main").await.unwrap();
        [one, two, three, four]
    }

    #[tokio::test]
    async fn an_old_copy_of_a_file_names_every_change_it_undoes() {
        let r = repo();
        let [_, two, three, four] = history(&r).await;
        let stale = commit(&r, &[four], &[("f", Some(&body("a", 6)))], "mine").await;
        assert_eq!(
            ask(&r, stale, "main").await,
            [("f".to_string(), true, vec![three, two])]
        );
        let got = r.undoes(stale, "main", Freshness::Legacy).await.unwrap();
        assert_eq!(got.undoes[0].changes[1].title, "two");
    }

    #[tokio::test]
    async fn an_old_copy_with_an_edit_is_found_by_its_lines() {
        let r = repo();
        let [_, two, _, four] = history(&r).await;
        let edited = body("a", 6) + "something of my own\n";
        let stale = commit(&r, &[four], &[("f", Some(&edited))], "mine").await;
        // "three" added one line, too few to say.
        assert_eq!(
            ask(&r, stale, "main").await,
            [("f".to_string(), false, vec![two])]
        );
    }

    #[tokio::test]
    async fn ordinary_work_is_quiet() {
        let r = repo();
        let [_, _, three, four] = history(&r).await;
        let f = body("a", 6) + &body("b", 6) + "a last line\n";
        for (name, change) in [
            ("add", ("f", Some(f.clone() + &body("c", 9)))),
            ("edit", ("f", Some(f.replace("number 3", "number three")))),
            ("new", ("h", Some("g\n".to_string()))),
            ("delete", ("f", None)),
        ] {
            let c = commit(&r, &[four], &[(change.0, change.1.as_deref())], name).await;
            assert_eq!(ask(&r, c, "main").await, [], "{name}");
        }
        // Based before a change, it cannot undo it: the land keeps both.
        let old = commit(&r, &[three], &[("h", Some("h\n"))], "old base").await;
        assert_eq!(ask(&r, old, "main").await, []);
        // Already landed.
        assert_eq!(ask(&r, four, "main").await, []);
    }

    #[tokio::test]
    async fn on_a_branch_only_what_main_holds_counts() {
        let r = repo();
        let [_, two, three, four] = history(&r).await;
        let f = body("a", 6) + &body("b", 6) + "a last line\n";
        let w = commit(&r, &[four], &[("f", Some(&(f.clone() + &body("w", 9))))], "try").await;
        r.land(w, "review/x").await.unwrap();
        let back = commit(&r, &[w], &[("f", Some(&f))], "no, back").await;
        assert_eq!(ask(&r, back, "review/x").await, []);
        let stale = commit(&r, &[w], &[("f", Some(&body("a", 6)))], "stale").await;
        assert_eq!(
            ask(&r, stale, "review/x").await,
            [("f".to_string(), true, vec![three, two])]
        );
        assert!(matches!(
            r.undoes(stale, "nope", Freshness::Legacy).await,
            Err(Error::NotFound(_))
        ));
    }
}
