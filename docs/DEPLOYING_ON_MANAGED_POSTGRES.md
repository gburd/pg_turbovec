# Deploying pg_turbovec on managed / hosted PostgreSQL

This page consolidates the platform-relevant facts for running `pg_turbovec`
on a managed or hosted PostgreSQL service (a service that runs PostgreSQL for
customers, typically with separated storage, physical read replicas, and a
restricted-superuser role model). It is vendor-neutral: it describes the
*properties* the extension provides, not any one platform's internals.

## Durability and replication

[`PRODUCTION.md`](PRODUCTION.md#replication-and-standbys) describes WAL, crash
safety, and queries on a standby.  What matters to a platform:

- WAL replay needs no extension code, so storage nodes and standbys can replay
  it without the library.  Only a server that runs queries needs the library.
- All index data is in the index's own relation and is read through shared
  buffers, so the platform's backup, restore, and replication cover it.  A build
  also uses PostgreSQL's temporary files.
- `turbovec.partition_summary` is an ordinary table that belongs to the
  extension.  `pg_dump` does not include its rows: after restoring a dump, call
  `turbovec.refresh_partition_summary()` again if you use it.

## Restricted-superuser compatibility

- **No function requires superuser.** Only `turbovec.refresh_partition_summary()`
  writes, to its own table. Indexes are written only by the AM callbacks
  (`ambuild` / `aminsert` / `ambulkdelete`), which core never invokes on a read
  replica. The read functions (`turbovec.knn()`, `turbovec.colbert_search()`,
  etc.) enforce table ACLs through SPI.
- **All GUCs are per-session** (`GucContext::Userset`). There is no
  `PGC_SUSET` / `PGC_SIGHUP` / `PGC_POSTMASTER` knob, and no crash-injection or
  debug GUC in a release build. This is enforced by `scripts/drift-check.sh`
  (§ 11b). Every tuning knob is therefore settable both per session and via a
  platform parameter group with no privilege gymnastics.
- The extension installs into its own schema (`turbovec`) and is **not
  relocatable**.

## Cancellation and timeouts

- `pg_turbovec` polls for interrupts (`CHECK_FOR_INTERRUPTS`) at every point it
  controls where no buffer content lock is held: on each `amgettuple` entry, at
  each `CREATE INDEX` build-stage boundary, and at the top of each
  `GenericXLog` batch in the relfile write path. So `statement_timeout` and
  `pg_cancel_backend()` (and the platform's administrative signals delivered by
  the same mechanism) take effect promptly for the iterative-scan path, builds,
  and large flushes.
- **Known limitation:** a single large *flat-kind* `search()` call is currently
  internally uninterruptible (the whole-corpus distance computation happens in
  one call into the Postgres-free `turbovec` crate). Finer-grained polling
  inside that call needs a block-scoring API from the kernel crate and is
  tracked follow-up work. In practice, prefer the IVF kind
  (`WITH (lists = N)`) for large corpora: it is sublinear, and its scan is more
  finely cancellable.

## Memory and insert cost model

`pg_turbovec` is a build-then-query design, and operators should size for it:

- **A write transaction materializes an in-memory copy of the index.** Peak
  backend memory scales with index size for a transaction that mutates the
  index.
- **`aminsert` is O(n) per transaction, not O(1) per row**: the commit goes
  through the whole index and writes the pages that changed. For 1-bit and
  ColBERT indexes it is O(n) per row. Many small autocommitted
  inserts into a large existing index are slow by design.
- **Recommended ingestion pattern:** bulk-load, then `REINDEX` (or build the
  index after loading), rather than trickle-inserting into a large existing
  index.
- `turbovec.cache_size_mb = 0` disables the per-backend cache: less memory
  between queries, but every query loads the index again.

## Build cost and parallelism

- Parallel index build across maintenance workers is **not** enabled
  (`amcanparallel = false`); the build parallelizes internally via a rayon pool.
- `turbovec.build_parallelism` sizes that pool (default derived from
  `max_parallel_maintenance_workers`). Size maintenance windows for large
  corpora accordingly and consult `CHANGELOG.md` / `docs/BENCHMARKS.md` for
  representative build wall-clock at scale.

## Upgrades and wire-format changes

- **Patch releases never change the on-disk format.** `ALTER EXTENSION
  pg_turbovec UPDATE` is always sufficient and cannot fail on existing indexes.
- **A wire-format bump requires `REINDEX INDEX <name>`.** The binary detects a
  pre-format index and `ERROR`s at first scan with a clear `HINT: REINDEX INDEX
  <name>;` — never silent corruption.
- **A duplicate-id corrupt relfile** (which an unclean shutdown / `pg_resetwal`
  can leave) is detected at index-open and `ERROR`s with the same REINDEX hint,
  on both the read and write paths (v1.27.4 / v1.28.2+), rather than silently
  mis-serving reads while failing writes.
- The full version-to-version migration matrix is in `docs/UPGRADING.md`.

## Introspection

- `turbovec.index_is_degraded(regclass)` reports whether an IVF index has
  fallen back to a flat O(n) scan.

## Supported PostgreSQL versions

PostgreSQL 13 to 19. See [`PG_VERSION_SUPPORT.md`](PG_VERSION_SUPPORT.md). The
build needs the cargo-pgrx version pinned in `Cargo.toml`, which can be newer
than the one a platform packages.
