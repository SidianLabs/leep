# 0160. Time limits for database sessions
Status: Proposed
Date: 2027-01-01

## Context
The server bounds a Postgres statement while the database runs it
(`statement_timeout`, `--meta-statement-timeout`). Nothing bounded the rest
of a session's time: the wait of an open transaction for the client's next
statement, the time Postgres takes to notice that a client is gone, and on
the client's side a lease call whose statement or answer is on its way.
Lease connections had no bound at all, so that a renewal under load is late
rather than cancelled (ADR 0056). And a land on a coordinated ref judged
`forward_wait` only after each routing step had returned.

## Decision
1. **Session settings.** Every connection of every pool (data, land, index,
   lease) asks, after it connects:

   | Setting | Value |
   |---|---|
   | `idle_in_transaction_session_timeout` | 30 s |
   | `tcp_keepalives_idle`, `_interval`, `_count` | 10 s, 5 s, 3 |
   | `tcp_user_timeout` | 30 s |
   | `client_connection_check_interval` | 5 s |

   They are set in one round trip. If the database refuses that (an older
   Postgres that lacks one, a pooler that refuses one), each is set on its
   own and the refused ones are logged; the connection is used either way,
   and the server starts.
2. **Transactions that wait by design turn the idle limit off for
   themselves** with `SET LOCAL idle_in_transaction_session_timeout = 0`:
   migrations, and the transactions of `backup` and `restore`, which write
   or read files between their statements. Every other transaction sends
   its statements back to back; measured under load, on a slow link and
   with the servers short of CPU, the longest wait between two of them was
   a few milliseconds.
3. **A session ended by the idle limit is a database that went away.** Its
   error (SQLSTATE `25P03`) is `DatabaseUnavailable`, answered 503 with
   Retry-After and no `Leep-Refused`, like a lost connection. The
   transaction was rolled back, but the client is told to look before it
   repeats the request, and a land retried with its land id finds its
   record.
4. **Lease calls are bounded by the client.** Each Postgres lease call
   (read, claim, renewal, release) has 5 s once it has a connection, and
   waits at most 2 s for one. A cut call is `DatabaseUnavailable`. The
   limit is far above the lease TTL, so a slow but answering database does
   not see its calls cut; a renewal that late is of no use anyway. A call
   that is cut off, fails or is dropped by its caller hands its connection
   back only once it answers a ping within 5 s (which also reads what the
   call still owed), and closes it otherwise: sqlx tests a connection on
   its way back to the pool with no time limit of its own, and the lease
   pool has two. Safety does not depend on any of it: a claim is judged by
   the store, and a holder acts on a lease only through a ref's CAS.
5. **One deadline per coordinated land.** `forward_wait` (30 s) is a
   deadline over routing and forwarding: a lease call or forward still
   running at it is cut off. A land batched on this server is not: it has
   bounds of its own (ADR 0067), and cutting it would leave its outcome
   unknown. At the deadline a land that was forwarded is answered 409
   `forward_failed` as before; one that never got as far as a forward is
   answered the database's 503, since its lease calls never settled where
   it goes.

## Consequences
- A transaction left open by a client that stopped sending ends after
  30 s, with its locks. A new transaction that waits by design between
  statements must turn the limit off for itself, as item 2 does.
- Postgres notices a client that is gone in about 25 s whether or not a
  transaction is open.
- A lease renewal never waits on one connection for longer than 5 s, and
  a land on a coordinated ref is answered within `forward_wait` unless it
  is being landed here.
- The settings are fixed, not flags. The server's `SET` wins over a value
  set on the role or the database, so a change of value is a change here.
- `25P03` joins the SQLSTATEs of `leep_meta`'s `unreachable_state`.
- Metric `leep_meta_lease_calls_cut_total` counts lease calls cut off by
  the limit.
