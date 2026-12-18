//! Which environment variables behind a command-line option hold a
//! credential, and a check that no binary's `--help` prints one. clap shows
//! an option's environment value in its help (`[env: NAME=value]`) unless
//! the option sets `hide_env_values`, so a help page printed in a terminal,
//! a CI log or a bug report would show the caller's own database password
//! or token. Every binary's tests call [`env_value_is_secret`] while walking
//! its clap command, and [`help_leaks`] on the built binary.

use std::path::Path;
use std::process::Command;

/// Variables that are a credential, or a URL that can carry one in its
/// userinfo (`postgres://user:password@host/db`, `s3://key:secret@...`).
const SECRET: &[&str] = &[
    "LEEP_META",
    "LEEP_BLOBS",
    "LEEP_SERVER",
    "LEEP_TOKEN",
    "LEEP_ADVERTISE_URL",
    "LEEP_PEER_URL_PREFIX",
    "LEEP_SOAK_POSTGRES_URL",
];

/// Names that look like a credential but are not one: a path to a file
/// holding keys or tokens, or a limit named after tokens.
const NOT_SECRET: &[&str] = &[
    "LEEP_TOKENS_FILE",
    "LEEP_SIGNING_KEY",
    "LEEP_SIGNING_KEYS_FILE",
    "LEEP_MAX_CONCURRENT_PER_TOKEN",
];

/// Parts of a name that make it a credential unless [`NOT_SECRET`] lists
/// it, so a new option such as `LEEP_S3_SECRET` or `LEEP_MIRROR_URL` must
/// hide its value or be listed there.
const SECRET_PARTS: &[&str] = &[
    "TOKEN",
    "SECRET",
    "PASSWORD",
    "PASSWD",
    "CREDENTIAL",
    "DSN",
    "_URL",
    "_KEY",
];

/// Whether the value of the environment variable `name` may hold a
/// credential, so an option reading it must set `hide_env_values`.
pub fn env_value_is_secret(name: &str) -> bool {
    if NOT_SECRET.contains(&name) {
        return false;
    }
    SECRET.contains(&name) || SECRET_PARTS.iter().any(|p| name.contains(p))
}

/// What [`help_leaks`] found.
#[derive(Debug, Default)]
pub struct HelpScan {
    /// The help pages read, as the arguments before `--help`.
    pub pages: Vec<Vec<String>>,
    /// The secret variables the pages name.
    pub secrets: Vec<String>,
    /// Pages that printed a secret variable's value: the page and the
    /// variable.
    pub leaks: Vec<(Vec<String>, String)>,
}

/// Read `bin --help` and the help of each subcommand it lists (two levels
/// down), find every secret variable the pages name, then read them all
/// again with each such variable set to a sentinel and report the pages
/// that print it. Every other `LEEP_` variable is removed from the child's
/// environment, so the caller's own values cannot leak into a test log.
pub fn help_leaks(bin: &Path) -> HelpScan {
    let mut scan = HelpScan::default();
    let mut todo: Vec<Vec<String>> = vec![Vec::new()];
    let mut texts: Vec<String> = Vec::new();
    while let Some(page) = todo.pop() {
        let text = help(bin, &page, &[]);
        if page.len() < 2 {
            for sub in subcommands(&text) {
                let mut next = page.clone();
                next.push(sub);
                todo.push(next);
            }
        }
        texts.push(text);
        scan.pages.push(page);
    }
    let mut secrets: Vec<String> = texts
        .iter()
        .flat_map(|t| env_names(t))
        .filter(|n| env_value_is_secret(n))
        .collect();
    secrets.sort();
    secrets.dedup();
    let env: Vec<(String, String)> = secrets
        .iter()
        .map(|n| (n.clone(), format!("leep-help-sentinel-{n}")))
        .collect();
    for page in &scan.pages {
        let text = help(bin, page, &env);
        for (n, v) in &env {
            if text.contains(v.as_str()) {
                scan.leaks.push((page.clone(), n.clone()));
            }
        }
    }
    scan.secrets = secrets;
    scan
}

