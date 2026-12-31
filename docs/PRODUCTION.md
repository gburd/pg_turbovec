# pg_turbovec in Production

A deployment guide for operating `pg_turbovec` on a real PostgreSQL
cluster. For development setup see [`BUILDING.md`](BUILDING.md). For
upgrading from pgvector see
[`MIGRATING_FROM_PGVECTOR.md`](MIGRATING_FROM_PGVECTOR.md).

---

## Before anything else: preload the library

```sql
ALTER SYSTEM SET shared_preload_libraries = 'pg_turbovec';   -- then restart
```

Every `turbovec.*` GUC is registered by `_PG_init`, i.e. when the shared
library loads. Without preloading, a backend has **zero** of them:

```sql
SELECT count(*) FROM pg_settings WHERE name LIKE 'turbovec.%';   -- 0 = not preloaded
```

In that state `SET turbovec.probes = 16` is accepted and silently ignored,
`SET turbovec.out_of_core = on` cannot be set at all, and every query runs at
compiled-in defaults regardless of what you configure. Indexes still build and
queries still return correct results, which is exactly why this is easy to
misdiagnose as "tuning has no effect" or "IVF pruning doesn't work" — it cost
a full benchmark round on 2026-09-22 before being spotted.

If you cannot set `shared_preload_libraries` (some managed providers), see
[`DEPLOYING_ON_MANAGED_POSTGRES.md`](DEPLOYING_ON_MANAGED_POSTGRES.md);
`session_preload_libraries` or an explicit `LOAD 'pg_turbovec';` per session
also registers the GUCs.

---

## Audience

This document is for operators running PostgreSQL 13 or newer who
want `pg_turbovec` for low-latency, low-storage ANN search on
high-dimensional embeddings (typically 128–1536 dim).

If you're evaluating `pg_turbovec` against `pgvector`, the headline
trade-off is:

- `pg_turbovec` — **5× smaller indexes**, **2.6× faster builds**,
  **identical recall** at HNSW-`ef=40` quality, **2-3× faster warm
  scans** on RAM-constrained hosts. Loses on cold-scan latency
  (~12× slower than HNSW on first-access-per-backend).
- `pgvector` HNSW — battle-tested in many production clusters,
  faster cold scans, much larger on-disk footprint.

If your workload is connection-pooled (most production REST APIs are),
warm scans dominate and `pg_turbovec` is a clear win. If you have many
short-lived backends doing one-shot vector queries, evaluate cold-scan
latency carefully against your SLO.

---

## Installation

```bash
git clone https://codeberg.org/gregburd/pg_turbovec
cd pg_turbovec
git checkout vX.Y.Z    # the release you want
# pg<N> is the major of the PostgreSQL that pg_config belongs to.
cargo pgrx install --release --pg-config "$(command -v pg_config)" \
    --no-default-features --features pg17
```

Prerequisites:
- Rust and `cargo-pgrx` at the versions in
  [`CONTRIBUTING.md`](../CONTRIBUTING.md), then
  `cargo pgrx init --pg17 "$(command -v pg_config)"`.
- LLVM/Clang for the bindgen step (`LIBCLANG_PATH` must point at
  `libclang.so`).
- OpenBLAS for the SIMD inner loop. On non-NixOS hosts you may
  need `LD_PRELOAD=/path/to/libopenblas.so.0` set on the
  postmaster (see "Operational gotchas" below).

Verify:

```sql
CREATE EXTENSION pg_turbovec;
SELECT extname, extversion FROM pg_extension WHERE extname='pg_turbovec';
-- expect: pg_turbovec | 1.7.1
```

---

## Schema setup

```sql
SET search_path = turbovec, public;

CREATE TABLE docs (
    id   bigint PRIMARY KEY,
    body text,
    emb  vector(1536)        -- dim must be a multiple of 8; 1..=16000
);

-- One index per (table, column, bit_width) combo. bit_width=4 is
-- the default and the recall/storage sweet spot for cosine. 2-bit
-- is denser (2x smaller) but recall@10 drops 5-10 points on
-- typical embedding distributions; 8-bit gives ~1% better recall
-- at 2x the storage of 4-bit.
CREATE INDEX docs_emb_idx ON docs USING turbovec
    (emb turbovec.vec_cosine_ops)
    WITH (bit_width = 4);
```

Operator class name maps to distance:

| Operator class | Distance | SQL operator |
|---|---|---|
| `vec_l2_ops` | Euclidean | `<->` |
| `vec_cosine_ops` | Cosine | `<=>` |
| `vec_ip_ops` | Inner product | `<#>` |
| `vec_l1_ops` | Manhattan | `<+>` |

Cosine is the most common for embedding search.

### Grants for application roles

A role that does not own the extension needs USAGE on its schema, for the
types, operators, and functions, and SELECT on the tables it searches:

```sql
GRANT USAGE ON SCHEMA turbovec TO app;
GRANT SELECT ON docs TO app;
```

`turbovec.knn()` and `turbovec.colbert_search()` run with the caller's
privileges.  SELECT on only the id and vector columns is enough, but then
each call builds its index anew: the check that a cached index is still
current reads system columns, which needs SELECT on the whole table.

Partition pruning reads one more table.  A role that calls
`turbovec.nearest_partitions()` needs the first grant, and a role that calls
`turbovec.refresh_partition_summary()` needs the second:

```sql
GRANT SELECT ON turbovec.partition_summary TO app;
GRANT SELECT, INSERT, DELETE ON turbovec.partition_summary TO loader;
```

The refresh reads each partition by name, so `loader` also needs SELECT on
the partitions themselves.  SELECT on the parent table does not cover them.

Do not grant SELECT on `turbovec.partition_summary` to PUBLIC.  It holds the
mean vector of every summarized partition in the database, so any role could
read a digest of tables it has no access to.  Row security on the
partitioned table does not apply to it either.

---

## Column storage for vector columns

**Short version:** leave the default unless kNN latency is your bottleneck,
your vectors are roughly 400–1,616 dims, and the table is rarely scanned or
updated for any other reason. In that case, storing the vector inline (`SET
STORAGE MAIN` on the column, or
[`toast_tuple_target = 8160`](#alternative-toast_tuple_target--8160) on the
table) removes about 4–5 µs (3.8 µs at 768-d, 5.3 µs at 1536-d) from every
candidate the index rechecks. The cost is that every other heap access gets
much more expensive. Numbers below are from
[`benches/results/storage_20261006/FINDINGS.md`](../benches/results/storage_20261006/FINDINGS.md)
(pg_turbovec v2.11.0, PostgreSQL 16, 100k synthetic unit-norm vectors, Intel
Sapphire Rapids). The per-candidate saving is the TOAST fetch, which the
2.12.0 kernel and decoding changes don't touch; the millisecond totals were
measured before those changes and will be lower on 2.12.0.

### What happens today

`turbovec.vector` is stored as a serde-CBOR varlena of about **13 + 5 × dim
bytes** for full-precision float32 values (5,133 B at 1024-d, against 4,096 B
of raw float32). Values exactly representable in half precision take 3 bytes
instead of 5, so check yours with
`SELECT avg(pg_column_size(emb)) FROM docs;`. The type's
storage is `EXTENDED`, so once a row exceeds ~2 KB PostgreSQL first tries to
compress the vector and then moves it to the table's TOAST relation.
Embedding floats don't compress (no vector was compressed in our tests,
synthetic or real Cohere embeddings), so the compression attempt is wasted
work and the vector always ends up out of line. With only an id column next
to it, that happens from **398 dims** up.

Out of line, the main heap is tiny (~60 bytes/row) and each vector is a
TOAST pointer. That matters for kNN because the turbovec index stores only
quantized codes. For each candidate it returns (`search_k × oversample`,
widened by `hi_dim_rerank = auto` to `min(dim, 1024)` at dim ≥ 256),
PostgreSQL fetches the row and computes the exact distance from the stored
vector. With TOAST, every one of those fetches also probes the TOAST index
and reads the value's chunks (3 at 1024-d).

### What `MAIN` changes (measured)

100k × 1024-d, flat 4-bit index, warm unless noted:

| | default (`EXTENDED`) | `SET STORAGE MAIN` |
|---|---:|---:|
| main heap / TOAST | 6 MB / 558 MB | 782 MB / 0 |
| kNN, `search_k = 1024` | 16.5 ms | **11.4 ms** (−4.9 µs per candidate) |
| kNN at defaults (`search_k = 32`, `hi_dim_rerank = auto` → 1,024 candidates) | 16.5 ms | **11.4 ms** |
| kNN, `search_k = 32`, `hi_dim_rerank = off` | 1.23 ms | 1.00 ms |
| first kNN after restart + dropped OS cache (`search_k = 1024`; includes loading the index) | 2.6 s | 1.4 s |
| `SELECT count(*), sum(id)` (seq scan, never reads the vector), cold | **38 ms** | **4,312 ms** |
| same, warm | 5 ms | 46 ms |
| `UPDATE` of a non-vector column, 10k rows, just after a checkpoint: WAL written | 2.8 MB | 96 MB |
| HOT updates of a non-vector column (`fillfactor = 50`) | 100% | 0% |

Per-candidate saving by dimension at `search_k = 1024`: **384-d: none**
(already inline), **768-d: 3.8 µs**, **1024-d: 4.9–5.1 µs**, **1536-d: 5.3 µs**.
`PLAIN` measured the same as `MAIN`. `EXTERNAL` (pgvector's default since
0.6.0) measured the same as `EXTENDED` for size and latency; it only skips
the failed compression attempt, which made a 100k-row `COPY` ~10% faster.

