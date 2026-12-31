# Migrating from pgvector to pg_turbovec

A pragmatic, copy-paste-friendly guide to running the two
extensions side-by-side and migrating columns and queries.

There are two ways, and the first is enough for most users:

- **Keep your pgvector columns** and build turbovec indexes on them (§ 2).
- **Convert the column** to `turbovec.vector` (§ 3).  This is needed only for
  this extension's own functions, such as `turbovec.knn()`.

The two types have the same *text* representation (`'[1, 2, 3]'`) but different
*binary* layouts, so convert between them through `real[]` or `text`.  There is
no direct cast.

## 1. Coexistence

Both extensions can be installed in the same database without
collisions: `pgvector`'s `vector` lives in the `public` schema by
default; `pg_turbovec`'s `vector` lives in `turbovec`. Distance
operator symbols (`<->`, `<#>`, `<=>`, `<+>`) are reused but
dispatched by argument type, so:

```sql
SELECT '[1,2,3]'::vector            <-> '[1,2,3]'::vector;            -- pgvector
SELECT '[1,2,3]'::turbovec.vector <-> '[1,2,3]'::turbovec.vector;  -- pg_turbovec
```

both compile and resolve to their respective implementations.

## 2. Index a pgvector column

Since v2.20.0 a turbovec index can be built on a column of pgvector's own
`vector` type:

```sql
CREATE EXTENSION vector;             -- if it is not there yet
SELECT turbovec.enable_pgvector();   -- once per database, as superuser

CREATE INDEX CONCURRENTLY docs_emb_tv_idx ON docs
    USING turbovec (embedding vector_cosine_ops) WITH (bit_width = 4);

SELECT id FROM docs ORDER BY embedding <=> $1 LIMIT 10;   -- unchanged
```

`enable_pgvector()` creates four operator classes in pgvector's schema, with
pgvector's names: `vector_cosine_ops` (`<=>`), `vector_ip_ops` (`<#>`),
`vector_l2_ops` (`<->`), and `vector_l1_ops` (`<+>`, pgvector 0.7.0 or later).
None is the default, so name one in `CREATE INDEX`.  Everything else works as
on a `turbovec.vector` column: `lists`, `bit_width`, a filter column, inserts,
and VACUUM.  The number of dimensions must be a multiple of 8.

**With a pgvector index on the same column**, the planner takes the one with the
lower estimated cost.  On 1M x 768-d vectors it chose HNSW over a flat turbovec
index, but an IVF turbovec index (`lists = 1000`) over HNSW, and HNSW was the
faster one in our measurements.  Check with `EXPLAIN`.  To compare them, hide one
for a single transaction:

```sql
BEGIN;
DROP INDEX docs_emb_hnsw_idx;   -- locks the table until the ROLLBACK
EXPLAIN ANALYZE SELECT id FROM docs ORDER BY embedding <=> $1 LIMIT 10;
ROLLBACK;
```

**Do not use `vector_ip_ops` if the lengths of your vectors vary.**  The index
compares angles only; pgvector's indexes do not have this limit.  Recall@10 on 200k real
768-d vectors rescaled to random lengths, default settings:

| lengths (1st to 99th percentile) | `vector_ip_ops` | `vector_l2_ops` | HNSW, `vector_ip_ops` |
|---|---|---|---|
| all equal | 1.000 | 1.000 | 0.928 |
| 0.89 to 1.12 | 0.984 | 1.000 | 0.957 |
| 0.79 to 1.26 | 0.785 | 1.000 | 0.964 |
| 0.63 to 1.59 | 0.383 | 1.000 | 0.988 |

L2 held up here, but fell to 0.58 on random 64-d vectors of very different
lengths, so measure it on yours.  `vector_cosine_ops` is not affected.  To see the
lengths: `SELECT min(vector_norm(embedding)), max(vector_norm(embedding)) FROM docs;`

**pgvector's `halfvec`** has no operator class of its own.  Index the cast, and
write the same cast in the query:

```sql
CREATE INDEX ON docs USING turbovec ((embedding_half::vector(1536)) vector_cosine_ops);
SELECT id FROM docs ORDER BY embedding_half::vector(1536) <=> $1 LIMIT 10;
```

**An index made for an earlier version** on `(embedding::real[]::turbovec.vector)`
keeps working.  The direct index is several times faster, because it doesn't
convert each candidate row.  On 1M x 768-d vectors (flat, 4-bit, everything in
memory, one client):

| | index build | median query, `search_k = 32` | `search_k = 100` | recall@10 |
|---|---|---|---|---|
| pgvector column, direct | 6 s | 9.4 ms | 11.6 ms | 1.000 |
| `turbovec.vector` column | 8 s | 23.7 ms | 39.8 ms | 1.000 |
| pgvector column, expression | 32 s | 35.9 ms | 64.4 ms | 1.000 |

Scripts and raw output: `benches/results/pgvector_column_20261231/`.

