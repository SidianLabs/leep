---
name: add-storage-backend
description: Add a new BlobStore or MetaStore backend to Leep (e.g. GCS, Azure Blob, CockroachDB, FoundationDB, Redis cache). Use when Leep needs to run on a new database or object store.
---

# Add a storage backend

Backends implement `leep_core::BlobStore` (in `leep-store`) or
`leep_core::MetaStore` (in `leep-meta`). See ADR 0006.

## Steps

1. Put it in the right crate, behind a Cargo feature if it pulls in heavy
   dependencies.
2. Implement the trait:
   - Map every backend error to `Error::Storage`.
   - "Not found" is `Ok(None)`, not an error.
   - Writes are idempotent. A blob or changeset that already exists is
     success.
   - Garbage collection (ADR 0008) needs three more methods on every backend:
     - `BlobStore::list_page(after, limit)`: at most `limit` blobs with hash
       strictly greater than `after`, in ascending hash order, with `size` and
       `modified` (unix seconds, or `None` if unknown; GC keeps those). Skip
       temp files and foreign keys. Do not return an unordered listing.
     - `BlobStore::delete(hash)`: idempotent, absent is success.
     - A repeated `put` of an existing blob must refresh `modified`, or the
       grace window will not protect re-uploaded orphans.
     - `MetaStore::list_changesets(after, limit)`: ids strictly greater than
       `after` in ascending byte order. Never skip or repeat across pages.
   - Repair (ADR 0025, ADR 0052) needs `MetaStore::list_derived`,
     `count_derived` (count without reading values; the default pages
     through `list_derived`) and `delete_derived_step`: bounded steps that
     each commit on their own, with an opaque cursor, deleting several
     kinds in one pass. Delete in storage order when the kinds are a large
     share of the table, so each page is read and changed once.
   - Durability (ADR 0044): a `BlobStore` whose `put` returns before the
     blob would survive power loss must override `flush(named)` to make
     every earlier put, and the stored copies of `named`, durable; the
     default no-op is only right when puts are durable on return. Such a
     store should also override `flush_blobs(hashes)` to make only those
     blobs durable (ADR 0048); the default calls `flush(hashes)`, which is
     correct but makes every create wait for every recent upload. A store
     that can answer many existence checks at once should override
     `contains_many` (the default runs 64 `contains` at a time), and one
     that can read many blobs at once should override `get_many` (the
     default runs 32 `get`s at a time; tree walks and blame read whole
     levels through it). Wrappers forward all four.
   - **MetaStore `cas_ref` must be one atomic conditional operation.** That
     means a conditional update/insert/delete, or a transaction at
     serializable isolation. Never read then write. The same goes for
     `cas_derived` (required, no default; ADR 0103): one conditional
     statement, with "no row" as a valid expected state, and
     `check_cas_derived_contract` races it from a value and from no row.
     And for `put_changeset_with_derived_if_new` (ADR 0086): its `if_new`
     rows go in the transaction that inserts the changeset, and only if it
     did. The default refuses them, so a server with tokens could store no
     commit.
   - **Write guards (ADR 0128)** are optional: `set_write_guard`,
     `write_guard` and `put_derived_declared`. Without them the defaults
     answer `Unsupported` and write declared rows as any others, and the
     operator has to stop older servers instead. A backend that has them
     keeps the guard in the database, so it also stops a server that is
     already running, and `check_meta_store_contract` then checks them; call
     `check_write_guard_contract(store, true)` too if the guard refuses this
     process's undeclared writes. A wrapper forwards all three.
   - Values returned from `get_changeset` must decode, and their id must
     match the key. Otherwise return `Error::Storage`.
3. Register a URL scheme in `open_blob_store` / `open_meta_store`. A
   MetaStore with a schema must version it like the SQL backends (ADR 0023):
   an ordered, append-only migration list driven by `leep_meta::migrate`
   (`Session` over one transaction, an exclusive lock so concurrent starts
   apply each step once, a `schema_migrations` record with checksums, refusal
   of a newer or edited history), `migrate_meta_store` and `SchemaMode`
   support, and `schema_version()`. Add `migrate_tests.rs`-style tests: a
   fixture per earlier schema, newer-version and checksum refusal, concurrent
   migrators, and a failing migration that rolls back fully.
4. Tests:
   - call `leep_core::memory::check_blob_store_contract` /
     `check_meta_store_contract` (it includes the insert-once and, for a store
     with guards, the write guard checks);
   - for MetaStore, a race: 32 tasks CAS from the same expected value, and
     exactly one wins;
   - if the backend needs a service, gate the tests on an env var
     (`LEEP_TEST_<NAME>_URL`), skip with a printed note when it's unset, and
     add the service to `.github/workflows/rust.yml`;
   - give each test a namespace of its own (a schema, a database, a key
     prefix) behind a guard that removes it on `Drop`, a panicking test's
     included, as `leep_meta::pg_test::{TestSchema, TestDb}` do for
     Postgres: a test server is shared between runs, and whatever a run
     leaves piles up. `pg_test` names each database with its pid, a random
     tag and the minute it was made, and the first guard of a run drops
     those older than two days that nobody is connected to: a killed run's
     leftovers. It touches only names with one of
     `pg_test::TEST_DB_PREFIXES`, and a guard refuses any other prefix.
     A namespace must also hold every lock the store takes: Postgres
     advisory locks are per database, so a `TestSchema` gets a database of
     its own, or parallel tests wait on each other's keys and time out.
5. Fault tolerance (ADR 0021): run the contract through a quiet
   `leep_testkit::FaultyBlobStore` / `FaultyMetaStore` (it must still pass),
   and write down in `docs/ARCHITECTURE.md` §9 what the backend guarantees
   when a call is killed or cancelled mid-flight and what an error after the
   call applied means for it. For a MetaStore, abandon `cas_ref_logged` at
   random suspension points (`leep_testkit::cancel_after_polls`) and check
   the ref log still replays to the refs.
6. Backups (ADR 0026). `leep_store::sync::sync_blobs` copies between any two
   `BlobStore`s and relies on `list_page` being strictly ascending and on
   `put_with_hash`/`delete` being idempotent, so a blob backend needs nothing
   more (the conformance test covers the listing). A MetaStore does need
   work: `leep_meta::snapshot` reads and writes each backend's tables through
   a `Source` and `Sink`; add them for the new backend, with a snapshot of
   the new backend restoring into SQLite and back in `snapshot_tests.rs`, or
   say in the ADR that backups of it use the database's own tooling.
7. Add the schema or key layout to FORMATS.md and a row to the scaling table in
   ARCHITECTURE.md §11 if relevant.
