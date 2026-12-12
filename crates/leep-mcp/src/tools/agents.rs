//! Delegated agent identities (ADR 0112): an orchestrator spawns one child
//! identity per worker, hands its token to that worker, and revokes it at
//! the end. The token is shown once; these tools keep it out of the
//! transcript when the caller names a file to put it in.

use std::io::Write;
use std::path::Path;

use leep_core::api::SpawnAgentRequest;
use serde::Deserialize;
use serde_json::{json, Value};

use super::{parse_args, ToolError, ToolOutput, ToolResult};
use crate::Server;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SpawnArgs {
    name: String,
    #[serde(default)]
    ttl: Option<i64>,
    #[serde(default)]
    role: Option<String>,
    #[serde(default)]
    refs: Vec<String>,
    #[serde(default)]
    paths: Vec<String>,
    #[serde(default)]
    checks: Vec<String>,
    #[serde(default)]
    review: bool,
    #[serde(default)]
    spawn: bool,
    #[serde(default)]
    token_file: Option<String>,
    #[serde(default)]
    env_file: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RevokeArgs {
    name: String,
}

/// Write `body` to a new file only its owner can read. Refuses to replace
/// an existing file: an old token there may belong to a live worker.
fn write_secret(path: &str, body: &str) -> Result<(), ToolError> {
    let p = Path::new(path);
    if let Some(dir) = p.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)
            .map_err(|e| ToolError(format!("cannot create {}: {e}", dir.display())))?;
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(p).map_err(|e| {
        ToolError(format!(
            "cannot write {path}: {e}. The file must not exist yet; choose a new path"
        ))
    })?;
    f.write_all(body.as_bytes())
        .map_err(|e| ToolError(format!("cannot write {path}: {e}")))
}

/// Refuse a target file before anything is spawned: a token made and then
/// not written is lost, and the name cannot be used again.
fn check_target(path: &str) -> Result<(), ToolError> {
    if std::fs::symlink_metadata(path).is_ok() {
        return Err(ToolError(format!(
            "{path} exists: the token goes only to a new file; choose a new path. Nothing was \
             spawned"
        )));
    }
    Ok(())
}

/// A shell snippet a worker sources at the start of every command, since
/// many harnesses start a new shell each time.
fn env_snippet(server: &str, token: &str, name: &str) -> String {
    let q = |s: &str| format!("'{}'", s.replace('\'', "'\\''"));
    format!(
        "# Leep identity {name}; source this at the start of every command.\n\
         export LEEP_SERVER={}\nexport LEEP_TOKEN={}\n",
        q(server),
        q(token)
    )
}

impl Server {
    pub(super) fn agent_spawn(&self, args: Value) -> ToolResult {
        let a: SpawnArgs = parse_args(args)?;
        let name = a.name.trim();
        if name.is_empty() || name.contains('/') {
            return Err(ToolError::new(
                "`name` is the child's own short name (such as `w07`), without `/`; the server \
                 names it `<your name>/<name>`",
            ));
        }
        let token_file = a.token_file.filter(|p| !p.is_empty());
        let env_file = a.env_file.filter(|p| !p.is_empty());
        if token_file.is_some() && token_file == env_file {
            return Err(ToolError::new(
                "`token_file` and `env_file` name the same file; give one, or two paths",
            ));
        }
        for p in token_file.iter().chain(&env_file) {
            check_target(p)?;
        }
        // Absent refs and paths inherit the parent's; absent checks,
        // review and spawn grant nothing (ADR 0112).
        let some = |v: Vec<String>| (!v.is_empty()).then_some(v);
        let req = SpawnAgentRequest {
            name: name.to_string(),
            ttl: a.ttl,
            role: a.role.filter(|r| !r.is_empty()),
            refs: some(a.refs),
            paths: some(a.paths),
            checks: some(a.checks),
            review: a.review.then_some(true),
            spawn: a.spawn.then_some(true),
            ..Default::default()
        };
        let spawned = self.client.spawn_agent(&req)?;
        if spawned.token.is_empty() {
            return Err(ToolError::new("the server's answer holds no token"));
        }
        let token = spawned.token;
        let full = spawned.agent.name.clone();
        let expires = spawned.agent.expires;
        let mut made = json!({ "agent": spawned.agent, "lineage": spawned.lineage });
        let mut written: Vec<Value> = Vec::new();
        let mut files: Vec<(&str, String, &str)> = Vec::new();
        if let Some(p) = &token_file {
            files.push((p, format!("{token}\n"), "token"));
        }
        if let Some(p) = &env_file {
            files.push((p, env_snippet(self.client.server(), &token, &full), "env"));
        }
        for (p, body, holds) in files {
            if let Err(e) = write_secret(p, &body) {
                // The token exists nowhere else now: take back what was
                // written and the identity, rather than leave a live child
                // nobody can use or a half-done hand-off.
                for w in &written {
                    if let Some(done) = w["path"].as_str() {
                        let _ = std::fs::remove_file(done);
                    }
                }
                let undo = match self.client.revoke_agent(&full) {
                    Ok(_) => format!("{full} was revoked again"),
                    Err(r) => format!(
                        "{full} could not be revoked ({}): revoke it with leep_agent_revoke",
                        super::describe(&r)
                    ),
                };
                return Err(ToolError(format!(
                    "{}; {undo}. Names are never reused: spawn again under a new name",
                    e.0
                )));
            }
            written.push(json!({ "path": p, "holds": holds }));
        }
        let mut text = format!("Spawned {full}, expires at unix time {expires}.");
        if written.is_empty() {
            made["token"] = json!(token);
            text.push_str(
                "\nThe token is in `token` and is shown only this once: pass it to the worker \
                 (its LEEP_TOKEN), never print or log it. Next time give `token_file` or \
                 `env_file` to keep it out of the transcript.",
            );
        } else {
            for w in &written {
                text.push_str(&format!(
                    "\nWrote the {} to {} (mode 0600).",
                    w["holds"].as_str().unwrap_or(""),
                    w["path"].as_str().unwrap_or("")
                ));
            }
            text.push_str("\nThe token is not repeated here; the server keeps only its digest.");
            made["written"] = json!(written);
        }
        text.push_str(&format!(
            "\nThe worker should call leep_whoami first and check it is {full}. Revoke it with \
             leep_agent_revoke when the worker is done."
        ));
        Ok(ToolOutput {
            text,
            structured: Some(made),
            is_error: false,
        })
    }

