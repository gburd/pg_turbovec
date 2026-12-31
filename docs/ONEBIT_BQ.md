# 1-bit indexes (`bit_width = 1`)

A 1-bit index keeps one bit per dimension: the sign of each coordinate after
the corpus mean is subtracted.  It finds candidates by Hamming distance, then
PostgreSQL ranks them by the exact distance of the stored vectors.  It is the
smallest index pg_turbovec has, about a quarter of a 4-bit one, and it needs
many more exact distances per query to reach the same recall.

```sql
CREATE INDEX docs_emb ON docs USING turbovec (emb turbovec.vec_cosine_ops)
    WITH (bit_width = 1);
```

It shipped in 2.6.0, and works with `lists = N` since 2.7.0.  It is never the
default: `turbovec.bit_width_default` does not accept 1.  `turbovec.knn()`,
`turbovec.colbert_search()`, and ColBERT indexes need 2, 3, or 4 bits.

## When to use it

Use it when index size is the limit and query latency has slack.  Otherwise
2 bits is the better small index: twice the size, and 2.7 to 6.1 times as fast
at the same recall in the runs below.

- Prefer 768 dimensions or more.  At 256 dimensions it had to rank 6.4 % of
  the table exactly to reach R@10 0.99.
- Load the table first, then create the index.  Every inserted row costs a
  pass over the whole index, and an index created on an empty table has no
  corpus mean to subtract until `REINDEX`.
- Raise `turbovec.search_k` if you read past the first ten rows.  Recall at
  depth 100 falls faster than recall at depth 10.

### Flat or IVF

| your case | use |
|---|---|
| about 1M rows or more, R@10 target up to about 0.95 | `lists` near `sqrt(n)`, and 64 to 128 probes |
| R@10 target of 0.98 or more | flat: at 1M rows IVF measured between 14 % faster and 15 % slower |
| well below 1M rows | flat: IVF saved 10 to 12 % at 250k rows and took ten times as long to build |
| index larger than memory | 2 or more bits with `lists`: a 1-bit index is always loaded whole |

