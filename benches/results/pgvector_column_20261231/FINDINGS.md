# Indexing a pgvector column directly (2.20.0)

2026-12-31, one EC2 r6id.4xlarge (Xeon 8375C, 16 vCPU, 123 GiB), PostgreSQL
18.7, pgvector 1.0.0, wiki_dpr 1M x 768-d, flat 4-bit index, `LIMIT 10`, 200
queries, one client, everything in RAM, vectors stored inline (`STORAGE PLAIN`).

**Verdict: NOISY, conclusion limited.**  A virtual machine without control of the
clock, one run order, client on the same host.  The two rounds agree within
5 %, and the differences reported are 2.5 times or more.  This measures the cost
of one query, not the pooled workload that `benches/METHODOLOGY.md` asks for.

| cosine, recall@10 = 1.000 | build | p50, `search_k` 32 | p50, `search_k` 100 |
|---|---|---|---|
| pgvector column, direct | 6 s | 9.5 / 9.2 ms | 11.6 / 11.5 ms |
| `turbovec.vector` column | 8 s | 23.7 / 23.7 ms | 39.8 / 39.8 ms |
| pgvector column, cast expression | 32 s | 35.8 / 36.1 ms | 64.0 / 64.7 ms |

The candidates are the same; the difference is the exact distance computed for
each one.  pgvector's operator reads the vector in place, ours decodes CBOR first,
and the expression converts the vector twice before that.

Recall does not depend on the column type: 1.000 for cosine and L2, and 0.9945 to
0.998 for inner product, on vectors with norms from 10.7 to 15.8.  2.19.0 gave the
same recall and times on the `turbovec.vector` column (`raw/rec_native.txt`).

## Vectors of unequal length

`raw/norms.txt` and `raw/norms2.txt`: 200k of the same vectors, scaled to length 1
and then multiplied by a log-normal factor; 100 queries, exact answers.  Inner
product falls from 1.000 to 0.383 when lengths run from 0.63 to 1.59, and a larger
`search_k` barely helps.  With `turbovec.normalize_on_insert = off` in every
session, a flat 4-bit index keeps 1.000 for inner product but loses L2, and IVF
and 1-bit indexes stay poor (0.69 and 0.30).  So that setting is not advice worth
giving.

## Memory of an INSERT

`raw/insmem.txt`: 20,000 rows of 1536 dimensions stored out of line.  2.19.0 held
160 MB until the statement ended, 2.20.0 holds none.

## Planner

With an HNSW index on the same column, the planner chose HNSW over a flat turbovec
index (`raw/ab.txt`), and an IVF turbovec index (`lists = 1000`) over HNSW
(`raw/cost.txt`).

## Upstream issue #569

`raw/dead.txt`: 20 rounds of inserts followed by 40 out-of-core or in-memory IVF
scans with `scan_parallelism = 8`, on a host that uses the staged search.  No hang.
