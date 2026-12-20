//! Store and server URLs as an error message may show them. A URL can
//! carry a credential in its userinfo (`postgres://user:password@host/db`)
//! or its query (`?password=...`), and an error reaches a terminal, a CI log
//! or a bug report.

/// `s` with its userinfo replaced by `***@`, each query value by `***` and
/// its fragment by `#***`.
///
/// The URLs this is for are often malformed, with a raw `/`, `?`, `#`, `@`
/// or space in the password, so the rules lean to redacting too much:
///
/// - The scheme counts only at the front, and is whatever comes before the
///   first `://` if that holds no `/`, `?`, `#`, `@` or `:` (`my_pg://`
///   too), as in [`text`]. A scheme-less `//` starts an authority too.
/// - The userinfo runs to the *last* `@` after the scheme, wherever it is.
///   Only a `/` straight after the scheme (`file:///...`, an empty
///   authority) means there is none. So `https://h/a@b` becomes
///   `https://***@b`.
/// - When a `?` or `#` comes before that `@`, everything after the scheme
///   becomes `***`: either the password holds one, or the `@` is in a query
///   value, and what follows may be part of a secret.
/// - With no `@`, an authority `name:rest` whose `rest` is not a port is
///   userinfo that lost its `@`; everything after the colon becomes `***`.
/// - Query keys are kept (`?sslmode=***`) so a message still says which
///   option was wrong. A secret put in key position (`?hunter2=1`) stays,
///   unless it holds a character no option name has.
pub fn url(s: &str) -> String {
    scrub(s, "***@")
}

/// `s` with its userinfo removed (not masked) and query values and
/// fragment masked as in [`url`]: for output that reads as an address.
/// It is not the same address: passed back, it reaches the server only
/// where the credential was not in the URL, and it names a different
/// token store entry when the userinfo was part of the key.
pub fn without_credentials(s: &str) -> String {
    scrub(s, "")
}

fn scrub(s: &str, mark: &str) -> String {
    let start = match scheme_len(s) {
        0 if s.starts_with("//") => 2,
        n => n,
    };
    let (head, rest) = s.split_at(start);
    let mut out = head.to_string();
    let rest = match rest.rfind('@').filter(|_| !rest.starts_with('/')) {
        Some(at) if rest[..at].contains(['?', '#']) => {
            out.push_str("***");
            return out;
        }
        Some(at) => {
            out.push_str(mark);
            &rest[at + 1..]
        }
        None if start > 0 => {
            let authority = &rest[..rest.find(['/', '?', '#']).unwrap_or(rest.len())];
            if let Some(colon) = lost_userinfo(authority) {
                out.push_str(&rest[..=colon]);
                out.push_str("***");
                return out;
            }
            rest
        }
        None => rest,
    };
    let end = rest.find(['?', '#']).unwrap_or(rest.len());
    out.push_str(&rest[..end]);
    let rest = &rest[end..];
    if let Some(q) = rest.strip_prefix('?') {
        let (query, fragment) = q.split_at(q.find('#').unwrap_or(q.len()));
        out.push('?');
        for (i, pair) in query.split('&').enumerate() {
            if i > 0 {
                out.push('&');
            }
            match pair.split_once('=') {
                Some((k, _)) if is_key(k) => {
                    out.push_str(k);
                    out.push_str("=***");
                }
                _ if pair.is_empty() => {}
                _ => out.push_str("***"),
            }
        }
        if !fragment.is_empty() {
            out.push_str("#***");
        }
    } else if rest.starts_with('#') {
        out.push_str("#***");
    }
    out
}

/// The colon of an authority with no `@` that reads `name:secret`: a colon
/// not followed by a port alone. `host`, `host:5432`, `[::1]` and
/// `[::1]:5432` are hosts. A password of digits only cannot be told from a
/// port, so `postgres://leep:12345678` is left as it is.
fn lost_userinfo(authority: &str) -> Option<usize> {
    // An unclosed `[` is no IPv6 host: the colon rule applies from the start.
    let host_end = match authority.strip_prefix('[') {
        Some(v6) => v6.find(']').map_or(0, |e| e + 2),
        None => 0,
    };
    let colon = host_end + authority[host_end..].find(':')?;
    let port = &authority[colon + 1..];
    (!port.bytes().all(|b| b.is_ascii_digit())).then_some(colon)
}

/// Closing punctuation that may follow a URL in a sentence.
const AFTER_URL: &[char] = &['"', '\'', '`', ')', ']', '}', '>', ',', '.', ';', ':', '!'];

