//! `conflicted_count` on every exit 5 answer with `--json`: how many paths
//! the working copy records as in conflict after the command, with markers
//! or without, each once.
//!
//! A command that stops prints its answer through
//! [`print_answer`](crate::commands::print_answer), which adds the field
//! where the answer is printed, so nothing waits. An exit 5 error gets it
//! from [`CliError::report`](crate::error::CliError::report), from the
//! count [`run_with`](crate::cli) read after the command, under its lock.

use std::cell::Cell;

use crate::state::WorkCopy;

thread_local! {
    /// The count for an exit 5 error, read after the command returned.
    static FOR_ERROR: Cell<Option<usize>> = const { Cell::new(None) };
    /// Whether an exit 5 answer went out through `print_answer`.
    static STOP_PRINTED: Cell<bool> = const { Cell::new(false) };
}

/// The count for the error printed after the command; `None` when it is
/// not known.
pub(crate) fn set_for_error(n: Option<usize>) {
    FOR_ERROR.with(|c| c.set(n));
}

pub(crate) fn for_error() -> Option<usize> {
    FOR_ERROR.with(Cell::get)
}

pub(crate) fn stop_printed(yes: bool) {
    STOP_PRINTED.with(|c| c.set(yes));
}

/// Whether an exit 5 answer was printed with the field since the last
/// call; clears it.
pub(crate) fn take_stop_printed() -> bool {
    STOP_PRINTED.with(|c| c.replace(false))
}

/// The number of paths the working copy around the current directory
/// records as in conflict; `None` outside a working copy or when its state
/// cannot be read.
pub(crate) fn conflicted_here() -> Option<usize> {
    let root = crate::wc_lock::root_of(&std::env::current_dir().ok()?)?;
    Some(WorkCopy::open(&root).ok()?.conflicted_count())
}

/// The answer `text` of a command that ends with `code`: as it is unless
/// `code` is 5, which adds the working copy's `count`.
pub(crate) fn for_exit(text: String, code: i32, count: impl FnOnce() -> usize) -> String {
    if code != crate::error::exit::CONFLICT {
        return text;
    }
    stop_printed(true);
    with_conflicted_count(text, count())
}

/// `text`, a pretty-printed answer, with `"conflicted_count": n` as its
/// last field. Done on the text, so the rest of the answer stays byte for
/// byte as the command printed it. Anything but an object is left as it is.
pub(crate) fn with_conflicted_count(text: String, n: usize) -> String {
    let Ok(serde_json::Value::Object(map)) = serde_json::from_str::<serde_json::Value>(&text)
    else {
        return text;
    };
    debug_assert!(!map.contains_key("conflicted_count"), "{text}");
    if map.is_empty() {
        return format!("{{\n  \"conflicted_count\": {n}\n}}");
    }
    let Some(body) = text.trim_end().strip_suffix('}') else {
        return text;
    };
    format!("{},\n  \"conflicted_count\": {n}\n}}", body.trim_end())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_count_goes_last_and_the_rest_stays_as_printed() {
        let v = serde_json::json!({ "status": "conflicts", "b": [1, 2], "a": {"x": 1} });
        let text = serde_json::to_string_pretty(&v).unwrap();
        let out = with_conflicted_count(text.clone(), 3);
        let head = text.strip_suffix("\n}").unwrap();
        assert_eq!(out, format!("{head},\n  \"conflicted_count\": 3\n}}"));
        let back: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(back["conflicted_count"], 3);
        assert_eq!(back["a"], v["a"]);
        assert_eq!(
            with_conflicted_count("{}".into(), 0),
            "{\n  \"conflicted_count\": 0\n}"
        );
        assert_eq!(with_conflicted_count("[1]".into(), 2), "[1]");
    }

    #[test]
    fn any_other_exit_prints_the_answer_byte_for_byte() {
        let v = serde_json::json!({ "status": "merged", "conflicts": [], "n": 1 });
        let text = serde_json::to_string_pretty(&v).unwrap();
        stop_printed(false);
        for code in [0, 1, 3, 4, 6, 7] {
            let out = for_exit(text.clone(), code, || panic!("counted for exit {code}"));
            assert_eq!(out, text, "exit {code}");
        }
        assert!(!take_stop_printed());
        let out = for_exit(text.clone(), 5, || 2);
        assert!(out.ends_with(",\n  \"conflicted_count\": 2\n}"), "{out}");
        assert!(take_stop_printed());
    }
}
