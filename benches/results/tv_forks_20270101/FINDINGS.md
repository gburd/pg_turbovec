# turbovec carries #11 and #12

2027-01-01.  Compares turbovec `24fc1b4` (the code of pg_turbovec 2.20.1) with
`a5977f1` (2.21.0).

**Verdict: NOISY, conclusion limited.**  Virtual machines without control of the
clock, client on the same host, everything in RAM.  Runs of one library agree within
about 8 %.  Both libraries were built in the same way.

## Carry #11: a lone query on ARM

The staged search of an index with 32,768 or more rows ranks all rows by a coarse
table first.  On aarch64 a query alone used a coarser one than a query in a batch.
PostgreSQL always searches one query at a time.

Library alone, r8gd.4xlarge (Graviton4), 500 queries, one thread, 4 bits.  "Missed"
is the share of the rows a scan of the whole index finds that the staged search does
not (`raw/arm_recall_table.txt`, which also has 2 bits and 100k rows):

| data | k | missed, before | after (= in a batch) | median time |
|---|---|---|---|---|
| 40,000 random, 128-d | 10 | 24.62 % | 23.84 % | 83 -> 91 us |
| 40,000 random, 128-d | 1,000 | 1.23 % | 0.80 % | 838 -> 842 us |
| 1M wiki_dpr, 768-d | 10 | 0.48 % | 0.42 % | 4.79 -> 4.92 ms |
| 1M wiki_dpr, 768-d | 64 | 1.73 % | 1.09 % | 5.02 -> 5.08 ms |
| 1M wiki_dpr, 768-d | 128 | 1.19 % | 0.71 % | 5.32 -> 5.32 ms |
| 1M wiki_dpr, 768-d | 1,000 | 0.20 % | 0.07 % | 7.53 -> 7.54 ms |

The fork that the fix comes from reports 1.18 and 0.83 % for random rows at
k = 1,000, which these numbers confirm.

Users will rarely see it.  pg_turbovec asks for many candidates and ranks them by
exact distance.  The true nearest ten were among 64 candidates for all but 2 of 5,000
neighbours after the change, and for all of them before it.  In the PostgreSQL runs
below, every query returned the same rows with both libraries.

The finer tables cost time below 400,000 rows.  Synthetic clustered data, 768-d, 4
bits, one thread, two runs, by the reviewer (`raw/arm_lone_latency.txt`; the same
library against itself differs by less than 1 %):

| rows | k = 10 | k = 100 |
|---|---|---|
| 33,000 | 220 us, +8 to 9 % | 343 us, +6 % |
| 60,000 | 345 us, +7 to 8 % | 481 us, +6 % |
| 100,000 | 534 us, +7 % | 700 us, +5 to 6 % |
| 200,000 | 1,024 us, +1 % | 1,246 us, +2 to 3 % |
| 400,000 | 2,120 us, -1 to 0 % | 2,438 us, 0 % |

At 2 bits the change is smaller, and at k = 64 on 100k rows slightly for the worse
(0.016 to 0.025 %).

## Carry #12: writing the kernels' layout in place

An out-of-core IVF scan puts the codes of the cells it probes into the layout that
the kernels read, on every query.  That took more than half of the query.

The step alone, one thread (`raw/repack_*.txt`, `raw/prepare_*.txt`); the bytes are
the same:

| rows, 768-d | Graviton4 | Sapphire Rapids |
|---|---|---|
| 16,000, 4-bit | 16.9 -> 2.6 ms | 10.1 -> 1.8 ms |
| 16,000, 2-bit | 10.4 -> 1.3 ms | 6.5 -> 0.8 ms |
| 60,000, 4-bit (staged) | 7.2 -> 4.5 ms | 7.8 -> 2.5 ms |
| 60,000, 2-bit (staged) | 39.6 -> 2.2 ms | 26.0 -> 1.2 ms |

## In PostgreSQL

PostgreSQL 18, a pgvector column of 1M x 768-d, `LIMIT 10`, 300 queries, median of
three interleaved rounds (`raw/postgres_arm.txt`, `raw/postgres_x86.txt`).  The IVF
index has `lists = 1000`.  Recall is the same with both libraries.

| | r8gd.4xlarge (Graviton4) | r6id.4xlarge (Xeon 8375C) |
|---|---|---|
| IVF 4-bit, default settings, recall 0.976 | 28.5 -> 8.4 ms | 27.8 -> 10.1 ms |
| the same, `probes = 8`, recall 0.936 | 17.9 -> 5.5 ms | 17.2 -> 6.6 ms |
| the same, `probes = 64`, recall 0.990 | 18.9 -> 15.7 ms | 35.5 -> 17.4 ms |
| the same with a 1 % filter | 32.6 -> 23.4 ms | 29.4 -> 21.4 ms |
| IVF 2-bit, default settings, recall 0.976 | 19.5 -> 5.5 ms | 18.1 -> 6.0 ms |
| IVF 4-bit, `out_of_core = off` | 3.96 -> 3.99 ms | 4.9 -> 5.0 ms |
| flat 4-bit | 7.8 -> 8.0 ms | 10.3 -> 10.4 ms |
| first query of a session, flat 4-bit | 508 -> 445 ms | 697 -> 530 ms |

Queries a second with 1, 8 and 16 clients, IVF 4-bit with default settings:

| | before | after |
|---|---|---|
| Graviton4 | 38, 300, 592 | 127, 950, 1,740 |
| Xeon 8375C | 39, 248, 322 | 109, 582, 864 |
