# 0149. Compressed JSON answers on named routes
Status: Accepted
Date: 2026-12-27

## Context
A clone reads the file listing (`GET /v1/files/{id}`) as JSON, page by
page, and on a large repository those pages are the one large uncompressed
part of a clone: the blob batches come as zstd frames since ADR 0148. JSON
of paths and hex hashes compresses severalfold at the fastest levels, for
a small fraction of the work of building the answer. The gain is real on
slow links and nothing on fast ones, since the blob batches are most of a
clone's bytes. Other read answers (tree, log, diff, search, blame, the ref
list) are the same kind of JSON and can be as large.

The server had no response compression, and the CLI's HTTP client asked for
none.

## Decision
1. **Named routes opt in.** `compress::ROUTES` lists the routes whose
   answers may be compressed: the files listing, tree, log, diff, search,
   blame and the ref list. An answer is compressed only when the request is
   a `GET` on one of them, the answer is 200 with `application/json`, its
   body is whole with a known size, and that size is at least 8 KiB and at
   most 64 MiB. Everything else is sent as before: login, tokens, whoami,
   errors, the octet-stream blob batches and blob reads, and every streamed
   or long-poll answer (the event feed, notes), which is never buffered,
   since a streamed body has no known size. A list, not "all JSON with
   exceptions", so a new route is never compressed by accident, and a route
   that might carry a secret never is. A router test asks every route of
   the router, read from its source, and fails when a route outside the
   list answers compressed.
2. **zstd and gzip, both at level 1.** zstd when the client offers it, gzip
   when it offers only that, nothing otherwise; every `Accept-Encoding`
   line counts, joined as one list, a coding with `q=0` is refused and `*`
   is not taken as an offer. `Vary: Accept-Encoding` is on
   every answer of a named route, compressed or not. An answer that does
   not get smaller goes as it was.
3. **Where it runs.** The middleware is the innermost layer, so it runs
   under the read class permit (ADR 0060) and inside the request timeout.
   An answer from 128 KiB up is compressed on a blocking thread, since at
   level 1 that is about a millisecond of work or more. The body it reads
   is already whole in memory. While it packs, the encoder holds a buffer
   of about the plain answer's size (zstd reserves its compress bound), so
   one compression holds up to about twice the answer, at most twice the
   64 MiB ceiling; the packed buffer is shrunk to its length before it
   becomes the body, so a slow client holds only the packed bytes. A
   compression on a blocking thread runs to its end even after the request
   has timed out, outside the read permit, which the timeout gives back.
4. **The client asks for both** (reqwest's `gzip` and `zstd` features), and
   reqwest unpacks what comes. Every JSON answer is read up to
   `MAX_JSON_ANSWER` (1 GiB) of unpacked bytes and refused past it, then
   parsed whole (faster than parsing as it is read), so a small packed
   answer cannot fill memory; the client's other limits on an
   answer (`file_quick`) count the bytes read, which are unpacked bytes.
   The text of an error or ready answer is read up to `MAX_TEXT_ANSWER`
   (1 MiB) unpacked and what came is kept, so a long page from a proxy is
   still known by its start; the server never compresses errors, but a
   proxy or a broken server may. The device login's own reads are left as
   they are.
5. **No change to `/v1`.** No field, endpoint or feature name is added:
   `Accept-Encoding` is the whole negotiation. An old client sends none and
   gets the answers it always got; a new client against an old server gets
   identity answers, which reqwest reads as before. Both are tested.

## Requests are not compressed
A compressed request body would have to be unpacked before its size could
be checked: the body limits (`RequestBodyLimitLayer`, the per-route caps
and the in-flight budget) count the bytes that arrive, so a small packed
body could unpack to far more than any of them allows, and each would need
a second count after unpacking. The largest JSON request of a clone is the
hash list of a blob batch, hex text that does not compress well. Later: a
binary hash list would shrink it more than compression would.

## Proxies
Cloudflare's documentation says that it asks the origin for `br, gzip` by
default and accepts gzip, Brotli or identity from it; zstd is used only from
its edge to the visitor. A changelog entry of 2026-11-24 says it now
forwards the client's own `Accept-Encoding` on HTTPS `GET`s; `POST`s and
fetches for its cache still send its own. So the server offers gzip as well
as zstd, and behind such a gateway the listing may come as gzip, or be
re-encoded at the edge. This was not tried through the live gateway; it is
one check to make after the update that installs this version.

## Caching
The server sends no `ETag`. If one is added, listing pages by tree id are
immutable and good candidates; the validator must then be weak or name the
coding, since a strong validator differs per content coding (RFC 9110), and
`Vary` stays.

## BREACH
The attack needs a secret and attacker-chosen text in the same compressed
answer. Tokens travel in request headers and are not echoed; the named
routes answer with repository data, which anyone who can write to it can
already read; the routes that issue or name credentials are not named.

## Consequences
- reqwest's features are unified across the workspace, so the HTTP clients
  of leep-server (forwarding to a peer), leep-git and the device login also
  send `Accept-Encoding: gzip, zstd` and unpack transparently. Their code is
  unchanged.
- Three crates join the lock through reqwest (async-compression and its
  codec crates); zstd and flate2 were already in it.
- A response's `Content-Length` is the packed length; reqwest drops it when
  it unpacks, so a client limit that looked at it falls back to counting
  the bytes it reads.
