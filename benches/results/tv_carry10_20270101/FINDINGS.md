# turbovec carry #10: one query over a small 4-bit index

2027-01-01.  Compares turbovec `0c6ca16` (pg_turbovec 2.20.0) with `2a00aab`
(2.20.1).  Results were identical in every cell of every run.

**Verdict: NOISY, conclusion limited.**  Virtual machines without control of the
clock, client on the same host, everything in RAM.  Runs of one build agree within
about 7 %, except two fast cells of the 30,000-row table (up to 15 %).

## The library alone

One query, one thread, `k = 32`, best of 400, 768 dimensions, 4 bits
(`raw/micro_*.txt` also has 1024 dimensions and 2 bits):

| vectors | c7i (AVX-512 VBMI and VNNI) | c8g (Graviton4) |
|---|---|---|
| 32 | 44.1 -> 4.3 us | 31.7 -> 4.5 us |
| 1,000 | 62.8 -> 14.5 us | 46.5 -> 19.7 us |
| 4,000 | 117.9 -> 43.7 us | 88.8 -> 62.0 us |
| 16,000 | 336.7 -> 191.1 us | 259.1 -> 230.7 us |
| 32,000 | 612.5 -> 368.8 us | 499.3 -> 470.9 us |

At 2 bits nothing changes.

## In PostgreSQL

r6id.4xlarge (Xeon 8375C), PostgreSQL 18.7, pgvector column of 768 dimensions,
`LIMIT 10`, one client, median of 300 queries, four interleaved rounds.  Both
libraries were built the same way from the same pg_turbovec source
(`raw/small_tables.txt`, `raw/large_tables.txt`).

| table and index | before | after |
|---|---|---|
| 2,000 rows, flat | 1.32 ms | 1.22 ms |
| 10,000 rows, flat | 1.35 ms | 0.92 ms |
| 30,000 rows, flat | 2.18 ms | 1.38 ms |
| 30,000 rows, flat, `rerank_multiplier = 1` | 1.37 ms | 0.54 ms |
| 1M rows, IVF (`lists = 1000`), default | 27.6 ms | 27.3 ms (no difference) |
| 1M rows, IVF, 1 % filter, default | 30.5 ms | 30.4 ms (no difference) |
| 1M rows, flat, in memory | 10.5 ms | 10.5 ms (no difference) |

The gain is for indexes under 32,768 rows.  Larger ones search a single query
through other paths.

## A trap

The first comparison (`raw/against_released_library.txt`) had the released library,
built from the git dependency, against a candidate built from a path dependency.  It
showed the default IVF scans 3 to 7 % faster.  With both built from paths the
difference was gone, so it came from the build and not from the change.
