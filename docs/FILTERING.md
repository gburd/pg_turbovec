# Filtering & hybrid search with pg_turbovec

_Last updated: 2026-06-17 (v1.13.0). Source-of-truth read directly
from `src/knn.rs`, `src/index/scan.rs`, the turbovec kernel
(`search.rs::block_has_allowed`), and the C-2 crossover bench
(`benches/results/allowlist_crossover_floki_v1_13_0_20260617.json`)._

"Filtered ANN" / "hybrid search" means: return the `k` nearest
vectors **that also satisfy a metadata predicate** (a tenant id, a
topic, a price range, a per-query id set). pg_turbovec gives you
**three working mechanisms** for this, each with a different sweet
spot. This is the canonical guide to picking one.

If you just want the answer: **use a partial index for known,
low-cardinality filters; use `turbovec.knn(..., allowed)` for
selective, per-query id sets; use the index AM's iterative scan for
the normal `ORDER BY ... LIMIT` ergonomics with a moderately
selective `WHERE`.** The decision matrix in § 5 makes this precise.

---

## TL;DR decision matrix

> **The filter column (v2.17.0) is the default answer for a condition on one
> column**: `=`, and since v2.19.0 also ranges, `IN (...)`, and `= ANY (...)`.
> `CREATE INDEX ... USING turbovec (emb vec_cosine_ops, tenant_id)` plus a
> plain btree on `tenant_id` makes the ordinary `WHERE tenant_id = $1 ORDER BY
> emb <=> $2 LIMIT k` query exact for selective filters and high-recall for
> broad ones, on flat and IVF indexes, with no caller plumbing.  See
> [section 2.5](#25-filter-column-v2170).  The rest of this guide covers the
> cases it does not: conditions on several columns, on expressions, and
> computed id sets.

| Filter shape | Selectivity | Corpus | Use |
|---|---|---|---|
| `=`, `<`, `<=`, `>=`, `>`, `BETWEEN`, `IN (...)`, `= ANY (...)` on one column | any | any | **Filter column** (§ 2.5) |
| Known/enumerable value (tenant, category) | any | any | **Partial index** (§ 2) |
| Computed per query, an id set | **selective** (≤ ~5-10%) | flat-friendly (≤ ~1M) | **`knn(..., allowed)`** (§ 3) or **`SET turbovec.allowlist`** on the `ORDER BY` path (§ 3.5) |
| Computed per query, an id set | **selective** | IVF (large) | **`SET turbovec.allowlist`** — in-kernel block-skip scoped to probed cells ∧ the id set (§ 3.5) |
| Computed per query, an id set | not selective (> ~10%) | any | plain ANN, then post-filter; or partial index |
| Arbitrary `WHERE col = x` with `ORDER BY <=> q LIMIT k` | moderate | any | **Iterative scan** (§ 4) |
| Arbitrary `WHERE`, very selective, huge corpus | very low | huge | partial index if value is known; else accept the `max_scan_tuples` ceiling (§ 4) |

The honest limitation that shapes this table: the **index AM's
`ORDER BY` scan does not itself evaluate `WHERE col = x`** -- it
returns candidate TIDs and the executor rechecks the predicate. True
*in-traversal* pushdown (the index intersecting the filter with the
cell scan, Qdrant/VectorChord style) is **not** implemented on the
AM path. See § 6.

---

## 1. The three mechanisms at a glance

| | Partial index | `knn(..., allowed)` / `turbovec.allowlist` | Iterative scan |
|---|---|---|---|
| What pushes the filter | PostgreSQL planner (native) | the SIMD kernel (in-kernel) | nothing -- executor rechecks; AM just widens |
| Where the filter lives | index predicate (`WHERE` on `CREATE INDEX`) | a `bigint[]` arg (`knn`) or `turbovec.allowlist` GUC (operator path) | the query's `WHERE` clause |
| Index structure | flat **or** IVF | `knn()` **flat only**; `turbovec.allowlist` **flat or IVF** | flat **or** IVF |
| API | `ORDER BY emb <=> q LIMIT k` | `turbovec.knn(...)` function **or** `SET turbovec.allowlist` + `ORDER BY emb <=> q LIMIT k` | `ORDER BY emb <=> q LIMIT k` |
| Wins when | filter value is known & enumerable | filter is selective & per-query | you want index-scan ergonomics |
| Cost model | exact, smaller index | cheaper as filter tightens (§ 3) | extra candidates scanned under selective filter |

---

## 2. Partial index (the recommended default)

**The PostgreSQL-idiomatic answer for known, low-cardinality
categorical filters** (multi-tenant `tenant_id = X`, a fixed set of
topics, a status flag). PostgreSQL pushes the partial-index predicate
**natively** -- the index only contains rows matching its `WHERE`, so
the scan is **exact** (no under-return, no post-filter) and the index
is **smaller**.

```sql
-- One index per tenant (or per hot category):
CREATE INDEX items_emb_t5 ON items USING turbovec (embedding turbovec.vec_cosine_ops)
    WHERE tenant_id = 5;

-- The planner uses items_emb_t5 automatically when the query's WHERE
-- implies the index predicate:
SELECT id FROM items
WHERE  tenant_id = 5
ORDER  BY embedding <=> $1
LIMIT  10;
```

**When it wins:** the filter column has few distinct values you query
by, and you know them at index-build time. Each partial index is
exact and compact; there is no candidate widening and no recheck cost.

**When it loses:** high-cardinality or open-ended filters (you can't
build an index per user id), or filters computed at query time. You'd
need thousands of partial indexes -- don't. Use § 3 or § 4 instead.

**Cost model:** a partial index over a fraction `f` of the corpus is
roughly `f x` the size and `f x` the scan cost of the full index.
This is the cheapest option when it applies because the filter is
"baked in" -- zero per-query filtering work.

---

## 2.5. Filter column (v2.17.0)

A turbovec index may name **one plain column after the vector column**.  The
planner then hands the query's conditions on it to the index as index
conditions, and the scan narrows the vector search to the rows that match.

```sql
CREATE INDEX items_emb ON items USING turbovec (embedding vec_cosine_ops, tenant_id)
    WITH (lists = 1000);
CREATE INDEX items_tenant ON items (tenant_id);    -- required: the matches come from here

SELECT id FROM items
WHERE  tenant_id = $1
ORDER  BY embedding <=> $2
LIMIT  10;
```

```
 Limit
   ->  Index Scan using items_emb on items
         Index Cond: (tenant_id = $1)
         Order By: (embedding <=> $2)
```

**How it works.**  The filter value is not stored in the turbovec index.  On
the first `amgettuple` the scan looks the matching heap rows up in a plain
btree on the column, under the query's own snapshot, and then:

- **Up to `turbovec.filter_exact_max` matches (default 1024), or no more than
  the candidate window:** every match is scored and the executor reranks them
  all exactly, so the filtered top-k is **exact** (recall 1.0).  IVF probes
  every cell, so a match in a cell far from the query is never missed.
- **More matches:** the match set becomes the kernel's slot mask, so only
  matching rows are scored, and both the IVF probe count and the candidate
  window are widened by 1/selectivity (the candidate window up to
  `turbovec.filter_exact_max`).  The scan therefore draws its candidates from
  about as many matching rows as an unfiltered scan draws from the whole
  index.

The executor still rechecks the condition against every returned row, so the
filter can only make results narrower and never wrong.  The lookup uses the
query's snapshot, so the filter follows MVCC exactly like the heap: this
transaction's own uncommitted rows are found, other sessions' uncommitted
rows are not, and under READ COMMITTED a later statement sees rows committed
meanwhile (`tests/e2e/06_filter_column.sh`).  Rows the btree still lists but
the snapshot cannot see (dead, not yet vacuumed) count toward the match total
until VACUUM, which only affects the exact/masked choice.

**Measured** (EC2 c7i.8xlarge, PG 16, 200,000 x 64-d, IVF `lists = 256`,
default `probes`/`search_k`, 50 queries, recall@10 against the exact filtered
top-10; the filter is independent of vector position, the hard case):

| selectivity | single-column index (post-filter) | filter column | mode |
|---|---|---|---|
| 0.1 % (200 rows) | 0.002 @ 12.3 ms | **1.000** @ 16.4 ms | exact |
| 1 % (2,000 rows) | 0.030 @ 12.2 ms | **1.000** @ 18.3 ms | masked |
| 10 % (20,000 rows) | 0.270 @ 12.1 ms | **0.994** @ 24.3 ms | masked |

On 1M x 768-d vectors (`lists = 1000`, 2.19.0), a 1 % filter takes 14 to 28 ms
and a 10 % filter 15 to 25 ms, at recall@10 of 1.000 and 0.971 to 0.999
([comparison with pg_pinecone](COMPARE_PG_PINECONE.md)).  Since 2.21.0 the slower end,
which is the default setting, is about a quarter faster.

The single-column index answers quickly and wrongly: it ranks the whole
index, keeps `search_k` candidates, and the executor throws away nearly all
of them.  (`iterative_scan = relaxed_order` recovers some of that by
refilling, at a much higher latency.)

**Requirements and limits.**

- The column must be a plain table column of type `int2`, `int4`, `int8`,
  `text`, `uuid`, `bool`, `date`, `timestamp`, or `timestamptz` (the last two
  since v2.19.0), and there may be only one.  Expressions
  and a second filter column are refused at `CREATE INDEX`.
- A **btree whose first column is the filter column** must exist: valid, not
  partial, no expression columns, using the same collation as the query, and
  with the query's `=` in its operator family.  Without one the scan cannot
  narrow: it falls back to post-filtering (correct rows, fewer of them) and
  warns once per backend.  Integer columns accept cross-type literals
  (`bigint_col = 5`).
- Column 1 must be the vector column; a non-vector first column, or a second
  vector column, is refused at `CREATE INDEX`.
- The index serves the filter only together with `ORDER BY` on the vector
  column.  A plain `WHERE col = v` should use the btree.
- Flat, IVF and 1-bit indexes only.  A ColBERT index refuses a
  filter column.
- `=`, `<`, `<=`, `>=`, `>`, `BETWEEN`, `IN (...)`, and `= ANY (array)`, in
  any combination joined by `AND`.  Before v2.19.0 only `=` reached the index.
  `<>`, `NOT IN`, `IS NULL`, and in general `LIKE` and conditions joined by
  `OR` are applied after the vector search, as are conditions on other columns
  (§ 3.5 has a way around that).  `EXPLAIN` tells: what narrows the search is
  in `Index Cond`.
- A range on a `text` column needs a btree in the collation of the query,
  which is what a plain `CREATE INDEX` gives.  A `text_pattern_ops` btree
  serves `=` and `IN`, but no range.
- A filter matching more than `turbovec.filter_max_matches` rows (default
  1,000,000) is not collected; the scan post-filters, as for a missing btree.
  At that breadth the filter removes little anyway.
- When the planner estimates very few matches it may prefer the btree plus a
  Sort over this index.  That plan is exact too (it reads every match).

**Observability.**  `SELECT * FROM turbovec.last_filter_mode()` reports how
this backend's last turbovec scan used its filter: `mode` (`none`, `empty`,
`exact`, `masked`, `postfilter`), the btree `matches`, and the IVF `probes`
it started from (0 = every cell).

