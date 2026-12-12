//! Identity lineage (ADR 0112): a delegated identity is named
//! `<parent>/<name>`, so an identity's ancestors and descendants are read
//! from its name alone, with no store lookup.
//!
//! The review policy uses it to refuse a verdict from an identity on work
//! of its own family: an orchestrator approving the change of a worker it
//! started is the author approving itself.

use std::fmt;

/// How a reviewer is related to a changeset's author, by name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Relation {
    /// The same identity.
    Itself,
    /// The reviewer spawned the author, directly or not.
    Ancestor,
    /// The author spawned the reviewer, directly or not.
    Descendant,
    /// Both have the same parent (never true of two root identities).
    Sibling,
}

impl Relation {
    /// The rule name a refusal carries.
    pub fn rule(self) -> &'static str {
        match self {
            Relation::Itself => "self",
            Relation::Ancestor => "ancestor",
            Relation::Descendant => "descendant",
            Relation::Sibling => "sibling",
        }
    }
}

impl fmt::Display for Relation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.rule())
    }
}

/// `name`'s ancestors, root first: `a/b/c` gives `a`, `a/b`.
pub fn ancestors(name: &str) -> Vec<&str> {
    name.match_indices('/').map(|(i, _)| &name[..i]).collect()
}

/// `name`'s lineage, root first and ending with `name` itself.
pub fn lineage(name: &str) -> Vec<&str> {
    let mut v = ancestors(name);
    v.push(name);
    v
}

/// The parent of `name`, `None` for a root identity.
pub fn parent(name: &str) -> Option<&str> {
    name.rfind('/').map(|i| &name[..i])
}

/// How `reviewer` is related to `author`, or `None` when they are not
/// family. Siblings are reported only when `siblings` is set.
pub fn relation(reviewer: &str, author: &str, siblings: bool) -> Option<Relation> {
    let under =
        |a: &str, b: &str| a.len() > b.len() && a.starts_with(b) && a[b.len()..].starts_with('/');
    if reviewer == author {
        Some(Relation::Itself)
    } else if under(author, reviewer) {
        Some(Relation::Ancestor)
    } else if under(reviewer, author) {
        Some(Relation::Descendant)
    } else if siblings && parent(reviewer).is_some() && parent(reviewer) == parent(author) {
        Some(Relation::Sibling)
    } else {
        None
    }
}

/// Stable text in a refused verdict or review request; the server maps it
/// to [`crate::api::error_code::REVIEW_LINEAGE`].
pub const REVIEW_LINEAGE_MARKER: &str = "may not review a changeset created by";

/// The refusal text for `reviewer` reviewing `author`'s changeset: names
/// the rule that matched.
pub fn refusal(reviewer: &str, author: &str, rel: Relation) -> String {
    let who = match rel {
        Relation::Itself => "itself".to_string(),
        Relation::Ancestor => format!("its descendant {author:?}"),
        Relation::Descendant => format!("its ancestor {author:?}"),
        Relation::Sibling => format!("its sibling {author:?}"),
    };
    format!(
        "{reviewer:?} {REVIEW_LINEAGE_MARKER} {who} (review lineage rule: {})",
        rel.rule()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ancestors_come_from_the_name() {
        assert_eq!(ancestors("a"), Vec::<&str>::new());
        assert_eq!(ancestors("a/b/c"), vec!["a", "a/b"]);
        assert_eq!(lineage("a/b"), vec!["a", "a/b"]);
        assert_eq!(parent("a/b/c"), Some("a/b"));
        assert_eq!(parent("a"), None);
    }

    #[test]
    fn relations() {
        assert_eq!(relation("a", "a", false), Some(Relation::Itself));
        assert_eq!(relation("a", "a/b", false), Some(Relation::Ancestor));
        assert_eq!(relation("a", "a/b/c", false), Some(Relation::Ancestor));
        assert_eq!(relation("a/b/c", "a", false), Some(Relation::Descendant));
        assert_eq!(relation("a/b", "a/c", false), None);
        assert_eq!(relation("a/b", "a/c", true), Some(Relation::Sibling));
        // Cousins and unrelated roots are not family, siblings or not.
        assert_eq!(relation("a/b/x", "a/c/y", true), None);
        assert_eq!(relation("a", "b", true), None);
        // A name that merely starts with another is not its child.
        assert_eq!(relation("zen", "zen-2", true), None);
        assert_eq!(relation("zen-2", "zen", true), None);
        assert_eq!(relation("zen", "zen-2/w", true), None);
    }

    #[test]
    fn refusals_name_the_rule() {
        let t = refusal("o", "o/w", Relation::Ancestor);
        assert!(t.contains(REVIEW_LINEAGE_MARKER), "{t}");
        assert!(t.ends_with("(review lineage rule: ancestor)"), "{t}");
        assert!(t.contains("its descendant \"o/w\""), "{t}");
        let t = refusal("a", "a", Relation::Itself);
        assert!(t.contains("created by itself"), "{t}");
    }
}