The numbers behind this are under [Measured results](#measured-results).

## How it works

The turbovec library rejects fewer than 2 bits, so this is a separate scheme
and not TurboQuant with one bit: no rotation, no codebook, and no per-vector
scale.  The code is in `src/index/onebit.rs`.

A build normalizes each vector (`turbovec.normalize_on_insert`), computes the
mean of every dimension, subtracts it, and stores the sign bits.  A query is
centered by the same stored mean.  Without the subtraction, data whose
coordinates are all positive gets the same code for every row; GIST measured
R@10 = 0.0 that way in an offline FAISS test.  If all codes are still equal
after centering, the build raises an error.

Hamming distance between such codes follows the angle between the vectors.  The
candidates therefore fit cosine distance, and inner product or L2 on unit
vectors.

### The rerank window

The rerank window is the number of candidates that get an exact distance.
Hamming distance over `dim` bits has only `dim + 1` values, so ties are common
and this window decides the recall.  It is `search_k * oversample`, raised by
`turbovec.hi_dim_rerank = auto` to at least

```text
clamp(ceil(search_k * oversample) * rerank_multiplier, 64, 1024)
```

That is 512 at the default settings.  For a 1-bit index `auto` applies at every
dimension; for other widths, from 256 dimensions up.  Before 2.14.0 the floor
was `clamp(dim, 256, 1024)`.

### On disk

A 1-bit index has `kind = KIND_BQ` in its meta page and stores, in this order:
codes (`dim / 8` bytes per row), row positions (8 bytes per row), the corpus
mean (`dim` floats), and with `lists` the cell centroids and the cell
directory.  VACUUM adds a bitmap of dead slots.

IVF cells of a 1-bit index live in the normalized space, not in the rotated
space that TurboQuant indexes use, because the codes are not rotated either.
A scan that rotated the query would probe the wrong cells and lose recall
without an error.

`turbovec_check` reports `kind = 'bq'`.  It checks that the mean is present,
and that the cells of an IVF index cover every slot once.

### Writes and VACUUM

- An insert reads the whole index and writes back the pages that changed, under
  an exclusive lock, once per row and not once per transaction.
- The mean stays as the build computed it, because changing it would invalidate
  every stored code.  `REINDEX` after the data has shifted.
- An insert into an index with `lists` drops the cells.  The index is then
  scanned flat until `REINDEX`; `turbovec.index_is_degraded()` and a warning
  report it.  Indexes with 2 or more bits keep their cells
  (`turbovec.ivf_max_delta_pct`).
- VACUUM marks dead slots and leaves them in place.  `REINDEX` removes them.

### Memory

Each backend keeps the whole index in memory, also with `lists`.
`turbovec.out_of_core` has no effect on it.

A flat build holds two copies of the vectors as floats, at least `8 * n * dim`
bytes, whatever `maintenance_work_mem` says: 8 GB for 1M rows of 1024
dimensions.  On 1M × 768-d generated rows (2.7.3, Xeon E5-2697 v2) the peak was
8.98 GiB, against 5.95 GiB for 2-bit and 6.18 GiB for 4-bit.  A build with
`lists` reads the vectors from a temporary file in blocks.

### The Hamming kernel

`onebit::hamming` counts bits eight bytes at a time, with a byte loop for the
rest.  It has no `unsafe` code and no CPU detection, so every machine runs the
same path.  A 1-bit scan uses one thread, whatever `turbovec.scan_parallelism`
says.

An AVX2 version was written and declined.  It was slower below 512 dimensions,
at most 1.8× faster above, and CI cannot test the path of a CPU without AVX2.
Times for the ten best of 200k random codes, median of 9, on an Intel Core
Ultra 7 258V:

| dim | one byte at a time | eight bytes (shipped) | AVX2 |
|---:|---:|---:|---:|
| 128 | 2.75 ms | 1.27 ms | 1.82 ms |
| 256 | 5.08 ms | 1.17 ms | 1.24 ms |
| 512 | 9.93 ms | 2.42 ms | 1.69 ms |
| 768 | 14.99 ms | 3.30 ms | 1.88 ms |
| 1024 | 22.35 ms | 4.52 ms | 2.50 ms |
| 1536 | 31.47 ms | 6.79 ms | 3.78 ms |

Against the byte loop it replaced, the shipped kernel took 1.28 ms instead of
6.13 ms on 100k × 768-d, and 13.66 ms instead of 59.04 ms on 1M × 768-d.
These are kernel times.  A query also pays for the exact distances.

## Measured results

All runs use cosine distance, exact ground truth from a sequential scan with
the same operator, queries that are not in the table, and warm single-client
p50 from `EXPLAIN (ANALYZE)`.  "Window" is the rerank window.

| run | data | host | version |
|---|---|---|---|
| A | 250k × 1024-d Cohere Wikipedia | i9-12900H, AVX2, pinned to CPUs 2 to 5 | 2.7.2, PG 17.9 |
| B | 1M × 1024-d Cohere Wikipedia 2023-11, multilingual v3 | r7i.8xlarge, 32 vCPU, AVX-512 | 2.7.6 (4-bit: 2.8.1), PG 17.11 |
| C | the same dataset as B | c7i.8xlarge, 32 vCPU | 2.10.2 and 2.10.3, PG 16 |

Runs A and B used 100 queries.  In run C the flat rows and those up to 128
probes used 40, the rest 100.

### Size

Run A, flat indexes:

| `bit_width` | index | bytes per row | against 4-bit | build |
|---:|---:|---:|---:|---:|
| 1 | 33.9 MiB | 142.3 | 3.98× smaller | 7.4 s |
| 2 | 66.9 MiB | 280.5 | 2.02× smaller | 6.8 s |
| 4 | 134.9 MiB | 565.7 | 1.00× | 7.8 s |

1-bit is 1.97× smaller than 2-bit.  (Release notes say 2.02×, which is 2-bit
against 4-bit.)  At 1M rows (run B) it took 140.5 bytes per
row and 2-bit 278.9.

### Recall and latency by window

Run A, repeated on 2026-09-10 after an unrelated process that kept the host
busy was gone:

| window | 1-bit R@10 | R@100 | p50 | 2-bit R@10 | R@100 | p50 | 4-bit R@10 | p50 |
|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 32 | 0.744 | 0.244 | 4.7 ms | 0.993 | 0.319 | 5.1 ms | 1.000 | 8.0 ms |
| 100 | 0.899 | 0.531 | 8.9 ms | 1.000 | 0.834 | 9.4 ms | 1.000 | 12.4 ms |
| 256 | 0.967 | 0.762 | 14.0 ms | 1.000 | 0.995 | 14.6 ms | 1.000 | 18.3 ms |
| 400 | 0.981 | 0.845 | 18.3 ms | 1.000 | 0.999 | 19.7 ms | 1.000 | 23.1 ms |
| 800 | 0.994 | 0.929 | 30.9 ms | 1.000 | 1.000 | 34.8 ms | 1.000 | 38.3 ms |
| 1024 | 0.994 | 0.948 | 38.0 ms | 1.000 | 1.000 | 43.9 ms | 1.000 | 47.7 ms |
| 2000 | 1.000 | 0.981 | 68.5 ms | 1.000 | 1.000 | 88.2 ms | 1.000 | 92.7 ms |

The harness flagged the 4-bit rows from window 256 up for host load, and no
others.

The cheapest setting that reaches each target, with the p50 of the first run,
which other documents quote, and of the repeat:

| target | 1-bit | 2-bit | 4-bit |
|---|---|---|---|
| R@10 ≥ 0.90 and ≥ 0.95 | window 256: 16.2 ms, 14.0 ms | window 32: 6.0 ms, 5.1 ms | window 32: 9.2 ms, 8.0 ms |
| R@10 ≥ 0.99 | window 800: 36.7 ms, 30.9 ms | window 32: 6.0 ms, 5.1 ms | window 32: 9.2 ms, 8.0 ms |

So at matched recall 1-bit took 2.7 to 6.1 times as long as 2-bit, and needed
a 25× wider window for R@10 ≥ 0.99.  The first run gave 2.70× and 6.13×, the
repeat 2.75× and 6.09×.  Recall was identical in both; the repeat was 11 to
17 % faster throughout.

### Dimension

The same host, data, and queries as run A, with the vectors cut to their first
256 or 512 coordinates.  1-bit R@10:

| window | 256-d | 512-d | 1024-d |
|---:|---:|---:|---:|
| 32 | 0.394 | 0.581 | 0.744 |
| 100 | 0.577 | 0.771 | 0.899 |
| 256 | 0.729 | 0.888 | 0.967 |
| 400 | 0.782 | 0.925 | 0.981 |
| 800 | 0.866 | 0.966 | 0.994 |
| 1024 | 0.890 | 0.977 | 0.994 |
| 2000 | 0.933 | 0.990 | 1.000 |

| dim | window for R@10 ≥ 0.95: 1-bit | 2-bit | ratio | 1-bit bytes per row | 2-bit is larger by | 4-bit is larger by |
|---:|---:|---:|---:|---:|---:|---:|
| 256 | 4000 | 100 | 40× | 41.65 | 1.902× | 3.513× |
| 512 | 800 | 32 | 25× | 75.20 | 1.946× | 3.730× |
| 1024 | 256 | 32 | 8× | 142.31 | 1.971× | 3.975× |

At 256 dimensions, R@10 ≥ 0.99 took a window of 16 000, 6.4 % of the table.
Release notes up to 2.18.0 give the ratio at 256 dimensions as 125×; that
divided by a 2-bit window of 32, which reached only 0.922.

A model trained for 256 dimensions packs its information into them, while a cut
vector loses most of it.  The penalty at low dimension is therefore probably
smaller for such a model than shown here.

### IVF at 1M rows

1-bit, `lists = 1024`.  Run B:

| target | flat | IVF | IVF against flat |
|---|---|---|---|
| R@10 ≥ 0.90 | 25.6 ms (window 100) | 13.7 ms (64 probes, window 100) | 47 % less |
| R@10 ≥ 0.95 | 33.2 ms (window 256) | 20.7 ms (128 probes, window 256) | 38 % less |
| R@10 ≥ 0.98 | 39.3 ms (window 400) | 44.2 ms (128 probes, window 800) | 12 % more |
| R@10 ≥ 0.99 | 56.8 ms (window 800) | not reached with 128 probes | |

Run C went on to 512 probes, for which it used a second instance of the same
type:

| target | flat | IVF |
|---|---|---|
| R@10 ≥ 0.90 | 26.8 ms (window 256) | 12.0 ms (128 probes, window 256) |
| R@10 ≥ 0.95 | 26.8 ms (window 256) | 20.8 ms (128 probes, window 800) |
| R@10 ≥ 0.98 | 29.8 ms (window 400) | 25.6 ms (256 probes, window 1024) |
| R@10 = 1.000 | 40.2 ms (window 1024) | 46.3 ms (512 probes, window 2000) |

Each number of probes has a highest recall that a wider window cannot raise,
because the missing neighbours are in cells the scan did not read.  In run B
that was 0.846, 0.904, 0.944, 0.971, and 0.986 for 8, 16, 32, 64, and 128
probes.  In run C it was lower for the same settings, for example 0.9625 at 128
probes and window 800.  More probes raise it, up to a full scan when `probes`
reaches `lists`.

IVF added 3.1 % to the index (144.8 bytes per row) and took 94.2 s to build
instead of 17.6 s.

`lists = 4096` was worse than 1024 in every respect: 157.4 bytes per row, a
1066.7 s build (11×), and 21.5 ms and 27.9 ms at R@10 ≥ 0.90 and ≥ 0.95, both
with 256 probes.  Smaller cells need more probes for the same recall.  Do not
go above `sqrt(n)`.

### IVF at 250k rows

Run A's data and host, `lists = 512`, while the host was still busy:

| target | flat | IVF |
|---|---|---|
| R@10 ≥ 0.90 | 16.2 ms (window 256) | 14.2 ms (32 probes, window 256) |
| R@10 ≥ 0.95 | 16.2 ms (window 256) | 14.5 ms (64 probes, window 256) |
| R@10 ≥ 0.98 | 21.3 ms (window 400) | 34.4 ms (128 probes, window 800) |

The highest recall was 0.846, 0.906, 0.955, 0.981, and 0.989 for 8, 16, 32, 64,
and 128 probes.  IVF added 6.0 % to the index, about 8.5 bytes per row, and
took 76.3 s to build instead of 7.3 s.

### IVF at 2 and 4 bits

`lists = N` works with every `bit_width`.  Up to 1M rows it does not pay from 2
bits up: these codes rank well enough for a window of 32, so a full scan is
already cheap.  Run B, 1M rows, `lists = 1024`:

| `bit_width` | flat | fastest IVF at R@10 ≥ 0.90 | at R@10 ≥ 0.95 |
|---:|---|---|---|
| 2 | 4.8 ms, R@10 0.993 | 15.9 ms (32 probes) | 16.2 ms (128 probes) |
| 4 | 6.08 ms, R@10 1.000 | 16.04 ms (64 probes, 0.936) | 16.13 ms (128 probes, 0.959) |

With 128 probes the 4-bit index stayed at 0.959 for every window from 32 to
2000.  In run C it reached 0.990 with 256 probes in 174 ms, and 1.000 with 512
in 364 ms, against 5.2 ms for flat.  Its scripts set neither
`turbovec.cache_size_mb` nor `turbovec.out_of_core`; at their defaults, a query
on an index of this size reads its cells through the buffer manager each time.

| 4-bit, run B | bytes per row | build | peak build memory |
|---|---:|---:|---:|
| flat | 559.95 | 14.89 s | 2.641 GiB |
| `lists = 1024` | 564.17 | 101.22 s (6.8×) | 2.154 GiB |

At 10M rows (`lists = 3162`, 2.13.0, i7i.metal-24xl), a 4-bit flat index took
41.9 ms at R@10 1.000, and IVF 28.2 ms at 0.890 and 63.2 ms at 0.950.  On
Graviton4 flat was faster at every target
([findings](../benches/results/vs_pgvectorsearch_20261014/FINDINGS.md)).

## What the results do not show

- How much slower 1-bit is than 2 or 4 bits today.  Before 2.13.0 a 2-bit or
  4-bit scan used every core it could and a 1-bit scan used one: in run B, about
  10 of the 32 CPUs against 1.  Since 2.14.0 every scan uses one thread by
  default, which narrows the gap, and 2.11.0 made 2-bit and 4-bit scans faster
  on some CPUs, which widens it.  Nobody has measured the result.
- Recall at today's default window of 512, except at 512 dimensions, where it was
  0.947 at depth 10 and 0.737 at depth 100.  The other runs set the window by
  hand or used the old default, `dim`.
- The effect of table size.  The 250k and 1M datasets come from different
  models, so a difference between runs A and B can come from either.  Nothing
  covers a 1-bit index of more than 1M rows.
- The current cell training.  These IVF indexes were trained with Lloyd
  k-means; since 2.16.0 the default is e-means.
- Other data.  All of it is Cohere text embeddings.  No dataset with only
  positive coordinates went through the extension at scale.
- Throughput with many clients, a cold cache, or the speed of inserts and
  VACUUM.
- A comparison with pgvector's `binary_quantize()`.

Runs B and C loaded the same dataset, but their recall at equal probes differs,
and so do the distances: the 100th neighbour was 154 to 203 % farther than the
first in the first sweep of run B, and 18.6 to 69.1 % in the 4-bit sweep.  The
cause is unknown.  Compare flat with IVF inside one run only.

## Repeating the measurements

`benches/scripts/bq/` has the harness, and
[its section in the scripts README](../benches/scripts/README.md#bq-1-bit-index-benchmark)
the rules for a valid run.  The raw results are in `benches/results/`:

- run A: `bq_frontier_20260908/`, `bq_retime_20260910/` (the repeat),
  `bq_dimsweep_20260909/`, and `bq_ivf_20260909/`
- run B: `bq_1m_20260910/` and `bq_1m_bw4ivf_20260911/`
- run C: `rebench_20260925/` and `finish_20260926/`

`bq_scale_20260909/` holds a run on generated data whose recall is not usable.
Its `DISCARDED.md` says why.
