//! Keep environment values out of `--help`. clap shows an option's
//! environment value in its help (`[env: NAME=value]`) unless the option
//! sets `hide_env_values`, so a help page pasted into a CI log or a bug
//! report would carry the caller's database URL, password or token. Naming
//! the variables that are secret has to guess (`LEEP_META` holds
//! `postgres://user:password@host`), so every binary hides every value and
//! help shows only the variable's name.

use clap::Command;

/// `cmd` with every option's environment value hidden from help, in every
/// subcommand at any depth. Each binary parses with the returned command.
pub fn hide_env_values(cmd: Command) -> Command {
    cmd.mut_args(|a| a.hide_env_values(true))
        .mut_subcommands(hide_env_values)
}

/// Parse the process's arguments as `P`, with [`hide_env_values`]; the
/// stand-in for `P::parse()`.
pub fn parse<P: clap::Parser>() -> P {
    let mut cmd = hide_env_values(P::command());
    let m = cmd.get_matches_mut();
    P::from_arg_matches(&m).unwrap_or_else(|e| e.format(&mut cmd).exit())
}

#[cfg(feature = "test-support")]
pub use scan::{env_args, help_leaks, subcommand_paths, HelpScan};

/// Checks for the binaries' tests. They run processes, so they are built
/// only with the `test-support` feature, which only dev-dependencies enable.
#[cfg(feature = "test-support")]
mod scan {
    use clap::{Arg, Command};
    use std::path::Path;

    /// Every option of `cmd` that reads an environment variable, hidden
    /// ones included, in every subcommand at any depth: the subcommand path
    /// and the option.
    pub fn env_args(cmd: &Command) -> Vec<(Vec<String>, Arg)> {
        let mut out = Vec::new();
        let mut todo: Vec<(Vec<String>, &Command)> = vec![(Vec::new(), cmd)];
        while let Some((path, c)) = todo.pop() {
            for a in c.get_arguments().filter(|a| a.get_env().is_some()) {
                out.push((path.clone(), a.clone()));
            }
            for sc in c.get_subcommands() {
                let mut p = path.clone();
                p.push(sc.get_name().to_string());
                todo.push((p, sc));
            }
        }
        out
    }

    /// What [`help_leaks`] found.
    #[derive(Debug, Default)]
    pub struct HelpScan {
        /// The pages read, as the arguments before `-h` or `--help`.
        pub pages: Vec<Vec<String>>,
        /// The variables set to a sentinel.
        pub vars: Vec<String>,
        /// How many of the pages read printed a usage line: a binary that
        /// printed nothing would have none.
        pub usage: usize,
        /// The page, flag and variable of each sentinel printed.
        pub leaks: Vec<(Vec<String>, &'static str, String)>,
    }

    /// Pages below this depth are not read: no binary nests that deep, and
    /// a word misread as a subcommand cannot loop.
    const MAX_DEPTH: usize = 6;

    /// Every subcommand of `cmd` at any depth, hidden ones included, as
    /// the arguments that reach it; `help` left out.
    pub fn subcommand_paths(cmd: &Command) -> Vec<Vec<String>> {
        let mut out = Vec::new();
        let mut todo: Vec<(Vec<String>, &Command)> = vec![(Vec::new(), cmd)];
        while let Some((path, c)) = todo.pop() {
            for sc in c.get_subcommands().filter(|sc| sc.get_name() != "help") {
                let mut p = path.clone();
                p.push(sc.get_name().to_string());
                out.push(p.clone());
                todo.push((p, sc));
            }
        }
        out
    }

    /// Read `bin -h` and `bin --help`, and both for every subcommand the
    /// pages list, at any depth. With `known`, the binary's own command,
    /// its hidden subcommands and hidden options are read too. Then set
    /// each variable any page or `known` names to a sentinel, read every
    /// page again and report each one that prints a sentinel. The caller's
    /// own `LEEP_` variables are removed from the child's environment, so
    /// they cannot reach a test log either way.
    pub fn help_leaks(bin: &Path, known: Option<&Command>) -> HelpScan {
        let name = bin
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        let mut scan = HelpScan::default();
        let mut todo: Vec<Vec<String>> = vec![Vec::new()];
        let mut vars: Vec<String> = Vec::new();
        if let Some(cmd) = known {
            todo.extend(subcommand_paths(cmd));
            vars.extend(
                env_args(cmd)
                    .iter()
                    .map(|(_, a)| a.get_env().unwrap().to_string_lossy().into_owned()),
            );
        }
        while let Some(page) = todo.pop() {
            for flag in ["-h", "--help"] {
                let text = help(bin, &page, flag, &[]);
                scan.usage += usize::from(text.contains("Usage:"));
                vars.extend(env_names(&text));
                if page.len() < MAX_DEPTH {
                    for sub in subcommands(&text).into_iter().filter(|s| *s != name) {
                        let mut next = page.clone();
                        next.push(sub);
                        if !scan.pages.contains(&next) && !todo.contains(&next) {
                            todo.push(next);
                        }
                    }
                }
            }
            scan.pages.push(page);
        }
        vars.sort();
        vars.dedup();
        let env: Vec<(String, String)> = vars
            .iter()
            .map(|n| (n.clone(), format!("leep-help-sentinel-{n}")))
            .collect();
        for page in &scan.pages {
            for flag in ["-h", "--help"] {
                let text = help(bin, page, flag, &env);
                for (n, v) in &env {
                    if text.contains(v.as_str()) {
                        scan.leaks.push((page.clone(), flag, n.clone()));
                    }
                }
            }
        }
        scan.vars = vars;
        scan
    }

