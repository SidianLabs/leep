# 0125. Lands can name the head they expect
Status: Accepted
Date: 2026-12-17

Builds on 0056 (land coordination) and 0057 (land ids).

## Context
When a ref has moved, the server rebases a land onto the new head. That is
what most lands want. It is wrong for a client that ran its checks on one tree
and means to land exactly that tree: what lands is then a tree nobody checked.
`leep land --squash --exact` compares the head before it sends the land, which
leaves a gap between the comparison and the land. Only the server can close it.

## Decision
`LandRequest` gains the optional `expected_head`, a changeset id. The land
applies only if the ref is at that changeset. Otherwise the answer is 409 with
the code `head_moved`, naming both heads, and nothing lands.

**What "is at" means.** The head is the one the land would be replayed onto,
the same one the compare-and-swap starts from. In a batch it is the head the
lands before it leave, so an earlier land in the batch counts as a move. When
the swap is lost, the next attempt compares again with the new head.

**A land the ref already holds is answered with its result first**, whether
found by its land id or in the head's history. A swap can apply and lose its
answer; the next attempt then finds the ref moved, by this very land, and
"nothing landed" would be false. So `landed` with `rebased: true` is possible
for a changeset that somebody landed earlier without `expected_head`.

**A missing ref is at no head**, so the land is refused. With `create: false`
it stays 404 `ref_missing`.

**Not `cas_lost`.** That code says a retry can succeed. This land cannot, until
the client has looked at the new head.

### Servers that do not know the field
An older server ignores unknown fields, so it would land anyway.

- `GET /v1/ready` and the `Leep-Features` header list `land-expected-head`. A
  client checks it before it relies on the field.
- A server may forward a land to the server that holds the ref's lease
  (0056), which during a rolling upgrade can be an older one. Holders now put
  `expected-head` in their lease's `meta`. A land with an `expected_head` is
  not forwarded to a holder that does not say so; it runs on the server that
  got it. That is the race with the holder that 0056 already allows for
  servers without coordination: correct, because the swap guards it, but
  contended.
- A client behind a balancer can read the features from a new server and land
  through an old one. Finish upgrading the servers before relying on the
  field.

## Consequences
- Nothing stored changes, and a land without the field behaves as before.
- On a busy ref such a land is often refused, and its client has to merge,
  check and try again. That is the point, and why it is not the default.
- `leep_land_total` gains the outcome `head_moved`, so these refusals do not
  count as `error`.

## Testing
`an_expected_head_is_judged_per_land_in_a_batch`,
`an_expected_head_lost_to_another_server_refuses_the_land`,
`an_expected_head_refuses_a_missing_ref`,
`an_expected_head_survives_a_lost_answer`,
`an_expected_head_is_not_forwarded_to_a_server_that_ignores_it`, and over HTTP
`land_refuses_a_head_it_does_not_expect`.
