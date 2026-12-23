//! A command's output on stdout, for every Leep binary.
//!
//! Rust ignores SIGPIPE, so once the reader of stdout goes away
//! (`leep log | head -1`) every write fails with `BrokenPipe`, and `println!`
//! panics on that. Restoring the default SIGPIPE disposition instead would
//! also kill a server that writes to a closed socket, so the binaries write
//! through these functions and the [`out!`](crate::out) and
//! [`outln!`](crate::outln) macros, which end the process quietly.

use std::fmt;
use std::io::{self, Write};

/// Exit status once stdout's reader has gone: what a shell reports for a
/// process killed by SIGPIPE (128 + 13), as for `git log | head -1`. Not 0,
/// because the command stopped before it finished.
pub const BROKEN_PIPE_EXIT: i32 = 141;

/// Exit with [`BROKEN_PIPE_EXIT`] if `e` says stdout's reader has gone.
pub fn exit_if_broken_pipe(e: &io::Error) {
    if e.kind() == io::ErrorKind::BrokenPipe {
        // Destructors do not run; every caller is a one-shot command that
        // must survive SIGINT at the same point anyway.
        std::process::exit(BROKEN_PIPE_EXIT);
    }
}

/// `print!` that exits quietly when the reader has gone. Any other error
/// panics, as `print!` does.
pub fn print(args: fmt::Arguments<'_>) {
    #[cfg(feature = "test-support")]
    if capture::take(|| fmt::format(args).into_bytes()) {
        return;
    }
    let res = io::stdout().lock().write_fmt(args);
    if let Err(e) = res {
        exit_if_broken_pipe(&e);
        panic!("failed printing to stdout: {e}");
    }
}

/// Write `bytes` and flush, exiting quietly when the reader has gone. Other
/// errors (a full disk behind `>`) are the caller's to report.
pub fn write_all(bytes: &[u8]) -> io::Result<()> {
    #[cfg(feature = "test-support")]
    if capture::take(|| bytes.to_vec()) {
        return Ok(());
    }
    let res = {
        let mut out = io::stdout().lock();
        out.write_all(bytes).and_then(|()| out.flush())
    };
    if let Err(e) = &res {
        exit_if_broken_pipe(e);
    }
    res
}

/// For tests that call a command's functions in process: what they print
/// through [`print()`] and [`write_all`] on this thread, instead of stdout.
#[cfg(feature = "test-support")]
pub mod capture {
    use std::cell::RefCell;

    thread_local! {
        static SINK: RefCell<Option<Vec<u8>>> = const { RefCell::new(None) };
    }

    /// Run `f`, and return what it printed on this thread. A panic inside
    /// `f` leaves nothing captured for the next call.
    pub fn output<R>(f: impl FnOnce() -> R) -> (R, String) {
        SINK.with(|s| *s.borrow_mut() = Some(Vec::new()));
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                SINK.with(|s| *s.borrow_mut() = None);
            }
        }
        let _reset = Reset;
        let r = f();
        let out = SINK.with(|s| s.borrow_mut().take()).unwrap_or_default();
        (r, String::from_utf8_lossy(&out).into_owned())
    }

    /// Whether a capture is on; if so, the bytes are added to it.
    pub(super) fn take(bytes: impl FnOnce() -> Vec<u8>) -> bool {
        SINK.with(|s| match s.borrow_mut().as_mut() {
            Some(buf) => {
                buf.extend(bytes());
                true
            }
            None => false,
        })
    }
}

/// Stdout as an [`io::Write`] that exits quietly when the reader has gone,
/// for a one-shot command's log writer. Never for a long-running server,
/// which must outlive whatever reads its logs.
#[derive(Clone, Copy, Debug, Default)]
pub struct Stdout;

impl Write for Stdout {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        io::stdout().write(buf).inspect_err(exit_if_broken_pipe)
    }

    fn write_all(&mut self, buf: &[u8]) -> io::Result<()> {
        io::stdout().write_all(buf).inspect_err(exit_if_broken_pipe)
    }

    fn flush(&mut self) -> io::Result<()> {
        io::stdout().flush().inspect_err(exit_if_broken_pipe)
    }
}

/// `print!` through [`print()`]: exits with [`BROKEN_PIPE_EXIT`] instead of
/// panicking when stdout's reader has gone.
#[macro_export]
macro_rules! out {
    ($($arg:tt)*) => {
        $crate::stdout::print(::std::format_args!($($arg)*))
    };
}

/// `println!` through [`print()`]: exits with [`BROKEN_PIPE_EXIT`] instead of
/// panicking when stdout's reader has gone.
#[macro_export]
macro_rules! outln {
    () => {
        $crate::stdout::print(::std::format_args!("\n"))
    };
    ($($arg:tt)*) => {
        $crate::stdout::print(::std::format_args!("{}\n", ::std::format_args!($($arg)*)))
    };
}