---

## 3. Allowlist `knn(..., allowed)` -- in-kernel pushdown

**For a filter computed per query that yields a SELECTIVE id set.**
This is the one place pg_turbovec does **true in-kernel pushdown**:
the SIMD scoring kernel skips entire 32-vector blocks whose allowed
mask is empty, *before any LUT work*. A selective allowlist therefore
gets **cheaper**, not more expensive.

Exact signature (`src/knn.rs`):

```sql
turbovec.knn(
    rel       regclass,
    id_col    text,        -- bigint key column
    vec_col   text,        -- vector column
    query     turbovec.vector,
    k         integer,
    bit_width integer        DEFAULT 4,
    allowed   bigint[]       DEFAULT NULL   -- the allowlist
) RETURNS TABLE(id bigint, score double precision)
```

Pass the id set as a `bigint[]`. `NULL` (or omitting it) does an
unfiltered search.

```sql
-- Top-10 nearest, restricted to a per-query id set:
SELECT k.id, d.body
FROM   turbovec.knn(
         'items'::regclass,
         'id', 'embedding',
         $1::turbovec.vector,
         10, 4,
         ARRAY(SELECT id FROM items WHERE tenant_id = $2 AND price < $3)::bigint[]
       ) k
JOIN   items d USING (id)
ORDER  BY k.score DESC;
```

