# turbovec fork-carry upstreaming — DRAFTS, NOT YET SUBMITTED

Three additive deltas on gburd/turbovec@pgtv-2.0.0-port over upstream 1.0.0
(ccab9f3) that we want to retire the fork by landing upstream:
  #1 pub pack::repack (537a289)
  #2 IdMapIndex parts API (f29a2f2)
  #3 parallel pack::repack (47a26a3) — byte-identical, shipped in pg_turbovec v2.10.3

Strategy (00-strategy.md): issue-FIRST, not cold PRs (turbovec is invite-only
for PRs per its CONTRIBUTING). Lead with #3+#1 as a linked pair on the existing
#70 thread the maintainer invited reopening; #2 separately after (widest surface,
maintainer already flagged it as maybe a fork concern).

BEFORE SUBMITTING:
- Re-verify the #3 micro-bench (250k x 1024d x 4-bit ~6s->~250ms on 8 cores) on
  an AVX2 host (arnold) before quoting it publicly. The end-to-end cold-scan
  1766->566 ms is already independently confirmed (benches/results/rebench_20260925/,
  finish_20260926/coldopen_profile.txt shows repack is now 2ms / 0.7% of cold).
- Verify current live state of issue #70 and upstream issue numbers on github.

## 2026-10-05: rebased onto 1.1.1 + carry #4

Carries #1-#3 cherry-picked unchanged onto upstream v1.1.1 (branch
`pgtv-2.11.0-port`). New carry #4 (`04-parallel-planes-repack.md`): 1.1's
planes cache build is serial and bypassed carry #3 on staged-search hosts
(279 ms / 1.09 s at 1M x 1024-d on Graviton4 -> 18-32 ms). Not yet filed;
natural follow-on to #545.

## 2026-10-14: merged upstream 1.1.2 + carry #5 (now on fork `main`)

