//! `leep log -L`: the history of a range of lines (ADR 0144), walked by the
//! server (`GET /v1/log/{id}/lines`) and printed as `leep log` entries, each
//! with the range's part of its diff.

use std::collections::HashSet;

use leep_core::api::{LineLogEntry, LineLogStop, FEATURE_LINE_LOG};
use leep_core::FileKind;

use super::history::{header, subject, Detail, LogArgs};
use super::{print_json, Remote};

use crate::error::{CliError, ErrorKind, Result};
use crate::fmt::{one_line, range_block, short};
use crate::source_items::{self, SourceItem, Unknown};
use crate::term;

/// Most entries asked for in one request: the server's cap.
const MAX_PAGE: usize = 1000;

/// What `-L` names before the file.
#[derive(Debug, PartialEq, Eq)]
enum Spec {
    /// Lines, 1-based and inclusive.
    Lines(u32, u32),
    /// An item of a Rust file.
    Name(String),
}

const FORMS: &str = "-L takes START,END:FILE, START,+N:FILE or :NAME:FILE";

/// `-L`'s value as a range or a name, and the file.
fn parse(arg: &str) -> Result<(Spec, String)> {
    let bad = |why: &str| {
        CliError::new(ErrorKind::Usage, format!("bad -L {}: {why}", one_line(arg))).with_hint(FORMS)
    };
    if let Some(rest) = arg.strip_prefix(':') {
        // A name may hold `::` (`impl fmt::Display for X`), so the file is
        // what follows the last colon.
        let (name, file) = rest.rsplit_once(':').ok_or_else(|| bad("no file"))?;
        if name.is_empty() {
            return Err(bad("no name"));
        }
        if file.is_empty() {
            return Err(bad("no file"));
        }
        return Ok((Spec::Name(name.to_string()), file.to_string()));
    }
    let (range, file) = arg.split_once(':').ok_or_else(|| bad("no file"))?;
    if file.is_empty() {
        return Err(bad("no file"));
    }
    let (a, b) = range
        .split_once(',')
        .ok_or_else(|| bad("the range is not START,END"))?;
    let number = |t: &str| -> Result<u32> {
        match t.parse::<u32>() {
            Ok(n) if n >= 1 && t.bytes().all(|c| c.is_ascii_digit()) => Ok(n),
            _ => Err(bad("lines are numbers from 1")),
        }
    };
    let start = number(a)?;
    let end = match b.strip_prefix('+') {
        Some(n) => start
            .checked_add(number(n)? - 1)
            .ok_or_else(|| bad("the range is too long"))?,
        None => number(b)?,
    };
    if end < start {
        return Err(bad("the end is before the start"));
    }
    Ok((Spec::Lines(start, end), file.to_string()))
}

/// An item's own segment of its path (`fn land` of `impl Repo > fn land`)
/// and its bare name (`land`).
fn own_names(item: &SourceItem) -> (&str, &str) {
    let own = item.name.rsplit(" > ").next().unwrap_or(&item.name);
    let bare = own
        .strip_prefix(item.kind)
        .and_then(|r| r.strip_prefix(' '))
        .unwrap_or(own);
    (own, bare)
}

