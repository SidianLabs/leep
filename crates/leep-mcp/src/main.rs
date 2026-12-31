//! `leep-mcp`: MCP server over stdio. Stdout carries protocol messages only;
//! every log line goes to stderr.

use std::io::{self, BufRead, Write};
use std::process::ExitCode;

use leep_mcp::{Config, Server};

fn main() -> ExitCode {
    // No argument parser: stdio is the protocol and other arguments were
    // always ignored, so only `--version` is recognised, letting operators
    // tell builds apart without starting a session.
    if matches!(std::env::args().nth(1).as_deref(), Some("--version" | "-V")) {
        println!("leep-mcp {}", leep_core::build_version!());
        return ExitCode::SUCCESS;
    }
    let cfg = match Config::from_env() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("leep-mcp: {e}");
            return ExitCode::from(2);
        }
    };
    eprintln!(
        "leep-mcp: serving {} over stdio",
        leep_core::redact::url(&cfg.server)
    );
    let server = Server::new(cfg);
    let mut out = io::stdout().lock();
    let mut input = io::stdin().lock();
    let mut buf = Vec::new();
    loop {
        // Bytes, not `lines()`: a line that is not UTF-8 is answered as a
        // parse error instead of ending the session.
        buf.clear();
        match input.read_until(b'\n', &mut buf) {
            Ok(0) => break,
            Ok(_) => {}
            Err(e) => {
                eprintln!("leep-mcp: stdin error: {e}");
                return ExitCode::from(1);
            }
        }
        let line = buf.strip_suffix(b"\n").unwrap_or(&buf);
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if std::str::from_utf8(line).is_ok_and(|l| l.trim().is_empty()) {
            continue;
        }
        if let Some(reply) = server.handle_bytes(line) {
            if writeln!(out, "{reply}").and_then(|_| out.flush()).is_err() {
                return ExitCode::from(1);
            }
        }
    }
    ExitCode::SUCCESS
}
