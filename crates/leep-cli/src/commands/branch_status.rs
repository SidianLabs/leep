//! `leep branch --status`: what the target ref holds of every branch, read
//! with `POST /v1/ref-status` (ADR 0153). It only reads, and never says a
//! branch may be deleted: `leep branch -d NAME` checks again.

use leep_core::api::{
    HeldState, RefStatus, RefStatusRequest, ReviewRequestState, FEATURE_REF_STATUS, MAX_REF_STATUS,
};
use leep_core::outln;
use leep_core::refname::is_tag;

use super::clone::DEFAULT_REF;
use super::{print_json, Ctx};
use crate::error::{CliError, Result};
use crate::fmt::{one_line, plural, short, utc_time};

/// The text state column, in the order the list is sorted.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Class {
    Landed,
    Partly,
    Reverted,
    Maybe,
    Open,
    Unchecked,
}

impl Class {
    const ALL: [Class; 6] = [
        Class::Landed,
        Class::Partly,
        Class::Reverted,
        Class::Maybe,
        Class::Open,
        Class::Unchecked,
    ];

    fn label(self) -> &'static str {
        match self {
            Class::Landed => "landed",
            Class::Partly => "partly",
            Class::Reverted => "reverted",
            Class::Maybe => "maybe",
            Class::Open => "open",
            Class::Unchecked => "unchecked",
        }
    }

    fn summary(self) -> &'static str {
        match self {
            Class::Maybe => "maybe landed",
            Class::Unchecked => "not checked",
            c => c.label(),
        }
    }
}

/// One branch as the server answered it. `status` is `None` when this build
/// cannot read the answer (a newer server's state, say); it then shows as
/// not known, never as landed.
struct Row {
    name: String,
    status: Option<RefStatus>,
    raw: serde_json::Value,
    /// The time limit cut this entry (its state or its file comparison).
    cut: bool,
}

/// The answers for all the branches asked, merged over pages.
struct Answer {
    head: Option<serde_json::Value>,
    complete: bool,
    copies_looked_up: bool,
    requests_read: bool,
    /// A page whose review requests the time limit may have cut: not
    /// complete and the requests not read. The answer cannot tell a cut
    /// read from a failed one there, so it counts as cut. Its rows that
    /// are not asked again never have their requests read, so it stays.
    requests_cut: bool,
    rows: Vec<Row>,
    /// Said under the summary, such as why a second ask failed.
    notes: Vec<String>,
}

pub fn branch_status(ctx: &Ctx, target: Option<&str>) -> Result<i32> {
    let features = ctx.client.server_features()?;
    if !features.iter().any(|f| f == FEATURE_REF_STATUS) {
        return Err(CliError::user(
            "this server is too old for `leep branch --status`; nothing was listed",
        )
        .with_hint("`leep branch -d NAME` checks one branch and deletes it only if it landed"));
    }
    let refs = ctx.client.refs()?.refs;
    // `main` when the server has it, as `leep clone` takes; else the
    // working copy's target.
    let target = match target {
        Some(t) => t.to_string(),
        None if refs.contains_key(DEFAULT_REF) => DEFAULT_REF.to_string(),
        None => ctx.wc.config.target_ref.clone(),
    };
    let names: Vec<String> = refs
        .into_keys()
        .filter(|n| !is_tag(n) && *n != target)
        .collect();
    let mut answer = ask(ctx, &target, &names)?;
    again(ctx, &target, &mut answer);
    answer.complete = !answer.requests_cut && !answer.rows.iter().any(|r| r.cut);
    if ctx.json {
        print_json(&serde_json::json!({
            "target": target,
            "head": answer.head,
            "complete": answer.complete,
            "copies_looked_up": answer.copies_looked_up,
            "requests_read": answer.requests_read,
            "branches": answer.rows.iter().map(|r| &r.raw).collect::<Vec<_>>(),
            "notes": answer.notes,
        }))?;
        return Ok(0);
    }
    for line in lines(&answer, &target, &ctx.wc.config.target_ref) {
        outln!("{line}");
    }
    Ok(0)
}