/// The lines of the one item of `path` (its content `data`) that `name`
/// names: by full path, else by `kind name`, else by bare name. More than
/// one at the first of those that matches any is refused with the list.
fn find_item(path: &str, data: &[u8], kind: Option<FileKind>, name: &str) -> Result<(u32, u32)> {
    if !source_items::known_language(path) {
        return Err(CliError::user(
            "-L :NAME: reads the items of Rust (.rs) files only; give the lines as -L START,END:FILE",
        ));
    }
    let items = if kind == Some(FileKind::Symlink) {
        Err(Unknown::Symlink)
    } else {
        source_items::find(path, data)
    }
    .map_err(|u| {
        CliError::user(format!(
            "cannot read the items of {}: {}",
            one_line(path),
            u.reason()
        ))
        .with_hint("give the lines as -L START,END:FILE")
    })?;
    let tiers: [&dyn Fn(&SourceItem) -> bool; 3] =
        [&|i| i.name == name, &|i| own_names(i).0 == name, &|i| {
            own_names(i).1 == name
        }];
    for tier in tiers {
        let found: Vec<&SourceItem> = items.iter().filter(|i| tier(i)).collect();
        match found.as_slice() {
            [] => continue,
            [one] => return Ok((one.start as u32, one.end as u32)),
            many => {
                let mut msg = format!(
                    "-L :{}: names {} items of {}:",
                    one_line(name),
                    many.len(),
                    one_line(path)
                );
                for i in many {
                    msg.push_str(&format!(
                        "\n  {} (lines {}-{})",
                        one_line(&i.name),
                        i.start,
                        i.end
                    ));
                }
                return Err(CliError::new(ErrorKind::Usage, msg).with_hint(
                    "name one by its full path, or give its lines as -L START,END:FILE",
                ));
            }
        }
    }
    Err(CliError::not_found(format!(
        "no item of {} is named {}",
        one_line(path),
        one_line(name)
    ))
    .with_hint("`leep diff --functions` lists a change's items by name"))
}

/// What a stop's reason means, for the note on stderr.
fn stop_reason(reason: &str) -> String {
    match reason {
        "not_text" => "a version there is not text".into(),
        "too_large" => "a version there is over 16 MiB or 1,000,000 lines".into(),
        "walk_limit" => "the server's bound on merges and renames followed".into(),
        "too_many_lines" => "too many lines of history open at once".into(),
        "too_many_parents" => "a merge's parents past its fourth are not followed".into(),
        other => one_line(other),
    }
}

/// What prints for an entry whose text the server left out (too large to
/// send): that it is left out, the parts' numbers, and the diff that
/// shows the change.
fn omitted(e: &LineLogEntry) -> String {
    let parts: Vec<String> = e
        .ranges
        .iter()
        .map(|r| {
            format!(
                "-{},{} +{},{}",
                r.old_start, r.old_lines, r.new_start, r.new_lines
            )
        })
        .collect();
    let path = one_line(e.path.as_str());
    let paths = match &e.from {
        Some(f) => format!(
            "{} {}",
            shell_word(&from_here(f.as_str())),
            shell_word(&from_here(e.path.as_str()))
        ),
        None => shell_word(&from_here(e.path.as_str())),
    };
    format!(
        "{path}: lines {} changed; the text is left out, too large to send\n\
         see it with: leep diff {} -- {paths}\n",
        parts.join(" "),
        short(e.changeset.id)
    )
}