How the pushdown works: `run_search` -> `IdMapIndex::search_with_allowlist`
-> `search_with_mask`. The mask is packed to one bit per slot;
`block_has_allowed()` tests the 32-bit window for a block and
`continue`s (skipping all LUT scoring for those 32 vectors) when it's
zero. The `turbovec::search::BLOCKS_SKIPPED_BY_MASK` counter is
incremented on each skip -- you can read it as a telemetry proxy.

### Two caveats you must know

1. **Flat only, no IVF.** `knn()` always builds/uses a **flat**
   `IdMapIndex` (confirm in `src/knn.rs`: it walks the heap via SPI or
   reuses the shared flat cache; it never consults the IVF coarse
   model). So the allowlist short-circuit operates on a flat scan.
   Practical ceiling: corpora where a flat (block-skipping) scan is
   acceptable -- roughly up to ~1M rows, less at high dim. For huge
   corpora with a known filter, prefer a partial index (§ 2).
2. **It's a function, not the `ORDER BY` operator.** `knn()` is
   `STABLE PARALLEL SAFE` and returns `(id, score)`; you join it back
   to the heap. It is *not* the index-AM `ORDER BY emb <=> q LIMIT k`
   path. If you want operator ergonomics, use § 4.

### Measured crossover (C-2)