/// `text` (an error message, say) with [`url`] applied to every URL in it.
///
/// A URL starts at a `://`, with whatever run of scheme characters comes
/// before it, even none or one starting with a digit (`1postgres://`,
/// `://`): a mistyped scheme still names a credential. It runs to the next
/// whitespace, less closing punctuation after its last `@` (a quote or
/// bracket before it stays inside, as part of a password). A space in a
/// password cannot be told from the end of the URL: when what came before
/// the space reads `name:rest` after the scheme (a userinfo with a colon,
/// or with no `@` a colon whose rest is no port), the URL runs on to the
/// whitespace after the last `@` on the line, if one comes before another
/// `://`. A URL with no such shape (`http://host:7070`, `https://h/x`)
/// never takes an e-mail address later on the line as its own; one that
/// has it may, and then shows that address's host, its credential still
/// masked.
///
/// Limits, besides [`url`]'s: a credential with no `://` before it
/// (`u:pw@host`, `//u:pw@host`) is not found, and a space in a query
/// value, in a password whose `@` was lost, or in a userinfo with no `:`
/// before the space (`postgres://SEC RET@h/db`) ends the URL, and what
/// follows it is printed. Each URL rescans the rest of its line, which is
/// quadratic in the line's length; error lines are short.
pub fn text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(i) = rest.find("://") {
        let whitespace_after = |from: usize| {
            rest[from..]
                .find(char::is_whitespace)
                .map_or(rest.len(), |j| from + j)
        };
        let mut end = whitespace_after(i);
        let body = &rest[i + 3..end];
        let authority = &body[..body.find(['/', '?', '#']).unwrap_or(body.len())];
        // `name:rest` before the space: the password may go on after it.
        let password_open = match body.rfind('@') {
            Some(at) => body[..at].contains(':'),
            None => lost_userinfo(authority).is_some(),
        };
        if password_open {
            let line = &rest[end..rest[end..].find('\n').map_or(rest.len(), |j| end + j)];
            let line = &line[..line.find("://").unwrap_or(line.len())];
            // The last `@`: a password may hold more than one.
            if let Some(at) = line.rfind('@') {
                end = whitespace_after(end + at);
            }
        }
        let token = &rest[i + 3..end];
        let after_at = token.rfind('@').map_or(0, |a| a + 1);
        let core = after_at + token[after_at..].trim_end_matches(AFTER_URL).len();
        out.push_str(&rest[..i + 3]);
        // As an authority after `//`, whatever the scheme was.
        out.push_str(&url(&format!("//{}", &token[..core]))[2..]);
        out.push_str(&token[core..]);
        rest = &rest[end..];
    }
    out.push_str(rest);
    out
}

/// The length of `scheme://` at the front of `s`, or 0. The scheme is
/// whatever comes before the first `://` if it holds no `/`, `?`, `#`, `@`
/// or `:` (a `:` there is a userinfo whose password holds `://`), close to
/// the rule [`text`] uses: a mistyped or made-up scheme (`my_pg://`,
/// `1pg://`) still names a credential, so all three functions agree.
fn scheme_len(s: &str) -> usize {
    match s.find("://") {
        Some(colon) if !s[..colon].contains(['/', '?', '#', '@', ':']) => colon + 3,
        _ => 0,
    }
}

/// A query key worth keeping: a plain option name, nothing that could be a
/// value pasted in the wrong place.
fn is_key(k: &str) -> bool {
    !k.is_empty()
        && k.len() <= 40
        && k.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
}

#[cfg(test)]
mod tests {
    use super::{text, url, without_credentials};