    pub(super) fn agent_revoke(&self, args: Value) -> ToolResult {
        let a: RevokeArgs = parse_args(args)?;
        let name = a.name.trim();
        if name.is_empty() {
            return Err(ToolError::new("`name` is required"));
        }
        let out = self.client.revoke_agent(name)?;
        let revoked = out.revoked.clone();
        let out = serde_json::to_value(&out).map_err(|e| ToolError(e.to_string()))?;
        let text = if revoked.is_empty() {
            format!("Revoked {name}.")
        } else {
            format!(
                "Revoked {} identit{}: {}. Their next request is refused.",
                revoked.len(),
                if revoked.len() == 1 { "y" } else { "ies" },
                revoked.join(", ")
            )
        };
        Ok(ToolOutput {
            text,
            structured: Some(out),
            is_error: false,
        })
    }

    pub(super) fn agents(&self) -> ToolResult {
        let out = self.client.agents()?;
        let out = serde_json::to_value(&out).map_err(|e| ToolError(e.to_string()))?;
        let list = out["agents"].as_array().cloned().unwrap_or_default();
        let mut text = if list.is_empty() {
            "You have spawned no identities.".to_string()
        } else {
            format!(
                "{} identit{}:",
                list.len(),
                if list.len() == 1 { "y" } else { "ies" }
            )
        };
        for a in &list {
            let mut line = format!("\n{}", a["name"].as_str().unwrap_or("?"));
            if let Some(state) = a["state"].as_str() {
                line.push_str(&format!(" [{state}]"));
            }
            if let Some(e) = a.get("expires").and_then(Value::as_i64) {
                line.push_str(&format!(" expires {e}"));
            }
            text.push_str(&line);
        }
        Ok(ToolOutput {
            text,
            structured: Some(out),
            is_error: false,
        })
    }

    pub(super) fn whoami(&self) -> ToolResult {
        let me = self.client.whoami()?;
        let v = serde_json::to_value(&me).map_err(|e| ToolError(e.to_string()))?;
        let name = v["name"]
            .as_str()
            .unwrap_or("anonymous (authentication is off)");
        let mut text = format!("You are {name}");
        if let Some(role) = v["role"].as_str() {
            text.push_str(&format!(" ({role})"));
        }
        if let Some(l) = v["lineage"].as_array().filter(|l| l.len() > 1) {
            let chain: Vec<&str> = l.iter().filter_map(Value::as_str).collect();
            text.push_str(&format!(", spawned through {}", chain.join(" -> ")));
        }
        if let Some(e) = v["expires"].as_i64() {
            text.push_str(&format!(", expires at unix time {e}"));
        }
        text.push('.');
        Ok(ToolOutput {
            text,
            structured: Some(v),
            is_error: false,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_snippet_quotes_values() {
        let s = env_snippet("https://h/x", "ab'c", "lead/w1");
        assert!(s.contains("export LEEP_TOKEN='ab'\\''c'"), "{s}");
        assert!(s.contains("export LEEP_SERVER='https://h/x'"), "{s}");
    }

    #[test]
    fn write_secret_refuses_to_overwrite() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("sub/tok");
        let p = p.to_str().unwrap();
        write_secret(p, "t1\n").unwrap();
        assert!(write_secret(p, "t2\n").is_err());
        assert_eq!(std::fs::read_to_string(p).unwrap(), "t1\n");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(p).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }
}