`benches/allowlist_crossover` times `search_with_allowlist` (the exact
`knn()` kernel path) against the naive post-filter baseline (fetch
`k*oversample` unfiltered, drop ids not in the set) at varying
selectivity. Host: floki (Intel Core Ultra 7 258V, AVX2), corpus
300k x 256-d, 4-bit, k=10, oversample=4. p50 microseconds:

| allowed fraction | allowlist p50 (us) | naive post-filter p50 (us) | blocks skipped | allowlist vs baseline |
|---:|---:|---:|---:|---:|
| 100%  | 17860 | 6759 | 0      | 0.38x (slower) |
| 50%   | 14606 | 6763 | 0      | 0.46x (slower) |
| 10%   |  8894 | 7022 | 15650  | 0.79x (~break-even) |
| 1%    |  2719 | 7095 | 338200 | **2.61x faster** |
| 0.1%  |   481 | 7082 | 454050 | **14.7x faster** |

The shape is the point (absolute numbers are host-dependent): the
allowlist latency **decreases monotonically** as the filter tightens
(17.9 ms -> 0.48 ms, ~37x), while the naive post-filter is **flat**
(~7 ms regardless of selectivity, because it always scans the whole
corpus). They cross at roughly **7-10% selectivity**. Below that the
allowlist wins, and the win grows as the filter tightens.

**The corollary you must respect:** at the non-selective end
(allowlist covers most of the corpus) the allowlist path is *slower*
than plain ANN -- building and checking a full-width mask with zero
blocks skipped is pure overhead. **Only use an allowlist when it is
selective.** For non-selective filters, use a partial index or plain
ANN + a cheap SQL post-filter.

### Which side of the crossover is *your* query on?

The table above is only actionable if you know your filter's
selectivity. Ask PostgreSQL -- it already estimates this for the
planner, so you do not have to guess or count rows yourself:

```sql
-- Estimated fraction of the table your WHERE keeps.
-- Run ANALYZE first; this reads the planner's own estimate.
EXPLAIN (FORMAT JSON)
SELECT 1 FROM items WHERE category = 'electronics' AND in_stock;
--                          ^^^^^^ your real predicate
-- Read "Plan Rows" from the output and divide by:
SELECT reltuples FROM pg_class WHERE oid = 'items'::regclass;
```

Then:

| estimated fraction | use |
|---:|---|
| ≲ 1 %   | **allowlist** (§ 3) — the win grows as the filter tightens (14.7× at 0.1 %) |
| 1–7 %   | **allowlist**, still ahead (2.6× at 1 %) |
| ~7–10 % | break-even — either works; prefer iterative scan (§ 4) for ergonomics |
| ≳ 10 %  | **plain ANN + SQL post-filter**, or a partial index. An allowlist here is *slower* |

Two caveats. The crossover percentage is host- and corpus-dependent —
the *shape* (allowlist falls with selectivity, post-filter is flat)
is what transfers, not the exact 7–10 %. And a selectivity estimate
is only as good as your statistics: if `ANALYZE` is stale, or the
predicate correlates across columns in a way PostgreSQL does not
model, the estimate can be badly off. Measure on your own data before
building anything around a borderline number.

