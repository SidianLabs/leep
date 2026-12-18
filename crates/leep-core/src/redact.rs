//! Store and server URLs as an error message may show them. A URL can
//! carry a credential in its userinfo (`postgres://user:password@host/db`)
//! or its query (`?password=...`), and an error reaches a terminal, a CI log
//! or a bug report.

/// `s` with its userinfo replaced by `***@` and its query and fragment by
/// `?***` and `#***`. Anything that is not a URL comes back as it was,
/// except an `@` before the first `/`, which is taken for userinfo.
pub fn url(s: &str) -> String {
    let start = s.find("://").map_or(0, |i| i + 3);
    let (head, rest) = s.split_at(start);
    let host_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let mut out = head.to_string();
    match rest[..host_end].rfind('@') {
        Some(at) => {
            out.push_str("***@");
            out.push_str(&rest[at + 1..host_end]);
        }
        None => out.push_str(&rest[..host_end]),
    }
    let tail = &rest[host_end..];
    let path_end = tail.find(['?', '#']).unwrap_or(tail.len());
    out.push_str(&tail[..path_end]);
    match tail[path_end..].chars().next() {
        Some('?') => out.push_str("?***"),
        Some('#') => out.push_str("#***"),
        _ => {}
    }
    out
}

#[cfg(test)]
mod tests {
    use super::url;

    #[test]
    fn credentials_are_removed_and_the_rest_kept() {
        let cases = [
            (
                "postgres://leep:SENTINEL@db.internal:5432/leep",
                "postgres://***@db.internal:5432/leep",
            ),
            ("postgres://SENTINEL@h/db", "postgres://***@h/db"),
            ("postgres://h/db?password=SENTINEL", "postgres://h/db?***"),
            (
                "s3://bucket?endpoint=http://u:SENTINEL@m:9000",
                "s3://bucket?***",
            ),
            ("mysql://u:p@ss:SENTINEL@h/db", "mysql://***@h/db"),
            ("https://h/x#SENTINEL", "https://h/x#***"),
            ("u:SENTINEL@h:5432/db", "***@h:5432/db"),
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
}