Why the downsides are so large: an inline 1024-d or 1536-d row fills most of
an 8 KB page, so **each heap page holds one row instead of ~130**. Anything
that walks the heap without needing the vector now reads ~130× the pages:
sequential scans, filtered queries without a supporting index, `VACUUM`,
non-index-only counts. Every update of any column writes a new copy of the
whole vector, and a 5 KB tuple leaves no room on its page for a HOT update.
At 1024-d the inline table is also 37% larger overall, because each 5 KB
tuple wastes the remaining ~3 KB of its page. At 768-d and 1536-d the totals
come out about even.

### Inline size limits

Measured on 8 KB pages, table `(id bigint, emb vector)`:

| storage | stays inline up to | above that |
|---|---:|---|
| `EXTENDED` (default), `EXTERNAL` | 397-d | moved to TOAST |
| `MAIN` | 1,623-d (1,616-d is the largest multiple of 8, which the index requires) | **silently** moved to TOAST: same as the default, no error |
| `PLAIN` | 1,623-d | `INSERT` fails: `row is too big` |

Other fixed-width columns in the row lower both limits by about 1 dim per 5
bytes (12 extra `bigint`s measured 378-d and 1,603-d).

Under `MAIN`, PostgreSQL moves every *other* toastable column out of line
before it touches the vector, and keeps doing so while the row is over ~2 KB,
which an inline 400+-dim vector always is. So any `text`/`jsonb` value
longer than about 24 bytes in the same row (a title, a URL, a body) goes to
TOAST. It no longer counts against the limit, but reading it now costs a
TOAST fetch. If those columns are read often, set them to `MAIN` too (they
then count against the limit), keep them in a separate table, or use
[`toast_tuple_target`](#alternative-toast_tuple_target--8160) instead of
`MAIN`. Measured with a 40-byte title and a 300-byte body: both went to TOAST
at 1024-d and 1536-d under `MAIN`, and both stayed inline under the default
storage.

1536-d embeddings fit inline under `MAIN`. 3072-d embeddings fit under
neither mode, so `MAIN` does nothing for them and `PLAIN` makes every insert
fail. **Prefer `MAIN` over `PLAIN`:** at its limit it falls back to today's
behaviour instead of erroring. These limits are for the current encoding,
and a more compact one would move them.

### When `MAIN` helps

All of these should hold:

- Query latency is dominated by kNN with many rechecked candidates: a large
  `search_k` or `oversample`, or simply dim ≥ 256 with the default
  `hi_dim_rerank = auto`.
- The vectors are out of line today (check with the query below) and would
  fit inline: with only an id beside them that is ~400 to ~1,616 float32
  dims. Other columns in the row lower both bounds.
- The inline heap fits in RAM next to everything else. Budget roughly one
  8 KB page per row from ~810-d to 1,616-d, and two rows per page at 768-d
  (an estimate from the measured layouts, for a table with few other
  columns).
- Few sequential scans, heap-walking filters, or frequent updates of other
  columns hit this table.

### When it hurts

- Reports, exports, `count(*)`, or filters that scan the table: measured
  113× slower cold, 9× warm.
- Frequently updated metadata columns (status, counters, timestamps) on the
  same row: 34× the WAL in our test (just after a checkpoint; each new row
  version carries the whole ~5 KB vector) and no HOT updates. If you need
  both, consider keeping those columns in a separate table.
- Tables much larger than RAM. With TOAST, the small main heap stays cached
  and vectors are read only for candidates. Inline, the heap *is* the
  vectors, so every non-vector query competes with them for cache. (The cold
  kNN itself was faster inline in our test; the cost lands on everything
  else. This was not measured on a table larger than RAM.)
- Vectors above ~1,616 dims: no benefit.

### DDL

New table. Set the column's storage **before** loading data:

```sql
CREATE TABLE docs (
    id   bigint PRIMARY KEY,
    body text,
    emb  turbovec.vector
);
ALTER TABLE docs ALTER COLUMN emb SET STORAGE MAIN;   -- before any INSERT/COPY
-- PG 16+ can also write it inline: emb turbovec.vector STORAGE MAIN
-- With emb inline, body goes to TOAST (see Inline size limits).
```

Existing table. `SET STORAGE` changes only the catalog. **Rows already in
the table stay in TOAST until they are rewritten**: measured, the TOAST
relation was still 558 MB after the `ALTER`, and 0 after `VACUUM FULL`.
An `UPDATE` that leaves the vector unchanged does not move it either, and
that includes `SET emb = emb`. So it takes two steps: change the setting,
then rewrite the table.

```sql
-- Step 1, the catalog change. Takes ACCESS EXCLUSIVE but finishes
-- instantly; set a lock_timeout so it can't queue behind a long query and
-- block everything that arrives after it.
SET lock_timeout = '5s';
ALTER TABLE docs ALTER COLUMN emb SET STORAGE MAIN;
```

Step 2, the rewrite. Choose one:

```sql
-- Offline: VACUUM FULL holds ACCESS EXCLUSIVE (no reads or writes) for the
-- whole rewrite, needs free disk for the new copy plus its indexes (at
-- 1024-d the inline copy is ~1.4x the old heap+TOAST), and rebuilds every
-- index, the turbovec one included (4.8 s for 100k x 1024-d; scales with
-- size).
VACUUM FULL docs;
```

```bash
# Online: pg_repack holds ACCESS EXCLUSIVE only briefly at the start and
# end. Needs the pg_repack extension (superuser, or the owner with
# --no-superuser-check), a primary key or a unique index on NOT NULL
# columns, and free disk for the new copy plus its indexes (at 1024-d the
# inline copy is ~1.4x the old heap+TOAST). Tested with pg_repack 1.5.3 on
# an idle table: flat and IVF turbovec indexes came back complete and not
# degraded. Writes made during the repack are replayed as inserts, so on a
# busy table check turbovec.index_is_degraded() afterwards.
pg_repack -d mydb -t docs
```

Avoid two tempting shortcuts:

- **`CREATE TABLE ... AS SELECT`** gives the new column the type default
  (`EXTENDED`), not `MAIN`. To copy into a new table, create it with
  `(LIKE docs INCLUDING ALL EXCLUDING INDEXES)` (or run `SET STORAGE` on it
  first), load it, then add the primary key and indexes. An IVF turbovec
  index created on the empty copy never gets cells and is not reported as
  degraded.
- **A batched in-place `UPDATE`** (e.g. `SET emb = emb::real[]::turbovec.vector`)
  does move vectors inline, but each updated row adds a turbovec index
  entry. On an IVF index those entries land outside its cells; once they pass
  `turbovec.ivf_max_delta_pct` (default 10% of the indexed rows) the index
  degrades to a flat scan until `REINDEX` (see
  [Detecting a degraded IVF index](#detecting-a-degraded-ivf-index)). A full
  migration rewrites every row, so it always crosses that bound.
  In our test VACUUM also skipped index vacuuming (PostgreSQL 14+ does this
  when fewer than 2% of heap pages have dead items), leaving the flat index
  with twice as many entries as rows. Results stay correct, because dead
  entries fail the heap visibility check, but each one costs a heap fetch and
  takes a candidate slot until removed. Run `VACUUM (INDEX_CLEANUP ON) docs;`
  after the last batch.

Check where your vectors are:

```sql
SELECT a.attstorage,                                   -- x = EXTENDED, m = MAIN, ...
       pg_size_pretty(pg_relation_size(c.oid))           AS heap,
       pg_size_pretty(pg_relation_size(c.reltoastrelid)) AS toast
  FROM pg_class c JOIN pg_attribute a ON a.attrelid = c.oid
 WHERE c.oid = 'docs'::regclass AND a.attname = 'emb';
```

A large `toast` next to a small `heap` means the vectors are out of line.

**Set storage per column, and leave the type alone.** `ALTER TYPE
turbovec.vector SET (STORAGE = main)` affects only columns created
afterwards. `pg_dump` writes `SET STORAGE` only for columns whose storage
differs from their type's current default, so after a type change neither
those columns nor any column you had already set to `MAIN` by hand appear in
the dump, and a restore into a fresh `CREATE EXTENSION` brings them back as
`EXTENDED`. With the type at its default, a per-column `ALTER TABLE ... SET
STORAGE MAIN` is dumped and restored.

**This is independent of the index.** The turbovec index stores only
quantized codes computed from the vector's values, which storage does not
change, and its size was identical under every storage mode. Changing column
storage never needs a `REINDEX`. The rewrites above rebuild the index only
because they rewrite the table.

### Alternative: `toast_tuple_target = 8160`

Instead of changing the column, you can raise the table's TOAST target to a
full page and leave the column at its default storage:

```sql
ALTER TABLE docs SET (toast_tuple_target = 8160);   -- before loading, or rewrite after
```

PostgreSQL then leaves values inline while the row fits on a page. The
vector sits in the heap exactly as under `MAIN`, and it measured the same
(1024-d, `search_k = 1024`, one run with all three arms): 16.2 ms default,
11.0 ms `MAIN`, 11.1 ms `toast_tuple_target = 8160`. The costs are the
same as `MAIN` too: a 782 MB heap for 100k rows (so a sequential scan reads
as many pages; not timed separately), 96 MB of WAL for the 10k-row
non-vector update, and 0% HOT updates. What differs:

- Other columns stay inline. The 40-byte title and 300-byte body stayed in
  the row at 1024-d and 1536-d. They do count against the ~8 KB limit.
- When a row doesn't fit a page anyway, the largest value goes to TOAST
  first, which is usually the vector (1024-d next to a 3,500-byte body: the
  vector went out, the body stayed). `MAIN` would move the text instead.
- It takes `SHARE UPDATE EXCLUSIVE` instead of `ACCESS EXCLUSIVE`, so it
  doesn't block reads or writes (it does wait for a running `VACUUM` or
  `ANALYZE`).
- `pg_dump` writes it (`WITH (toast_tuple_target='8160')`), and it doesn't
  depend on the type's storage.

Caveats:

- It applies to the whole table, every column.
- `CREATE TABLE ... (LIKE docs INCLUDING ALL)` and `CREATE TABLE ... AS` don't
  copy it. Set it on the new table before loading.
- Existing rows need the same rewrite as for `MAIN`. `VACUUM FULL` and
  `pg_repack` both honoured it in our test; an `UPDATE` that leaves the
  vector unchanged did not move it.

**Which to use.** If the vector is the only wide column in the row, either
works and measured the same: `toast_tuple_target` takes the weaker lock and
is dumped whatever the type's storage; `MAIN` affects only the vector column
and is copied by `LIKE ... INCLUDING ALL`. If the row also has `text` or
`jsonb` columns that queries read, use `toast_tuple_target = 8160`, because
`MAIN` alone pushes them to TOAST. If some rows can exceed a page (a long
body next to the vector), set both: then an oversized row sends the text to
TOAST and keeps the vector inline (placement measured; latency of the
combination not measured, though the vector sits inline as under `MAIN`).

---

## Configuration GUCs

All 24 `turbovec.*` settings, with the defaults and ranges the library
registers.  All of them can be set per session, per role, per database, or in
`postgresql.conf`.

| GUC | Type | Default | Range | What it does |
|---|---|---|---|---|
| `turbovec.allowlist` | string | empty | CSV of bigint | Restrict an `ORDER BY` scan to these heap TIDs |
| `turbovec.bit_width_default` | int | 4 | 2 to 4 | Bits per dimension for an index created without `bit_width` |
| `turbovec.build_parallelism` | int | 0 | 0 to 128 | Index build threads; 0 = `max_parallel_maintenance_workers` + 1 |
| `turbovec.cache_size_mb` | int | 256 | 0 to 65536 | Index cache per backend; 0 = no cache |
| `turbovec.coarse_graph` | enum | auto | off, auto, on | IVF: find the nearest cells through a graph instead of a linear scan |
| `turbovec.filter_exact_max` | int | 1024 | 0 to 10000000 | Filter column: up to this many matches are all ranked exactly |
| `turbovec.filter_max_matches` | int | 1000000 | 1 to 2147483647 | Filter column: past this many matches the filter runs after the search |
| `turbovec.graph_build_partitions` | int | -1 | -1 to 4096 | Graph kind (deprecated): build shards; -1 = auto, 0 or 1 = one pass |
| `turbovec.graph_ef` | int | 0 | 0 to 1000000 | Graph kind (deprecated): beam width; 0 = 512 |
| `turbovec.hi_dim_rerank` | enum | auto | off, auto, on | Widen the exact rerank; auto = at 256 dimensions and up, and for 1-bit |
| `turbovec.iterative_scan` | enum | off | off, relaxed_order | Search again with more candidates when a filter discards too many |
| `turbovec.ivf_emeans_epochs` | int | 4 | 1 to 64 | IVF build: training passes of the e-means trainer |
| `turbovec.ivf_max_delta_pct` | int | 10 | 0 to 100 | IVF: rows inserted since the build, as a percentage, before the index falls back to a flat scan |
| `turbovec.ivf_use_emeans` | bool | on | | IVF build: e-means trainer; off = Lloyd k-means |
| `turbovec.max_probes` | int | 64 | 1 to 65536 | IVF: most cells an iterative scan widens to |
| `turbovec.max_scan_tuples` | int | 20000 | 1 to 10000000 | Most candidates one iterative scan examines |
| `turbovec.normalize_on_insert` | bool | on | | Normalize vectors to unit length before indexing |
| `turbovec.out_of_core` | enum | auto | off, auto, on | IVF: read only the probed cells; auto = when the codes exceed half of `cache_size_mb` |
| `turbovec.oversample` | float | 1.0 | 1.0 to 100.0 | Multiplies the candidates per scan (`search_k`) |
| `turbovec.probes` | int | 16 | 1 to 65536 | IVF: cells scanned per query |
| `turbovec.rerank_multiplier` | float | 16.0 | 1.0 to 1024.0 | Size of the `hi_dim_rerank` window, as a multiple of the candidates per scan |
| `turbovec.scan_parallelism` | int | 0 | 0 to 128 | Threads per scan; 0 = 1 |
| `turbovec.search_k` | int | 32 | 1 to 100000 | Candidates per scan |
| `turbovec.warn_on_rebuild` | bool | on | | Deprecated, has no effect |

Tuning notes for the ones that matter most:

```sql
-- Tune at session level; or set persistently in postgresql.conf.

-- Number of candidates the index returns per scan, which the
-- executor then ranks by exact distance. Higher = better recall at
-- the cost of latency, which scales linearly. On dbpedia-1M, 100
-- gives recall@10 ~ 0.95, 500 ~ 0.99, 1000 ~ 0.999. Must be at least
-- your LIMIT. At 256 dimensions and up, hi_dim_rerank (below)
-- already widens it. Sweep it against your recall SLO.
SET turbovec.search_k = 32;

-- IVF cell probing (v1.10.0+, only for indexes built WITH (lists = N)).
-- For an IVF index, amgettuple first coarse-searches the N cell
-- centroids, picks the `probes` nearest cells, and fine-searches ONLY
-- those cells' contiguous code ranges (turbovec's blocked kernel skips
-- the unprobed ranges, so latency drops roughly proportional to
-- probes/lists). This is the IVF latency/recall dial, analogous to
-- ivfflat.probes / hnsw.ef_search:
--   * lower  = fewer cells scanned = faster, lower recall;
--   * higher = more cells scanned  = slower, higher recall;
--   * probes >= lists probes every cell and reduces EXACTLY to the
--     flat exact scan (recall ceiling, no latency win).
-- Clamped to [1, lists] at scan time. No effect on flat (lists = 0)
-- indexes, or on an IVF index degraded to flat by VACUUM swap-remove
-- (those always scan the whole corpus). Start near sqrt(lists) and
-- sweep against your recall SLO. Default 16 (since v1.22.2; was 8 --
-- the old default capped recall at ~0.40-0.80 depending on corpus,
-- well below a reasonable SLO -- see CHANGELOG.md).
SET turbovec.probes = 16;

-- Per-backend cache size for the prepared turbovec index data.
-- Each entry is the size of the index on disk (codes + scales +
-- ids + blocked + caches + rotation). Default 256 MiB; set to
-- ~ 2x the sum of hot turbovec indexes you query in one session.
-- ALSO the budget that turbovec.out_of_core = auto compares the
-- index codes against (see below).
SET turbovec.cache_size_mb = 256;

-- Out-of-core IVF serving (v1.13.0+): serve an IVF index larger
-- than RAM by caching only bounded metadata (coarse centroids,
-- cell directory, rotation, codebook, per-slot scales/ids), then
-- per query gathering ONLY the probed cells' contiguous code ranges
-- through PostgreSQL's buffer manager into a compact throwaway
-- sub-index. The per-backend resident set is then
-- O(probes * cell_size) instead of O(n) -- only the probed cells'
-- pages are read; the buffer manager + OS cache hold hot pages,
-- cold pages are read on demand. This is THE mechanism that lets a
-- >RAM IVF index be queried at all (pairs with the v1.12.0
-- out-of-core BUILD). All index data is read through the buffer
-- cache (no relfile mmap; see docs/BUFFER_CACHE_ONLY_DESIGN.md).
--
--   * auto (DEFAULT): cell-scoped only when the index codes exceed
--     0.5 * cache_size_mb -- i.e. the index that actually needs
--     out-of-core. An IVF index that fits the cache budget loads
--     whole (no per-query gather/reblock cost). This is the right
--     default: no latency tax on in-RAM indexes, automatic >RAM
--     serving when the index is large.
--   * on: always cell-scoped (pays the per-query reblock CPU even
--     on small indexes). Use only to force the memory bound.
--   * off: always load the whole index into a per-backend Arc
--     (lowest warm latency once cached, but O(n) resident -- must
--     fit in RAM). The pre-v1.13.0 behaviour.
--
-- Tradeoff: cell-scoped serving pays a per-query gather + reblock
-- of the probed cells (measured ~2.4x the warm whole-load p50 on a
-- cache-resident index), in exchange for an O(probes/lists)
-- resident set. auto only pays that when the index is too large to
-- keep whole, which is exactly when you need it. No effect on flat
-- (lists = 0) or vacuum-degraded indexes: they have no cells to
-- scope and always load whole (still O(n)-resident -- use IVF,
-- WITH (lists = N), for a >RAM corpus).
SET turbovec.out_of_core = auto;

-- turbovec.mmap_static_blocked was REMOVED in v1.22.0 (it had been
-- a deprecated no-op since v1.19.0, when pg_turbovec's relfile mmap
-- was deleted). All index data is read through PostgreSQL's
-- shared-buffer cache (ReadBufferExtended); there is no GUC to
-- toggle. Size shared_buffers to hold the hot (compressed) index for
-- best cold-fill latency -- pg_turbovec's 7-15x compression is what
-- makes "the index fits shared_buffers" achievable where fp32 HNSW
-- could not. See docs/BUFFER_CACHE_ONLY_DESIGN.md.

-- Normalise embeddings on insert. Useful if your embedding
-- producer doesn't normalise; lets you use cosine distance
-- without an explicit l2_normalize() call. Default ON (true) --
-- SET to off only if your producer already emits unit vectors.
SET turbovec.normalize_on_insert = on;

-- Iterative index scan (v1.8.0+). With a selective WHERE filter +
-- ORDER BY emb <=> q LIMIT k, the executor post-filters the
-- index's candidates and can under-return if a single search_k
-- batch doesn't contain k matching rows. relaxed_order re-runs the
-- search with a doubled k and feeds the new candidates until the
-- LIMIT is satisfied or the cap below is hit; the reorder queue
-- keeps results exactly distance-ordered. off (the **default since
-- v1.20.1**) restores the pre-v1.8.0 single-batch behaviour: faster
-- by ~450x on an UNFILTERED ORDER BY (measured SIFT-1M/128d IVF:
-- ~2ms vs ~900ms), because PostgreSQL's reorder queue can only
-- return a tuple early when the AM's advertised distance is exact;
-- since we advertise NEG_INFINITY (opclass-agnostic safety) it
-- never is, so under relaxed_order the executor drove the AM's OWN
-- refill schedule to its cap (max_probes/max_scan_tuples) on EVERY
-- query regardless of LIMIT. off may under-return under a
-- SELECTIVE WHERE filter, and whenever many of the nearest index
-- entries are rows the snapshot cannot see (deleted/updated but not
-- yet vacuumed, other sessions' uncommitted or rolled-back inserts):
-- the first search_k candidates are all the executor gets. Opt into
-- relaxed_order (or raise search_k, or let VACUUM run) for that case;
-- for WHERE col = v use a filter column (docs/FILTERING.md § 2.5).
-- pgvector parity: mirrors hnsw.iterative_scan (which also defaults
-- off; strict_order is future work).
SET turbovec.iterative_scan = off;  -- off (default) | relaxed_order

-- Hard ceiling on candidates examined per iterative scan. Matches
-- pgvector's hnsw.max_scan_tuples (default 20000). Only consulted
-- when turbovec.iterative_scan != off. Raise for very selective
-- filters over large indexes; lower to bound worst-case scan work.
SET turbovec.max_scan_tuples = 20000;

-- IVF probe-widening cap (v1.10.0+, only for indexes built WITH
-- (lists = N)). Under iterative_scan = relaxed_order, when a
-- selective WHERE filter drains the cells currently probed and the
-- executor still wants tuples, the refill WIDENS the probe set
-- (probes, 2*probes, 4*probes, ...) and re-runs the cell-restricted
-- search, instead of only growing k within the initial cells. This
-- recovers true neighbours whose cell was NOT in the initial
-- `probes` nearest set -- the failure mode plain k-growth can't fix,
-- because those rows live in cells that were never scanned.
-- max_probes is the IVF analogue of ivfflat.max_probes: it caps that
-- widening at min(max_probes, lists). Clamped to lists at scan time.
-- No effect on flat (lists = 0) or vacuum-degraded indexes (no cells
-- to widen; they keep the k-growth refill). turbovec.max_scan_tuples
-- still caps total candidate work as a backstop. Default 64 (4x the
-- probes default of 16).
--
-- The recall-knob model: `probes` is the primary IVF dial (it sets,
-- and iterative refill widens, the CELL set); `search_k`/`oversample`
-- set the candidate count WITHIN the probed cells; `max_probes` and
-- `max_scan_tuples` are the caps on those two axes respectively.
SET turbovec.max_probes = 64;

-- Oversampling (differentiator #5): tunable recall lever. The scan
-- fetches ceil(search_k * oversample) candidates ranked by the
-- lossy 2-4 bit quantized distance, then the executor's reorder
-- queue (xs_recheckorderby) re-ranks them by EXACT full-precision
-- distance and the LIMIT trims to the true top-k. Widening the
-- candidate set recovers true neighbours the quantized ranking
-- placed just outside search_k, so quantization stops being a fixed
-- accuracy point and becomes a tunable recall frontier. Matches
-- Qdrant's `oversampling` and VectorChord's rerank knob.
-- 1.0 (default) = no oversampling = pre-feature behaviour.
-- Measured (4-bit, 3000x64, search_k=10): recall@10 climbs
-- 0.81 -> 0.96 -> 0.99 -> 1.0 at oversample 1.0/1.5/2.0/4.0, with
-- p50 latency rising ~ linearly (3.8 -> 4.7 ms). Composes with
-- iterative_scan: this sets the INITIAL k, iterative refill grows
-- it from there. NOTE: there is no separate `turbovec.rescore` GUC;
-- oversampling plus the always-on reorder queue together ARE the
-- rescore mechanism (the reorder queue already re-ranks every
-- returned tuple by exact distance).
SET turbovec.oversample = 1.0;  -- 1.0 .. 100.0
```

### `turbovec.hi_dim_rerank`

```sql
-- Gap-B fix (v1.25.0). At high dimension the lossy quantized score
-- is noisy enough that a true nearest neighbour often sits at rank
-- ~200-800 WITHIN the probed cells, below a small search_k -- so
-- end-to-end recall caps well below the retrieval ceiling (e.g.
-- GIST-1M/960d ~0.86 out of a 0.99+ ceiling). This is an in-cell
-- quantized-RANKING loss, NOT a retrieval one: the true NNs ARE in
-- the probed cells (measured cell recall 0.98-0.996 at probes
-- 64-128). The cure
-- is scan-side only -- fetch a WIDER candidate set so the always-on
-- exact-L2 reorder recheck re-ranks enough survivors to recover the
-- true top-k (measured: an SQ4 analog lifts R@10 0.666 -> 0.978 at
-- 960-dim by reranking ~800 candidates instead of ~64).
--
-- This must NOT blanket-widen: at low dim recall already plateaus by
-- search_k~=25, so widening there is pure latency tax. Hence a
-- DIM-AWARE floor: `auto` (the default) applies a candidate floor
-- ONLY for indexes with dim >= 256 and for 1-bit indexes, and only
-- ever RAISES the count -- an explicit search_k/oversample override
-- past the floor always wins. Since 2.14.0 the floor is
-- clamp(ceil(search_k * oversample) * rerank_multiplier, 64..=1024):
-- 512 at the defaults. So SIFT-128 is untouched (no latency
-- cost); GIST-960 / OpenAI-1536 / the 512-768d families get the
-- wider window automatically. `on` applies the floor regardless of
-- dim; `off` honours search_k/oversample exactly (pre-fix behaviour).
-- No wire-format change, no REINDEX; identical result set to setting
-- search_k/oversample by hand to the same candidate count.
SET turbovec.hi_dim_rerank = auto;  -- off | auto | on
```

### `turbovec.graph_ef`

```sql
-- v2.2.0. SCAN-time knob for the graph index kind (WITH (graph =
-- true)) ONLY -- the graph's recall/latency dial, the direct analogue
-- of hnsw.ef_search (and of turbovec.probes for IVF).
--
-- A graph query is a greedy beam search: it keeps the `ef` best
-- candidates seen so far and stops once the best unexpanded candidate
-- can no longer improve that set. So `ef` is literally "how much of
-- the graph is one query allowed to explore": higher = better recall,
-- more scoring work; lower = faster, lower recall.
--
--   0 (default) -- auto = 512.
--   N           -- pin the beam at N.
--
-- Always clamped UP to the query's candidate count (a beam narrower
-- than the candidate count cannot fill it) and DOWN to the live
-- corpus size, so tiny indexes and huge LIMITs both stay coherent.
--
-- The measured frontier the 512 default comes from (32 vCPU
-- AVX-512, 1M rows, R@10 vs exact cosine GT, warm p50):
--
--   SIFT-1M (128d)    ef=64   R@10 0.943 /  1.25ms
--                     ef=512  R@10 0.990 /  5.19ms   <- default
--                     ef=2048 R@10 0.991 / 14.13ms
--   GIST-1M (960d)    ef=64   R@10 0.760 /  8.65ms
--                     ef=512  R@10 0.920 / 34.55ms   <- default
--                     ef=2048 R@10 0.966 / 93.44ms
--
-- At 128d 512 is the knee (within 0.001 R@10 of the 2048 ceiling at
-- 0.37x its p50). At 960d the curve has NOT plateaued by 2048, so 512
-- is a deliberate latency CAP, not a knee -- raise it explicitly if you
-- want 960d recall past 0.92 and can afford ~95ms.
--
-- NOTE (v2.2.0 migration): a 960d graph index under the DEFAULT
-- hi_dim_rerank = auto used to get an undocumented 3840-wide beam as a
-- side effect (R@10 0.971 at ~194ms p50). That is a recall regression
-- here, deliberately -- `SET turbovec.graph_ef = 3840` reproduces it
-- exactly, now as an explicit, documented choice.
--
-- HONEST SCALE LIMIT: at 1M rows the FLAT kind beats the graph on both
-- recall AND latency on both corpora (SIFT-1M flat 0.993/0.96ms; GIST-1M
-- flat 0.997/5.91ms). turbovec's SIMD full scan is one linear sweep at
-- memory bandwidth; the graph does ~ef scattered gathers with a serial
-- hop dependency. Prefer flat/IVF at this scale. The graph's measured
-- win is CONCURRENCY scaling: flat goes 713->1313 qps from 1->8 clients
-- (1.8x, bandwidth-bound) while the graph goes 688->4906 (7.1x).
--
-- Recall is a pure function of the BEAM, not of dim: the same beam
-- gives the same recall whatever turbovec.hi_dim_rerank is set to.
-- Through v2.1.0 that was NOT true -- the beam was (k * 4).max(64),
-- i.e. a function of the candidate count, so hi_dim_rerank = auto
-- (whose real job is the flat/IVF exact-rerank WINDOW at dim >= 256)
-- set the graph's beam as a side effect. Symptom: an INVERTED recall
-- cliff, where 128d (below the rerank threshold, beam stuck at the 64
-- floor) was the WORST at R@10 0.720 while 512d looked perfect, and
-- recall collapsed at EVERY dim with hi_dim_rerank = off. The beam is
-- now independent, so the two knobs no longer interact.
--
-- Pure scan-time knob: no wire-format change, no REINDEX -- a graph
-- index built by any 2.x binary honours it immediately.
SET turbovec.graph_ef = 0;   -- 0=auto(512) | N=pin the beam
```

### `turbovec.graph_build_partitions`

```sql
-- Phase G-2d(a) (v1.26.0). Build-time knob for the graph index kind
-- (WITH (graph = true)) ONLY. The single-pass Vamana build is serial
-- by necessity (each insertion navigates the graph every prior
-- insertion left) and does not complete in a usable time at millions
-- of rows. The partitioned build splits the corpus into P shards,
-- builds each shard's sub-graph IN PARALLEL across the build pool,
-- then stitches them with a parallel cross-shard refinement pass --
-- ~8x faster (P=16, 200k rows, 8-core) and, because the refinement
-- pass's greedy search over the merged graph surfaces better
-- cross-shard neighbours than incremental insertion, it MATCHES or
-- BEATS the single-pass build's recall (0.958 -> 0.996 R@10 in a
-- findable regime), not a speed-for-recall trade.
--
-- It emits the IDENTICAL on-disk CSR shape a single-pass build does:
-- no wire-format change, no REINDEX, and it only affects how NEW
-- graph indexes are built (existing ones are untouched). Bit-identical
-- for a fixed (corpus, seed, P) and across build-pool sizes.
--
--   -1 (default)   -- derive P from corpus size + build-pool budget
--                     (single-pass below a size threshold where the
--                     serial build is already fast enough).
--   0 or 1         -- force the single-pass reference build.
--   N (>= 2)       -- force N shards (capped by corpus size).
-- Composes with turbovec.build_parallelism (the pool size the shards
-- and the refinement pass fan across).
SET turbovec.graph_build_partitions = -1;  -- -1=auto | 0 or 1=single-pass | N=shards
```

### `turbovec.allowlist`

```sql
-- Phase C operator-path allowlist: a per-query, pre-materialized
-- row set the ORDER BY index scan restricts to, with the same
-- in-kernel 32-vector-block short-circuit pushdown turbovec.knn(
-- ..., allowed) gives -- now on the operator path AND on IVF
-- indexes (cell-scope AND allowlist). The index AM keys vectors by
-- heap TID (NOT your id column), so this is a CSV of heap TIDs
-- encoded as bigint via (block << 32) | offset; build it from ctid:
SELECT set_config('turbovec.allowlist',
  (SELECT string_agg(
     ( (split_part(btrim(ctid::text,'()'),',',1)::bigint << 32)
       | split_part(btrim(ctid::text,'()'),',',2)::bigint )::text, ',')
   FROM items WHERE tenant_id = 5),   -- your selective filter -> TIDs
  false);
SELECT id FROM items ORDER BY emb <=> $1 LIMIT 10;
RESET turbovec.allowlist;
-- Whitespace tolerated; empty tokens ignored. SET it before the
-- query and RESET it after; a leftover value silently restricts
-- later queries in the same session. Empty / unset (the default)
-- is unfiltered with ZERO added cost. A non-integer token ERRORs
-- the scan. NOT arbitrary-WHERE pushdown: the AM honours a
-- pre-materialized TID set, it never interprets scan keys. Only
-- worth it when the row set is SELECTIVE (<= ~7-10% of the corpus);
-- see docs/FILTERING.md sect 3.5. For id-column (primary-key)
-- ergonomics on a flat index, use turbovec.knn(..., allowed) instead.
```

---

## Operational tuning

### `turbovec.scan_parallelism`: threads per query

Every index scan (flat, IVF, ColBERT, 1-bit) runs on a small per-backend
thread pool of `turbovec.scan_parallelism` threads. **Since 2.14.0 the
default `0` means 1 — one core per query.** `1` runs the scan serially on
one thread; a positive value pins it (set it to your core count for
single-query latency on an idle server). Only scans big enough to split use
more than one thread (about 32k rows or more for flat, or several thousand
probed rows for IVF); smaller ones run serially regardless.

**Changed in 2.14.0 (Phase S1).** The auto default dropped from
`min(cores, 4)` to 1. Under pooled high concurrency the old default let
~N concurrent queries each fan across several cores and oversubscribe the
host, collapsing aggregate QPS; one core per query is the throughput-optimal
default for a server answering many queries at once. Multi-thread is now an
explicit low-concurrency latency knob — set `turbovec.scan_parallelism` to
your core count for single-query latency on an otherwise idle server. This
changes only latency/CPU, never which rows a query returns.

**Changed in 2.13.0.** Before 2.13.0 only the out-of-core IVF scan was
bounded. Flat and whole-load IVF scans used rayon's global pool, one thread
per core, for every single query. On a 96-vCPU host a 1M-row flat query
then cost ~100 ms of CPU for ~7 ms of latency, most of it thread
coordination, and concurrent queries fought over the same cores. 2.13.0
bounded that to `min(cores, 4)`; 2.14.0 (above) drops the default to 1.
Measure on your hardware; the benchmark in
`benches/results/vs_pgvectorsearch_*` reports both.

`turbovec.search_concurrency` was removed in 2.13.0. It never had any
effect. A `postgresql.conf` that still sets it keeps working: PostgreSQL
treats `turbovec.*` names it doesn't know as placeholders and ignores them.

### `shared_buffers`

The pgrx test cluster default is 128 MiB; production should run with
`shared_buffers = 25–40% of RAM`. For `pg_turbovec` specifically:

- **All index data is read through `shared_buffers`** (the buffer
  manager). As of v1.19.0 there is no relfile mmap; size
  `shared_buffers` to hold the hot index so cold cache-fills stay
  fast. pg_turbovec's **7–15× compression** is what makes this
  practical: the index that must fit `shared_buffers` is the
  *compressed* one, not the fp32 corpus.
- For a 10M × 1536-d × 4-bit index (~15 GiB), size `shared_buffers`
  to hold it if you query frequently (e.g. `shared_buffers = 24 GiB`
  on a 64 GiB host). For a >RAM index, use **IVF** (`WITH (lists =
  N)`) + `turbovec.out_of_core` so only the probed cells' pages are
  read — the resident set is then O(probes/lists) of the index, not
  the whole thing.
- Warm queries never touch the buffer manager (the prepared index is
  cached per-backend); `shared_buffers` sizing only affects cold
  cache-fill latency. Lower `shared_buffers` will not corrupt
  anything; it'll just make cold-fill p50 noisier as buffer-manager
  evictions force refills.

### glibc malloc: heap trimming under large `search_k`

A measured latency hazard: under default glibc malloc, a warm backend running
large-candidate queries can settle into a state where glibc trims the top of
its heap after every query and faults it back in on the next. On 1024-d
vectors at `search_k = 1024` that is **~2,000 minor page faults and +2–3 ms per
query** (14.6 ms vs 11.4 ms in one measured cell). Whether a backend enters the
state depends on its allocation history, so it shows up per backend and
bimodally: some connections are affected and others aren't. In the measured
runs it appeared only at `search_k = 1024`, never at 32 or 256: at 384-d with
both storage modes (~515 faults/query) and at 1024-d and 1536-d with inline
(`MAIN`) storage (~2,000)
([`benches/results/storage_20261006/FINDINGS.md` § 2.1](../benches/results/storage_20261006/FINDINGS.md)).

Starting the postmaster with

```bash
GLIBC_TUNABLES=glibc.malloc.mmap_threshold=67108864:glibc.malloc.trim_threshold=268435456 \
    pg_ctl -D "$PGDATA" start
```

removed it in every cell measured (0 faults per query, deterministic
latency). Setting only `trim_threshold` made it worse, so set both. Under
systemd, put it in the unit as `Environment=GLIBC_TUNABLES=...`. The trade-off
(not measured here): with `trim_threshold = 256 MB` a backend may keep up to
that much freed heap instead of returning it to the OS, and allocations under
64 MB come from the heap rather than fresh `mmap`s, so allow for it in the
per-connection memory budget. The setting only applies to glibc-based
systems. To tell whether you are affected, compare `minflt` (field 10) in
`/proc/<backend pid>/stat` before and after a query: thousands of faults per
warm query is this state.

### `maintenance_work_mem`

`CREATE INDEX` and `REINDEX` use this for the heap-scan staging buffer
(v1.6.0+ Phase W streaming change). Set to **at least 1 GiB** before
large index builds; v1.6.0+ caps the staging buffer at
`min(maintenance_work_mem * 0.75, 1 GiB)`.

```sql
SET maintenance_work_mem = '8GB';
SET max_parallel_maintenance_workers = 16;
CREATE INDEX docs_emb_idx ON docs USING turbovec ...;
```

Peak `CREATE INDEX` memory at 10M × 1536-d × 4-bit on v1.7.1 is ~22.5
GiB. Hosts with less than ~32 GiB free RAM may need to reduce the
corpus size or build in batches via `aminsert` (slower per-row but
bounded memory).

---

## Filtering

Three working metadata-filter patterns; pick by filter shape. Full
guide, decision matrix, and the measured allowlist crossover:
[`docs/FILTERING.md`](FILTERING.md).

- **Partial index** — the default for known, low-cardinality filters
  (`CREATE INDEX ... USING turbovec (...) WHERE tenant_id = X`). PG
  pushes the predicate natively; the index is smaller and the scan is
  exact. No GUC needed.
- **In-kernel allowlist** — `turbovec.knn(..., allowed bigint[])` for
  a selective per-query id set. The kernel skips 32-vector blocks with
  zero allowed slots, so a selective filter gets *cheaper* (crossover
  ~7–10% selectivity on AVX2). Flat-only (no IVF); use it when the
  filter is genuinely selective — a non-selective allowlist is slower
  than plain ANN.
- **Iterative scan** — `turbovec.iterative_scan = relaxed_order` +
  `turbovec.max_scan_tuples` for the `ORDER BY emb <=> q LIMIT k` AM
  path with a moderately selective `WHERE`. The AM widens the
  candidate set so the executor's post-filter still returns `k`,
  bounded by `max_scan_tuples`.

**Limitation:** there is no true in-traversal pushdown on the `ORDER
BY` AM path — the index returns distance-ranked candidates and the
executor rechecks the `WHERE` (the index stores only vector codes +
TID, no payload columns). See [`docs/FILTERING.md`](FILTERING.md) § 6.

---

## Hybrid & multivector search

Three query-layer patterns, all additive SQL surface (no wire-format
or index-AM change). Full guide with worked CTEs:
[`docs/HYBRID_SEARCH.md`](HYBRID_SEARCH.md).

- **Dense + sparse hybrid (RRF)** — fuse a dense ANN ranking with a
  keyword / full-text (or `sparsevec`) ranking using
  `turbovec.rrf_score(rank, k=60)` = `1/(k+rank)`. Each ranker emits a
  `ROW_NUMBER()` rank; sum the per-ranker `rrf_score`; order by the
  sum. A document ranked highly by both rankers wins.
- **Multivector / late interaction (MaxSim)** — `turbovec.max_sim`
  (dot) / `max_sim_cosine` (cosine) score a (query, doc) pair of
  per-token `vector[]` arrays as ColBERT MaxSim. This is a **re-rank**
  primitive: ANN-retrieve candidates on a pooled vector, then
  MaxSim-rerank the top-N. The token arrays are not indexed; recall is
  bounded by the pooled-ANN recall (index-native late interaction is a
  future phase).
- **Named vectors** — multiple `turbovec.vector` columns per row, one
  `turbovec` index each, fused at query time with RRF.

---

## Should you enable IVF (`WITH (lists = N)`)? — decide it on your own data

`WITH (lists = N)` works with **every** `bit_width`. If someone tells you IVF is
"1-bit only", that is a misreading of a benchmark result about *which
`bit_width` benefits*, not about what is supported — 4-bit IVF is the original
IVF path and has been out-of-core end-to-end since v1.13.0.

**The trade in one paragraph.** IVF prunes the scan to the nearest
`turbovec.probes` cells, so it trades a *bounded* recall ceiling for a smaller
scan. That helps when your scan is the bottleneck and hurts when it is not.
Measured guidance (`docs/BQ_RECALL_BENCH.md` § 0.6e, § 0.6g):

| your situation | recommendation |
|---|---|
| `bit_width = 1`, n ≳ 1M, target ≲ R@10 0.95 | **use `lists = N`** — measured 38–47 % faster |
| `bit_width = 1`, target ≳ R@10 0.98 | **flat** — IVF cannot reach it at any `probes` |
| `bit_width ≥ 2`, up to ~1M | **flat** — the scan is already cheap. Measured for both 2-bit *and* 4-bit at 1M: 4-bit flat is 6.08 ms at R@10 = **1.000** (window 32), while IVF cannot reach R@10 ≥ 0.98 at any `probes` and is 62 % slower where it does reach. |
| n well below ~1M | **flat** — measured to win at every target at 250k |

**Two costs to weigh before enabling it on a production index:**

1. **IVF caps recall, and widening the rerank window does not fix it.** The
   ceiling is per-probe-count: 0.986 at `probes = 128`, with R@10 ≥ 0.99
   unreachable at any setting in the measured runs. The true neighbours are
   simply not in the probed cells, so no amount of exact re-ranking recovers
   them. Check this against *your* recall requirement first.
2. **Build memory.** See the next section — bound `maintenance_work_mem`
   explicitly or a high-dim, many-list build can get the backend OOM-killed.

### The 20-minute experiment that beats any published curve

Published numbers come from someone else's corpus. Since v2.8.1 the 1M and 250k
figures in this project even come from *different* corpora (the older dataset
became gated), so cross-scale deltas there are suggestive rather than measured.
**Your corpus is the only authority for your workload.** Run this:

```sql
-- 1. Baseline: what does your CURRENT index give you, at YOUR target?
--    Use a held-out query set -- rows NOT in the index -- or you will
--    measure a 1/k floor instead of recall.
	iming on
SELECT id FROM docs
 ORDER BY emb OPERATOR(turbovec.<=>) $1 LIMIT 10;   -- repeat, take the median

-- 2. Build an IVF copy alongside it. lists ~ sqrt(n): ~1000 at 1M.
--    Do NOT exceed sqrt(n) -- lists=4096 at 1M measured 11x the build time
--    and ~50% HIGHER latency than lists=1024.
SET maintenance_work_mem = '1GB';          -- bound it; see the next section
SET max_parallel_maintenance_workers = 2;
CREATE INDEX docs_ivf ON docs
  USING turbovec (emb turbovec.vec_cosine_ops)
  WITH (bit_width = 4, lists = 1024);       -- your bit_width, unchanged

-- 3. Sweep probes and find where recall meets YOUR bar.
SET turbovec.probes = 32;   -- then 64, 128; recall rises, latency rises
```

Then compare **at matched recall**, not at matched settings — an iso-knob
comparison flatters whichever index happens to get a wider effective window.
Verify with `EXPLAIN` that you are getting `Index Scan using docs_ivf`, because a
sequential-scan fallback will look like a latency result and is not one.

If IVF does not clear your recall bar at any `probes`, that is your answer:
`DROP INDEX docs_ivf` and stay flat. A negative result from your own data is
worth more than a positive one from someone else's.

## Bound `maintenance_work_mem` for high-dim IVF builds

A high-dimension, many-list IVF build can get the backend **killed by the
OOM killer**, which presents to an operator as an unexplained backend
termination rather than an error.

Measured: `bit_width = 4, lists = 512` at **1024-d** over 250k rows reached
**20.3 GB anon-RSS** on a 31 GB host with `maintenance_work_mem = 3GB` and
default parallel workers, and was killed (`Out of memory: Killed process ...
(postgres)`, signal 9 — not a crash in pg_turbovec). The same build finished
in **50.6 s** with:

```sql
SET maintenance_work_mem = '1GB';
SET max_parallel_maintenance_workers = 2;
CREATE INDEX ... USING turbovec (emb turbovec.vec_cosine_ops)
  WITH (bit_width = 4, lists = 512);
```

The k-means training set scales with `lists × dim`, and each parallel
maintenance worker gets its own allocation — so the effective ceiling is
roughly `maintenance_work_mem × (1 + max_parallel_maintenance_workers)`, not
`maintenance_work_mem`. Budget accordingly: for `dim ≥ 768` with
`lists ≥ 512`, start at 1 GB and two workers rather than raising
`maintenance_work_mem` to speed the build up.

If a `CREATE INDEX` dies with the client seeing "server closed the connection
unexpectedly", check the kernel log for an OOM kill before suspecting a bug:

```
journalctl -k | grep -i "killed process"
```

---

## WAL cost of inserts — batch your writes

**`pg_turbovec` WAL scales with the number of COMMITS, not just the
number of rows.** If you insert row-at-a-time, you pay a per-commit
overhead that is independent of how much data the row added. Batch your
inserts into larger transactions.

Why: an `aminsert` accumulates into a per-transaction snapshot and
flushes the index at PreCommit (see [ARCHITECTURE.md](ARCHITECTURE.md)).
One commit = one flush, regardless of whether it carried 1 row or 5000.

As of **v2.3.0** a flush only WAL-logs the index pages whose contents
actually *changed* — new vectors append at the tail, so the untouched
leading pages are no longer re-logged. **v2.4.0** extends that: chain
allocations are padded so a growing index keeps its chain *start* block
numbers, instead of relocating (and therefore re-logging) every page of
the chains that follow the one that grew. On a 768d/4-bit index a codes
page holds only 21 rows, so before v2.4.0 essentially every flush crossed
an allocation boundary and paid to move the scales and ids chains. Before v2.3.0 every flush
WAL-logged a full-page image of the **entire** index relfile; an operator
running a single-row backfill against an 882 MB / 2.4 M-vector IVF index
measured **~500 MB of WAL per commit** and ~4.3 TB of WAL/day, which was
the dominant consumer of their NVMe write endurance. If you are on an
earlier version, upgrade — and batch regardless.

Batching still matters after the fix, because a flush also rewrites the
tail pages, the meta page, and (for IVF) the cell directory:

```sql
-- Good: one flush for 500 rows.
BEGIN;
INSERT INTO docs (id, emb) SELECT ... ;  -- 500 rows
COMMIT;

-- Costly: 500 flushes for 500 rows.
-- (each autocommit INSERT is its own transaction)
```

A batch size of a few hundred to a few thousand rows per transaction is
a good default. Bulk-loading a large corpus from scratch is still
fastest via `CREATE INDEX` after the data is in the heap.

### Measuring it yourself

`pg_stat_statements` does **not** attribute index-maintenance WAL to the
`INSERT` statement, so a WAL problem here looks like it comes from
nowhere. Measure LSN deltas around the transaction instead:

```sql
SELECT pg_current_wal_lsn() AS before \gset
-- ... run your insert transaction ...
SELECT pg_current_wal_lsn() - :'before'::pg_lsn AS wal_bytes;
```

Divide by the number of rows in the transaction and vary the batch size:
if WAL-per-row falls as a clean `1/batch` curve, you are paying
per-commit overhead and should batch harder.

---

## Verifying a PARTIAL index actually scans

If you create a partial index, **a query that omits the index predicate
cannot use it** — the planner silently falls back to a sequential scan.
That is a correctness-of-diagnosis trap: a slow seq scan looks like a
latency problem, and it will mask a genuine index fault entirely.

```sql
CREATE INDEX docs_emb_idx ON docs
  USING turbovec (emb turbovec.vec_cosine_ops)
  WHERE emb IS NOT NULL;            -- partial!

-- Does NOT use the index (seq scan + sort):
SELECT id FROM docs ORDER BY emb <=> $1 LIMIT 5;

-- Uses the index (predicate repeated):
SELECT id FROM docs WHERE emb IS NOT NULL
 ORDER BY emb <=> $1 LIMIT 5;
```

Always confirm with `EXPLAIN` that you see
`Index Scan using <your index>` before drawing any conclusion about
latency or health. An operator chasing a 30 s query on a 2.18 M-vector
partial index found it was a masked seq scan; adding the predicate
surfaced the real (scan-fatal) error in 2 s.

---

## Replication and standbys

`pg_turbovec` indexes are crash-safe and replicate cleanly:

- `ambuild`, `aminsert` and `ambulkdelete` are all WAL-logged with
  core record types.  [`DEPLOYING_ON_MANAGED_POSTGRES.md`](DEPLOYING_ON_MANAGED_POSTGRES.md)
  has the details, and what differs for a scan on a standby.
- **All index data is read through PostgreSQL's buffer manager**
  (`ReadBufferExtended`) — no direct relfile `mmap`/`pread`. This is
  the correct posture for hot standbys, managed/sandboxed Postgres,
  and any environment that restricts direct file access; the buffer
  manager is the single source of truth for page reads.
- The per-backend cache (`turbovec.cache_size_mb`) is process-local,
  so primary and standby backends maintain independent caches; no
  shared-memory invalidation hazards.
- Logical replication: `pg_turbovec` indexes are not replicated by
  logical replication (PG doesn't replicate index DDL via logical
  protocol). The subscriber's table will exist without the index;
  re-create the index on the subscriber via `CREATE INDEX` once the
  initial data sync finishes.

Standby smoke test:

```sql
-- On primary:
CREATE EXTENSION pg_turbovec;
CREATE TABLE t (id bigint PRIMARY KEY, emb vector(8));
INSERT INTO t VALUES (1, '[1,0,0,0,0,0,0,0]'), (2, '[0,1,0,0,0,0,0,0]');
CREATE INDEX t_idx ON t USING turbovec (emb turbovec.vec_cosine_ops);

-- On standby (after replay catches up):
SELECT id FROM t ORDER BY emb <=> '[1,0,0,0,0,0,0,0]'::turbovec.vector LIMIT 1;
-- expect: 1
```

---

## VACUUM behavior

`pg_turbovec` implements `ambulkdelete` via swap-remove on the codes /
scales / ids chains (flat indexes), or via tombstoning (IVF indexes,
`WITH (lists = N)` — see below):

- Deletes shrink the index in place; no orphan pages.
- A subsequent autovacuum run reclaims trailing pages via
  `RelationTruncate` (Phase L hardening item 3).
- The blocked-codes chain is rebuilt lazily on the first scan after
  a delete; this triggers a one-time `pack::repack` cost (~12-15s at
  10M scale) similar to a cold-scan. Subsequent scans are warm.
- VACUUM FULL on a turbovec-indexed table works; the index is
  rebuilt from scratch (matches PG's standard behaviour for index
  AMs that don't implement `amvacuumcleanup`-only paths).

For tables with high delete churn, schedule vacuums against the
parent table normally. `pg_turbovec` does not have a separate
maintenance command.

### IVF indexes and VACUUM (`WITH (lists = N)`)

IVF indexes store their codes in **cell-contiguous** order: each
coarse cell occupies a contiguous slot range recorded in the cell
directory. The flat swap-remove above would move the last slot into a
deleted hole, crossing cell boundaries and breaking that layout.
Before v1.10.2 the vacuum path "fixed" this by blanking the IVF
metadata, which **silently degraded the index to an O(n) flat scan**
— a query that took tens of milliseconds suddenly took seconds, with
no signal to the operator. For a churning multi-million-row index
this was a production latency landmine.

**As of v1.10.2, IVF indexes survive VACUUM.** Instead of
swap-removing, the vacuum path **tombstones** deleted slots:

- The dead slot is left in place; nothing moves. `n_vectors`, the
  cell directory, and the coarse centroids stay valid, so the index
  keeps serving cell-restricted (fast) scans — `has_ivf()` stays
  true.
- The dead slot is recorded in a per-slot tombstone bitmap (a small
  on-disk chain, ~`n_vectors / 8` bytes). At scan time the
  tombstoned slots are masked out of the cell-restriction mask, so a
  deleted row is **never returned**, even though its bytes remain on
  disk until the next REINDEX.
- Dead space accumulates with churn. A `REINDEX INDEX <name>;`
  compacts the tombstones and re-clusters. Schedule a REINDEX when
  the dead fraction grows large (e.g. >20-30% of rows deleted since
  the last build) — the same cadence you would use for B-tree bloat.

Flat indexes (`lists = 0`, the default) are unaffected: they still
swap-remove, which has no contiguity invariant to protect.

### Detecting a degraded IVF index

With tombstone vacuums a healthy IVF index should never degrade. As a
safety net, any path that does invalidate the IVF metadata now leaves
the degradation **observable** instead of silent:

- A throttled scan-time `WARNING` fires once per backend per index:
  `turbovec index "<name>" was built WITH (lists > 0) but has
  degraded to a flat scan after VACUUM` with a `HINT: REINDEX INDEX
  ...`.
- A queryable signal: `turbovec.index_is_degraded(regclass)` returns
  `true` for an IVF index that has degraded to flat, `false`
  otherwise. Poll it from monitoring:

  ```sql
  SELECT c.relname,
         turbovec.index_is_degraded(c.oid) AS degraded
  FROM pg_class c
  JOIN pg_am a ON a.oid = c.relam
  WHERE a.amname = 'turbovec';
  ```

  A `degraded = true` row means: `REINDEX INDEX <name>;` to restore
  IVF (cell-restricted) query performance.

One case is **not** detected (2.12.0 and earlier): an IVF index created on an
empty table, or on a table that is then `TRUNCATE`d, has no cells to keep, and
rows loaded afterwards leave it a flat scan that reports `degraded = false`
and `lists = 0` in `turbovec.index_degradation()`. `CREATE TABLE ... (LIKE
t INCLUDING ALL)` creates exactly this. Create IVF indexes after loading, or
`REINDEX` once the table is loaded. To find affected indexes:

```sql
-- IVF indexes declared WITH (lists = N) that have no cells
SELECT c.relname
  FROM pg_class c JOIN pg_am a ON a.oid = c.relam AND a.amname = 'turbovec',
       LATERAL turbovec.index_degradation(c.oid) d
 WHERE d.lists = 0
   AND EXISTS (SELECT 1 FROM unnest(c.reloptions) o WHERE o ~ '^lists=[1-9]');
```

---

## Monitoring

Useful queries:

```sql
-- Index storage breakdown
SELECT
    relname AS index_name,
    pg_size_pretty(pg_relation_size(c.oid)) AS size,
    pg_relation_size(c.oid) AS size_bytes
FROM pg_class c
JOIN pg_index i ON c.oid = i.indexrelid
JOIN pg_class h ON i.indrelid = h.oid
WHERE c.relam = (SELECT oid FROM pg_am WHERE amname = 'turbovec');

-- Per-backend cache hit visibility
-- (Currently no built-in observability; the cache lives in the
-- backend's process heap. Use a debug build with the Phase U-1
-- tracepoint pattern if you need cache-miss instrumentation.
-- Production builds intentionally don't expose cache stats per
-- the "don't ship debug tracepoints" decision.)

-- Confirm wire format version of an existing index
SELECT
    pg_relation_filepath(c.oid)
FROM pg_class c
WHERE c.relname = 'docs_emb_idx';
-- Then read the meta page (block 0) byte 8..12 for the version
-- (8 since v2.0.0; see docs/UPGRADING.md).
```

### Index integrity check (`turbovec.turbovec_check`)

Since v1.28.4, a read-only, ownership-checked function reports the
health of a turbovec index's on-disk relfile without attempting a
write (it takes only `AccessShareLock`, so it never blocks writers):

```sql
SELECT * FROM turbovec.turbovec_check('docs_emb_idx'::regclass);
--  wire_version | kind | n_vectors | slot_count | count_matches
--  | duplicate_id | is_corrupt | tombstone_density | reason
```

**Monitoring should alert on `is_corrupt = true`**, and read `reason`
(NULL when healthy) for what tripped. It surfaces the
duplicate-id `.tvim` corruption (which an unclean shutdown /
`pg_resetwal` can leave) that a normal health check misses —
`pg_index.indisvalid` stays `true` on a corrupt turbovec index, and
`pg_amcheck` inspects only the heap/TOAST, not the turbovec relfile.
Recovery for a flagged index: `REINDEX INDEX <name>;` (durable as of
v1.28.4), or `DROP` + `CREATE` if the corruption predates v1.28.4.
See the "Known issues" section and `docs/UPGRADING.md`.

For a `kind = graph` index the check also decodes the persisted CSR
adjacency chain and validates its structure: offsets monotonic and
consistent with the neighbor array, every neighbor id `< n_vectors`,
a valid entry point that has at least one out-neighbor, no
self-loops, strictly-ascending (deduplicated) neighbor lists, and at
least one edge when `n_vectors > 1`. Before this, a corrupt graph
adjacency (torn write, or a concurrent-insert bug) produced no health
signal here at all — `turbovec_check` validated only the flat/IVF ids
bijection and tombstones. The graph checks are `O(n + edges)` over
the adjacency chain only (no vector data is read), so they stay cheap
enough to poll.

---

## Operational gotchas

### `cblas_sgemm` undefined symbol

If the postmaster fails to load `pg_turbovec.so` with:

```
ERROR:  could not load library "...pg_turbovec.so": .../pg_turbovec.so:
        undefined symbol: cblas_sgemm
```

your build linked against OpenBLAS but the runtime linker can't find
`libopenblas.so` in the postmaster's `LD_LIBRARY_PATH`. Two fixes:

1. **`LD_PRELOAD` on the postmaster** (works everywhere):
   ```bash
   LD_PRELOAD=/path/to/libopenblas.so.0 pg_ctl -D ... start
   ```
2. **System-wide `ldconfig`** (Linux distros): place a `.conf` file
   in `/etc/ld.so.conf.d/openblas.conf` with the path to the
   OpenBLAS lib dir, then `ldconfig`.

This is needed on Ubuntu/Debian and other distros where OpenBLAS
isn't on the default loader path. NixOS gets it automatically via
the build-time `RUSTFLAGS="-L /nix/store/.../lib"`.

### Don't `kill -9` the postmaster

`UNLOGGED` tables are truncated on crash recovery. If you have
`pg_turbovec` indexes on `UNLOGGED` tables (common for vector caches
that can be regenerated), a `kill -9` of the postmaster will lose
the data + indexes on next startup. Always use `pg_ctl stop -m fast`
or `-m smart`.

### Codeberg HTTPS endpoint flakiness

If you `git fetch` from `https://codeberg.org/gregburd/pg_turbovec`
and get 504s, fall back to the GitHub mirror at
`https://github.com/gburd/pg_turbovec`. The release tags are
identical on both.

### Cache eviction on long-lived backends

The `enforce_cap` rule (`len() > 1`) keeps the most-recently-used
entry resident even when total cache size exceeds
`turbovec.cache_size_mb`. For a single-index workload, this means
the cache effectively never evicts the active entry. If you have
multiple turbovec indexes queried by one backend, set
`cache_size_mb` to ≥ 2× the largest one or you'll see cold-scan
latency on every cross-index switch.

---

## Upgrading

See [`UPGRADING.md`](UPGRADING.md) for the full migration matrix.
Quick reference:

```sql
-- Patch upgrade (e.g. 1.7.0 → 1.7.1): wire format frozen.
-- Just install the new .so and:
ALTER EXTENSION pg_turbovec UPDATE TO '1.7.1';

-- Minor upgrade (e.g. 1.4.x → 1.5.x → 1.6.x → 1.7.x): wire format
-- compatible across all of v1.4.0+. ALTER EXTENSION suffices.
ALTER EXTENSION pg_turbovec UPDATE TO '1.7.1';

-- Cross-major-wire-format upgrade (e.g. v1.0/1/2/3 → v1.4+):
-- the binary detects the legacy format at scan time and ERRORs
-- with a HINT: REINDEX. Run:
REINDEX INDEX CONCURRENTLY docs_emb_idx;
-- (use CONCURRENTLY if downtime is unacceptable; this avoids
-- holding an AccessExclusiveLock on the table).
```

The binary refuses to scan an out-of-date index — it ERRORs cleanly
rather than silently misbehaving. So you can safely deploy a new .so,
restart, and let the first ANN query tell you whether REINDEX is
needed.

---

## Troubleshooting

### "type modifier is not allowed for type turbovec.vector"

You wrote `vector(N)` somewhere `pg_turbovec`'s vector type doesn't
take a typmod. Use `turbovec.vector` without a parenthesised
dimension. The dim is fixed by the column's actual values + the
index's `bit_width` reloption.

### "could not access status of transaction" or "MultiXactId ... has not been created yet"

These are PG-internal errors not specific to `pg_turbovec`. Usually
indicates an inconsistent `pg_clog`/`pg_subtrans` or an interrupted
upgrade. Treat as you would for any PG cluster.

### Recall is lower than expected

- Confirm `turbovec.search_k` is set high enough. Recall@10 ≈ 0.95 at
  k=100 on typical OpenAI embeddings; raise to 500 or 1000 for higher
  recall. Latency scales linearly.
- Confirm embeddings are normalised (`l2_normalize`) if using cosine
  distance. The TurboQuant kernel assumes unit-norm input for cosine.
- Confirm `bit_width` is appropriate for your distribution. 4-bit is
  the default; 8-bit gives 1-2 percentage points better recall at 2×
  the storage cost.

### Build OOMs at scale

Set `maintenance_work_mem` to ≤ 1 GiB explicitly. v1.6.0+ caps the
staging buffer at `min(maintenance_work_mem * 0.75, 1 GiB)`. If you
inherited a session that set `maintenance_work_mem = '64GB'`, the
staging buffer is still capped at 1 GiB but the IdMapIndex's
`packed_codes` Vec grows unbounded — at 10M × 1536-d × 4-bit, that's
~7.7 GiB on its own.

The current peak RSS at 10M × 1536-d × 4-bit on `meh` is ~22.5 GiB.
Hosts with ≥ 32 GiB free RAM build cleanly. For tighter hosts,
batch via `aminsert` (slower but bounded).

### Cold scan latency unacceptable

This is the known weak point. After the first scan in a backend, the
`pack::repack` cost (~10-15 s at 1M scale, ~100-150 s at 10M scale)
is paid once and cached. Mitigations:

- Pre-warm the cache on backend startup with a dummy query.
- Use connection pooling so warm scans dominate.
- Size `shared_buffers` to hold the hot (compressed) index so cold
  cache-fills are served from the buffer cache rather than disk.

---

## Known issues

### Pre-AVX2 x86_64 wrong-results bug (FIXED in v1.7.3)

**Status:** root cause found 2026-06-15; **fixed in v1.7.3** via the
turbovec fork upgrade to v0.9.0.

**Symptom:** On x86_64 CPUs **without AVX2** (e.g. Intel
Ivy Bridge / Sandy Bridge Xeons, pre-2014), the turbovec index
AM's `ORDER BY emb_expr <=> probe LIMIT N` returned the same
`id` N times instead of the top-N nearest neighbours. First
observed on the 10 M × 1024-d Cohere wikipedia bench on `meh`
(an Intel Xeon E5-2697 v2, `avx` but no `avx2`).

**Root cause:** NOT a pg_turbovec bug. The pinned turbovec
v0.7.0 (`6e80a59`) had a kernel bug where the pre-AVX2 x86_64
scalar fallback read the perm0-interleaved (FAISS-style) SIMD
code layout as if it were sequential, producing silently-wrong
top-k. CPUs with AVX2/AVX-512 took the correct SIMD path and
were never affected — which is why it never reproduced on
AVX2 dev hosts or `arnold`, only on the pre-AVX2 `meh`.
Upstream turbovec fixed this in PR #108 (issue #106), released
in v0.8.0, with a proper `score_query_into_heap` scalar
fallback and a `FORCE_SCALAR_FALLBACK` regression test.

**Fix:** upgrade the turbovec fork to v0.9.0 (which contains the
fix). Shipping as **v1.7.3**. Wire format unchanged; no REINDEX.

**Affected users / workaround until v1.7.3:**
- Only pre-AVX2 x86_64 hosts are affected. Check with
  `grep -o avx2 /proc/cpuinfo | head -1` — if empty, you're on
  a pre-AVX2 CPU and should wait for v1.7.3 or force seq scans
  (`SET enable_indexscan = off;`).
- AVX2 (Haswell 2013+), AVX-512, and ARM NEON hosts are
  unaffected; the SIMD path was always correct there.

See `docs/RECALL.md § 2.9` for the bench artefact that
surfaced this.

## Reporting bugs

`pg_turbovec` is developed at:

- Primary: https://codeberg.org/gregburd/pg_turbovec
- Mirror: https://github.com/gburd/pg_turbovec

Issues, bug reports, and pull requests welcome on either. For bug
reports include:

- `pg_turbovec` version (`SELECT extversion FROM pg_extension WHERE
  extname='pg_turbovec';`).
- PostgreSQL version (`SELECT version();`).
- The exact `CREATE INDEX` statement that built the affected index.
- A minimal reproducer if at all possible.
- Output of `EXPLAIN (ANALYZE, BUFFERS)` for the failing query.

For performance regressions specifically, also include:
- `shared_buffers`, `maintenance_work_mem`, `turbovec.search_k`,
  `turbovec.cache_size_mb` settings.
- Approximate corpus size (`SELECT count(*), avg(array_length(emb::real[],1))
  FROM your_table;`).
- Index storage (`SELECT pg_size_pretty(pg_relation_size('your_idx'));`).