    /// `bin PAGE... FLAG`, stdout and stderr, with only `env` among the
    /// `LEEP_` variables, run in the temporary directory so no checkout or
    /// config file of the caller's is read.
    fn help(bin: &Path, page: &[String], flag: &str, env: &[(String, String)]) -> String {
        let tmp = std::env::temp_dir();
        let mut c = std::process::Command::new(bin);
        for (k, _) in std::env::vars_os() {
            if k.to_string_lossy().starts_with("LEEP_") {
                c.env_remove(k);
            }
        }
        c.args(page)
            .arg(flag)
            .current_dir(&tmp)
            .env("HOME", &tmp)
            .env("XDG_CONFIG_HOME", &tmp)
            .env("NO_COLOR", "1");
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
    /// grouped heading of the CLI's own (`Work:`, `Branches:`), any heading
    /// but options, arguments and usage; lines indented by exactly two
    /// spaces whose first word is a command name (deeper ones continue a
    /// description) and the name padded from the rest by two spaces or
    /// more. `help` is left out. A word that is no command only
    /// costs a page that prints an error.
    pub(super) fn subcommands(text: &str) -> Vec<String> {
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
            // clap pads a command's name from its description by two
            // spaces or more; an example (`  leep land --ref main`) has one.
            let after = &line[2 + name.len()..];
            if !(after.is_empty() || after.starts_with("  ")) {
                continue;
            }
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

    /// The variables a help page names as `[env: NAME]` or
    /// `[env: NAME=...]`.
    pub(super) fn env_names(text: &str) -> Vec<String> {
        let mut out = Vec::new();
        let mut rest = text;
        while let Some(i) = rest.find("[env: ") {
            rest = &rest[i + "[env: ".len()..];
            let end = rest
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .unwrap_or(rest.len());
            out.push(rest[..end].to_string());
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Arg;

    fn cli() -> Command {
        Command::new("x")
            .arg(Arg::new("meta").long("meta").env("X_META").global(true))
            .subcommand(Command::new("a").subcommand(
                Command::new("b").subcommand(
                    Command::new("c").arg(Arg::new("t").long("t").env("X_T").hide(true)),
                ),
            ))
    }

    #[test]
    fn every_value_is_hidden_at_any_depth() {
        let mut cmd = hide_env_values(cli());
        cmd.build();
        let mut seen = 0;
        let mut todo = vec![&cmd];
        while let Some(c) = todo.pop() {
            for a in c.get_arguments().filter(|a| a.get_env().is_some()) {
                assert!(a.is_hide_env_values_set(), "{} {:?}", c.get_name(), a);
                seen += 1;
            }
            todo.extend(c.get_subcommands());
        }
        // `meta` on the root and propagated to a, b and c; `t` on c.
        assert_eq!(seen, 5);
    }

    #[cfg(feature = "test-support")]
    #[test]
    fn help_pages_are_parsed_for_subcommands_and_variables() {
        use scan::{env_names, subcommands};
        let page =
            "Usage: x [OPTIONS] <COMMAND>\n\nCommands:\n  serve   Run it, a long\n          \
                    description\n  verify  Check it\n  help    Print this\n\nOptions:\n      \
                    --meta <META>  Store [env: LEEP_META=postgres://u:p@h/db]\n      --token \
                    <T>  [env: LEEP_TOKEN]\n";
        assert_eq!(subcommands(page), ["serve", "verify"]);
        let grouped = "Usage: leep <COMMAND>\n\nWork:\n  init    Create\n  cherry-pick  Copy\n\n\
                       Exit codes:\n  0  ok\n\nExamples:\n  leep land --ref main\n  status\n";
        assert_eq!(subcommands(grouped), ["init", "cherry-pick", "status"]);
        assert_eq!(env_names(page), ["LEEP_META", "LEEP_TOKEN"]);
        let mut names: Vec<String> = env_args(&cli())
            .iter()
            .map(|(p, a)| format!("{}:{}", p.join(" "), a.get_env().unwrap().to_string_lossy()))
            .collect();
        names.sort();
        assert_eq!(names, [":X_META", "a b c:X_T"]);
        assert_eq!(
            subcommand_paths(&cli()),
            [vec!["a"], vec!["a", "b"], vec!["a", "b", "c"]]
        );
    }
}
