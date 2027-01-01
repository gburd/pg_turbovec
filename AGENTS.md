# Agent notes — `pg_turbovec`

This file captures the rules and conventions any AI coding agent should
read before making changes to this repo. It's the canonical source for
versioning policy, build environment, and project-specific gotchas.

If you're a human and you're updating something here, also propagate
the change to `docs/UPGRADING.md` (versioning policy) and the
`.pi/skills/drift-check/SKILL.md` (enforcement rules).

> ### NEVER SEND EMAIL (2026-10-07, absolute)
>
> Agents **never** send email: not to pgsql-hackers, any list, any
> person, and not a test copy. No SMTP, no Proton bridge, no
> `git send-email`, no mail client. This holds **even after the user
> approves the patch or cover letter**: approval is of the draft, never
> of sending. Upstream patches end as files on disk (e.g.
> `~/ws/pg_turbovec-upstream/<topic>/`: `git format-patch` output +
> `COVER.md` with recipients and `In-Reply-To`), then "ready for you to
> send". The user sends. On 2026-10-07 an agent sent the lossy-ORDER-BY
> comments patch to pgsql-hackers after the user said "yes" to it; a
> list post can't be recalled.

---

## Versioning policy — **READ THIS BEFORE BUMPING ANY VERSION**

> ### HARD MANDATE (2026-08-11, non-negotiable)
>
> 1. **Corruption is NOT acceptable, ever.** Any code path that writes,
>    reads, reconstructs, or reindexes the `.tvim` relfile / `slot_to_id`
>    id table is safety-critical. A change to format/persist/scan code
>    ships ONLY with: a reproduction test that fails before and passes
>    after, AND validation that it does not RE-CORRUPT under sustained
>    insert load (the v1.28.4 fix shipped on code-reasoning alone and
>    FAILED in production — never again). When in doubt, do not ship.
> 2. **Every non-major upgrade MUST be either (a) zero format change, or
>    (b) online-upgradable in place.** A minor may NOT require a
>    `REINDEX` as its migration for the flat/IVF kinds — rebuilding from
>    an extremely large corpus is not an option and MUST be avoided. If
>    the wire format must change, the new binary MUST read the OLD
>    format transparently (additive/back-compatible decode), so existing
>    indexes keep working with no rebuild.
> 3. **Even MAJOR upgrades must offer an OFFLINE migration TOOL when a
>    format break is unavoidable** — an in-place converter that rewrites
>    the relfile pages without re-embedding/re-quantizing from the heap.
>    A full `REINDEX`/rebuild-from-corpus is a LAST resort, allowed only
>    when an in-place converter is genuinely impossible, and must be
>    justified in `docs/UPGRADING.md`.
>
> These rules override the softer language below where they conflict.

`pg_turbovec` follows a **wire-format-aware** SemVer policy. The version
number tells users what they have to do at upgrade time:

### Patch releases (X.Y.Z → X.Y.Z+1)

**Wire format is FROZEN across patch releases.** The on-disk index
format must be byte-identical to the prior patch in the same minor
line. Patch releases may:

- Change build-time behaviour (e.g. memory profile, build wall-clock).
- Fix scan-side bugs that don't change the on-disk format.
- Add bench results, docs, or non-functional improvements.
- Bundle bench-results-only commits.

Patch releases must NOT:

- Change `MetaPageData::version` (currently 4).
- Change page layout, chain ordering, meta-page field layout.
- Change the SQL surface (operators, type names, function signatures).
- Require any user action to upgrade. `ALTER EXTENSION ... UPDATE` must
  be sufficient and cannot fail on existing indexes.

This is enforced mechanically by:
- `scripts/drift-check.sh` § 7 (forbids `VERSION` constant change in a
  patch bump).
- `wire_format_version_is_stable` `#[pg_test]` in `src/lib.rs`
  (`EXPECTED_WIRE_FORMAT_VERSION = 4` constant).

### Minor releases (X.Y.Z → X.Y+1.0)

**Must provide a non-destructive, online, efficient, IN-PLACE upgrade
path from ANY prior minor in the same major line.** Per the HARD
MANDATE above, a `REINDEX` is NOT an acceptable minor-version migration
for the flat/IVF kinds (rebuild-from-corpus is banned). Concretely:

- Existing on-disk indexes from any earlier minor MUST remain readable
  and writable with no rebuild — if the wire format changes, the new
  binary reads the old format transparently (additive/back-compatible
  decode), the way v4→v5→v6 were strictly additive per kind.
- A `REINDEX`-only migration is a policy VIOLATION for a minor unless
  the format is genuinely unreadable AND an in-place page converter is
  proven impossible (document why in `docs/UPGRADING.md`) — and even
  then prefer shipping an offline converter tool over forcing a
  corpus rebuild.
- If a pre-format index truly cannot be read, the binary detects it via
  an `is_legacy_v{N}()` predicate AND emits a clear `ERROR` with a
  `HINT` from `ambeginscan` at first scan — NEVER silent corruption.