    #[test]
    fn credentials_are_removed_and_the_rest_kept() {
        let cases = [
            (
                "postgres://leep:SENTINEL@db.internal:5432/leep",
                "postgres://***@db.internal:5432/leep",
            ),
            ("postgres://SENTINEL@h/db", "postgres://***@h/db"),
            (
                "postgres://h/db?sslmode=nonsense&password=SENTINEL",
                "postgres://h/db?sslmode=***&password=***",
            ),
            (
                "postgres://leep:SEN/TINEL@db/leep",
                "postgres://***@db/leep",
            ),
            ("postgres://leep:SEN#TINEL@db/leep", "postgres://***"),
            ("postgres://leep:SEN?TINEL@db/leep", "postgres://***"),
            (
                "postgres://leep:S@SENTINEL@db/leep",
                "postgres://***@db/leep",
            ),
            (
                "postgres://leep:SEN TINEL@db/leep",
                "postgres://***@db/leep",
            ),
            ("u:SENTINEL@h/db?x=http://y", "***@h/db?x=***"),
            ("u:SENTINEL@h:5432/db", "***@h:5432/db"),
            ("//leep:SENTINEL@h/db", "//***@h/db"),
            ("postgres://leep:SENTINEL/db", "postgres://leep:***"),
            ("postgres://leep:SENTINEL", "postgres://leep:***"),
            // Any run before `://` is a scheme, as in `text`.
            ("my_pg://u:SENTINEL@h/db", "my_pg://***@h/db"),
            ("my_pg://u:SENTINEL", "my_pg://u:***"),
            ("1pg://u:SENTINEL@h", "1pg://***@h"),
            ("é://u:SENTINEL@h", "é://***@h"),
            ("postgres://h:5432/db", "postgres://h:5432/db"),
            // An unclosed `[` falls to the colon rule.
            ("postgres://[u:SENTINEL/db", "postgres://[u:***"),
            ("postgres://[::1]:5432/db", "postgres://[::1]:5432/db"),
            ("postgres://[::1]:SENTINEL/db", "postgres://[::1]:***"),
            ("s3://bucket?endpoint=http://u:SENTINEL@m:9000", "s3://***"),
            ("postgres://h/db?password=SEN@TINEL", "postgres://***"),
            ("mysql://u:p@ss:SENTINEL@h/db", "mysql://***@h/db"),
            ("https://h/x#SENTINEL", "https://h/x#***"),
            ("https://h/x?SENTINEL", "https://h/x?***"),
            ("https://h/x?a=1&SENTINEL#f", "https://h/x?a=***&***#***"),
            ("sqlite://./leep.db?mode=rwc", "sqlite://./leep.db?mode=***"),
            ("sqlite:./leep.db", "sqlite:./leep.db"),
            (
                "file:///var/lib/leep@2/blobs",
                "file:///var/lib/leep@2/blobs",
            ),
            ("/var/lib/leep@2/blobs", "/var/lib/leep@2/blobs"),
            ("http://localhost:7070", "http://localhost:7070"),
            ("", ""),
        ];
        for (input, want) in cases {
            assert_eq!(url(input), want, "{input}");
            assert!(!url(input).contains("SENTINEL"), "{input}");
        }
        assert_eq!(
            without_credentials("https://bot:SENTINEL@leep.example/"),
            "https://leep.example/"
        );
        assert_eq!(
            without_credentials("http://127.0.0.1:7070"),
            "http://127.0.0.1:7070"
        );
        assert_eq!(
            without_credentials("my_pg://u:SENTINEL@h/db"),
            "my_pg://h/db"
        );
        // The three agree on a made-up scheme.
        for s in [
            "my_pg://u:SENTINEL@h",
            "my_pg://u:SENTINEL",
            "x.y-z://u:SENTINEL@h",
        ] {
            assert!(!url(s).contains("SENTINEL"), "{s}");
            assert!(!without_credentials(s).contains("SENTINEL"), "{s}");
            assert!(!text(&format!("at {s} now")).contains("SENTINEL"), "{s}");
        }
    }

    #[test]
    fn every_url_in_a_message_is_redacted() {
        let cases = [
            (
                "error sending request for url (http://u:SENTINEL@minio:9000/b/k?X-Sig=SENTINEL): refused",
                "error sending request for url (http://***@minio:9000/b/k?X-Sig=***): refused",
            ),
            (
                "connect \"postgres://a:SENTINEL@h/db\" and https://ok/x",
                "connect \"postgres://***@h/db\" and https://ok/x",
            ),
            ("connect postgres://u:a SENTINEL@h/db failed", "connect postgres://***@h/db failed"),
            ("connect postgres://u:a'SENTINEL@h/db failed", "connect postgres://***@h/db failed"),
            ("connect (postgres://u:a(SENTINEL@h/db) x", "connect (postgres://***@h/db) x"),
            ("connect postgres://u:a`SENTINEL@h/db x", "connect postgres://***@h/db x"),
            ("x \"postgres://u:a\\\"SENTINEL@h/db\"", "x \"postgres://***@h/db\""),
            ("x postgres://h/db?password=abc)SENTINEL", "x postgres://h/db?password=***"),
            ("«postgres://u:SENTINEL@h/db»", "«postgres://***@h/db»"),
            ("→ https://u:SENTINEL@h/é → ok", "→ https://***@h/é → ok"),
            ("a «b» ünïcode", "a «b» ünïcode"),
            ("no url :// here", "no url :// here"),
            // A scheme run that is not a scheme still starts a URL.
            ("connect 1postgres://u:SENTINEL failed", "connect 1postgres://u:*** failed"),
            ("connect +pg://u:SENTINEL failed", "connect +pg://u:*** failed"),
            ("connect ://u:SENTINEL failed", "connect ://u:*** failed"),
            ("é://u:SENTINEL@h", "é://***@h"),
            ("postgres://[u:SENTINEL", "postgres://[u:***"),
            ("postgres://[::1]:5432/db ok", "postgres://[::1]:5432/db ok"),
            // An address later on the line is not this URL's.
            (
                "connect http://localhost:7070 failed: mail admin@example.com",
                "connect http://localhost:7070 failed: mail admin@example.com",
            ),
            (
                "got 5xx from https://api.example.com/v1/x; email ops@example.com",
                "got 5xx from https://api.example.com/v1/x; email ops@example.com",
            ),
            // Named limits: no `://`, and a password of digits only.
            ("login u:SECRET@h failed", "login u:SECRET@h failed"),
            ("x //u:SECRET@h y", "x //u:SECRET@h y"),
            ("postgres://leep:12345678 failed", "postgres://leep:12345678 failed"),
            // A space in a userinfo with no `:` before it ends the URL.
            ("x postgres://SEC RET@h/db", "x postgres://SEC RET@h/db"),
            ("tab\tpostgres://u:SENTINEL@h\tx", "tab\tpostgres://***@h\tx"),
            ("a\npostgres://u:SENTINEL@h\nb", "a\npostgres://***@h\nb"),
            ("", ""),
        ];
        for (input, want) in cases {
            assert_eq!(text(input), want, "{input}");
            assert!(!text(input).contains("SENTINEL"), "{input}");
        }
    }