/// `bin PAGE... --help`, stdout and stderr, with only `env` among the
/// `LEEP_` variables.
fn help(bin: &Path, page: &[String], env: &[(String, String)]) -> String {
    let mut c = Command::new(bin);
    for (k, _) in std::env::vars_os() {
        if k.to_string_lossy().starts_with("LEEP_") {
            c.env_remove(k);
        }
    }
    c.args(page).arg("--help").env("NO_COLOR", "1");
    for (k, v) in env {
        c.env(k, v);
    }
    let out = c.output().expect("running the binary for its help");
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// The subcommands a help page lists: under clap's `Commands:` or a
/// grouped heading of the CLI's own (`Work:`, `Branches:`), any heading but
/// options, arguments and usage; lines indented by exactly two spaces whose
/// first word is a command name (deeper ones continue a description).
/// `help` is left out. A word that is no command only costs a page that
/// prints an error.
fn subcommands(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut inside = false;
    for line in text.lines() {
        if !line.starts_with(' ') && !line.trim().is_empty() {
            let h = line.trim_end().to_lowercase();
            inside = h.ends_with(':')
                && !["options:", "arguments:"].iter().any(|x| h.ends_with(x))
                && !h.starts_with("usage");
            continue;
        }
        if !inside || line.len() <= 2 || !line.starts_with("  ") || line[2..].starts_with(' ') {
            continue;
        }
        let name = line.split_whitespace().next().unwrap_or("");
        let name = name.trim_end_matches(',');
        let word = name.starts_with(|c: char| c.is_ascii_lowercase())
            && name
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
        if word && name != "help" && !out.iter().any(|o| o == name) {
            out.push(name.to_string());
        }
    }
    out
}

/// The variables a help page names as `[env: NAME]` or `[env: NAME=...]`.
fn env_names(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(i) = rest.find("[env: ") {
        rest = &rest[i + "[env: ".len()..];
        let end = rest
            .find(|c: char| !(c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_'))
            .unwrap_or(rest.len());
        out.push(rest[..end].to_string());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credentials_and_urls_are_secret_and_file_paths_are_not() {
        for n in [
            "LEEP_META",
            "LEEP_TOKEN",
            "LEEP_SOAK_POSTGRES_URL",
            "LEEP_S3_SECRET",
            "LEEP_MIRROR_URL",
            "LEEP_ADMIN_PASSWORD",
            "LEEP_ACCESS_KEY",
        ] {
            assert!(env_value_is_secret(n), "{n}");
        }
        for n in [
            "LEEP_TOKENS_FILE",
            "LEEP_SIGNING_KEY",
            "LEEP_MAX_CONCURRENT_PER_TOKEN",
            "LEEP_LISTEN",
            "LEEP_AGENT_MODEL",
            "LEEP_INDEX_KINDS",
        ] {
            assert!(!env_value_is_secret(n), "{n}");
        }
    }

    #[test]
    fn help_pages_are_parsed_for_subcommands_and_variables() {
        let page =
            "Usage: x [OPTIONS] <COMMAND>\n\nCommands:\n  serve   Run it, a long\n          \
                    description\n  verify  Check it\n  help    Print this\n\nOptions:\n      \
                    --meta <META>  Store [env: LEEP_META=postgres://u:p@h/db]\n      --token \
                    <T>  [env: LEEP_TOKEN]\n";
        assert_eq!(subcommands(page), ["serve", "verify"]);
        let grouped = "Usage: leep <COMMAND>\n\nWork:\n  init    Create\n  cherry-pick  Copy\n\n\
                       Exit codes:\n  0  ok\n";
        assert_eq!(subcommands(grouped), ["init", "cherry-pick"]);
        assert_eq!(env_names(page), ["LEEP_META", "LEEP_TOKEN"]);
    }
}