/// Asks once more for exactly the entries the time limit cut. When that
/// fails the first answer stands, those entries stay cut (shown as not
/// checked), and a note says why.
fn again(ctx: &Ctx, target: &str, answer: &mut Answer) {
    let cut: Vec<String> = answer
        .rows
        .iter()
        .filter(|r| r.cut)
        .map(|r| r.name.clone())
        .collect();
    if cut.is_empty() {
        return;
    }
    match ask(ctx, target, &cut) {
        Ok(again) => {
            answer.requests_read &= again.requests_read;
            answer.requests_cut |= again.requests_cut;
            for row in again.rows {
                if let Some(old) = answer.rows.iter_mut().find(|r| r.name == row.name) {
                    *old = row;
                }
            }
        }
        Err(e) => answer.notes.push(format!(
            "Asking again for the {} the time limit cut failed, so {} shown as not checked: {}",
            branches(cut.len()),
            if cut.len() == 1 { "it is" } else { "they are" },
            one_line(&e.to_string())
        )),
    }
}

fn state(row: &Row) -> Option<HeldState> {
    row.status.as_ref().map(|s| s.held.state)
}

fn branches(n: usize) -> String {
    if n == 1 {
        "1 branch".to_string()
    } else {
        format!("{n} branches")
    }
}

/// `names` in pages of [`MAX_REF_STATUS`].
fn ask(ctx: &Ctx, target: &str, names: &[String]) -> Result<Answer> {
    let mut out = Answer {
        head: None,
        complete: true,
        copies_looked_up: true,
        requests_read: true,
        requests_cut: false,
        rows: Vec::with_capacity(names.len()),
        notes: Vec::new(),
    };
    for page in names.chunks(MAX_REF_STATUS) {
        let v = ctx.client.ref_status(&RefStatusRequest {
            target: target.to_string(),
            refs: page.to_vec(),
        })?;
        let flag = |k: &str| v.get(k).and_then(|b| b.as_bool()).unwrap_or(false);
        out.complete &= flag("complete");
        out.copies_looked_up &= flag("copies_looked_up");
        out.requests_read &= flag("requests_read");
        if out.head.is_none() {
            out.head = v.get("head").cloned();
        }
        let refs = v.get("refs").and_then(|r| r.as_array()).cloned();
        let refs = refs.ok_or_else(|| {
            CliError::server("the server's ref-status answer has no refs list; nothing was listed")
        })?;
        // One entry per ref asked, in order: anything else is the server's
        // fault, never a shorter list.
        let names: Vec<Option<&str>> = refs
            .iter()
            .map(|r| r.get("name").and_then(|n| n.as_str()))
            .collect();
        if names.len() != page.len() || names.iter().zip(page).any(|(n, p)| *n != Some(p.as_str()))
        {
            return Err(CliError::server(format!(
                "the server's ref-status answer has {} for the {} refs asked, \
                 not one entry for each in order; nothing was listed",
                match refs.len() {
                    1 => "1 entry".to_string(),
                    n => format!("{n} entries"),
                },
                page.len()
            )));
        }
        for (raw, name) in refs.into_iter().zip(page) {
            let status: Option<RefStatus> = serde_json::from_value(raw.clone()).ok();
            let cut = raw.get("cut").and_then(|c| c.as_bool()).unwrap_or(false)
                || status.as_ref().map(|s| s.held.state) == Some(HeldState::NotChecked);
            out.rows.push(Row {
                name: name.clone(),
                status,
                raw,
                cut,
            });
        }
        // Whether or not the same page had a cut entry.
        if !flag("complete") && !flag("requests_read") {
            out.requests_cut = true;
        }
    }
    Ok(out)
}