Fork `main` = `pgtv-2.12.1-port` = `29de559`: upstream `c3b043b` (1.1.2:
staged-search recall fix on bunched corpora, #562/#563) merged with carries
#1-#4 unchanged, plus NEW carry #5 (`29de559`): `turbovec/build.rs` detects
LLVM < 22 and a `dpbusd!` macro emits `vpdpbusd` via inline asm instead of
`_mm512_dpbusd_epi32`, so the crate builds with nixpkgs' rustc (LLVM 21;
stdarch binds the intrinsic with LLVM 22's operand types). Pinned by
`dpbusd_matches_the_scalar_definition`. pg_turbovec 2.12.1 pins it.

Carry #5 is a good upstream candidate on its own: any Nix user of turbovec
hits the same error. It is not yet filed. File it as an issue first, per
`00-strategy.md`; nothing is posted without the user.

## 2026-10-15: carry #6 (fork `main` = `7873157`, pinned by pg_turbovec 2.13.0)

`codebook()`'s `memo_lock()` retries `try_lock` for up to 10 ms
(`MEMO_PATIENCE`) instead of re-solving the Lloyd-Max codebook on a lost
race. A contended warm codebook used to be re-solved (25-100 ms), which was
the out-of-core IVF ~100 ms tail. Pinned by
`warm_codebook_is_never_resolved_under_contention` and
`warm_lookup_waits_for_a_briefly_held_lock`. Upstream candidate: any caller
that builds throwaway indexes concurrently hits it.

## 2026-10-16: carry #7, Phase S2a (fork `main` = `1202a9e`, pinned by pg_turbovec main after 2.14.0)

Additive `prepared` module: `TurboQuantIndex::serialize_prepared() -> PiImage`
(pointer-free, `(offset,len)`-sectioned blob of the decoded search
structures), `PreparedView::new(&[u8])` (zero-copy borrowed view; validates
header, section bounds/alignment, and that section lengths match the
geometry, since `search::search` reads them with unchecked SIMD loads), and
`search_from_prepared`. Results are bit-identical to the owned `search`,
including over a relocated copy, in both classic and planes layouts
(`turbovec/tests/prepared_view.rs`, 6 tests). Prerequisite for pg_turbovec
Phase S2b (one decoded index per relation in shared memory). Upstream
candidate only if upstream wants foreign-memory search; otherwise a
long-lived carry.

## 2026-11-14 and 2026-11-20: carry #8 (e-means), pinned at `carry/emeans` = `545febc`

`662084c` adds the `cluster` module (deterministic Euclidean Lloyd and
e-means k-means; e-means is pg_turbovec's default IVF trainer since 2.16.0).
`545febc` (pg_turbovec 2.16.3) runs e-means batch assignment and the revival
coverage scan on the rayon pool; centroids stay byte-identical
(`emeans_determinism_independent_of_rayon_pool`). Filed as upstream issue
#570, with no maintainer response so far.  The `gburd:emeans-pr` branch
(`6571c54`) predates `545febc` and must be refreshed before any PR.  Fork
`main` is still `1202a9e` (carry #7); `carry/emeans` sits directly on it.

## 2026-11-30: upstream check, nothing to merge

upstream `main` is still `c3b043b` (1.1.2), an ancestor of `545febc`, so the
fork carries 14 commits on top of upstream and has nothing to pull.  Upstream
has not adopted any carry, so all eight stay.  Unmerged upstream WIP branches,
none pulled: `feat/ivf-residual` (35 commits, IVF residual coding; the one to
watch, since it touches the path pg_turbovec's IVF index uses),
`fix/masked-parallel-gate` (#557, mostly already on main),
`perf/2bit-hillclimb-2`, and `security/agent-token-isolation` (CI only).
Checked on EC2 Fedora 44 with the flake's nixpkgs rustc 1.99.1 (LLVM 21, so
carry #5's inline-asm path): `cargo test --release --lib` on `545febc`
passes 191/0.

## 2026-12-01: carry #8 follow-up, `cluster_emeans_cancellable` (`carry/emeans` = `e3d6bb5`)

`cluster_emeans_cancellable` takes a stop predicate polled once per
mini-batch and returns `None` when it fires; `cluster_emeans_tuned` runs the
same loop with a predicate that never fires, so the existing entry points are
bit-identical (`emeans_cancellable_matches_uncancelled_and_stops_early`).
pg_turbovec 2.17.0 pins it and installs a predicate reading PostgreSQL's
pending-interrupt flags: a cancel during a 400k x 256-d `lists = 2000` build
lands in 0.3 s instead of 187 s.  turbovec lib tests 192/0 on EC2.  Part of
the e-means upstream proposal (issue #570) if it is ever invited.

## 2026-12-31: carry #9, a heap for the top-k (`carry/emeans` = `0c6ca16`)

Every insertion into a full top-k list rescanned the whole list for its
minimum, so a search for many candidates spent time proportional to the
square of their number there (gburd/pg_turbovec#7).  The list is now a binary
heap with the same eviction order, so results are unchanged.  Pinned by
`heap_keeps_the_sorted_top_k`.  A good upstream candidate by itself: any
masked search with a large `k` gains.  Not filed.

`gburd/turbovec:emeans-pr`, the branch for issue #570, now has the parallel
assignment and `cluster_emeans_cancellable` as well.

## 2026-12-31: upstream check, nothing to merge

upstream `main` is still `c3b043b` (1.1.2), an ancestor of `0c6ca16`.  The fork
is 16 commits ahead and none behind; upstream has adopted no carry.

Upstream issue #569 (concurrent `search()` calls deadlock after `prepare()` on
the staged 4-bit route) needs several threads that search ONE index from the same
rayon pool.  pg_turbovec does not do that: a backend searches from one thread, and
the parallel out-of-core scan gives each task an index of its own.  20 rounds of
40 parallel scans after inserts on an AVX-512 VBMI host finished
(`benches/results/pgvector_column_20261231/raw/dead.txt`).  Take upstream's fix
when there is one.

## 2027-01-01: every upstream branch read; carry #10 (`2a00aab`)

upstream `main` has not moved (`c3b043b`, 1.1.2).  What its other branches hold:

- `fix/masked-parallel-gate`: already in `main`, squashed as #556 and #558.  The
  source files of its tip and of `f783de5` are identical.
- `perf/2bit-hillclimb-2`: already in `main`: #549 contains its last commit.
- `security/agent-token-isolation` (PR #566): upstream's CI only.  Its fork-side
  risk does not apply, since the fork has no secrets.
- `feat/ivf-residual`: an IVF index type that we don't need, with its own file
  layout, plus two general ideas that we do.  Carry #10 takes those two.

Carry #10 is adapted from `eb23127` (run the last batch at its own width) and
`26a86d2` (build no tables that the permute-dot kernel does not read).  Upstream
limits the second to its IVF type; here it applies to every 4-bit search.  Results
are bit-identical, pinned by `every_batch_width_scores_like_a_lone_query`.
Measurements: `benches/results/tv_carry10_20270101/`.  A good upstream candidate.
Not filed.

Other forks are not upstream, but one has a fix that concerns us.
`ai-pipestream/turbovec` `main` (`3bceeac`, 2026-12-30) reports that on aarch64 the
staged search gives a query alone coarser sign tables than a query in a batch, so it
misses more of the exact top k: 1.18 % against 0.83 % at 4 bits, k = 1,000, on
40,000 random rows.  PostgreSQL always searches one query at a time.  Not verified
here and not taken: it changes results on ARM, so it needs its own recall and latency
measurements, and a minor release.  Its other patches (mapped files, streaming,
search floors) serve distributed search.

## 2027-01-01: every fork surveyed; carries #11 (`66bfe36`) and #12 (`a5977f1`)

upstream `main` is still `c3b043b`.  Of its 1,508 forks, 20 are gone or private.
113 have branch tips that upstream never had, most of them old copies from before
upstream rewrote its history.  Compared by patch and by commit subject, 183 commits
that touch Rust code are new, in 25 forks.

Taken:

- **Carry #11**, from `ai-pipestream/turbovec` (`3bceeac`, Kristian Rickert): on
  aarch64 a lone query of a staged search read coarser sign tables than a batch.
  The claim holds.  On their kind of data (40,000 random rows) it missed 1.23 % of
  the whole-index scan's top 1,000 at 4 bits, and a batch 0.80 %.  On 1M real
  vectors the gap is smaller at k = 1,000 (0.20 and 0.07 %) and larger at the k that
  pg_turbovec uses (1.19 and 0.71 % at k = 128).
- **Carry #12**, from an idea in `vishwakulkarni/turbovec` (`ef9c652`): write the
  kernels' layout in place instead of through buffers.  Their code works bit by bit,
  for a layout of July 2026; ours is new.

Looked at and not taken:

- `ai-pipestream/turbovec`: mapped files, streaming results, a shared score floor,
  exhaustive search, and appends that keep the centre term.  They serve distributed
  search, several threads per query, or calibrated indexes, and we have none of
  these.
- `edwinyyyu/turbovec`: an IVF index on disk with its own maintenance.  PostgreSQL
  does that part here.  Two of its measurements matter to us.  A two-level centroid
  index loses too many cells when a query probes several of them, while a graph over
  the centroids does better, which is what we use.  And decoding through bit planes
  cost it 18 times more than reading the code bytes.
- `mc-cloude/turbovec`: 56 experiments on loading and saving turbovec's own files,
  which we don't use.
- `maximilliangrand/turbovec`: avoids nested parallel work in single queries.
  Upstream has since rewritten that code.
- `AdaWorldAPI/turbovec`: 9-bit codebooks, and an AVX2 kernel moved to another
  library.
- `faysou`, `GitTuanKiet`, `Suren2009`, and others: cache files, memory-mapped
  indexes, 8- and 16-bit codes, and bindings for other languages.
- `smarthi/turbovec`: removes `bit_width = 3`, which we offer.
- The other forks: build fixes, input checks, and early bug fixes that upstream has
  since made in its own way, or servers and bindings.

Both carries were reviewed independently.  No result was wrong.  91,038 shapes gave
the same repacked bytes as before.  A lone query equals its batch on one thread only:
with more, each thread keeps its own shortlist, on x86 as well and before this change.

Measurements: `benches/results/tv_forks_20270101/`.  Both are good upstream
candidates.  Not filed.
