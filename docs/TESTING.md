# Testing coverage and known gaps

This document describes what the `pg_turbovec` test suite covers, what
it deliberately does **not** cover, and why. It exists because a
silent wrong-results regression (the "pre-AVX2 bug", below) shipped
once already through a gap that looked, at a glance, like good
coverage. Read this before assuming a class of bug is tested.

## How to run

```bash
cargo pgrx test pg16          # full suite on PG 16 (local loop)
cargo pgrx install --pg-config "$(cargo pgrx info pg-config pg16)" \
    --no-default-features --features pg16
bash tests/e2e/run.sh "$(cargo pgrx info pg-config pg16)"   # end-to-end
bash scripts/drift-check.sh   # project-level invariants (docs vs code)
```

CI runs both for every supported major (see `docs/CI.md`).

## What `#[pg_test]` cannot see, and the end-to-end suite

A `#[pg_test]` runs inside ONE transaction that is always rolled back, in
ONE backend, on a server that never restarts.  So no `#[pg_test]` can
observe:

- **a real commit.**  The TurboQuant insert path defers its relfile write
  to the `PreCommit` callback, which never fires in a test.  Tests drive
  that path through `xact::flush_to_relfile_for_test` instead (see
  AGENTS.md); a plain `INSERT` in a test checks nothing about what reaches
  disk.
- **another session.**  Cross-session visibility (a second backend's
  commit, under READ COMMITTED) needs a second backend.
- **a crash.**  Crash recovery, and in particular resetting an unlogged
  index from its init fork, needs the server to stop and start.  A test
  that only checks the init fork's SIZE passes on a zeroed page.

Three bugs lived exactly in that blind spot (reported by Zishuo,
2026-11-20, fixed in 2.16.4): a savepoint rollback dropped the rows
inserted before it from the index; a READ COMMITTED transaction that had
inserted could not see other sessions' commits through the index; and an
unlogged index was unusable after a crash before the next checkpoint.
`tests/e2e/` covers that blind spot: each case is a shell script against a
throwaway cluster, using real `COMMIT`s, a second `psql` session, and
`pg_ctl -m immediate`, and each has a negative control (a `RELEASE`d
savepoint, REPEATABLE READ, a logged table).  `run.sh` also fails if the
server log shows a crashed backend.  Subtransactions themselves ARE
reachable from a `#[pg_test]` (a PL/pgSQL `EXCEPTION` block, or
`BeginInternalSubTransaction`), so the savepoint undo also has unit tests
(`subxact_*` in `src/lib.rs`).

Later cases use the same means for more: crash recovery of every index kind
(11), concurrent writers and VACUUM compared with a rebuilt index (12), upgraded
against fresh catalogs (13), and `CREATE INDEX CONCURRENTLY` under writes (14).

**`turbovec_check` cannot see a row in the wrong place.**  An entry stored in the
wrong IVF cell, or encoded with the wrong bit width, passes it, and a search of
every cell can still find the row.  Compare with a freshly built index at the
DEFAULT settings, as case 12 does.

Case 22 needs pgvector in the same PostgreSQL installation (0.8.7 is the last
version for PostgreSQL 13 and 14).

Add a case to `tests/e2e/` whenever a fix depends on commit, a second
session, or a restart.

## The bug this coverage exists to catch

A previous turbovec revision returned **silently wrong** ANN results
on CPUs **without AVX2**: instead of the top-N distinct neighbours it
returned the *same* TID N times. It shipped undetected because:

1. **No automated test exercised a corpus larger than ~2000 rows.**
   The bug only manifested at scale and non-trivial dimensionality on
   a specific CPU class. Every `#[pg_test]` used tiny corpora (often
   64 rows, never more than 2000).
2. **No recall-regression test compared against a real ground truth
   at meaningful scale.** A 64-row "recall" test is far below where
   quantiser behaviour is observable.
3. **CI ran only unit tests on AVX2 hardware**, so the scalar fallback
   path was never exercised by `pg_turbovec`'s own CI.

The single cheapest guard against the whole "wrong-ranking" class is a
**distinct-ids assertion** on every ANN result: the duplicate-id bug
fails it instantly, regardless of which SIMD path runs or how high
recall happens to be.