/// The list, sorted by state then name, and its summary.
/// `wc_target` is the working copy's target, which `leep branch -d` checks
/// against.
fn lines(answer: &Answer, target: &str, wc_target: &str) -> Vec<String> {
    let mut rows: Vec<(Class, &Row, String)> = answer
        .rows
        .iter()
        .map(|r| {
            let (class, held) = held(r, target);
            (class, r, held)
        })
        .collect();
    rows.sort_by(|a, b| (a.0, &a.1.name).cmp(&(b.0, &b.1.name)));
    let width = rows
        .iter()
        .map(|(_, r, _)| one_line(&r.name).chars().count())
        .max()
        .unwrap_or(0);
    let mut out: Vec<String> = rows
        .iter()
        .map(|(class, row, held)| {
            format!(
                "{:<9} {:<width$}  {held}  {}  {}",
                class.label(),
                one_line(&row.name),
                request(row, answer.requests_read),
                moved(row),
            )
        })
        .collect();
    if !out.is_empty() {
        out.push(String::new());
    }
    let n = rows.len();
    let counts: Vec<String> = Class::ALL
        .iter()
        .filter_map(|c| {
            let k = rows.iter().filter(|(class, ..)| class == c).count();
            (k > 0).then(|| format!("{k} {}", c.summary()))
        })
        .collect();
    let counts = if counts.is_empty() {
        String::new()
    } else {
        format!(": {}", counts.join(", "))
    };
    let delete = if wc_target == target {
        "`leep branch -d NAME` checks again before it deletes.".to_string()
    } else {
        format!(
            "`leep branch -d NAME` checks against {}, the target of the working copy it is run from, before it deletes.",
            one_line(wc_target)
        )
    };
    out.push(format!(
        "{} against {}{counts}. {delete}",
        branches(n),
        one_line(target)
    ));
    if !answer.copies_looked_up {
        out.push("Landed copies were not looked up: that needs write access.".into());
    }
    if !answer.requests_read {
        out.push("The review requests could not be read, so no branch names one.".into());
    }
    let cut_state = answer
        .rows
        .iter()
        .filter(|r| r.cut && state(r) == Some(HeldState::NotChecked))
        .count();
    if cut_state > 0 {
        out.push(format!(
            "The server ran out of time for {}; run again.",
            branches(cut_state)
        ));
    }
    let cut_files = answer
        .rows
        .iter()
        .filter(|r| r.cut && state(r) != Some(HeldState::NotChecked))
        .count();
    if cut_files > 0 {
        out.push(format!(
            "Files were not compared in time for {}; run again.",
            branches(cut_files)
        ));
    }
    out.extend(answer.notes.iter().cloned());
    out
}

/// The state column and the held text of one row.
fn held(row: &Row, target: &str) -> (Class, String) {
    let (class, text) = held_text(row, target);
    // A files-cut entry was not judged in full: never `open` or `maybe`.
    if row.cut {
        return (Class::Unchecked, text);
    }
    (class, text)
}

fn held_text(row: &Row, target: &str) -> (Class, String) {
    let Some(s) = &row.status else {
        return (
            Class::Open,
            "not known (this leep cannot read the server's answer for it; a newer leep can)".into(),
        );
    };
    let h = &s.held;
    let target = one_line(target);
    let id = |id: &Option<leep_core::ChangesetId>| id.map(short).unwrap_or_else(|| "?".into());
    let why = h.why.as_deref().map(one_line);
    match h.state {
        HeldState::Ancestor => match (&h.revert, why) {
            (Some(_), _) => (
                Class::Reverted,
                format!("in {target}'s history, reverted since by {}", id(&h.revert)),
            ),
            (None, Some(why)) if s.head.is_some() && why != "the target itself" => {
                (Class::Landed, format!("{}; {why}", ancestor(h, &target)))
            }
            _ => (Class::Landed, ancestor(h, &target)),
        },
        HeldState::Squash => (Class::Landed, format!("squash {}", id(&h.squash))),
        HeldState::Copies => (Class::Landed, format!("landed copy {}", id(&h.copy))),
        HeldState::Earlier => (
            Class::Partly,
            format!("up to {} by squash {}", id(&h.base), id(&h.squash)),
        ),
        HeldState::Reverted => {
            let what = match h.squash {
                Some(_) => format!("squash {}", id(&h.squash)),
                None => format!("landed copy {}", id(&h.copy)),
            };
            (
                Class::Reverted,
                format!("{what}, reverted by {}", id(&h.revert)),
            )
        }
        HeldState::NotChecked => (
            Class::Unchecked,
            "not checked (the server ran out of time; run again)".into(),
        ),
        HeldState::NotKnown => not_known(s, &target, why),
    }
}

/// An ancestor with no commits of its own above its fork (every ancestor,
/// and a branch just made from the target) adds nothing: say so rather
/// than suggest it landed work.
fn ancestor(h: &leep_core::api::Held, target: &str) -> String {
    if h.ahead == Some(0) {
        format!("nothing that {target} lacks")
    } else {
        format!("in {target}'s history")
    }
}