- The `migrations/NNN_pg_turbovec_vX.Y.0.sql` file is checked in, AND a
  runnable `sql/pg_turbovec--<from>--<to>.sql` upgrade script is
  generated (`cargo pgrx schema`) and committed so `ALTER EXTENSION
  pg_turbovec UPDATE` actually creates/alters new SQL objects in place
  (the v1.28.4 release FAILED to ship this — `turbovec_check()` was
  never created on in-place upgrade; see the 2026-08-11 report).
- The migration matrix in `docs/UPGRADING.md` gets a new row spelling
  out the (in-place, no-rebuild) upgrade action.

Minor bumps may change the wire format additively (old indexes still
decode), the SQL surface (additively), or runtime behaviour. They may
NOT remove SQL objects without a two-release deprecation window.

### Major releases (X.Y.Z → X+1.0.0)

**May break backwards compatibility ONLY as a last resort, and MUST
provide an OFFLINE in-place migration tool when a format break is
unavoidable** (per the HARD MANDATE). The bar:

- Prefer a transparent back-compatible decode (no migration at all).
- If the on-disk format truly must change incompatibly, ship an
  **offline converter that rewrites the relfile pages in place**
  (meta + chains) WITHOUT re-embedding/re-quantizing from the heap.
  Rebuilding from an extremely large corpus is banned except where an
  in-place converter is provably impossible.
- A full `REINDEX` / `pg_dump | pg_restore` is the ABSOLUTE last
  resort, justified explicitly in `docs/UPGRADING.md`.
- Pre-major indexes that can't be migrated must `ERROR` clearly at
  `ambeginscan`, not silently misbehave.

The current major (1.x) line held `MetaPageData::version = 3` from
v1.4.0 through v1.9.x; v1.10.0 bumped it to **4** for the IVF layer,
backward-compatibly (a v4 binary reads v3 indexes as flat, no
REINDEX). Future majors should attempt to remain online-upgradable
from the 1.x line unless the cost of doing so is prohibitive.

### Current (as of v2.21.0, 2027-01-01)

`docs/UPGRADING.md` holds the authoritative, per-release migration matrix —
it is updated every release and drift-check enforces that. The summary:

| From        | To     | Action |
|-------------|--------|--------|
| any 1.x     | 2.16.1 | `ALTER EXTENSION` **then `REINDEX INDEX`** (wire v7→v8 in v2.0.0 is NOT additive; migration is REINDEX-from-heap, and an in-place converter was measured too lossy at −20.7 pp R@10) |
| 2.0.0–2.14.0 | 2.16.1 | `ALTER EXTENSION` only for flat indexes; `REINDEX` IVF indexes that took inserts after a VACUUM (tombstone-loss bug, v1.11.0–v2.14.0) and any index VACUUM fully emptied while a writer was open. Wire format has been **v8** since v2.0.0 and every 2.x bump has been additive-or-code-only. |
| 2.14.1–2.15.0 | 2.15.1 | `ALTER EXTENSION` only — no REINDEX by the upgrade. `REINDEX` any FLAT index already showing `turbovec_check` `is_corrupt` from the cancelled-VACUUM bug (a plain REINDEX holds; the fault does not recur once 2.15.1 is installed). |
| 2.15.1      | 2.15.2 | `ALTER EXTENSION` only — no REINDEX; reconnect long-lived pooled backends. Latent REINDEX stale-cache hazard closed + BUG#6 ctid test/docs reframed (upstream fixed it); library+test/docs only, no wire/SQL/scoring change. |
| 2.15.2      | 2.16.0 | `ALTER EXTENSION` only — no forced REINDEX; reconnect backends. IVF coarse trainer switched to e-means (default, turbovec fork carry #8); build-time only, changes a NEW IVF build's centroids, not the wire format (v8) or scan path. `REINDEX` an IVF index to adopt it (optional, higher recall); `SET turbovec.ivf_use_emeans = off` to keep Lloyd. +2 GUCs. |
| 2.16.0      | 2.16.1 | `ALTER EXTENSION` only — no REINDEX. Packaging fix: v2.16.0 tagged a stale `Cargo.lock` (turbovec `1202a9e` vs `Cargo.toml`'s carry #8 `662084c`), breaking `--locked`/`--offline`/Nix source builds. v2.16.1 commits the matching lock; identical at runtime. drift-check § 1b now guards lock-vs-manifest rev. |
| 2.16.1      | 2.16.2 | `ALTER EXTENSION` only — no REINDEX, no reconnect for the format. **PostgreSQL 19 is now GA-supported** (was experimental against the beta): PG 19.0 released 2026-11-16, full suite passes against the GA build (494/9), no new C-ABI shims. pgrx `0.19.3`→`0.19.4` (CVE-2026-6460 fix). No code behaviour/wire/SQL/scoring change. |
| 2.16.2      | 2.16.3 | `ALTER EXTENSION` only — no REINDEX. **e-means IVF build parallelised**: since v2.16.0 e-means (default IVF trainer) assigned serially on one core, stalling a large build (10M/`lists=3162` hung >40 min); it now runs across the build pool (~12 min on 96 cores). Centroids **byte-identical** to prior e-means builds, so recall/scoring/format unchanged — build-time only. Plus two flaky-test fixes. Found on a metal 10M competitive bench. |
| 2.16.3      | 2.16.4 | `ALTER EXTENSION` only — no REINDEX to upgrade (REINDEX only an index already damaged; see CHANGELOG). **Savepoint rollback, cross-session visibility, unlogged crash recovery fixed** (external report): a subtransaction abort now undoes only its own pending rows; a scan rebases a dirty entry that predates the on-disk version; the init fork is WAL-logged. New `tests/e2e/` suite (real commits, two sessions, crash) in CI. No wire/SQL change. |
| 2.16.4      | 2.17.0 | `ALTER EXTENSION` only — no REINDEX. **MINOR: filter column + cancellable IVF build.** `USING turbovec (emb, col)` + a btree on col narrows a `WHERE col = v` scan to the btree's matches (exact up to `filter_exact_max`, else masked with IVF probes/window widened by 1/selectivity); nothing stored, no writer/VACUUM/wire change. IVF coarse training polls for cancel per batch/iteration (fork carry #8 `e3d6bb5`). +7 opclasses, `last_filter_mode()`, +2 GUCs. |
| 2.17.0      | 2.17.1 | `ALTER EXTENSION` only — no REINDEX by the upgrade. **PATCH:** the deferred commit-time flush (`xact.rs::flush_target`) skips a dropped index and follows storage another index took over in the transaction (PG19 `REPACK (CONCURRENTLY)`, ALTER COLUMN TYPE keeping the index); a dirty cache entry follows its index to copied storage (`SET TABLESPACE`); a rebuild in a rolled-back savepoint restores the pending rows. REINDEX an index that took `INSERT; SET TABLESPACE; INSERT`, or a savepoint-rolled-back REINDEX/TRUNCATE after inserts, in one transaction on 2.15.2–2.17.0. |
| 2.17.1      | 2.17.2 | `ALTER EXTENSION`; REINDEX only indexes already damaged (list in `docs/UPGRADING.md`). **PATCH:** IVF rows on reused TIDs, 1-bit writes dropping other indexes' rows, PREPARE TRANSACTION, `bit_width` changes, interrupted commits, standby reads, `search_path` hijack. |
| 2.17.2      | 2.18.0 | `ALTER EXTENSION` only, no REINDEX. **MINOR:** graph kind removed (old graph indexes are scanned as flat), queries without ORDER BY no longer come back empty with `enable_seqscan = off`, 3 GUCs gone. |
| 2.18.0      | 2.19.0 | `ALTER EXTENSION` only, no REINDEX, **new library first** (restart if preloaded): the handler's C symbol is new, so an old library errors instead of misreading a range key as `=`. **MINOR:** ranges, arrays and timestamps on the filter column; top-k heap in turbovec (carry #9); failed scans free their state. |
| 2.19.0      | 2.20.0 | `ALTER EXTENSION` only, no REINDEX. **MINOR:** `turbovec.enable_pgvector()` creates opclasses for pgvector's own `vector` columns; an `ORDER BY` on a NULL query returns rows instead of an error; the planner sees the scan's cost as startup cost. |
| 2.20.0      | 2.20.1 | `ALTER EXTENSION` only, no REINDEX. **PATCH:** turbovec carry #10, faster queries of 4-bit indexes under 32,768 rows; results bit-identical. |
| 2.20.1      | 2.21.0 | `ALTER EXTENSION` only, no REINDEX. **MINOR:** turbovec carries #11 (ARM: a lone query ranks like one in a batch, so candidates can differ) and #12 (out-of-core IVF scans 2 to 3 times faster). |

One exception worth knowing: a **`bit_width = 1`** index created before
v2.7.0 that took inserts after a VACUUM should be `REINDEX`ed — v2.7.0 fixed
a tombstone-resurrection bug in the BQ insert path. 2/3/4-bit was never
affected.

### Where the project actually is (v2.21.0)

Per-release detail lives in `CHANGELOG.md`; this section is only what an
agent needs to orient. Do not add release blurbs here — they go stale and
CHANGELOG is authoritative.

**pgvector columns (v2.20.0).** `turbovec.enable_pgvector()` creates `vector_*_ops` over pgvector's
type.  They must NOT become extension members (`src/pgvector.rs` says why).  `Vector::from_index_datum`
tells the two layouts apart by their bytes, so a new on-disk layout for `turbovec.vector` must stay
distinguishable from pgvector's.  E2e case 22 needs pgvector installed (0.8.7 is the last for PG 13 and 14).

**Filter column (v2.17.0).** `CREATE INDEX ... USING turbovec (emb opclass, col)` -- the second
key column is NEVER stored; `src/index/filter.rs` resolves `col = v` through a btree on `col` under
the scan's snapshot and feeds the TID set into the existing allowlist mask. Correctness rests on two
rules: the match set must never be NARROWER than the visible rows (so partial and expression btrees
are refused as sources), and `xs_recheck = true` whenever a filter key is present. Do not move the
value into the relfile without re-reading why it was kept out (`.agent/notes/FILTER_COLUMN_DESIGN.md`):
the flat VACUUM swap-remove is already at MAX_GENERIC_XLOG_PAGES.

**Index kinds.** `flat` (default) · `IVF` (`WITH (lists = N)`, out-of-core
end-to-end since v1.13.0) · `ColBERT` (multivector) · `1-bit sign-BQ`
(`WITH (bit_width = 1)`, v2.6.0, composable with IVF since v2.7.0) ·
~~`graph`~~ (removed in v2.18.0: at matched recall it lost to flat and IVF on
every axis). The `graph` option is accepted and ignored. An old graph index
(`KIND_GRAPH`) is scanned as flat, bitmap included; its first write makes it an
ordinary flat index (`relfile::retire_tombstoned`). **A flat index must never
carry a tombstone bitmap**: VACUUM moves its rows without looking for one.
`coarse_graph` (IVF centroid navigation) is unrelated and stays.

**Which to recommend:** flat below ~1M vectors, `WITH (lists = N)` at scale.
It is IVF, not the graph, that beats flat's O(n) wall. For 1-bit: only when
storage is the binding constraint and latency has slack (measured 3.98×
smaller than 4-bit but 2.7–6.1× slower than 2-bit at matched recall; at 250k
IVF+BQ saved only 10–12 % up to R@10 0.95 and lost above).

**turbovec 1.1 staged ("planes") search (v2.11.0).** On aarch64 dotprod and x86
AVX-512 VBMI+VNNI, an index of >= 32,768 rows keeps its in-memory cache as bit
planes, and after a mutation `packed_codes()` (what we persist) is RECONSTRUCTED
from that cache. `persist_is_byte_exact_through_planes_layout` guards it, but it
only exercises planes on such a host -- **arnold/meh are AVX2/AVX and never take
the planes path.** Qualify persist/scan changes on Graviton (EC2 c8g/c8gd).
Fork carry #4 parallelizes `planes_repack`; if upstream adds another cache-build
path, check it for the same serial cold-open regression. Candidate sets are
approximate under planes (scores exact); `TURBOVEC_{4,2}BIT_PLANES=0` disables.

**Rust state in palloc'd structs is never dropped by PostgreSQL.** `ScanOpaque`
is palloc'd but owns `Vec`/`HashSet`/`Arc` fields; until v2.11.0 `amendscan` was a
no-op, so every scan leaked them, and the leaked cache `Arc` pinned superseded
whole indexes (OOM after ~80 min of concurrent writes). Any new palloc'd struct
with Rust-owned fields needs an explicit drop in the matching end callback.
Soaks must watch backend RSS, not only `turbovec_check` -- the index stayed clean
the whole time it was eating memory.

**Per-transaction state on a cross-transaction cache entry must be reset at
flush.** The AM cache entry (and its `PersistState`) survives commit and is
reused by the backend's next transaction. `touched_ids` was never cleared, so
every later flush re-spliced all historical ids from a stale snapshot (silent
wrong codes / resurrected entries after VACUUM + TID reuse, since v1.29.1, fixed
v2.11.0). `turbovec_check` cannot see this class -- ids stay unique. The only
detector is a byte comparison of the soaked index against a fresh CREATE INDEX
of the same heap (root TIDs; NOT `SELECT ctid`, which returns heap-only TIDs).

**The exact distance kernels are part of the release contract.** `src/kernels.rs`
computes the exact distances the ORDER BY recheck sorts by. Since v2.12.0 they sum
in 8 f64 lanes; f32 lanes were tried and REJECTED (changed inner-product top-10
order on tight clusters). Any change that alters their bits is a minor, not a
patch (`docs/UPGRADING.md`: patches require bit-identical scoring), and
`normalise_into` must stay bit-identical forever (it feeds persisted codes;
`normalise_bit_identical_to_old` guards it, including the returned norm).

**Corruption history — read before touching persist/scan code.** Eight
distinct root causes have been found and fixed (counter-drift, VACUUM
lost-update, interrupted-flush torn write, graph unlocked RMW, BQ tombstone
resurrection, stale `touched_ids` re-splice in v2.11.0, reused
`am_version` in v2.14.1, and a cancelled-VACUUM swap-remove leaving a
duplicate id in v2.15.1; the v2.14.1 review also found the deferred flush
dropping an IVF index's tombstone list and rewriting a stale snapshot onto a
VACUUM-emptied index). The v2.15.1 one is the sharpest lesson on
**partial-progress durability**: the flat VACUUM swap-remove wrote each slot
move as its own `GenericXLog` record but lowered `n_vectors` only after the
loop, so a cancel (routinely an autovacuum lock-conflict cancellation) or a
crash between a move and the shrink left a live row counted at both its new
and old tail slot. Any multi-step relfile mutation must make each durable
image self-consistent: `swap_remove_slot_and_shrink` folds the move AND the
`n_vectors` decrement into ONE record. **Every relfile rewrite must carry
forward every chain it does not own** -- tombstones included: a writer that
plans a fresh meta page and passes `None` for a chain erases it. The
recurring one is a **chain-offset running sum
that omits a chain** — it has bitten four times (`graph_count` in v1.24.0,
three sites missing `bq_mean_count` in v2.6.0, two more in v2.7.0); since
v2.17.2 all of them derive from `MetaPageData::tail`.

**Writing the meta page last is not enough (v2.17.2).** Chains are packed
one behind another, so when the codes chain grows, the chains behind it
move, and new bytes land on blocks the still-current meta page points to. A
cancel, a lost connection or a crash then leaves a corrupt index. Every
rewrite goes through `relfile::place_chains`, which keeps off live blocks; a
new writer must too. `MetaPageData::tail` is the one list of chains: add a
chain there and every offset sum follows. The tests in `relfile.rs`
(`an_interrupted_write_*`) stop a write after each WAL record; add new kinds
to them, at sizes where the first write needs another codes page.

**A TID can mean a different row later.** VACUUM frees TIDs and the heap
reuses them. An IVF slot is tied to its cell, so a new row must never take
over an old row's slot: `reconcile_flush_image` retires the slot
(`retired_id`, bit 16 set) and appends the row. Anything that turns an id
into a TID must skip `is_retired_id`.

**`turbovec_check` cannot see missing or misplaced rows.** The v2.17.2 bugs
all passed it. What catches them is asking for every row by its own vector
at DEFAULT settings and comparing with a fresh index
(`tests/e2e/12_churn_matches_rebuild.sh`), and, for standby and concurrency
tests, a new connection per query, because a warm cache hides torn reads.

**`am_version` is a cache key and must change on every rewrite that changes
content.** The scan cache is keyed on `(relfilenode, am_version)`; a rewrite
that reuses a version leaves every backend that cached the old content serving
it (silently missing rows, invisible to `turbovec_check`). Every writer reads
the version on disk under the exclusive rewrite lock and stamps
`relfile::next_am_version` of it. It wraps, so compare versions only for
equality.
**The committing backend's cache entry is only current if nobody else
changed the index since it loaded:** `reconcile_and_write_flush` returns a
`FlushOutcome`, and `cache::clear_dirty` keeps the entry (relabelled with
the version actually stamped) only when the written image equals the
snapshot, else drops it. Labelling a stale snapshot with a current version
is the same bug from the other side. Detector: `benches/corruption-repro/am_version_soak.sh`,
whose writers burst then go QUIET; a busy soak hides this class, because the
next write bumps the version within milliseconds (an earlier draft saw 30
collisions in 120 s and zero stale reads). Its writers never read their own
writes, so the committing-backend case is covered by the pg_test
`committing_backend_does_not_serve_its_stale_snapshot` instead.

**Degradation must be OBSERVABLE.** An insert into an IVF index cannot place
the row in its cell without an O(n) reshuffle, so both insert paths append and
fall back to a flat scan. That trade-off is fine; being *silent* about it is
not. The BQ path preserves `lists` and stamps `ivf_degraded` so
`turbovec.index_is_degraded()` and the throttled `ambeginscan` WARNING both
fire. The TurboQuant path used to blank `lists` and report nothing; **Phase Z1
fixed that** (it now stamps both fields on the degrading flush). Rule for new
work: any path that quietly drops trained
structure (IVF cells, centroids, tombstone bitmaps) must leave a
machine-readable flag AND a user-visible warning. Slower-but-correct is
acceptable; undetectable is not - an operator cannot fix what does not report.

**The two insert paths write at DIFFERENT times - tests must match.** BQ
writes synchronously inside `aminsert`; TurboQuant only marks the cache dirty
and defers the relfile write to the `PreCommit` xact callback. A `#[pg_test]`'s
outer transaction always rolls back before PreCommit, so **a plain `INSERT` in a
test never exercises the TurboQuant flush path** - it will pass while testing
nothing, or fail for the wrong reason. Drive it with
`xact::flush_to_relfile_for_test`. Copying the BQ test's shape for a TurboQuant
path is how Phase Z1 initially failed CI on all seven legs.

**`assign_dups > 1` (IVF-4a soft assignment) indexes are effectively
READ-ONLY.** Soft assignment repeats an external id across cells by design, so
`slot_to_id` is not a bijection, and the insert path loads the whole index into
a flat `IdMapIndex::from_id_map_parts`, which requires
`id_to_slot.len() == slot_to_id.len()`. The load fails before any of our code
runs. Our `lists == 0` gate on `assert_ids_unique_or_reindex` correctly skips
OUR check for IVF, but cannot bypass turbovec's internal requirement. The
error says that the index does not support INSERT/UPDATE.

**Competitor comparisons are source reviews until measured.** The zvec review
(`docs/PARITY_GAPS.md`) is annotated as un-benchmarked on purpose. Do not
promote any of its statements into a performance claim, a README line, or a
positioning doc without measuring on an AVX2+ host (arnold) per the bench-host
table above. Two specific traps that review already caught: a rival "feature"
is often something PostgreSQL gives us for free (scalar filtering, durability,
full-text), and a rival's *directory* is not a shipped capability - check the
public dispatch path before believing an algorithm is exposed.

**Known upstream bug (now fixed in recent PG).** `SELECT ctid ... ORDER BY
<vec-op>` projected `(4294967295,0)` — a PostgreSQL core defect in
`ExecForceStoreHeapTuple` (reproduced with core GiST and no turbovec
loaded), reported upstream 2026-09-08 with a verified one-line fix. The fix
has since reached released PostgreSQL (confirmed on 16.16). The
`knn_scan_ctid_projection_roundtrips_or_sentinels` test (renamed from
`..._upstream_limitation` in v2.15.2) now accepts BOTH regimes: a kNN-scan
ctid round-trip must be all-or-nothing (10 on a fixed core, 0 on an unfixed
one) and a partial count is a turbovec regression; on a fixed core it also
checks the projected ctids are not the sentinel. The version-independent
user rule (chain on your key column, never a kNN-scan ctid) stands for PGs
that lack the backport. See `docs/upstream/bug6-pgsql-hackers-FILED.md`.

`MetaPageData::version` is **8** as of v2.0.0 (was **7** for
v1.27.0–v1.29.x, **6** for v1.23.0–v1.26.x, **5** for v1.17.0–v1.22.x,
**4** for v1.10.0–v1.16.x). v8 adopted turbovec 1.0.0's TQ+ calibration and
block-Hadamard rotation; like v7 it is NOT additive, so every pre-v8 index
needs a REINDEX, detected by `MetaPageData::is_legacy_v7()` (`version < 8`)
with `ambeginscan` raising a clear `HINT: REINDEX INDEX <name>;`.

New index KINDS since then have been additive via the `kind` byte rather
than a version bump — `KIND_BQ = 3` (1-bit sign-BQ, v2.6.0) is the current
example: existing indexes keep their kind and decode byte-identically. That
is the pattern to follow; prefer a new `kind` over a wire bump.

**v1.7.3+ is the recommended floor for all x86_64 users** — it
fixes a kernel bug where pre-AVX2 CPUs returned wrong ANN results.
v1.8.0 added iterative scans, parallel build, a cold-scan latency
cut, and `||`/halfvec arithmetic. v1.9.0 added `turbovec.oversample`
(tunable recall) + the first published benchmark.

---

## Where builds, tests and benchmarks run — EC2, never the workstation

> **(2026-10-17, user rule.)** Do NOT build, test or benchmark on the local
> workstation (`floki`). That covers `cargo build`, `cargo pgrx test`,
> `cargo pgrx install`, `cargo test`, `nix build`, the corruption repros and
> soaks, and any local PostgreSQL cluster. Run them on an EC2 host (Debian 12,
> on-demand, the current burner account, tagged `run=`, ssh with
> `IdentitiesOnly=yes`; see § AWS burner accounts). The workstation is for
> editing, git, review, and driving EC2 over ssh. Put this rule in every
> sub-agent brief. A Debian 12 / LLVM 14 host builds and tests the extension
> as-is (`benches/results/s0_pooled_smoke_20261016/host/env.sh`).

## Build environment (NixOS local worktree — editing/reference only; see above)

```bash
export LIBCLANG_PATH=/nix/store/10y7v0cqr8xqsqlqnfzw6i9s42f6f8rd-clang-17.0.6-lib/lib
export BINDGEN_EXTRA_CLANG_ARGS="-isystem /nix/store/x8lqlydsxbrwvf6p7v18gws8kn1xl37f-glibc-2.38-23-dev/include -isystem /nix/store/10y7v0cqr8xqsqlqnfzw6i9s42f6f8rd-clang-17.0.6-lib/lib/clang/17/include"
# Live openblas store path (the older wavv74... path was nix-GC'd 2026-06).
# Re-derive if this one is GC'd too: `ls -d /nix/store/*openblas-0.3.30`
export RUSTFLAGS="-L /nix/store/qbq20d6v6qf87cnlv5k55i0hnpzy00hq-openblas-0.3.30/lib -C link-arg=-fuse-ld=bfd"
```

**Toolchain:** the Rust and cargo-pgrx versions are in `CONTRIBUTING.md`;
drift-check § 6 holds them to `Cargo.toml`. The `-C link-arg=-fuse-ld=bfd`
flag is needed because the rustup `stable` toolchain's bundled
`gcc-ld/ld.lld` wrapper references a GC'd rustup store path on this box; bfd
is the system fallback.

**LLVM 21 (nix-profile / nixpkgs `rustc` 1.97–1.98.1) builds turbovec since
v2.12.1** via fork carry #5: `turbovec/build.rs` detects LLVM < 22 and the
`dpbusd!` macro emits `vpdpbusd` through inline asm instead of
`_mm512_dpbusd_epi32` (whose stdarch binding needs LLVM 22). Before it, the
error was `intrinsic signature mismatch for llvm.x86.avx512.vpdpbusd.512`. The
fork's `examples/` still call the intrinsic directly, so on LLVM 21 run
turbovec's tests with `--lib --tests`, not `--all-targets`.
`TURBOVEC_DPBUSD_ASM=1` forces the asm path on LLVM 22 (no CI leg does;
qualify it by hand on an AVX-512 VNNI host). A rustup toolchain (LLVM 22) is
still the default here: `TC=~/.rustup/toolchains/1.98.0-x86_64-unknown-linux-gnu;
export PATH=$TC/bin:$PATH RUSTC=$TC/bin/rustc`. If upstream turbovec adds a
new `_mm512_dpbusd_epi32` call site, route it through `dpbusd!`, or the Nix
build breaks again.

**aarch64 `cargo pgrx test` needs `RUSTFLAGS="-C target-feature=+fp16"`**
(debug profile only): `gemm-common` 0.18.2's fp16 inline asm does not
assemble at opt-level 0 (sarah-quinones/gemm#31). Release builds are fine.

Pre-test cleanup:
```bash
pkill -9 -f "test-pgdata"; sleep 2
test -d target/test-pgdata && mv target/test-pgdata /tmp/orphan-$$
```

Then `cargo pgrx test pg16` is the full test loop -- run it on the EC2 host, not here.
`cargo build --release` compiles the production binary.
`bash scripts/drift-check.sh` enforces project-level invariants.

### Bench hosts

> **Historical table.** Since 2026-10-17 new build/test/benchmark work runs
> on EC2 (§ "Where builds, tests and benchmarks run"). These hosts are kept
> for re-checking published historical results only. The SIMD lesson below
> still holds: pick an EC2 instance with AVX2 or better (c7i/m7i are AVX-512
> VNNI) for any latency or QPS number, and Graviton (c8g) for the planes path.

| Host    | Arch     | SIMD | Cores | RAM     | Disk      | Notes |
|---------|----------|------|------:|--------:|----------:|-------|
| `meh`   | x86_64   | **AVX only, NO AVX2** | 24 | 125 GiB | 779 GiB | NixOS; RAM-rich; pgrx 17.9 in `/scratch/pg_turbovec-bench/`. Ivy Bridge Xeon E5-2697 v2 — pre-AVX2. turbovec takes the SCALAR fallback here (~1000x slower than its AVX2/AVX-512 kernels: a 1M x 1024-d warm scan is ~68 s, not ms). **Use meh for correctness / recall / storage / build / memory ONLY — NEVER for latency or QPS.** Any tens-of-ms "meh warm p50" in old docs predates the v1.7.3 pre-AVX2 fix and was the fast-but-WRONG path. |
| `arnold`| x86_64   | **AVX2** | 20 | 31 GiB  | 1.9 TiB   | Fedora 44; the physical "NUC"; RAM-constrained (exposes buffer-manager bottlenecks). i9-12900H, has AVX2 — **this is the host for turbovec LATENCY / QPS benchmarks** (the SIMD kernels actually run). |
| `rv`    | riscv64  | scalar (no RVV) | 8 | 7.7 GiB | 165 GiB | Ubuntu 24.04; arch-correctness only; needs `LD_PRELOAD=libopenblas.so.0`. Scalar-path-slow like meh — correctness only, not latency. |

**SIMD matters more than RAM for turbovec latency.** The kernel
dispatches at runtime via `is_x86_feature_detected!`: AVX-512 > AVX2 >
scalar fallback. The scalar fallback is correct (since v1.7.3 /
turbovec v0.9.0) but ~1000x slower for the full-corpus scan. **Latency
and QPS benchmarks REQUIRE an AVX2+ host (arnold); meh and rv only
measure correctness, recall, storage, build time, and memory.** This
is why the Phase A1 "regression" looked like a bug (meh was on the
buggy fast path) and why the published latency frontier must come from
arnold, not meh.

`nuc` is NOT a separate host — it's an old name for `arnold` per session
history. Don't assume `nuc` resolves; it's not on tailscale.

The pgrx test cluster on `meh` listens on
`/scratch/pg_turbovec-bench/.s.PGSQL.28815`, NOT `/tmp/.s.PGSQL.*`.
Connect with `psql -h /scratch/pg_turbovec-bench -p 28815`.

---

## Heartbeat protocol for long-running benches

Read `.pi/skills/long-running-bench/SKILL.md`. Wrap any command longer
than ~60s with `benches/scripts/lib/with-heartbeat.sh`. Poll with
`benches/scripts/poll-heartbeat.sh`. Don't pipe through pagers
(`less`, `tail -f`, `nvim` etc.) — they wedge sub-agents.

---

## AWS burner accounts — check expiry BEFORE launching

Bench work on EC2 runs in short-lived burner accounts that **expire without
warning**, and an expiring account strands whatever it was running.

**Current burner: `kiwi` → account `830118047484`, region `us-east-2`**
(credentials in `~/.aws/credentials`; confirmed by the user 2026-10-14). Graviton
(`c8g`/`c8gd`/`r8gd`) and metal (`i7i.metal-24xl`, `r8gd.metal-24xl`) are
available there. `kiwi` is SHARED and busy (two dozen other running instances
on 2026-10-14), so select and tear down strictly by your own `run=` tag.

Expired/dead, do not use: `hotdog` (170848442262, credentials gone by
2026-10-14), `lava` (769093516156, replaced 2026-10-05), `bene` (292759875395,
expired **2026-09-11 12:03 UTC**), and before it `chiuso`, `lala`, `fred`,
`egret`, `numa`.

Rules, each of which has been paid for at least once:

- **Verify the profile before you launch:** `aws sts get-caller-identity
  --profile kiwi`. A launch on a nearly-expired account is money you cannot
  reclaim, because you lose the ability to terminate.
- **`InvalidClientTokenId` on a profile that worked minutes ago means the
  account expired, not that you broke something.** Do not spend turns retrying
  — check `get-caller-identity`, then escalate. On 2026-09-11 an agent burned
  ~20 retries over 15 minutes on exactly this.
- **NEVER open a security group to `0.0.0.0/0`** — it killed an earlier burner.
  Scope SSH to the current egress `/32` (`curl -s https://checkip.amazonaws.com`;
  it churns between Starlink and Comcast ranges), or use SSM with no inbound
  port at all.
- **Tag every instance `run=<something>`** and touch only your own tag. Other
  people's untagged instances share these accounts — `kiwi` has
  many instances that are not ours (some tagged Owner=gburd by other agents).
- **Pull artefacts down as you go, not at the end.** The 2026-09-11 run survived
  a mid-run account expiry with zero data loss purely because the agent had
  already copied everything locally.
- **Terminate first, report second** if you are low on turns. A forgotten
  `i4i.8xlarge` once ran for days.

## Operational gotchas

- **Never `kill -9` a running postmaster.** Crash recovery truncates
  `UNLOGGED` tables. Always `pg_ctl stop -m fast` or `-m smart`. The
  Phase W-2 validation cost a 31-minute corpus reload because of this.
- **Codeberg HTTPS endpoint is flaky.** Returns 504 intermittently;
  `git fetch origin` may fail. SSH endpoint banner exchange also
  occasionally times out. Just retry; the GitHub mirror is the
  fallback for cargo pulls.
- **Sub-agent worktree changes can leak into parent's main worktree.**
  Check `git status -sb` before commit. Use `git rm --cached
  vendor/turbovec/target/` if build artifacts leak (covered by
  `.gitignore` now).
- **Parallel sub-agents share one pgrx test cluster.** `cargo pgrx
  test` binds a fixed port (`32200 + major`, e.g. 32216 for pg16) and
  uses `~/.pgrx/data-16` — there is no per-worktree override in pgrx
  0.17. Two agents running `cargo pgrx test pg16` in different
  worktrees will collide: one's run kills the other's cluster
  ("terminating connection due to administrator command"). Serialize
  test runs across parallel worktree agents, or have each agent
  `pg_ctl stop -m fast` and retry on collision. **Never `kill -9`** the
  shared postmaster (truncates UNLOGGED tables). The pre-test cleanup
  `pkill` pattern must be scoped to `/target/test-pgdata` (not bare
  `test-pgdata`, which matches a worktree dir name and kills the
  agent's own postmaster).
- **Stale task notifications for completed agents are common.** Safe to
  acknowledge as "no action needed" if the work is already merged.

---

## Releases policy reminder

Every tagged release must:

1. Have an entry in `CHANGELOG.md` with the date and a Migration
   section describing the upgrade action.
2. Have a corresponding migration file in `migrations/`, even if empty.
3. Pass `cargo pgrx test pg16` cleanly (current count: 506 passed, 3 ignored,
   the same on 13, 16 and 19).
4. Pass `bash scripts/drift-check.sh`.
5. Be tagged AND pushed to BOTH `origin` (Codeberg) and `github`
   (mirror). Use `git push origin vX.Y.Z` and `git push github vX.Y.Z`.
6. Have its CHANGELOG date match the tag's commit date.
7. Have a green `.github/workflows/test.yml` run on the tagged commit itself (a
   pull-request run does not count): both release workflows wait for it and
   publish nothing without it (`ci/require-green.sh`).

Bench-results-only releases (no source code change) are still patch
bumps. They go in CHANGELOG with a "Bench-results-only release. Wire
format unchanged from X.Y.Z; no REINDEX needed." preamble.

---

## Where to find things

- Index AM core: `src/index/{mod,build,insert,scan,vacuum,cost,validate,options,page,relfile,mmap_static}.rs`
- Cache + xact: `src/cache.rs`, `src/xact.rs`, `src/guc.rs`
- Type surface: `src/{vec,halfvec,sparsevec,bitvec}.rs` (one file per concrete type)
- Distance kernels: `src/{distance,kernels}.rs`
- Phase progress notes: `docs/PHASE_*.md`
- Versioning policy detail: `docs/UPGRADING.md`
- Pgvector parity: `docs/PARITY_GAPS.md`, `docs/MIGRATING_FROM_PGVECTOR.md`
- Competitor-derived gaps + phases Z1-Z5: `docs/PARITY_GAPS.md`
  § "Gaps found against zvec"
- CI: `docs/CI.md`, `.github/workflows/`, `.forgejo/workflows/`
- Bench results archive: `benches/results/`
- BQ (1-bit) design, measured results, and what they do not show:
  `docs/ONEBIT_BQ.md`; rules for a valid run: `benches/scripts/README.md`
- Upstream bug reports we filed: `docs/upstream/`
- Drift checker: `scripts/drift-check.sh`, `.pi/skills/drift-check/SKILL.md`
- Heartbeat protocol: `.pi/skills/long-running-bench/SKILL.md`

See .agent-steering-domains.md for domain-specific steering (local).