## What the suite covers

- **Unit-scale ANN correctness** — `#[pg_test]`s that build a turbovec
  index on small corpora (8–384 dims, up to 2000 rows) and assert
  nearest-neighbour ordering, self-recall, and operator behaviour
  (`<->`, `<#>`, `<=>`, L1/L2/cosine opclasses).
- **Distinct-ids invariant** — every ANN-scan `#[pg_test]` that pulls
  back more than one id runs the result through `assert_distinct_ids`.
  This is the regression guard for the pre-AVX2 bug class. The helper
  and `fetch_ids` live in the `tests` module in `src/lib.rs`.
- **Medium-scale recall floor** — `index_am_recall_floor_{2,3,4}bit`
  build a 20 000 × 128 corpus of distinct deterministic random
  vectors, compute brute-force exact top-10 for 20 held-out queries
  (forced seqscan, exact `<=>`), and assert the index's recall@10
  clears a per-bit-width floor **and** that every returned id is
  distinct. This is the test the pre-AVX2 bug would have failed: it is
  ~10× larger than the historical ceiling and asserts distinct ids.
  - **Observed recall@10 = 1.000 at every bit width** on this
    synthetic uniform-random corpus (the vectors are near-orthogonal
    in 128-d, so even 2-bit TurboQuant separates them cleanly). The
    floors (4-bit ≥ 0.95, 3-bit ≥ 0.90, 2-bit ≥ 0.80) are therefore
    **catastrophic-collapse guards** — they fire well before the
    ~0.1 recall the duplicate-id bug produced — not fine-grained
    quality gates. Fine-grained per-bit-width quality is measured by
    VectorDBBench on real embeddings, not by this unit test.
  - In-harness corpus + query + index build is well under the ~30 s
    budget per test (the whole 3-test set, including compile, runs in
    ~60 s).
- **SQL surface** — operator/opclass registration, type round-trips
  (`vector`, `halfvec`, `sparsevec`, `bitvec`), `knn()` table function,
  filtered allowlist, reloption validation (`bit_width` 2..=4).
- **Iterative scan** — refill correctness, `max_scan_tuples` ceiling,
  `iterative_scan = off` single-batch behaviour, and **no duplicate
  TIDs across refill batches**.
- **Index lifecycle** — REINDEX, VACUUM /
  `ambulkdelete` dead-tuple removal, parallel vs serial build
  equivalence (same ranked top-k, same relfile size).
- **Wire-format stability** — `wire_format_version_is_stable`
  (`EXPECTED_WIRE_FORMAT_VERSION`) and the legacy-meta `ambeginscan`
  error path (an index older than wire v8 gives a clear `ERROR` with a
  `REINDEX` hint).
- **Upgrade matrix** — `migration_files_cover_documented_versions`
  cross-checks `migrations/` against the documented release history.

## What the suite does NOT cover (and why)

### (a) Large-scale behaviour (1M+ rows)

Unit tests cap at the ~20 000-row recall-floor corpus. Building 1M+
rows in the in-process pgrx harness is too slow for a unit test and
the harness holds the whole corpus in one transaction. **The
large-scale evidence is the VectorDBBench run** (see `benches/` and
`docs/RECALL.md`), not the unit suite. A regression that only appears
above ~20 000 rows would not be caught by `cargo pgrx test`; it is the
benchmark's job.

### (b) The pre-AVX2 scalar fallback path

**CI runs on GitHub `ubuntu-latest`, which is AVX2-capable.** turbovec
selects its SIMD kernel with a *runtime* `is_x86_feature_detected!`
check, so on AVX2 hardware the scalar path never runs — and you cannot
force it from `pg_turbovec` (turbovec's `FORCE_SCALAR_FALLBACK` is
`pub(crate)`). Compile-time `-C target-feature=-avx2` does **not** help:
it changes what the compiler emits, not what the runtime feature-detect
selects on an AVX2 machine, so a CI job built that way would still run
the AVX2 path and prove nothing. We deliberately do **not** add such a
job — it would be coverage theatre.

The real mitigations for a pre-AVX2 regression are:

