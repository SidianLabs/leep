//! Notices a land was forced past, per agent session, so that the same
//! notice does not stop every later land. A check that stops each round
//! for what the agent already weighed teaches a script to always force,
//! which defeats it.

use leep_core::api::Notice;
use serde_json::json;

use super::session::{principal, word};
use super::ToolResult;
use crate::Server;

/// Notices remembered as forced past; the oldest is forgotten first, and
/// then stops a land again.
pub(crate) const MAX_PASSED: usize = 512;

/// What makes a notice the same one again: all of it but the words an
/// agent may reword (the title) and the similarity those give. Another
/// file, session, changeset or count is another notice, and stops.
fn same(n: &Notice) -> Notice {
    let mut k = n.clone();
    k.untrusted.title.clear();
    k.similarity = None;
    k
}

/// One notice as the line after an answer names it: only what the server
/// vouches for; the paths stay in the fenced rows of the notices.
fn named(n: &Notice) -> String {
    let mut s = format!("[{}]", word(&n.level));
    if let Some(c) = n.changeset {
        s.push_str(&format!(" changeset {c}"));
    }
    if let Some(id) = n.session {
        s.push_str(&format!(" session #{id}"));
    }
    if let Some(p) = &n.principal {
        s.push_str(&format!(" of {}", principal(p)));
    }
    s
}

impl Server {
    fn session_key(&self) -> String {
        self.agent_session().unwrap_or_default()
    }

    /// `force` took a land past `notices`: they stop no later land of this
    /// agent session.
    pub(super) fn forced_past(&self, notices: &[Notice]) {
        let s = self.session_key();
        let mut passed = self.passed.lock().unwrap();
        for n in notices {
            passed.insert((s.clone(), same(n)), ());
        }
    }

    /// Whether this agent session forced a land past `n` before.
    pub(super) fn was_forced_past(&self, n: &Notice) -> bool {
        let key = (self.session_key(), same(n));
        self.passed.lock().unwrap().get(&key).is_some()
    }

    /// `notices` would have stopped this call's land and were forced past
    /// before: the answer says so after it ([`Server::with_passed`]).
    pub(super) fn passed_over(&self, notices: Vec<Notice>) {
        let mut now = self.passed_now.lock().unwrap();
        for n in notices {
            if !now.contains(&n) {
                now.push(n);
            }
        }
    }

    /// Run a land tool's `call`, its answer saying what it passed over.
    pub(super) fn landing(&self, call: impl FnOnce() -> ToolResult) -> ToolResult {
        self.passed_now.lock().unwrap().clear();
        self.with_passed(call())
    }

    /// `out`, the answer of a land tool, with the notices it passed over
    /// ([`Server::passed_over`]): a field `passed_over` and one line after
    /// the answer.
    pub(super) fn with_passed(&self, out: ToolResult) -> ToolResult {
        let passed = std::mem::take(&mut *self.passed_now.lock().unwrap());
        let Ok(mut o) = out else {
            return out;
        };
        if passed.is_empty() {
            return Ok(o);
        }
        let names: Vec<String> = passed.iter().map(named).collect();
        if let Some(s) = o.structured.as_mut().and_then(|s| s.as_object_mut()) {
            s.insert("passed_over".into(), json!(names));
        }
        let line = format!(
            "Not stopped for {} notice(s) this session forced a land past before: {}. A new \
             notice, or one about another file, session or change, still stops a land.",
            passed.len(),
            names.join("; ")
        );
        Ok(o.with_item(Some(line)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reworded_title_is_the_same_notice_and_another_path_is_not() {
        let n: Notice = serde_json::from_value(json!({
            "level": "claimed", "session": 7, "principal": "bob",
            "untrusted": { "title": "fix a", "path": "a.rs", "other_path": "a.rs" }
        }))
        .unwrap();
        let mut reworded = n.clone();
        reworded.untrusted.title = "fix a, again".into();
        assert_eq!(same(&n), same(&reworded));
        let mut other = n.clone();
        other.untrusted.other_path = Some("b.rs".into());
        assert_ne!(same(&n), same(&other));
        assert_eq!(named(&n), "[claimed] session #7 of bob");
    }
}