/// `maybe` when every file the branch changed is on the target as the
/// branch has it, `open` otherwise. Equal files are said beside "not known
/// to be landed", never instead of it.
fn not_known(s: &RefStatus, target: &str, why: Option<String>) -> (Class, String) {
    if let Some(f) = s.files.as_ref().filter(|f| f.changed > 0 && f.differ == 0) {
        let files = plural(f.changed as usize, "changed file");
        let verb = if f.changed == 1 { "matches" } else { "match" };
        return (
            Class::Maybe,
            format!("not known to be landed; its {files} {verb} {target}"),
        );
    }
    let mut parts = Vec::new();
    if s.head.is_some() {
        match s.held.ahead {
            Some(n) => parts.push(format!("{} not in {target}", plural(n as usize, "commit"))),
            None if why.is_none() => parts.push(format!("over 100 commits not in {target}")),
            None => {}
        }
    }
    match &s.files {
        Some(f) if f.changed == 0 => parts.push("no changed files".into()),
        Some(f) if f.changed == 1 => parts.push(format!("its changed file differs from {target}")),
        Some(f) => parts.push(format!(
            "{} of {} changed files differ from {target}",
            f.differ, f.changed
        )),
        None => {}
    }
    if let Some(why) = why {
        let why = why
            .strip_prefix("nothing shows that it landed")
            .map(|w| w.trim_start_matches("; ").to_string())
            .unwrap_or(why);
        if !why.is_empty() {
            parts.push(why);
        }
    }
    if parts.is_empty() {
        parts.push("not known to be landed".into());
    }
    (Class::Open, parts.join("; "))
}

fn request(row: &Row, read: bool) -> String {
    if !read {
        return "requests not read".into();
    }
    let Some(r) = row.status.as_ref().and_then(|s| s.request.as_ref()) else {
        return "no request".into();
    };
    let mut text = format!("request #{} ", r.id);
    text.push_str(match r.state {
        ReviewRequestState::Open => "open",
        ReviewRequestState::Landed => "landed",
        ReviewRequestState::Withdrawn => "withdrawn",
    });
    if r.state == ReviewRequestState::Open {
        if r.reviewers.is_empty() {
            text.push_str(", any reviewer");
        } else {
            let names: Vec<String> = r.reviewers.iter().map(|n| one_line(n)).collect();
            text.push_str(&format!(", for {}", names.join(", ")));
        }
    }
    let head = row.status.as_ref().and_then(|s| s.head);
    if head != Some(r.changeset) {
        text.push_str(&format!(" (on {})", short(r.changeset)));
    }
    text
}