1. **turbovec's own upstream test** —
   `x86_scalar_fallback_tests::scalar_fallback_matches_simd_topk`
   flips `FORCE_SCALAR_FALLBACK` and asserts the scalar top-k matches
   the SIMD top-k. That test owns this path.
2. **Validate turbovec bumps on a pre-AVX2 host (or QEMU).** When
   bumping the `turbovec` git rev in `Cargo.toml`, run the suite on a
   non-AVX2 target before tagging. The `rv` (riscv64) bench host
   exercises a non-x86 path; an x86 pre-AVX2 host or
   `qemu-x86_64 -cpu Nehalem` covers the scalar x86 kernel.

A future turbovec bump that reintroduced the scalar-path bug would
**not** be caught by `pg_turbovec` CI. Treat the turbovec rev bump as
the trigger for the host/QEMU validation above.

### (c) Cross-PG-version wire compatibility

The matrix tests each PG version independently (build-on-N,
read-on-N). It does **not** test build-on-16 / read-on-17. The
on-disk format does not depend on the PostgreSQL version, so this is
low risk, but it is not directly asserted.  Nor does any test read an
index built by an older pg_turbovec: 13_upgrade.sh upgrades old SQL
with the current library.

### (d) Concurrency / races

`tests/e2e/12_churn_matches_rebuild.sh` runs two writers that delete, VACUUM
and insert beside a reader for a few seconds per index kind, and
`14_create_index_concurrently.sh` builds under writes.  A race with a window of
microseconds needs longer: `benches/corruption-repro/` has soaks to run by hand,
for example `am_version_soak.sh`.

## The "ignored" tests are not skipped tests

`cargo pgrx test` reports six **ignored** tests.  They print timings, assert
nothing about correctness, and are run by hand with
`-- --ignored --nocapture`.

---

## Writing tests that measure a global counter (WAL, LSN, cluster stats)

**`#[pg_test]`s run concurrently against ONE shared cluster.** Any
assertion built on a cluster-wide counter therefore also observes every
*other* test's activity, and will be nondeterministic in a way that looks
like a bug in the code under test.

This bit hard during the v2.3.0 WAL-amplification work. A regression test
diffed `pg_current_wal_lsn()` around a flush to prove WAL dropped. Across
three CI runs the *same* operation measured **32 KB, then 1097 KB, then
1425 KB**, and one run ranked the fixed and unfixed arms **inverted** —
i.e. the measurement "disproved" a fix that was in fact working. The
numbers were other tests' WAL.

Rules that follow:

- **Count the thing you control, not a global.** The fix was a test-only
  `AtomicU64` counting pages the code path registered for WAL. Per-backend,
  deterministic, and a direct proxy for the quantity of interest.
- **Beware sequencing when a flush mutates what the next one observes.**
  An earlier version measured the two arms back-to-back; because the first
  flush left every page at its final contents, the second arm had nothing
  left to write. Reset to an identical starting state for each arm.
- **Assert the control arm is non-trivial.** `assert!(unfixed > 50)`
  alongside `assert!(fixed * 10 < unfixed)` — otherwise "0 vs 0" passes and
  proves nothing. An earlier version failed exactly this way, because a
  `#[pg_test]`'s outer transaction always rolls back before `PreCommit`
  fires, so the flush under test never ran at all. Use
  `xact::flush_to_relfile_for_test` to drive a flush in-band.
- **A wildly varying "before" number is a broken harness, not a flaky
  fix.** Investigate the measurement before relaxing the threshold;
  loosening it would have shipped a test that asserted nothing.
- **If you filter rows to exclude noisy ones, assert the BASELINE survives the
  filter.** Discarding contended rows and re-checking a ratio is a good habit,
  but it silently becomes a lie when the filter removes every baseline row —
  you then "prove" the treatment wins against an empty set. This actually
  happened: on one benchmark arm all eight `flat` baseline rows were flagged
  (they ran first, while load was still decaying) and zero survived, while the
  IVF rows ran later and survived. The comparison would have looked
  spectacular and meant nothing. Same shape as the control-arm rule above.

The same reasoning applies to `pg_stat_*` views, checkpoint counters, and
anything else that is cluster-global rather than backend-local.
