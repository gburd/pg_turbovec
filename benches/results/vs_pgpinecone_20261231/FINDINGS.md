# pg_turbovec 2.19.0 against pg_pinecone 0.16.0 and pgvector 1.0.0

2026-12-31, one EC2 r6id.4xlarge (Xeon 8375C, 16 vCPU, 123 GiB), PostgreSQL
18.7, wiki_dpr 1M x 768-d, cosine, `LIMIT 10`.  Dataset, filter columns,
queries, exact answers, recall definition and server settings come from
pg_pinecone's own benchmark (`bench/vector`), which uses L2 where this uses
cosine.

**Verdict: NOISY, conclusion limited.**  A virtual machine without control of
the clock, clients on the same host, everything in RAM.  Our two runs agree
within 5 %.  pg_pinecone's four runs differ by up to 19 % with one client, and
by 28 % in throughput with 16 in one cell.  2.18.0 and HNSW ran once.  Differences under
about 30 % mean nothing here.  This is a comparison of per-query cost, not the
pooled, larger-than-RAM workload that `benches/METHODOLOGY.md` asks for before
any headline claim.

## Setup

- Vectors stored inline (`STORAGE PLAIN`) in both tables, as pg_pinecone
  advises.  One index visible to the planner at a time; every plan checked.
- pg_turbovec: `lists = 1000`, 4-bit, default settings, and once more with
  `turbovec.out_of_core = off` ("in memory").  A btree on each filter column.
- pg_pinecone: native engine, default settings, which its build calibrates.
- HNSW: `m = 16`, `ef_construction = 64`, and with a filter
  `iterative_scan = relaxed_order`, `max_scan_tuples = 100000`.
- 500 queries per cell; the first 20 of each client are not timed.

## Filtered, one client

p50 in ms (recall@10).  "Random" filters are independent of the vectors;
"clustered" ones select whole regions, and the queries come from anywhere
("outside") or from those regions ("inside").

| filter | pg_pinecone | 2.19.0 in memory | 2.19.0 default | 2.18.0 in memory | 2.18.0 default | HNSW ef 40 | HNSW ef 160 |
|---|---|---|---|---|---|---|---|
| 0.1 % random | 9.2 to 10.6 (1.000) | 11.5 (1.000) | 13.5 (1.000) | 23.7 (1.000) | 736 (1.000) | 79 (0.986) | 76 (0.986) |
| 1 % random | 12.9 to 14.8 (1.000) | 15.6 (1.000) | 27.8 (1.000) | | | 11.5 (0.969) | 13.2 (0.973) |
| 1 % clustered, outside | 10.1 to 11.8 (0.988) | 14.2 (1.000) | 24.3 (1.000) | 27.6 (1.000) | 773 (1.000) | 57 (0.915) | 56 (0.922) |
| 1 % clustered, inside | 9.8 to 11.6 (1.000) | 14.4 (1.000) | 24.1 (1.000) | | | 1.0 (0.933) | 2.8 (0.987) |
| 10 % random | 16.4 to 18.1 (1.000) | 15.8 (0.996) | 24.8 (0.996) | | | 2.0 (0.908) | 2.9 (0.947) |
| 10 % clustered, outside | 13.4 to 14.5 (1.000) | 14.6 (0.971) | 21.7 (0.971) | 54 (0.971) | 94 (0.971) | 3.7 (0.893) | 4.7 (0.920) |
| 10 % clustered, inside | 13.0 to 13.9 (1.000) | 14.6 (0.999) | 21.5 (0.999) | | | 1.0 (0.933) | 2.6 (0.978) |

With 16 clients, pg_pinecone answers 613 to 1040 queries a second, 2.19.0
562 to 746 in memory and 306 to 611 by default.

## Unfiltered

| | one client, p50 ms | recall@10 | 16 clients, queries/s |
|---|---|---|---|
| pg_pinecone default | 0.9 | 0.923 | 11,190 to 11,640 |
| pg_pinecone, `scan_fraction = 0.0196` | 1.2 | 0.976 | |
| pg_pinecone, `scan_fraction = 0.0496` | 2.1 | 0.995 | |
| 2.19.0 in memory, `search_k = 8` | 3.7 | 0.976 | |
| 2.19.0 in memory | 6.2 | 0.976 | 1,470 |
| 2.19.0 default | 28 | 0.976 | 295 |
| HNSW ef 40 | 0.9 | 0.873 | 11,230 |
| HNSW ef 160 | 2.6 | 0.968 | 3,974 |

At recall 0.976 pg_pinecone is three times faster than the best setting of ours
that was tried, and 23 times faster than our default.

## Size, build and memory

| | pg_pinecone | pg_turbovec | HNSW |
|---|---|---|---|
| index | 130 MB | 389 MB, plus a 7 MB btree | 3,905 MB |
| build | 37 s | 143 s | 63 s |
| private memory of a backend after 100 queries | 4.5 MB | 76 MB; 776 MB in memory | 4.6 MB |

## What this says

- The filter column gives exact or nearly exact results, as pg_pinecone's does.
  In memory it costs 0.9 to 1.5 times as much per query, by default 1.3 to 2.5
  times.
- 2.19.0 is what made that so: with the default settings and a 1 % filter,
  2.18.0 took 773 ms.  It read every page of every cell it visited, although it
  needed 1 % of the rows.
- Unfiltered search is far behind.  A profile of the default setting shows
  over half of the time in turbovec rearranging the 4-bit codes of the visited
  cells for its SIMD kernels, for every query (`pack_blocked_sequential`,
  `extract_codes_flat`, `vector_major_chunk`).  pg_pinecone stores its codes
  ready to scan.  Storing them that way is the next thing to do; it needs a new
  kind of page.
- The in-memory setting pays with 776 MB for each backend, which rules it out
  for many connections.
- Our build is the slowest of the three.
- At 10 % clustered, outside, our recall is 0.971 where pg_pinecone's is 1.000.

## Files

`raw/results_final.jsonl` (labels: `pin-a` to `pin-d`, `final-*` = 2.19.0,
`v218-*`, `hnsw-*`; `v219-*` is an earlier build of 2.19.0 and not used here),
`raw/results_frontier.jsonl`, `raw/index_builds.txt`, `raw/memory.txt`,
`raw/environment.txt`.  `scripts/sum.py` prints the tables.  The measured
build lacks two later changes that these cells do not reach: more starting
points in the centroid graph (from 4,096 lists) and wider windows for
`assign_dups > 1`.