fn moved(row: &Row) -> String {
    let Some(m) = row.status.as_ref().and_then(|s| s.last_move.as_ref()) else {
        return "-".into();
    };
    format!(
        "{} {}Z {}",
        m.actor
            .as_deref()
            .map(one_line)
            .unwrap_or_else(|| "-".into()),
        &utc_time(m.time)[..16],
        one_line(&m.operation)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use leep_core::api::{FilesCompared, Held};
    use leep_core::{ChangesetId, Hash};

    fn id(s: &str) -> ChangesetId {
        ChangesetId(Hash::of_blob(s.as_bytes()))
    }

    fn held_as(state: HeldState) -> Held {
        Held {
            state,
            squash: None,
            base: None,
            copy: None,
            revert: None,
            ahead: None,
            why: None,
        }
    }

    fn row(name: &str, held: Held, files: Option<FilesCompared>) -> Row {
        let cut = held.state == HeldState::NotChecked;
        let s = RefStatus {
            name: name.into(),
            head: Some(id(name)),
            held,
            files,
            request: None,
            last_move: None,
            cut,
        };
        Row {
            name: name.into(),
            raw: serde_json::to_value(&s).unwrap(),
            cut: s.cut,
            status: Some(s),
        }
    }

    #[test]
    fn each_state_has_its_column_and_words() {
        let squash = Held {
            squash: Some(id("s")),
            ..held_as(HeldState::Squash)
        };
        assert_eq!(held(&row("a", squash, None), "main").0, Class::Landed);
        let reverted = Held {
            revert: Some(id("r")),
            ..held_as(HeldState::Ancestor)
        };
        let (c, text) = held(&row("a", reverted, None), "main");
        assert_eq!(c, Class::Reverted);
        assert!(text.contains("reverted since"), "{text}");
        let maybe = Held {
            ahead: Some(2),
            ..held_as(HeldState::NotKnown)
        };
        let files = FilesCompared {
            changed: 4,
            differ: 0,
        };
        let (c, text) = held(&row("a", maybe.clone(), Some(files)), "main");
        assert_eq!(c, Class::Maybe);
        assert_eq!(
            text,
            "not known to be landed; its 4 changed files match main"
        );
        let files = FilesCompared {
            changed: 4,
            differ: 2,
        };
        let (c, text) = held(&row("a", maybe, Some(files)), "main");
        assert_eq!(c, Class::Open);
        assert_eq!(
            text,
            "2 commits not in main; 2 of 4 changed files differ from main"
        );
        let ancestor = |ahead| Held {
            ahead,
            ..held_as(HeldState::Ancestor)
        };
        let (c, text) = held(&row("a", ancestor(Some(0)), None), "main");
        assert_eq!(
            (c, text.as_str()),
            (Class::Landed, "nothing that main lacks")
        );
        let (c, text) = held(&row("a", ancestor(None), None), "main");
        assert_eq!((c, text.as_str()), (Class::Landed, "in main's history"));
        let (c, _) = held(&row("a", held_as(HeldState::Earlier), None), "main");
        assert_eq!(c, Class::Partly);
        let (c, _) = held(&row("a", held_as(HeldState::NotChecked), None), "main");
        assert_eq!(c, Class::Unchecked);
    }

    /// A state a newer server sends is not known, never landed, and the
    /// other rows still read.
    #[test]
    fn an_unknown_state_is_shown_as_not_known() {
        let raw = serde_json::json!({
            "name": "x", "head": null, "held": {"state": "landed_elsewhere"}
        });
        let r = Row {
            name: "x".into(),
            status: serde_json::from_value(raw.clone()).ok(),
            raw,
            cut: false,
        };
        assert!(r.status.is_none());
        let (c, text) = held(&r, "main");
        assert_eq!(c, Class::Open);
        assert!(text.starts_with("not known"), "{text}");
    }

    #[test]
    fn the_summary_counts_and_notes() {
        let mut files_cut = row("c", held_as(HeldState::NotKnown), None);
        files_cut.cut = true;
        let answer = Answer {
            head: None,
            complete: false,
            copies_looked_up: false,
            requests_read: false,
            requests_cut: false,
            rows: vec![
                row("b", held_as(HeldState::Ancestor), None),
                row("a", held_as(HeldState::NotChecked), None),
                files_cut,
            ],
            notes: vec!["Asking again failed.".into()],
        };
        let out = lines(&answer, "main", "main");
        assert!(out[0].starts_with("landed    b"), "{out:?}");
        assert!(out[1].starts_with("unchecked a"), "{out:?}");
        assert!(out[2].starts_with("unchecked c"), "{out:?}");
        assert!(out[0].contains("requests not read"), "{out:?}");
        assert_eq!(
            out[4],
            "3 branches against main: 1 landed, 2 not checked. \
             `leep branch -d NAME` checks again before it deletes."
        );
        assert!(out[5].contains("write access"));
        assert!(out[6].contains("review requests could not be read"));
        assert_eq!(
            out[7],
            "The server ran out of time for 1 branch; run again."
        );
        assert_eq!(
            out[8],
            "Files were not compared in time for 1 branch; run again."
        );
        assert_eq!(out[9], "Asking again failed.");
        assert_eq!(out.len(), 10);
    }

    /// Listed against another ref than the working copy's target, the
    /// summary does not promise `-d` checks against it.
    #[test]
    fn the_summary_names_what_d_checks_against() {
        let answer = Answer {
            head: None,
            complete: true,
            copies_looked_up: true,
            requests_read: true,
            requests_cut: false,
            rows: vec![row("b", held_as(HeldState::Ancestor), None)],
            notes: Vec::new(),
        };
        let out = lines(&answer, "main", "review/x");
        assert_eq!(
            out.last().unwrap(),
            "1 branch against main: 1 landed. `leep branch -d NAME` checks against \
             review/x, the target of the working copy it is run from, before it deletes."
        );
    }
}