/// Repository path `path` as `leep diff` takes it from the current
/// directory: relative to it inside a working copy (`../src/a.rs` from
/// `docs`), else as it is.
fn from_here(path: &str) -> String {
    let Some(cwd) = std::env::current_dir()
        .ok()
        .and_then(|c| crate::paths::canonical(&c).ok())
    else {
        return path.to_string();
    };
    let Some(root) = cwd.ancestors().find(|d| d.join(crate::state::DIR).is_dir()) else {
        return path.to_string();
    };
    let here: Vec<String> = cwd
        .strip_prefix(root)
        .map(|p| {
            p.components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    relative_to(&here, path)
}

/// `path`, a repository path, from directory `here` (its components).
fn relative_to(here: &[String], path: &str) -> String {
    let parts: Vec<&str> = path.split('/').collect();
    let common = here
        .iter()
        .zip(&parts)
        .take_while(|(a, b)| a.as_str() == **b)
        .count()
        .min(parts.len() - 1);
    let mut out = "../".repeat(here.len() - common);
    out.push_str(&parts[common..].join("/"));
    out
}

/// `word` as one word for a POSIX shell: as it is when it holds only
/// characters no shell treats specially, else in single quotes.
pub(crate) fn shell_word(word: &str) -> String {
    let plain = !word.is_empty()
        && word
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-./+@%=,".contains(&b));
    if plain {
        word.to_string()
    } else {
        format!("'{}'", one_line(word).replace('\'', "'\\''"))
    }
}

/// The entry's block, as printed and as `--json`'s `patch`.
fn patch(e: &LineLogEntry) -> String {
    let to = e.path.as_str();
    let from = e.from.as_ref().map_or(to, |p| p.as_str());
    range_block(from, to, e.created, &e.ranges)
}

pub fn log_lines(r: &Remote, args: &LogArgs, raw: &str) -> Result<i32> {
    let (spec, path) = parse(raw)?;
    let id = r.resolve_default(args.rev.as_deref())?;
    if !r
        .client
        .known_features()?
        .iter()
        .any(|f| f == FEATURE_LINE_LOG)
    {
        return Err(CliError::user(
            "this server has no history of lines (it does not name `line-log` in its features)",
        )
        .with_hint("leep log -L needs a newer leep-server"));
    }
    let range = match spec {
        Spec::Lines(s, e) => (s, e),
        Spec::Name(name) => {
            // `:NAME:FILE` splits at the last colon, so a file whose name
            // holds one was read as part of the name.
            // A `::` in a name (`impl fmt::Display`) is not one of them.
            let colons = raw.replace("::", "").matches(':').count();
            let (data, kind) = r.client.file(&id, &path).map_err(|e| {
                if e.kind() == ErrorKind::NotFound && colons > 2 {
                    e.with_hint("a file whose name holds a colon needs -L START,END:FILE")
                } else {
                    e
                }
            })?;
            find_item(&path, &data, kind, &name)?
        }
    };
    let want = args.limit as usize;
    let mut entries: Vec<LineLogEntry> = Vec::new();
    let mut stops: Vec<LineLogStop> = Vec::new();
    let mut after = args.after.clone();
    let mut seen: HashSet<String> = after.iter().cloned().collect();
    let mut next: Option<String> = None;
    let mut stuck = false;
    while entries.len() < want {
        let ask = (want - entries.len()).min(MAX_PAGE);
        let page = r
            .client
            .log_lines(&id, &path, range, ask, after.as_deref())?;
        entries.extend(page.entries);
        // A version put back at a page's end may carry a stop the next
        // page reports again.
        for s in page.stops {
            if !stops.contains(&s) {
                stops.push(s);
            }
        }
        next = match page.next {
            // A cursor seen before would ask for the same pages for ever.
            Some(n) if seen.contains(&n) => {
                stuck = true;
                None
            }
            Some(n) => {
                seen.insert(n.clone());
                after = Some(n.clone());
                Some(n)
            }
            None => None,
        };
        if next.is_none() {
            break;
        }
    }
    entries.truncate(want);
    if r.json {
        let mut list = Vec::with_capacity(entries.len());
        for e in &entries {
            let mut v = serde_json::to_value(&e.changeset)?;
            if let Some(map) = v.as_object_mut() {
                let s = subject(&e.changeset.changeset.message);
                map.insert("subject".into(), s.into());
                map.insert("path".into(), serde_json::to_value(&e.path)?);
                if let Some(f) = &e.from {
                    map.insert("from".into(), serde_json::to_value(f)?);
                }
                if e.created {
                    map.insert("created".into(), true.into());
                }
                map.insert("ranges".into(), serde_json::to_value(&e.ranges)?);
                if e.text_omitted {
                    map.insert("text_omitted".into(), true.into());
                } else {
                    map.insert("patch".into(), patch(e).into());
                }
            }
            list.push(v);
        }
        let mut out = serde_json::json!({ "entries": list });
        if !stops.is_empty() {
            out["stops"] = serde_json::to_value(&stops)?;
        }
        if let Some(n) = &next {
            out["next"] = n.clone().into();
        }
        print_json(&out)?;
    } else {
        let mut out = String::new();
        for e in &entries {
            out.push_str(&header(
                &e.changeset,
                Detail {
                    abbreviate: true,
                    parents: false,
                    full: args.verbose,
                },
            ));
            out.push('\n');
            if e.text_omitted {
                out.push_str(&omitted(e));
            } else {
                out.push_str(&term::diff(&patch(e)));
            }
            out.push('\n');
        }
        term::page(&out, false)?;
        if let Some(n) = &next {
            eprintln!(
                "(there may be more changes to these lines than the {} shown: a larger -n \
                 lists more, and --after {n} the ones after these)",
                entries.len()
            );
        }
        for s in &stops {
            eprintln!(
                "(the range's history ends at {}: {})",
                short(s.changeset),
                stop_reason(&s.reason)
            );
        }
    }
    if stuck {
        return Err(CliError::server(format!(
            "the server answered with a page cursor it had already given; stopped after {} entries",
            entries.len()
        )));
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_are_given_from_the_current_directory() {
        let here = |d: &str| -> Vec<String> {
            d.split('/')
                .filter(|c| !c.is_empty())
                .map(String::from)
                .collect()
        };
        assert_eq!(relative_to(&here(""), "src/a.rs"), "src/a.rs");
        assert_eq!(relative_to(&here("src"), "src/a.rs"), "a.rs");
        assert_eq!(relative_to(&here("docs"), "src/a.rs"), "../src/a.rs");
        assert_eq!(relative_to(&here("src/x/y"), "src/a.rs"), "../../a.rs");
        // A directory named as the file is still left.
        assert_eq!(relative_to(&here("a.rs"), "a.rs"), "../a.rs");
    }

    #[test]
    fn words_are_quoted_where_a_shell_needs_it() {
        assert_eq!(shell_word("../src/a-b_c.rs"), "../src/a-b_c.rs");
        assert_eq!(shell_word("my file.rs"), "'my file.rs'");
        assert_eq!(shell_word("it's.rs"), "'it'\\''s.rs'");
        assert_eq!(shell_word("a$b"), "'a$b'");
    }

    #[test]
    fn the_forms_parse() {
        let ok = |a: &str| parse(a).unwrap();
        assert_eq!(ok("3,7:src/a.rs"), (Spec::Lines(3, 7), "src/a.rs".into()));
        assert_eq!(ok("3,+5:a.rs"), (Spec::Lines(3, 7), "a.rs".into()));
        assert_eq!(ok("4,4:a"), (Spec::Lines(4, 4), "a".into()));
        assert_eq!(
            ok(":land:src/a.rs"),
            (Spec::Name("land".into()), "src/a.rs".into())
        );
        assert_eq!(
            ok(":impl fmt::Display for X > fn fmt:x.rs"),
            (
                Spec::Name("impl fmt::Display for X > fn fmt".into()),
                "x.rs".into()
            )
        );
        for bad in [
            "",
            "3",
            "3,7",
            "3,7:",
            "0,2:a",
            "3,2:a",
            "a,b:f",
            "3,+0:f",
            "3,-2:f",
            "+3,4:f",
            "::f",
            ":name",
            ":name:",
            "2,+4294967295:f",
        ] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
    }

    fn item(name: &str, kind: &'static str, start: usize, end: usize) -> SourceItem {
        SourceItem {
            name: name.into(),
            kind,
            start,
            end,
        }
    }

    #[test]
    fn own_and_bare_names() {
        assert_eq!(
            own_names(&item("impl Repo > fn land", "fn", 1, 2)),
            ("fn land", "land")
        );
        assert_eq!(
            own_names(&item("impl Repo", "impl", 1, 2)),
            ("impl Repo", "Repo")
        );
        assert_eq!(own_names(&item("mod m", "mod", 1, 2)), ("mod m", "m"));
    }
}