**Dump and restore.**  The operator classes do not belong to either extension, so
`pg_dump` includes them and the restore needs no extra step.  It must run as
superuser.  After `ALTER EXTENSION vector SET SCHEMA` they stay in the old schema
and keep working.  `DROP EXTENSION vector` refuses while they exist; `CASCADE` drops
them with their indexes, and `enable_pgvector()` creates them again.  An older
pg_turbovec library cannot read these indexes and raises an error, so drop them
before going back to a version before 2.20.0.

## 3. Convert a single column

Most pgvector tables look like:

```sql
CREATE TABLE docs (
    id        bigint PRIMARY KEY,
    body      text,
    embedding vector(1536)
);
```

Add a parallel `vector` column:

```sql
ALTER TABLE docs ADD COLUMN embedding_tv turbovec.vector;

-- One-shot conversion. real[] is the intermediate format.
UPDATE docs SET embedding_tv = embedding::real[]::turbovec.vector;

-- Or, in batches if the table is large:
DO $$
DECLARE
    batch_size int := 10000;
    last_id    bigint := 0;
    n          int;
BEGIN
    LOOP
        UPDATE docs
        SET    embedding_tv = embedding::real[]::turbovec.vector
        WHERE  id > last_id
          AND  embedding IS NOT NULL
          AND  embedding_tv IS NULL
        ORDER  BY id
        LIMIT  batch_size;
        GET DIAGNOSTICS n = ROW_COUNT;
        EXIT WHEN n = 0;
        SELECT max(id) INTO last_id FROM docs WHERE embedding_tv IS NOT NULL;
        COMMIT;
    END LOOP;
END$$;
```

## 4. Build a turbovec index

```sql
CREATE INDEX CONCURRENTLY docs_emb_tv_idx
    ON docs USING turbovec (embedding_tv vec_cosine_ops)
    WITH (bit_width = 4);
```

Drop the old pgvector index when you're satisfied with the new
one:

```sql
DROP INDEX docs_emb_idx;
```

## 5. Migrate queries

| pgvector                                              | pg_turbovec                                              |
|-------------------------------------------------------|----------------------------------------------------------|
| `SELECT id FROM docs ORDER BY embedding <=> $1 LIMIT 10` | `SELECT id FROM docs ORDER BY embedding_tv <=> $1::vector LIMIT 10` |
| `SELECT id FROM docs ORDER BY embedding <#> $1 LIMIT 10` | `SELECT id FROM docs ORDER BY embedding_tv <#> $1::vector LIMIT 10` |
| `SELECT id FROM docs ORDER BY embedding <-> $1 LIMIT 10` *(L2)* | indexed — build `WITH (turbovec vec_l2_ops)`, or `ORDER BY l2_distance(embedding_tv, $1)` for an exact scan |
| `embedding <+> $1` *(L1)*                             | indexed — `vec_l1_ops`, or `l1_distance(embedding_tv, $1)` exact |

For ANN-only workloads you can also bypass the index entirely
and use `turbovec.knn()`, which is a convenient API for large
corpora when you want a caller-supplied allowlist without a partial index:

```sql
SELECT k.id, d.body
FROM   turbovec.knn(
         'docs'::regclass,
         'id', 'embedding_tv',
         $1::vector,
         10,
         4                      -- bit_width
       ) k
JOIN   docs d USING (id)
ORDER  BY k.score DESC;
```

### Filtered ANN

`pgvector` does post-filter: it asks the index for `k * 10` rows
and discards those that don't match the WHERE. `pg_turbovec` gives
you **three patterns** ([full guide: `docs/FILTERING.md`](FILTERING.md)):
a **partial index** (`CREATE INDEX ... WHERE tenant_id = X`) for
known filter values, the **in-kernel allowlist** `turbovec.knn(...,
allowed)` for selective per-query id sets, and **iterative scan**
(`turbovec.iterative_scan = relaxed_order`, opt-in; default `off`)
for the normal `ORDER BY ... LIMIT` ergonomics. The allowlist is the
one shown here — it
pushes the id set into the SIMD kernel:

```sql
SELECT k.id
FROM   turbovec.knn(
         'docs'::regclass,
         'id', 'embedding_tv',
         $1::vector, 10, 4,
         ARRAY(SELECT id FROM docs WHERE tenant_id = $2)::bigint[]
       ) k
ORDER BY k.score DESC;
```

The kernel short-circuits 32-vector blocks containing zero
allowed slots before any LUT work, so a **selective** allowlist
gets *cheaper*, not more expensive (measured crossover at ~7–10%
selectivity — see [`docs/FILTERING.md`](FILTERING.md) § 3). The
allowlist path is flat-only (no IVF) and is the `turbovec.knn`
function, not the `ORDER BY` operator; for known filter values a
partial index is usually the better default.

## 6. Aggregates

```sql
-- Centroid (centre of mass).
SELECT avg(embedding_tv) FROM docs WHERE topic = 'cats';

-- Sum (e.g. for batch-mean update in IVF).
SELECT sum(embedding_tv) FROM docs;
```

`pg_turbovec`'s aggregates use `f64` accumulators internally —
they preserve precision better than pgvector's `f32` accumulators
on corpora ≥ 1 M rows.

