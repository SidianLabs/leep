//! Compressed JSON answers on named routes (ADR 0149).
//!
//! Only the routes in [`ROUTES`] opt in, and only a `GET` answered 200 with
//! `application/json` whose body is whole and of a known size between
//! [`MIN_BYTES`] and [`MAX_BYTES`]. Everything else passes untouched, so a
//! streamed or long-poll answer is never buffered, and no answer of a route
//! that is not named (login, tokens, errors, blobs) is ever compressed.

use axum::body::Body;
use axum::body::HttpBody as _;
use axum::extract::{MatchedPath, Request};
use axum::http::{header, HeaderValue, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use std::io::Write;

/// The routes whose JSON answers may be compressed, as matched by the
/// router. A route not named here is never compressed; the router test
/// `compress_json::only_named_routes_compress` checks every route.
pub const ROUTES: &[&str] = &[
    "/v1/files/{id}",
    "/v1/tree/{id}",
    "/v1/log/{id}",
    "/v1/diff",
    "/v1/search/{*rev}",
    "/v1/blame/{id}",
    "/v1/refs",
];

/// Smallest answer compressed: below it the bytes saved do not pay for the
/// work or the header.
pub const MIN_BYTES: usize = 8 << 10;

/// Largest answer compressed. A larger one goes as it is, so the memory one
/// compression adds stays below this.
pub const MAX_BYTES: usize = 64 << 20;

/// Answers from this size are compressed on a blocking thread: at level 1
/// they take about a millisecond from here (gzip; zstd from about twice it).
const BLOCKING_FROM: usize = 128 << 10;

/// A lower [`MIN_BYTES`] for tests, put on the request by a layer outside
/// the router. Clients cannot set it.
#[derive(Clone, Copy, Debug)]
pub struct MinBytes(pub usize);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Coding {
    Zstd,
    Gzip,
}

impl Coding {
    fn name(self) -> &'static str {
        match self {
            Coding::Zstd => "zstd",
            Coding::Gzip => "gzip",
        }
    }
}

/// The coding to answer with for an `Accept-Encoding` value: zstd if it is
/// offered, else gzip, else none. A coding with `q=0` is refused; `*` is not
/// taken as an offer of either.
pub fn choose(accept: &str) -> Option<Coding> {
    let (mut zstd, mut gzip) = (false, false);
    for item in accept.split(',') {
        let mut parts = item.split(';');
        let name = parts.next().unwrap_or("").trim().to_ascii_lowercase();
        let refused = parts.any(|p| {
            let p = p.trim();
            p.strip_prefix("q=")
                .or_else(|| p.strip_prefix("Q="))
                .and_then(|q| q.trim().parse::<f32>().ok())
                .is_some_and(|q| q <= 0.0)
        });
        match name.as_str() {
            "zstd" => zstd = !refused,
            "gzip" | "x-gzip" => gzip = !refused,
            _ => {}
        }
    }
    if zstd {
        Some(Coding::Zstd)
    } else if gzip {
        Some(Coding::Gzip)
    } else {
        None
    }
}

/// `bytes` packed at level 1, in a buffer no larger than what it holds:
/// the encoders reserve about the plain size, and the body keeps its buffer
/// while a slow client reads it.
pub fn pack(coding: Coding, bytes: &[u8]) -> std::io::Result<Vec<u8>> {
    let mut packed = match coding {
        Coding::Zstd => zstd::bulk::compress(bytes, 1)?,
        Coding::Gzip => {
            let mut e = flate2::write::GzEncoder::new(
                Vec::with_capacity(bytes.len() / 4),
                flate2::Compression::new(1),
            );
            e.write_all(bytes)?;
            e.finish()?
        }
    };
    packed.shrink_to_fit();
    Ok(packed)
}

