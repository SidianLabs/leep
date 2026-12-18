//! `leep completions` prints scripts their shells accept.

use std::io::Write as _;
use std::process::{Command, Stdio};

fn script(shell: &str) -> String {
    // No working copy and no server: it must work from a shell's start-up.
    let dir = tempfile::tempdir().unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_leep"))
        .current_dir(dir.path())
        .env("LEEP_TOKEN", "not-for-the-script")
        .args(["completions", shell])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn every_shell_gets_the_commands_and_no_secrets() {
    for shell in ["bash", "zsh", "fish", "powershell"] {
        let s = script(shell);
        for want in ["cherry-pick", "merge-base", "squash"] {
            assert!(s.contains(want), "{shell}: {want}");
        }
        assert!(!s.contains("not-for-the-script"), "{shell}");
        let registers = match shell {
            "bash" => "complete -F _leep -o nosort -o bashdefault -o default leep\n",
            "zsh" => "#compdef leep\n",
            "fish" => "complete -c leep ",
            _ => "Register-ArgumentCompleter -Native -CommandName 'leep' ",
        };
        assert!(s.contains(registers), "{shell}: not for `leep`");
    }
}

/// A test that cannot run says so on the real stderr: `eprintln!` is
/// captured, and CI fails on any `SKIPPED:` line it sees.
fn skipped(why: &str) {
    use std::io::Write;
    let _ = writeln!(std::io::stderr().lock(), "SKIPPED: {why}");
}

/// Parse each script with its shell, where that shell is installed. On
/// Windows `bash` is the WSL stub and zsh and fish are absent, so all three
/// skip there and the test checks nothing.
#[test]
fn the_scripts_parse() {
    for shell in ["bash", "zsh", "fish"] {
        // Windows has a `bash` that only says WSL is not installed.
        let works = Command::new(shell)
            .args(["-c", "exit 0"])
            .output()
            .is_ok_and(|o| o.status.success());
        if !works {
            skipped(&format!("{shell} (install {shell}) in the_scripts_parse"));
            continue;
        }
        let Ok(mut child) = Command::new(shell)
            .arg("-n")
            .stdin(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
        else {
            panic!("{shell} did not start");
        };
        let text = script(shell);
        child
            .stdin
            .take()
            .unwrap()
            .write_all(text.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(
            out.status.success() && out.stderr.is_empty(),
            "{shell}: {out:?}"
        );
    }
}

/// What bash offers after `leep mer`, by running the script's function.
#[cfg(unix)]
#[test]
fn bash_completes_a_command_and_an_option() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("leep.bash");
    std::fs::write(&file, script("bash")).unwrap();
    let offered = |words: &str, n: usize| {
        let last = words.split(' ').next_back().unwrap();
        let prev = words.split(' ').rev().nth(1).unwrap();
        let test = format!(
            "source {}; COMP_WORDS=({words}); COMP_CWORD={n}; _leep leep '{last}' '{prev}'; \
             echo \"${{COMPREPLY[@]}}\"",
            file.display()
        );
        let Ok(out) = Command::new("bash").args(["-c", &test]).output() else {
            return None;
        };
        Some(String::from_utf8(out.stdout).unwrap().trim().to_string())
    };
    let Some(s) = offered("leep mer", 1) else {
        skipped("bash (install bash) in bash_completes_a_command_and_an_option");
        return;
    };
    assert_eq!(s, "merge merge-base");
    assert_eq!(offered("leep land --squ", 2).unwrap(), "--squash");
    // Global options are hidden from each command's help, not from here.
    assert_eq!(offered("leep land --serv", 2).unwrap(), "--server");
}