## 7. Coexistence checklist

| Item                     | pgvector | pg_turbovec | Notes                                  |
|--------------------------|---------:|------------:|----------------------------------------|
| Type name                | `vector` | `vector`   | namespaced under `turbovec`            |
| Default storage          | `external` | `extended` | both TOAST out of line above ~2 KB; see [column storage](PRODUCTION.md#column-storage-for-vector-columns) (columns created before pgvector 0.6.0 keep `extended`) |
| Storage per 1536-dim row | 6 144 B  | ≈ 388 B (4-bit) | `pg_turbovec` is ~16× smaller    |
| Distance ops             | `<-> <#> <=> <+>` | `<-> <#> <=> <+>` | dispatch by operand type        |
| Index AMs                | `ivfflat`, `hnsw` | `turbovec` | one AM, five opclasses (`vec_ip_ops`, `vec_cosine_ops`, `vec_l2_ops`, `vec_l1_ops`, `vec_colbert_ops`) |
| Filtered ANN             | post-filter | partial idx / allowlist `knn()` / iterative scan | three patterns — see [`docs/FILTERING.md`](FILTERING.md) |
| Halfvec / sparsevec      | yes      | no          | not on roadmap                         |
| `subvector`              | yes      | yes         | identical SQL signature                |
| JSONB casts              | no       | yes         | `vec_to_jsonb`, `jsonb_to_vec` |

## 8. When **not** to migrate

- You depend on pgvector's `halfvec` (16-bit float) or `sparsevec`
  types — pg_turbovec doesn't expose those.
- Your queries are dominated by `<->` (L2). pg_turbovec's index
  doesn't accelerate L2; you'd lose pgvector's HNSW speed-up.
- Recall floor matters more than memory. pgvector + HNSW with
  high `ef_search` reliably hits R@10 ≈ 1.0 on real
  embeddings; pg_turbovec at 4-bit is ~0.88 in our synthetic
  tests (real embeddings recall better — see `docs/RECALL.md`).

For everyone else, the storage savings and in-kernel filtered
search make the swap worthwhile.

## 9. Hybrid & multivector search

pg_turbovec ships the breadth pieces VectorChord/Qdrant lead on, at
the SQL layer (see [`HYBRID_SEARCH.md`](HYBRID_SEARCH.md)):

- **Dense + sparse hybrid** — fuse a dense ANN ranking with a
  full-text / `sparsevec` ranking via `turbovec.rrf_score` (reciprocal
  rank fusion). Replaces an app-side RRF loop with a single CTE.
- **Multivector / late interaction** — `turbovec.max_sim` /
  `max_sim_cosine` re-rank ColBERT token arrays over an ANN candidate
  set. (Re-rank primitive, not an index-native multivector scan.)
- **Named vectors** — multiple `turbovec.vector` columns, one index
  each, RRF-fused at query time.

pgvector has none of these built in (you'd hand-roll RRF and MaxSim in
SQL/app code), so this is a net gain on migration, not a gap.

## 10. Expression indexes on our `halfvec` and `sparsevec`

Our own `halfvec` and `sparsevec` columns are indexed through a cast to
`turbovec.vector`, written the same way in the query (for pgvector's `halfvec`,
see § 2):

```sql
-- halfvec column, cosine-distance ANN:
SET search_path = turbovec, public;
CREATE INDEX docs_emb_idx ON docs
    USING turbovec ((embedding::vector) vec_cosine_ops);

SELECT id FROM docs
ORDER BY embedding::vector <=> $1::vector LIMIT 10;
```

Postgres's expression-index machinery rebuilds the index against
the cast result during `CREATE INDEX` and again on each `INSERT`
(via `aminsert`); query-side, the same cast in the `ORDER BY`
matches the index. There is no halfvec/sparsevec-specific opclass
needed.

Cost trade-offs:

- **`halfvec`**: cast widens FP16 → FP32, free in CPU terms.
- **`sparsevec`**: cast materialises the dense form, so memory
  scales with `dim` rather than `nnz`. Skip if your sparsevecs
  are e.g. 30 000-dim with a handful of non-zeros.

## 11. Indexed L2 / L1 distance queries

The TurboQuant kernel ranks by inner product; we expose
`vec_l2_ops` and `vec_l1_ops` opclasses that drive the same kernel
and rely on the executor's `xs_recheckorderby` path to recompute
the exact distance against each heap tuple:

```sql
CREATE INDEX docs_emb_l2_idx ON docs
    USING turbovec (embedding vec_l2_ops);

SELECT id FROM docs ORDER BY embedding <-> $1 LIMIT 10;
```

The index stores each vector scaled to length 1, so it finds candidates by angle
alone.  The executor then computes the exact distance of each candidate, so the
order of the returned rows is exact, but a row that is not a candidate is missed.

- **All vectors of about the same length** (most embedding models): L2, inner
  product, and cosine find the same rows.
- **Lengths that vary**: L2 may lose recall, and inner product loses it quickly,
  because a long vector at a wider angle can have the larger product.  See the
  table in § 2.
- **L1**: the candidates are approximate in any case.