Since v2.8.5 `amcostestimate` uses this same selectivity (the
planner's `rel->rows / rel->tuples`) when costing an ANN scan, so
`EXPLAIN` costs also reflect how selective your filter is.

JSON: `benches/results/allowlist_crossover_floki_v1_13_0_20260617.json`.
Reproduce: `cargo bench --bench allowlist_crossover --no-default-features --features pg16 -- --json`.

---

## 3.5. Operator-path allowlist: `SET turbovec.allowlist` (flat **and** IVF)

**The same in-kernel block-skip pushdown as § 3, but on the normal
`ORDER BY emb <=> q LIMIT k` operator path — and it works on IVF
indexes too.** This is the Phase C follow-up to the `knn()` allowlist:
it removes the two caveats above (function-only, flat-only). Instead of
calling a function and joining back, you `SET` a per-query id set on a
session GUC and run an ordinary ANN query.

**Important: the id set is heap TIDs, not your `id` column.** The
index AM keys every vector by its **heap TID** (item pointer), not by
any heap `id` column — the index never sees your `id` column. So
`turbovec.allowlist` is a CSV of **heap TIDs encoded as bigint**, using
the `(block << 32) | offset` layout (`pgrx`'s
`item_pointer_to_u64`). Use the `turbovec.tid_to_bigint(ctid)` helper
to encode them — you never have to write the bit-twiddling yourself:

```sql
-- Encode the TIDs of the rows you want into the allowlist, then run
-- the ordinary ORDER BY query:
SELECT set_config(
  'turbovec.allowlist',
  (SELECT string_agg(turbovec.tid_to_bigint(ctid)::text, ',')
   FROM items
   WHERE tenant_id = $2 AND price < $3),     -- your selective filter
  false);

SELECT id FROM items ORDER BY emb <=> $1 LIMIT 10;

RESET turbovec.allowlist;                     -- back to unfiltered
```

`turbovec.tid_to_bigint(tid) -> bigint` is the canonical encoder; it
returns exactly the value the AM stores per slot, so the match is
exact. (If you'd rather not use the helper, the raw equivalent is
`(split_part(btrim(ctid::text,'()'),',',1)::bigint << 32) |
split_part(btrim(ctid::text,'()'),',',2)::bigint`.)

(If your filter naturally yields TIDs another way — e.g. a `BitmapAnd`
over B-tree indexes — encode those instead. The point is the AM
intersects a *set of physical rows*, identified by TID.)

> ### Do not harvest `ctid` from a kNN (`ORDER BY <=>`) scan — BUG#6
>
> Harvest `ctid` from an ordinary **filter** scan (as above: `FROM
> items WHERE tenant_id = ...`). That is correct and is what this
> section's recipe does.
>
> A `ctid` projected by an `ORDER BY emb <=> q LIMIT k` **index** scan
> is **not usable** — it comes back as the invalid-item-pointer
> sentinel `(4294967295,0)` for every reorder-queued row, so
> `turbovec.tid_to_bigint(ctid)` yields `-4294967296` and any
> ctid-based self-join, dedup, or `UPDATE ... WHERE ctid = ...` matches
> nothing:
>
> ```sql
> -- BROKEN: ctid harvested from a kNN scan is the sentinel
> WITH k AS (SELECT ctid FROM items ORDER BY emb <=> $1 LIMIT 10)
> SELECT count(*) FROM k JOIN items ON items.ctid = k.ctid;  -- 0
>
> -- SUPPORTED: chain on your own key column
> WITH k AS (SELECT id FROM items ORDER BY emb <=> $1 LIMIT 10)
> SELECT count(*) FROM k JOIN items USING (id);              -- 10
> ```
>
> Row **data** is unaffected — only the projected `ctid` system column
> is. The AM sets `xs_heaptid` correctly, which is why every real
> column (including your `id`) is right.
>
> **This is an upstream PostgreSQL bug, not a turbovec bug**, and the
> index AM cannot work around it. Core's `ExecForceStoreHeapTuple`
> (`src/backend/executor/execTuples.c`) clears `slot->tts_tid` in its
> `TTS_IS_BUFFERTUPLE` branch and never restores it from
> `tuple->t_self`; the projected `ctid` reads `tts_tid`. Any AM that
> sets `xs_recheckorderby = true` — which turbovec must, to re-rank its
> lossy quantized distances exactly — has its tuples routed through
> `nodeIndexscan.c`'s reorder queue and re-stored through that branch.
> **Core GiST reproduces it with no turbovec installed** (thin diagonal
> polygons, where the bbox distance under-estimates the true distance,
> so tuples get queued). A one-line core patch restoring `tts_tid`
> fixes both. The fix was filed on pgsql-hackers (2026-09-08) and has
> since reached released PostgreSQL (confirmed on 16.16); a core that
> carries it projects real ctids and the self-joins below return all
> `k`. On a PostgreSQL that still lacks the fix the sentinel behaviour
> stands, so the rule here remains the safe, version-independent one:
> chain on your own key column, never on a ctid harvested from a kNN
> scan. Tracked by the
> `knn_scan_ctid_projection_roundtrips_or_sentinels` regression test,
> which accepts both regimes and forbids a partial (buggy-AM)
> round-trip.
>
> Verified by building PostgreSQL both ways on one machine and running
> one script (stock 18.4 vs an 18.3 tree with only that hunk applied):
>
> | | unpatched | patched |
> |---|---:|---:|
> | ctid self-join, expect 5 | **1** | **5** |
> | `UPDATE ... WHERE ctid`, expect 5 rows | **1** | **5** |
> | sentinel ctids at `LIMIT 50` | **49/50** | **0/50** |
>
> The `UPDATE` row is the dangerous one: it raises no error, it just
> updates one row instead of five.
>
> **Reported upstream** on pgsql-hackers (2026-09-08), with the one-line
> patch and a core regression test:
> <https://www.postgresql.org/message-id/0498c10f-839b-4f68-9994-c29b454e55a4%40app.fastmail.com>
> Until a fixed PostgreSQL ships, the guidance below stands. The
> `knn_scan_ctid_projection_upstream_limitation` test asserts today's broken
> behaviour, so it will fail loudly when a fixed PG reaches CI — that is the
> signal to relax this warning.
>
> **There is no query-level workaround** — verified against stock 18.4:
> `WITH ... AS MATERIALIZED`, casting to `text` inside a subquery, and
> extra subquery nesting all still yield the sentinel, because it is
> already baked into the slot before any of them run. Forcing a
> sequential scan does return correct ctids, but that abandons the index
> and is O(n). Chain on your own key column instead (or use
> `turbovec.knn()`).
>
> Note 49 of 50, not 50: `IndexNextWithReorder` skips the queue for a
> tuple whose advertised ORDER BY value compares *exactly equal* to the
> recomputed one (`was_exact`). turbovec advertises `-inf`, which never
> compares equal, so **every** turbovec row is queued and every one is
> affected. Advertising a real lower bound would only make this
> intermittent — harder to diagnose, not safer.
>
> **Use instead:** your own key column, or `turbovec.knn(rel, id_col,
> vec_col, query, k)`, which returns `(id, score)` and never involves
> the executor's reorder queue.

The scan parses the CSV **once per scan** into a TID set and ANDs a
by-slot allow mask into the slot mask it hands the kernel:

- **Flat index:** the allow mask alone drives `search_with_mask`, so
  the kernel skips 32-vector blocks with no allowed slot — the same
  block-skip `knn(..., allowed)` gets.
- **IVF index:** the allow mask is ANDed with the **probed-cell** mask
  (and the tombstone mask), so the block-skip is scoped to *probed
  cells ∧ allowed slots*. The skip is the real latency win on a
  selective allowlist; it applies within the cells `turbovec.probes`
  selects. (Out-of-core / cell-scoped IVF gets it too: the allow mask
  is pushed into the compact per-query sub-index.)

Correctness: an allowlisted `ORDER BY` returns **only** rows in the
allowlist, and the **same** allowed top-k as the unfiltered scan
restricted to that row set (the allowlist restricts *which* allowed
neighbours are eligible, it never reorders them). It composes with
tombstones (a vacuum-deleted row is excluded even if allowlisted) and
with `probes >= lists` (exact search over the allowed set). Pointing
it at the TIDs of the SAME rows whose `id`s you'd pass to
`turbovec.knn(..., allowed => ...)` returns the same rows — the
operator path and the function path are equivalent (they just name the
rows in different id spaces: the AM in TID space, `knn()` in your
`id`-column space).

**GUC semantics.** `turbovec.allowlist` is a string GUC (CSV of
bigint TIDs; whitespace tolerated; empty tokens ignored). Empty /
unset (the default `''`) is **unfiltered with zero added cost** — the
slot-mask build is guarded behind a non-empty check, so the common
un-allowlisted query path is byte-identical to before. A non-integer
token (`'1,abc,3'`) **ERRORs the scan** clearly (the `SET` itself
succeeds; the error is raised when the scan parses the value).

**Ergonomics warts (be honest).** Two of them:
1. It's a *session GUC you `SET`/`RESET` around the query*, not a
   `WHERE` clause. You must materialize the row set yourself and inject
   it as text, and remember to `RESET` it (a leftover allowlist
   silently restricts later queries in the same session).
2. The id space is **heap TID, not your `id` column** — you encode
   `ctid`, you don't pass primary keys. That's because the AM only
   ever sees item pointers; mapping an `id`-column value to a TID
   would require the index to know your key column, which it doesn't.
   If you want `id`-column ergonomics, use `turbovec.knn(..., allowed)`
   (§ 3) — it walks the heap by your `id_col` and takes `bigint[]`
   primary keys directly (flat only).

It is **not** arbitrary-`WHERE` pushdown: the AM never interprets scan
keys or evaluates predicates; it honours a *pre-materialized row set*,
exactly like the `knn()` allowlist — now on the operator path and
IVF-aware. The **crossover guidance from § 3 still applies**: the
block-skip only pays off when the allowlist is *selective* (roughly
≤ 7-10% of the corpus). For a non-selective row set, prefer a partial
index or plain ANN + a cheap SQL post-filter.

---

## 4. Iterative scan + `WHERE` -- the index-AM path

**For the normal `ORDER BY emb <=> q LIMIT k` ergonomics with a
moderately selective `WHERE`.** Shipped in v1.8.0. The executor owns
the `WHERE` recheck; the AM's job is to keep feeding candidates until
the post-filter yields `k`.

```sql
SET turbovec.iterative_scan = relaxed_order;   -- opt-in; default is off (see PRODUCTION.md)
SET turbovec.max_scan_tuples = 20000;          -- safety ceiling (default)

SELECT id FROM items
WHERE  category = 'electronics' AND in_stock
ORDER  BY embedding <=> $1
LIMIT  10;
```

How it works: when the executor post-filters a returned batch down to
empty (the `WHERE` killed every candidate), `amgettuple` re-runs the
turbovec search with a **doubled `k`** (and, for an IVF index, widens
`probes`) and feeds the new, deduplicated candidates. Ordering across
refill batches is restored by the always-on `xs_recheckorderby`
reorder queue. The widening is **capped by `turbovec.max_scan_tuples`**
(default 20000, matching pgvector) so a pathological filter can't scan
the whole corpus unbounded.

**When it wins:** you want index-scan ergonomics (operator, planner
integration, `EXPLAIN`) and the filter is moderately selective -- the
AM widens a few times and the post-filter still returns `k`.

**When it loses (the worst case):** a **very** selective filter over a
**huge** corpus. The AM may widen all the way to `max_scan_tuples`
and *still* not find `k` survivors, because the filter is independent
of vector distance -- the nearest-by-vector candidates mostly fail the
`WHERE`. You then get fewer than `k` rows (bounded, not wrong) and
paid for `max_scan_tuples` candidates. For that regime, a partial
index (§ 2, if the value is known) or an allowlist (§ 3, if it's a
selective per-query id set) is strictly better.

**Cost model:** roughly `(k / filter_selectivity)` candidates scanned
to return `k`, capped at `max_scan_tuples`. Cheap when selectivity is
moderate; degrades toward the cap as selectivity drops.

---

## 5. Choosing -- the full decision matrix

Three axes: filter **cardinality** (low/enumerable vs high/dynamic) x
**selectivity** (fraction of corpus that passes) x **corpus size**.

| Cardinality | Selectivity | Corpus | Recommended | Why |
|---|---|---|---|---|
| Low / known (tenant, category) | any | any | **Partial index** (§ 2) | exact, smaller index, zero per-query filter cost |
| High / dynamic (per-query id set) | selective (≤ ~7%) | ≤ ~1M (flat ok) | **`knn(..., allowed)`** (§ 3) | in-kernel block skip makes it *cheaper* than post-filter |
| High / dynamic (per-query id set) | not selective | any | plain ANN + SQL post-filter | allowlist overhead exceeds its benefit above the crossover |
| Arbitrary `WHERE col=x` | moderate | any | **Iterative scan** (§ 4) | operator ergonomics; AM widens to keep returning k |
| Arbitrary `WHERE col=x` | very selective | huge | partial index if value known; else § 4 with a generous `max_scan_tuples` and accept the ceiling | no in-traversal pushdown on the AM path (§ 6) |

Quick reflexes:

- **Known filter value?** Partial index. Always the first choice.
- **Per-query id set that's small?** `knn(..., allowed)`.
- **Want `ORDER BY` and the filter is moderate?** Iterative scan.
- **Per-query id set that's large, or arbitrary WHERE over millions
  with a tiny pass rate?** None of these is magic -- partial index if
  you can, otherwise accept the post-filter / widening cost.

---

## 6. The honest limitation: no in-traversal pushdown on the AM path

> Conditions on one column can be pushed into the scan (§ 2.5).  This section
> describes everything else: conditions on other columns, and expressions.

This is the genuine gap versus Qdrant (filterable HNSW) and
VectorChord (prefilter). On the **index-AM `ORDER BY` path**,
pg_turbovec does **not** intersect an arbitrary `WHERE` predicate with
the index traversal. The flow is:

1. The AM (`amgettuple`) returns candidate TIDs ranked by quantized
   vector distance. It receives the query's scan keys but **does not
   evaluate** the `WHERE` predicate itself.
2. The **executor** rechecks the `WHERE` against the heap tuple.
3. If the batch is post-filtered empty, the AM **widens** (§ 4) -- it
   does not *prune* the cell scan by the filter.

**Why:** the turbovec index stores only the **quantized vector codes +
the TID** (plus the rotation matrix, codebook, and IVF centroids).
**It stores no payload columns.** There is nothing inside the index to
evaluate `category = 'electronics'` against -- the category lives in
the heap. So the index physically cannot prune by an arbitrary
predicate during traversal; it can only rank by distance and let the
executor recheck.

The `knn()` allowlist (§ 3) and the operator-path `turbovec.allowlist`
(§ 3.5) *are* true in-kernel pushdown, but they work because the
caller pre-computes the id set and hands it in as a bit mask -- the
index intersects a *materialized id set*, not a live predicate.
`turbovec.allowlist` now does this on the **operator path** and on
**IVF** (cell-scope ∧ allowlist), so the gap is narrower than it was:
what remains missing is *arbitrary `WHERE` pushed into the cell scan*
without the caller pre-materializing the id set.

**Workarounds (covered above):** partial index (bake the filter into
the index), allowlist `knn()` or `SET turbovec.allowlist` (§ 3 / § 3.5,
pre-materialize a selective id set, flat **or** IVF), or iterative
scan (widen + recheck). Between them they cover most real filtering
needs; the gap is specifically *arbitrary `WHERE` pushed into the IVF
cell scan* from a live predicate.

---

## 7. Future work: true AM pushdown feasibility (C-4 sketch)

Could the `knn()` allowlist be wired into the **IVF index-AM scan
path** -- cell-scope ∧ allowlist -- so the operator path gets in-kernel
filtering too?

**✅ DONE (Phase C follow-up, the "narrow, lower-risk first step"
below).** Shipped as the `turbovec.allowlist` session GUC (§ 3.5): a
pre-materialized id set flows into the IVF (and flat, and out-of-core)
`ORDER BY` scan and is ANDed into the slot mask before
`search_with_mask`, so the operator path gets the same 32-vector-block
short-circuit on both flat and IVF indexes, without any scan-key
rewrite or wire-format change. What it is *not*: arbitrary-`WHERE`
pushdown. The remaining future work is the two routes below (companion
bitmap / payload columns) that would push a **live predicate** — not a
pre-materialized id set — into the scan.

**The remaining routes (still future, not implemented):**

- The AM receives **scan keys** but the executor owns `WHERE`
  evaluation; the AM does not (and per `AGENTS.md` / the Phase-17
  `munmap_chunk` `amrescan` crash, **must not** be casually rewired to)
  evaluate predicates. Rewriting `amgettuple`/`amrescan` to interpret
  scan keys is the XL, risky path -- explicitly out of scope.
- For true predicate pushdown the index would need either (a) a
  **companion bitmap** built from a B-tree on the filter column,
  intersected with the cell scan (a `BitmapAnd`-style cooperation --
  the planner would have to feed the AM a TID bitmap, which the
  current AM ignores), or (b) **payload columns stored in the index**
  so it can evaluate predicates itself (a wire-format change -- new
  persisted state, a `MetaPageData::version` bump, a minor release
  with a REINDEX migration per `AGENTS.md`).
- The **narrow, lower-risk first step** — now **DONE** — was exactly to
  expose an AM-level pre-materialized id-set channel (the
  `turbovec.allowlist` GUC) that flows the id set into the IVF scan's
  `search_with_mask`, reusing the existing flat-path machinery without
  touching scan-key handling. This gives operator-path users the
  allowlist win on IVF without the predicate-evaluation rewrite.

**Verdict:** the narrow id-set channel shipped (§ 3.5). The remaining
bitmap/payload routes are each a multi-month (XL) build with a
wire-format or planner-cooperation cost; neither is in scope yet.

---

## See also

- `docs/MIGRATING_FROM_PGVECTOR.md` -- migrating filtered queries from
  pgvector's post-filter / partial-index patterns.
-  -- positioning vs Qdrant/VectorChord
  filtering.
- `docs/PRODUCTION.md` § Filtering -- operational notes.
- `src/knn.rs` -- the allowlist function source.
- `benches/allowlist_crossover.rs` -- the C-2 crossover bench.
