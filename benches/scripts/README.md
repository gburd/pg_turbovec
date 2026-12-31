# Benchmark scripts

Scripts that produce the data committed under `benches/results/`.
They are not run by `cargo bench`; they're driven by hand or by CI.

## `prepare_glove_fixture.py`

Converts an [ann-benchmarks](http://ann-benchmarks.com/) GloVe HDF5
file into the binary fixture format documented in
`docs/RECALL.md` § 6.1.

```bash
mkdir -p ../../fixtures && cd ../../fixtures
curl -L -O http://ann-benchmarks.com/glove-100-angular.hdf5
nix-shell -p python3Packages.numpy python3Packages.h5py --run \
    "python3 ../benches/scripts/prepare_glove_fixture.py \
        glove-100-angular.hdf5 ./glove-100 100000 1000"
```

Produces under `fixtures/glove-100/`:

- `corpus.bin` — 100 000 × 100-dim FP32 unit-norm GloVe vectors.
- `queries.bin` — 1 000 × 100-dim FP32 query vectors.
- `ground_truth.bin` — top-100 exact cosine neighbours for each
  query, **recomputed** against the subset (the published
  `neighbors` index into the full 1.18 M-row training set and are
  not directly applicable).
- `fixture.json` — metadata.

Pick a different size by passing `corpus_n` and `queries_n` as
positional args 3 and 4.

## `run_recall_vs_pgvector.py`

Drives a Postgres cluster that has both `pg_turbovec` and pgvector
loaded. Builds three indexes on the same corpus table — pgvector
HNSW, pg_turbovec at `bit_width = 4`, pg_turbovec at
`bit_width = 2` — runs identical query workloads against each, and
records R@1 / R@10 / R@100 plus p50/p95/p99 latency at LIMIT=10
versus the exact ground truth.

```bash
nix-shell -p python3Packages.numpy python3Packages.psycopg2 --run "
    python3 benches/scripts/run_recall_vs_pgvector.py \
        fixtures/glove-100 \
        benches/results/recall_vs_pgvector_$(date -u +%Y_%m_%d).json \
        --pg-bin /home/gburd/.pgrx/install-pg16/bin \
        --pg-data /home/gburd/.pgrx/data-16 \
        --port 28816 --socket-dir /home/gburd/.pgrx \
        --ef-search 40,80,200
"
```

Notes:

- The driver always restarts the cluster with `TMPDIR=/tmp` so
  `pg_turbovec`'s persist layer (which writes serialised
  `IdMapIndex` files via `std::env::temp_dir()` before encoding
  them into the side-table BYTEA) doesn't inherit a now-defunct
  `nix-shell` TMPDIR.
- pgvector and pg_turbovec both register a type called `vector`
  in different schemas. The driver disambiguates with explicit
  `OPERATOR(public.<=>)` / `OPERATOR(turbovec.<=>)` casts.
- pg_turbovec requires `dim % 8 == 0`; the driver zero-pads the
  `turbovec.vector` column to the next multiple of 8 (104 for
  GloVe-100). Zero-padding is identity-preserving for cosine on
  unit-norm input, so recall is unaffected. pgvector sees the
  un-padded data.

## `bq/`: 1-bit index benchmark

`bq/bq_frontier.py` builds one index per `bit_width` over one table and
reports recall against exact ground truth, index size, build time, and latency.
`bq/run_bq_frontier.sh` runs it in phases: `preflight`, `queryset`, `sweep`.
Its header lists the settings.  `bq/smoke_stub.sql` only tests that the driver
runs.  Results are in [`docs/ONEBIT_BQ.md`](../../docs/ONEBIT_BQ.md).

Rules for a valid run:

- Take latency only from a host with AVX2 or better.  Without it turbovec uses
  scalar code that is about 1000× slower, and the driver records no latency.
  Recall and size are valid anywhere.
- Compare at matched recall: the cheapest setting of each index that reaches
  the target.  At equal settings a comparison favors whichever index gets the
  wider rerank window.
- Record the rerank window of every row.  The driver's
  `rerank_window_predicted` is right for explicit `search_k` values with
  `hi_dim_rerank = off`.  For `auto` it still computes the default from before
  2.14.0.
- Query with vectors that are not in the table, 200 or more.  A query that is in
  the table always finds itself.
- Store the vectors in a `turbovec.vector` column.  A cast in `BQ_VEC_EXPR` runs
  for every row of every query; removing it took one query from 53 s to 2.7 s.
- Drop rows with `contended_flag`.  If you compare only unflagged rows, check
  that the baseline still has some.
- An index that never reaches a target has only failed to do so with the
  settings you tried.  Raise `probes` as far as `lists` before you call it a
  limit.
- Give each concurrent run its own database, or at least its own `BQ_RUN_ID`.

Generated data needs a check first: if the 100th neighbour is hardly farther
than the first, recall measures how ties break.

```sql
WITH q AS (SELECT qid, qvec FROM bq_query_set ORDER BY qid LIMIT 5)
SELECT q.qid,
       round((100 * (max(d) - min(d)) / greatest(min(d), 1e-9))::numeric, 1)
         AS spread_pct
FROM q, LATERAL (SELECT x.emb OPERATOR(turbovec.<=>) q.qvec AS d
                 FROM docs x ORDER BY 1 LIMIT 100) k
GROUP BY q.qid ORDER BY q.qid;
```

Real Cohere data gave 37 to 268 % at 250k rows.  A generated table with 6.6 to
10.4 % was useless, although its clusters were well separated
([why](../results/bq_scale_20260909/DISCARDED.md)).

No-database self-checks:

```bash
python3 benches/scripts/bq/bq_frontier.py --self-check     # pure logic
python3 benches/scripts/bq/bq_frontier.py --print-schema   # output shape
python3 benches/scripts/bq/bq_frontier.py --dry-run-sql \
    --dsn x --out /tmp/x.json --dim 1536 --query-provenance held_out
```

## Installing pgvector into the pgrx cluster

The pgrx-managed cluster doesn't ship pgvector by default. On
Nix, the easiest path is:

```bash
PGV=$(nix-build '<nixpkgs>' -A postgresql16Packages.pgvector --no-out-link)
PGRX=/home/gburd/.pgrx/install-pg16
cp -f $PGV/lib/vector.so       $PGRX/lib/
cp -f $PGV/share/postgresql/extension/vector*  $PGRX/share/postgresql/extension/
```

PG 16's ABI is stable across point releases, so a pgvector built
against 16.14 loads cleanly into a 16.9 cluster.
