//! `leep files`: the files Leep tracks, as the working copy has them (from
//! its own records and a scan, with no request) or at a revision.

use clap::Args;
use leep_core::{outln, FileKind};

use super::{print_json, Ctx};
use crate::error::Result;
use crate::status::{status, Change};

#[derive(Args, Debug)]
pub struct FilesArgs {
    /// List the files of this revision, from the server, instead of the
    /// working copy's.
    #[arg(long, short = 'r', value_name = "REV")]
    pub rev: Option<String>,
    /// Only files at or below these paths (relative to the current
    /// directory).
    pub paths: Vec<String>,
}

/// One listed file.
struct Listed {
    path: String,
    kind: FileKind,
    size: u64,
}

pub fn run(ctx: &Ctx, args: &FilesArgs) -> Result<i32> {
    let specs = args
        .paths
        .iter()
        .map(|p| super::restore::repo_spec(ctx, p))
        .collect::<Result<Vec<_>>>()?;
    let under = |path: &str| {
        specs.is_empty()
            || specs
                .iter()
                .any(|s| s.is_empty() || path == s || path.starts_with(&format!("{s}/")))
    };
    let (rev, mut listed) = match &args.rev {
        Some(rev) => {
            let id = ctx.remote().resolve(rev)?;
            // One listing per spec keeps a narrow ask narrow on the server.
            let prefixes: Vec<&str> = match specs.is_empty() {
                true => vec![""],
                false => specs.iter().map(String::as_str).collect(),
            };
            let mut listed = Vec::new();
            for prefix in prefixes {
                for f in ctx.client.files(&id, prefix)?.files {
                    let path = f.path.as_str().to_string();
                    if under(&path) {
                        listed.push(Listed {
                            path,
                            kind: f.kind,
                            size: f.size,
                        });
                    }
                }
            }
            (Some(id), listed)
        }
        None => (None, working(ctx, &under)?),
    };
    listed.sort_by(|a, b| a.path.cmp(&b.path));
    listed.dedup_by(|a, b| a.path == b.path);
    let prefixes = ctx.wc.prefixes();
    let sparse = rev.is_none() && prefixes != [String::new()];
    if ctx.json {
        let files: Vec<serde_json::Value> = listed
            .iter()
            .map(|f| serde_json::json!({ "path": f.path, "kind": f.kind, "size": f.size }))
            .collect();
        let mut v = serde_json::json!({ "rev": rev, "files": files });
        if sparse {
            v["prefixes"] = prefixes.into();
        }
        print_json(&v)?;
        return Ok(0);
    }
    for f in &listed {
        outln!("{}", f.path);
    }
    if sparse {
        eprintln!(
            "note: this working copy holds only {}; `leep files --rev @` lists the whole tree",
            prefixes.join(", ")
        );
    }
    Ok(0)
}

/// What a commit here would record: the base's files as the working copy
/// recorded them, with its uncommitted adds, edits and deletes. Read from
/// `.leep` and the disk only.
fn working(ctx: &Ctx, under: &dyn Fn(&str) -> bool) -> Result<Vec<Listed>> {
    let st = status(&ctx.wc)?;
    let mut files: std::collections::BTreeMap<&str, (FileKind, u64)> = ctx
        .wc
        .state
        .files
        .iter()
        .map(|(p, f)| (p.as_str(), (f.kind, f.size)))
        .collect();
    for e in &st.entries {
        match (&e.change, &e.now) {
            (Change::Deleted, _) | (_, None) => {
                files.remove(e.path.as_str());
            }
            (_, Some(now)) => {
                files.insert(e.path.as_str(), (now.kind, now.size));
            }
        }
    }
    Ok(files
        .into_iter()
        .filter(|(p, _)| under(p))
        .map(|(p, (kind, size))| Listed {
            path: p.to_string(),
            kind,
            size,
        })
        .collect())
}
