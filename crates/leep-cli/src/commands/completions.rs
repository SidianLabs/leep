//! `leep completions <shell>`: a completion script on stdout, made from the
//! command definitions, so it always matches this binary.

use std::io::Write as _;

use clap::{Args, ValueEnum};

use crate::error::Result;

#[derive(Args, Debug)]
pub struct CompletionsArgs {
    /// The shell to write the script for.
    pub shell: Shell,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
pub enum Shell {
    Bash,
    Zsh,
    Fish,
    #[value(name = "powershell")]
    PowerShell,
}

/// The script for `shell`, completing a command named `leep`.
pub fn script(shell: Shell) -> Vec<u8> {
    let generator = match shell {
        Shell::Bash => clap_complete::Shell::Bash,
        Shell::Zsh => clap_complete::Shell::Zsh,
        Shell::Fish => clap_complete::Shell::Fish,
        Shell::PowerShell => clap_complete::Shell::PowerShell,
    };
    let mut out = Vec::new();
    clap_complete::generate(generator, &mut crate::cli::command(), "leep", &mut out);
    out
}

pub fn run(args: &CompletionsArgs) -> Result<i32> {
    std::io::stdout().write_all(&script(args.shell))?;
    Ok(0)
}
