//! Store and server URLs as an error message may show them. A URL can
//! carry a credential in its userinfo (`postgres://user:password@host/db`)
//! or its query (`?password=...`), and an error reaches a terminal, a CI log
//! or a bug report.

/// `s` with its userinfo replaced by `***@`, each query value by `***`
/// (keys kept, so `?sslmode=***` still says which option was wrong) and
/// its fragment by `#***`.
///
/// The URLs this is for are often malformed, with a raw `/`, `?`, `#` or
/// `@` in the password, so the userinfo is taken to end at the *last* `@`
/// after the scheme, wherever it is; only a `/` straight after the scheme
/// (`file:///...`, an empty authority) means there is none. When a `?` or
/// `#` comes before that `@`, everything after the scheme is replaced. That
/// redacts too much when a path or query holds an `@` (`https://h/a@b`
/// becomes `https://***@b`): a nuisance, where too little would print a
/// password.
/// The scheme is looked for only at the front, so a `://` inside a query
/// does not count. Text without a scheme is read the same way.
pub fn url(s: &str) -> String {
    let start = scheme_len(s);
    let (head, rest) = s.split_at(start);
    let mut out = head.to_string();
    let rest = match rest.rfind('@').filter(|_| !rest.starts_with('/')) {
        // A `?` or `#` before it: a password holding one, or an `@` in a
        // query value. Either way what follows may be part of a secret.
        Some(at) if rest[..at].contains(['?', '#']) => {
            out.push_str("***");
            return out;
        }
        Some(at) => {
            out.push_str("***@");
            &rest[at + 1..]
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

/// `text` (an error message, say) with [`url`] applied to every URL in it:
/// each `scheme://` and what follows up to whitespace, a quote or a
/// bracket.
pub fn text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(i) = rest.find("://") {
        let start = rest[..i]
            .rfind(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')))
            .map_or(0, |j| j + 1);
        let end = rest[i..]
            .find(|c: char| {
                c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>' | '(' | ')' | '`')
            })
            .map_or(rest.len(), |j| i + j);
        out.push_str(&rest[..start]);
        if start == i {
            // No scheme before it: not a URL.
            out.push_str(&rest[i..i + 3]);
            rest = &rest[i + 3..];
            continue;
        }
        out.push_str(&url(&rest[start..end]));
        rest = &rest[end..];
    }
    out.push_str(rest);
    out
}

/// The length of `scheme://` at the front of `s` (RFC 3986: a letter, then
/// letters, digits, `+`, `-` or `.`), or 0.
fn scheme_len(s: &str) -> usize {
    let Some(colon) = s.find("://") else {
        return 0;
    };
    let scheme = &s[..colon];
    let ok = scheme.starts_with(|c: char| c.is_ascii_alphabetic())
        && scheme
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'));
    if ok {
        colon + 3
    } else {
        0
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
    use super::{text, url};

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
            ("u:SENTINEL@h/db?x=http://y", "***@h/db?x=***"),
            ("u:SENTINEL@h:5432/db", "***@h:5432/db"),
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
            ("http://localhost:7070", "http://localhost:7070"),
            ("", ""),
        ];
        for (input, want) in cases {
            assert_eq!(url(input), want, "{input}");
            assert!(!url(input).contains("SENTINEL"), "{input}");
        }
    }

    #[test]
    fn every_url_in_a_message_is_redacted() {
        assert_eq!(
            text("error sending request for url (http://u:SENTINEL@minio:9000/b/k?X-Sig=SENTINEL): refused"),
            "error sending request for url (http://***@minio:9000/b/k?X-Sig=***): refused"
        );
        assert_eq!(
            text("connect \"postgres://a:SENTINEL@h/db\" and https://ok/x"),
            "connect \"postgres://***@h/db\" and https://ok/x"
        );
        assert_eq!(text("no url :// here"), "no url :// here");
        assert_eq!(text(""), "");
    }

    /// For any password (printable ASCII, so raw `/`, `?`, `#`, `@`, `&`
    /// and `:` included), in the userinfo or the query, no part of it longer
    /// than its two-letter markers comes back.
    #[test]
    fn no_password_survives() {
        let mut seed: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let mut word = |n: usize, printable: bool| -> String {
            (0..n)
                .map(|_| {
                    let r = next();
                    if printable {
                        char::from(b' ' + (r % 95) as u8)
                    } else {
                        char::from(b'a' + (r % 26) as u8)
                    }
                })
                .collect()
        };
        for _ in 0..20_000 {
            let user = word(4, false);
            let password = format!("PW{}PW", word(12, true));
            let host = word(8, false);
            let shapes = [
                format!("postgres://{user}:{password}@{host}:5432/db"),
                format!("postgres://{user}:{password}@{host}/db?sslmode=require"),
                format!("postgres://{host}/db?password={password}"),
                format!("{user}:{password}@{host}/db"),
            ];
            for s in shapes {
                let out = url(&s);
                let inner = &password[2..password.len() - 2];
                assert!(!out.contains(inner), "{s:?} -> {out:?}");
            }
        }
    }
}