/// The middleware: innermost, so it runs under the read permit and the
/// request timeout of the layers outside it.
pub async fn answer(req: Request, next: Next) -> Response {
    let listed = req.method() == Method::GET
        && req
            .extensions()
            .get::<MatchedPath>()
            .is_some_and(|p| ROUTES.contains(&p.as_str()));
    if !listed {
        return next.run(req).await;
    }
    let min = req
        .extensions()
        .get::<MinBytes>()
        .map_or(MIN_BYTES, |m| m.0);
    // Every Accept-Encoding line, as one list (RFC 9110, 5.3).
    let accept: Vec<&str> = req
        .headers()
        .get_all(header::ACCEPT_ENCODING)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .collect();
    let coding = choose(&accept.join(","));
    let mut resp = next.run(req).await;
    resp.headers_mut()
        .append(header::VARY, HeaderValue::from_static("accept-encoding"));
    let Some(coding) = coding else {
        return resp;
    };
    let size = resp.body().size_hint().exact().map(|n| n as usize);
    let json = resp
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|t| t.starts_with("application/json"));
    let fits = size.is_some_and(|n| n >= min && n <= MAX_BYTES);
    if resp.status() != StatusCode::OK
        || !json
        || !fits
        || resp.headers().contains_key(header::CONTENT_ENCODING)
    {
        return resp;
    }
    let (mut parts, body) = resp.into_parts();
    // Whole and of a known size: collecting it takes no more than it holds.
    let bytes = match axum::body::to_bytes(body, MAX_BYTES).await {
        Ok(b) => b,
        Err(e) => {
            tracing::warn!("reading an answer to compress it: {e}");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let packed = if bytes.len() >= BLOCKING_FROM {
        let raw = bytes.clone();
        tokio::task::spawn_blocking(move || pack(coding, &raw))
            .await
            .map_err(std::io::Error::other)
            .and_then(|r| r)
    } else {
        pack(coding, &bytes)
    };
    match packed {
        Ok(p) if p.len() < bytes.len() => {
            parts.headers.insert(
                header::CONTENT_ENCODING,
                HeaderValue::from_static(coding.name()),
            );
            parts.headers.remove(header::CONTENT_LENGTH);
            Response::from_parts(parts, Body::from(p))
        }
        Ok(_) => Response::from_parts(parts, Body::from(bytes)),
        Err(e) => {
            tracing::warn!("compressing an answer: {e}");
            Response::from_parts(parts, Body::from(bytes))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zstd_first_then_gzip_and_q0_refuses() {
        assert_eq!(choose("gzip, zstd"), Some(Coding::Zstd));
        assert_eq!(choose("zstd;q=0.5, gzip"), Some(Coding::Zstd));
        assert_eq!(choose("gzip"), Some(Coding::Gzip));
        assert_eq!(choose("GZIP;q=1"), Some(Coding::Gzip));
        assert_eq!(choose("zstd;q=0, gzip"), Some(Coding::Gzip));
        assert_eq!(choose("zstd; q=0.0"), None);
        assert_eq!(choose("br, deflate, *"), None);
        assert_eq!(choose("identity"), None);
        assert_eq!(choose(""), None);
        // Lines are joined before choosing; a later line can refuse.
        assert_eq!(choose(&["gzip", "gzip;q=0"].join(",")), None);
    }

    #[test]
    fn packs_both_ways_and_unpacks() {
        let raw = br#"{"files":[{"path":"a/b.rs"}]}"#.repeat(500);
        let z = pack(Coding::Zstd, &raw).unwrap();
        assert_eq!(zstd::stream::decode_all(&z[..]).unwrap(), raw);
        let g = pack(Coding::Gzip, &raw).unwrap();
        let mut out = Vec::new();
        std::io::Read::read_to_end(&mut flate2::read::GzDecoder::new(&g[..]), &mut out).unwrap();
        assert_eq!(out, raw);
        assert!(z.len() < raw.len() / 10 && g.len() < raw.len() / 10);
        // Shrunk: unshrunk, the buffers hold about the plain size.
        assert!(z.capacity() < raw.len() / 5, "{}", z.capacity());
        assert!(g.capacity() < raw.len() / 5, "{}", g.capacity());
    }
}