    /// No 4-character window of `secret` is in `out`, unless the input has
    /// it outside the secret too (`b?pa` of a password and of `db?password`).
    fn no_window(secret: &str, out: &str, input: &str) {
        let elsewhere = input.replace(secret, "\n");
        let chars: Vec<char> = secret.chars().collect();
        for w in chars.windows(4) {
            let w: String = w.iter().collect();
            if elsewhere.contains(&w) {
                continue;
            }
            assert!(
                !out.contains(&w),
                "{w:?} of {secret:?} survives: {input:?} -> {out:?}"
            );
        }
    }

    /// For random passwords of printable ASCII (raw `/`, `?`, `#`, `@`,
    /// `&`, `:` and spaces included) in every shape [`url`] and [`text`]
    /// handle, no 4 characters of the password come back. The exceptions
    /// are the ones the doc comments name: no space or `&` in a query value,
    /// and no space in a password whose `@` was lost.
    #[test]
    fn no_password_survives() {
        let mut seed: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let mut word = |n: usize, from: &[u8]| -> String {
            (0..n)
                .map(|_| char::from(from[(next() % from.len() as u64) as usize]))
                .collect()
        };
        let printable: Vec<u8> = (b' '..=b'~').collect();
        // A raw `&` in a query value starts a new key, which is kept: the
        // trade-off [`url`] names.
        let query_safe: Vec<u8> = (b'!'..=b'~').filter(|&b| b != b'&').collect();
        let no_at: Vec<u8> = (b'!'..=b'~').filter(|&b| b != b'@').collect();
        let lower: Vec<u8> = (b'a'..=b'z').collect();
        for _ in 0..20_000 {
            let user = word(4, &lower);
            let host = word(8, &lower);
            let pw = format!("PW{}PW", word(12, &printable));
            let pw_query = format!("PW{}PW", word(12, &query_safe));
            let pw_no_at = format!("PW{}PW", word(12, &no_at));
            let urls = [
                (format!("postgres://{user}:{pw}@{host}:5432/db"), &pw),
                (
                    format!("postgres://{user}:{pw}@{host}/db?sslmode=require"),
                    &pw,
                ),
                (
                    format!("postgres://{host}/db?password={pw_query}"),
                    &pw_query,
                ),
                (format!("{user}:{pw}@{host}/db"), &pw),
                (format!("//{user}:{pw}@{host}/db"), &pw),
                (format!("postgres://{user}:{pw_no_at}"), &pw_no_at),
            ];
            for (s, secret) in &urls {
                no_window(secret, &url(s), s);
            }
            let seps = [" ", "\t", "\n", " « ", " → "];
            let mut sep = || seps[(word(1, b"01234").as_bytes()[0] - b'0') as usize];
            let (s1, s2) = (sep(), sep());
            let before = word(6, &printable);
            let after = word(6, &printable);
            // text() finds a URL by its scheme; the scheme-less shapes are not.
            for (s, secret) in urls.iter().filter(|(s, _)| s.starts_with("postgres://")) {
                let line = format!("{before}{s1}{s}{s2}{after}");
                no_window(secret, &text(&line), &line);
            }
        }
    }
}
