//! GUC (Grand Unified Configuration) variables exposed by pg_turbovec.
//!
//! All variables are registered under the `turbovec` namespace. They
//! can be set per-session (`SET turbovec.bit_width_default = 2;`) or
//! in `postgresql.conf`.
//!
//! | GUC                              | Type | Default | Range          |
//! |----------------------------------|------|---------|----------------|
//! | `turbovec.bit_width_default`     | int  | 4       | 2..=4          |
//! | `turbovec.cache_size_mb`         | int  | 256     | 0..=65536      |
//! | `turbovec.warn_on_rebuild`       | bool | true    | -              |
//! | `turbovec.normalize_on_insert`   | bool | true    | -              |
//! | `turbovec.search_k`              | int  | 32      | 1..=100000     |
//! | `turbovec.probes`                | int  | 16      | 1..=65536      |
//! | `turbovec.iterative_scan`        | enum | off     | off, relaxed_order |
//! | `turbovec.max_scan_tuples`       | int  | 20000   | 1..=10_000_000 |
//! | `turbovec.filter_max_matches`    | int  | 1000000 | 1..=i32::MAX   |
//! | `turbovec.filter_exact_max`      | int  | 1024    | 0..=10_000_000 |
//! | `turbovec.ivf_max_delta_pct`     | int  | 10      | 0..=100 |
//! | `turbovec.build_parallelism`     | int  | 0       | 0..=128        |
//! | `turbovec.scan_parallelism`      | int  | 0       | 0..=128        |
//! | `turbovec.oversample`            | float| 1.0     | 1.0..=100.0    |
//! | `turbovec.rerank_multiplier`     | float| 16.0    | 1.0..=1024.0   |
//! | `turbovec.max_probes`            | int  | 64      | 1..=65536      |
//! | `turbovec.out_of_core`           | enum | auto    | off, auto, on  |
//! | `turbovec.coarse_graph`          | enum | auto    | off, auto, on  |
//! | `turbovec.hi_dim_rerank`         | enum | auto    | off, auto, on  |
//! | `turbovec.graph_build_partitions`| int  | -1      | -1 (auto), 0/1 (single-pass), N |
//! | `turbovec.graph_ef`              | int  | 0       | 0 (auto), 1..=1_000_000 |
//! | `turbovec.allowlist`             | str  | `""`    | CSV of bigint ids |

use core::ffi::CStr;
use std::ffi::CString;

use pgrx::guc::PostgresGucEnum;
use pgrx::{GucContext, GucFlags, GucRegistry, GucSetting};

pub static BIT_WIDTH_DEFAULT: GucSetting<i32> = GucSetting::<i32>::new(4);
pub static CACHE_SIZE_MB: GucSetting<i32> = GucSetting::<i32>::new(256);
pub static WARN_ON_REBUILD: GucSetting<bool> = GucSetting::<bool>::new(true);
pub static NORMALIZE_ON_INSERT: GucSetting<bool> = GucSetting::<bool>::new(true);
pub static SEARCH_K: GucSetting<i32> = GucSetting::<i32>::new(32);
/// S4: the exact-rerank candidate window is `user_count * this`,
/// clamped to `[RERANK_MIN_FLOOR, 1024]` — a function of the
/// REQUESTED k, not the index `dim`. See
/// `hi_dim_rerank_candidate_count`. Default 16.0 (search_k=32 =>
/// 512-candidate rerank window, measured recall@10-neutral at
/// mean/min 1.000 vs the old dim-floored ~1024 window while halving
/// per-query CPU — see `~/s4/FINDINGS.md`). Raise for more head-room,
/// lower for less CPU; `hi_dim_rerank = off` disables widening
/// entirely.
pub static RERANK_MULTIPLIER: GucSetting<f64> = GucSetting::<f64>::new(16.0);
pub static PROBES: GucSetting<i32> = GucSetting::<i32>::new(16);

/// IVF-3: iterative-scan cap on probe-set growth under a selective
/// `WHERE` filter, the IVF analogue of `ivfflat.max_probes`.
///
/// Under `turbovec.iterative_scan = relaxed_order`, when the cells
/// currently probed by an IVF scan drain and the executor still wants
/// tuples, the refill WIDENS the probe set (probes, 2·probes, 4·probes,
/// …), rebuilds the cell mask, and re-runs the cell-restricted fine
/// search — instead of only growing `k` within the initial cells. That
/// recovers true neighbours whose cell was not in the initial `probes`
/// nearest set (the failure mode IVF-2's k-growth refill couldn't fix
/// under a selective filter). `max_probes` is the ceiling on that
/// growth; the widening stops at `min(max_probes, lists)`. When the
/// probe set reaches `lists` the whole corpus has been scanned and the
/// next drain returns false (exhausted).
///
/// Default `64` mirrors a typical `ivfflat.max_probes` and is 4× the
/// `turbovec.probes` default of 16. Clamped to `lists` at scan time, so
/// a value larger than the index's cell count just means "widen to all
/// cells". No effect on flat (`lists = 0`) or vacuum-degraded indexes,
/// which have no cells to widen and keep the v1.8.0 `k`-growth refill.
/// `turbovec.max_scan_tuples` still caps total candidate work as a
/// backstop regardless of probe widening.
pub static MAX_PROBES: GucSetting<i32> = GucSetting::<i32>::new(64);

/// Phase Z5 (bounded delta): the largest APPEND REGION, as a percentage of
/// the index's cell-partitioned rows, that an IVF index will search
/// exhaustively before it gives up and degrades to a flat scan.
///
/// An `aminsert` cannot place a row in its cell without an O(n) reshuffle,
/// so appended rows land at the tail, outside every cell. Rather than
/// throwing the cell layout away on the first insert (which turned the whole
/// index into an O(n) scan), the scan now probes its cells AND sweeps that
/// tail. The sweep is exact, so recall is unaffected; the cost is linear in
/// the delta's size, which is exactly what this bounds.
///
/// `0` disables the delta entirely (pre-Z5 behaviour: any insert degrades
/// the index to flat). The default 10 % keeps a large win -- at 1M rows with
/// `lists = 1024, probes = 16` a 10 % delta still scans ~8.6x less than the
/// flat fallback -- while guaranteeing the delta can never dominate.
pub static IVF_MAX_DELTA_PCT: GucSetting<i32> = GucSetting::<i32>::new(10);

/// Phase B-1/B-2 (out-of-core query): when on (the default), an
/// IVF index scanned cold from the relfile is served **cell-scoped**
/// — the backend caches only bounded metadata (coarse centroids,
/// cell directory, rotation, codebook, and the small per-slot
/// scales/ids tables), and per query gathers ONLY the probed cells'
/// contiguous code ranges through PostgreSQL's buffer manager to
/// build a compact throwaway sub-index. The per-backend resident set
/// is then `O(probes * cell_size)` instead of `O(n)`, so an IVF
/// index larger than RAM can be
/// served: the OS page cache holds hot (recently-probed) cells and
/// cold cells fault from disk on demand.
///
/// When `off`, the scan loads the WHOLE index into a per-backend
/// `Arc` (the pre-B-1 behaviour) — lowest per-query latency once
/// warm, but resident set `O(n)`, so the index must fit in RAM.
///
/// When `auto` (**the default**), the scan goes cell-scoped ONLY
/// when the index's codes are large relative to the per-backend
/// cache budget (`turbovec.cache_size_mb`) — i.e. the index that
/// actually needs out-of-core serving. An IVF index that comfortably
/// fits the budget loads whole (no per-query gather/reblock cost),
/// so `auto` pays the cell-scoped CPU tax only when it buys the
/// memory bound. `on` forces cell-scoped regardless of size; `off`
/// forces whole-load. See [`out_of_core_cell_scoped`].
///
/// **No effect on flat (`lists = 0`) or vacuum-degraded indexes:**
/// they have no cells to scope and always load whole (and are
/// therefore still `O(n)`-resident — use IVF for a >RAM corpus). No
/// effect on the mutable (post-insert) or dirty-fallback paths,
/// which keep their in-memory mirror. Results are identical to the
/// whole-load IVF path (`probes >= lists` still reduces to the flat
/// exact scan; tombstones are still masked; soft-assign duplicates
/// are still deduped by the scan's emitted-id set).
#[derive(Copy, Clone, Debug, PartialEq, Eq, PostgresGucEnum)]
pub enum OutOfCoreMode {
    /// Always load the whole index into the per-backend `Arc`
    /// (`O(n)` resident; lowest warm latency; must fit in RAM).
    #[name = c"off"]
    Off,
    /// Cell-scoped only when the codes are large relative to
    /// `turbovec.cache_size_mb` (the default).
    #[name = c"auto"]
    Auto,
    /// Always serve IVF cell-scoped (`O(probes*cell_size)` resident;
    /// pays the per-query gather/reblock tax regardless of size).
    #[name = c"on"]
    On,
}

pub static OUT_OF_CORE: GucSetting<OutOfCoreMode> =
    GucSetting::<OutOfCoreMode>::new(OutOfCoreMode::Auto);

/// Phase G-1: whether IVF coarse-cell
/// selection (`coarse_probe`) navigates an in-memory
/// [`crate::index::ivf::CentroidGraph`] instead of scanning every
/// centroid. The graph is built once per backend, in-memory, from
/// the already-persisted coarse centroids (never written to the
/// relfile) — purely additive, no wire-format change, no REINDEX.
///
/// `auto` (the default) builds/uses the graph only when
/// `lists >= `[`crate::index::ivf::GRAPH_MIN_LISTS`]` (below that the
/// plain linear scan is already cheap and a graph's build + per-query
/// heap overhead isn't worth it — see [`crate::index::ivf::GRAPH_MIN_LISTS`]'s
/// doc for the reasoning). `on` forces the graph regardless of
/// `lists` (mostly useful for testing); `off` always uses the exact
/// linear scan.
#[derive(Copy, Clone, Debug, PartialEq, Eq, PostgresGucEnum)]
pub enum CoarseGraphMode {
    /// Always use the exact O(lists*dim) linear scan.
    #[name = c"off"]
    Off,
    /// Use the graph only when `lists` is large enough to be worth
    /// it (the default).
    #[name = c"auto"]
    Auto,
    /// Always build/use the graph, regardless of `lists`.
    #[name = c"on"]
    On,
}

pub static COARSE_GRAPH: GucSetting<CoarseGraphMode> =
    GucSetting::<CoarseGraphMode>::new(CoarseGraphMode::Auto);

/// High-dimension automatic rerank-window widening (Phase Gap-B fix).
///
/// The offline Gap-B investigation
/// established that the
/// high-dimensional recall gap (e.g. GIST-1M/960d capping ~0.86) is
/// NOT retrieval-bound (the true NNs land in the probed cells) but
/// **in-cell quantized-ranking-bound**: at high dim the lossy 4-bit
/// quantized score is noisy enough that a true neighbour often sits at
/// rank ~200-800 *within* the probed cells, below a small `search_k`.
/// The cure is purely scan-side: fetch a WIDER candidate set so the
/// exact-L2 reorder-queue recheck (`xs_recheckorderby`) can pull it
/// back — measured to lift an SQ4 analog from R@10=0.666 to 0.978 at
/// 960-dim by reranking ~800 candidates instead of ~64.
///
/// This must NOT blanket-raise the candidate count: at low dim recall
/// already plateaus by `search_k≈25` (see the search_k default's doc
/// and `benches/results/searchk_recall_frontier_*.json`), so widening
/// there is pure latency tax for zero recall. Hence a DIM-AWARE floor,
/// applied only when the user has left `search_k`/`oversample` at
/// their defaults (an explicit user override always wins).
///
/// `auto` (default): apply the k-scaled rerank floor for high-dim indexes
/// only. `on`: always apply it. `off`: never (pre-fix behaviour —
/// the user tunes `search_k`/`oversample` by hand). No wire-format
/// change, no REINDEX; a scan-side GUC only.
#[derive(Copy, Clone, Debug, PartialEq, Eq, PostgresGucEnum)]
pub enum HiDimRerankMode {
    /// Never auto-widen; honour `search_k`/`oversample` exactly.
    #[name = c"off"]
    Off,
    /// Auto-widen for high-dim indexes only, and only when the user
    /// left `search_k`/`oversample` at their defaults (the default).
    #[name = c"auto"]
    Auto,
    /// Always apply the k-scaled rerank floor, regardless of dim.
    #[name = c"on"]
    On,
}

pub static HI_DIM_RERANK: GucSetting<HiDimRerankMode> =
    GucSetting::<HiDimRerankMode>::new(HiDimRerankMode::Auto);

/// Dimension at/above which `auto` mode starts widening the candidate
/// window. Below this the search_k recall plateau holds and widening
/// is pure latency tax; at/above it the in-cell quantized-ranking
/// noise (Gap-B) makes a wider exact-L2 recheck worthwhile. 256 is a
/// conservative floor: SIFT-128 stays untouched; GIST-960, OpenAI-
/// 1536, and the 512/768-d embedding families get the wider window.
pub const HI_DIM_RERANK_MIN_DIM: usize = 256;

/// S4: the absolute minimum exact-rerank window, independent of
/// `dim`. Even a tiny `search_k` reranks at least this many
/// candidates when `hi_dim_rerank` engages, because the high-dim /
/// 1-bit quantized ranking places true neighbours a few dozen ranks
/// deep (Gap-B). 64 was the recall knee in the S4 sweep (R@10 held
/// at 64; 32 lost a point at 1024-d). Below `hi_dim_rerank`'s reach
/// (low-dim 2/3/4-bit) this floor never applies.
pub const RERANK_MIN_FLOOR: usize = 64;

/// S4: candidate-rerank floor is a function of the REQUESTED k, not
/// the index `dim`. Before S4 the floor was `clamp(dim, 256..=1024)`,
/// so a `search_k=32`/`LIMIT 10` query at 1024-d exact-rechecked ~1024
/// heap tuples regardless of how few rows it asked for — the single
/// biggest per-query CPU term (`.agent/notes/SCALE_RESEARCH_concurrency.md`
/// §3-4, `docs/SCALE_PLAN.md` Phase S4). Now the floor is
/// `clamp(user_count * rerank_multiplier, RERANK_MIN_FLOOR..=1024)`,
/// where `user_count = ceil(search_k * oversample)` is the user's own
/// requested candidate count and `rerank_multiplier`
/// (`turbovec.rerank_multiplier`, default 16.0) is the recall-safety
/// head-room. This still RAISES the count for the high-dim/1-bit
/// quantized-ranking noise Gap-B documented, but proportional to what
/// was asked for: search_k=32 => a 512-candidate window instead of
/// ~1024, measured recall@10-neutral at 1024-d (see
/// `~/s4/FINDINGS.md`). The 1024 cap is unchanged (the measured knee).
/// `auto` engages only at `dim >= HI_DIM_RERANK_MIN_DIM` (or any 1-bit
/// index); `on` always; `off` honours search_k/oversample exactly.
/// An explicit search_k/oversample override past the floor always
/// wins — the floor only ever RAISES the count, never lowers it.
///
/// Scoring is untouched (the exact kernels / `normalise_into` are the
/// release contract); this changes only HOW MANY candidates the
/// executor exact-rechecks, a recall/latency trade and therefore a
/// MINOR, never a patch.
pub fn hi_dim_rerank_candidate_count(
    mode: HiDimRerankMode,
    dim: usize,
    bit_width: u8,
    user_k: usize,
    user_oversample: f64,
    rerank_multiplier: f64,
) -> usize {
    let user_count = (user_k as f64 * user_oversample).ceil() as usize;
    // 1-bit sign-BQ is lossy at ANY dim (the coarse Hamming rank places
    // the true NN at rank ~a few hundred, not the top-k, per the BQ
    // feasibility study: R@10=1.0 needs a rerank window ~400 even at
    // 1536d). Treat a 1-bit index as if it were at least the high-dim
    // threshold so `auto` engages the wider exact-heap-rerank floor
    // regardless of dim. 2/3/4-bit is unchanged.
    let effective_dim = if bit_width == 1 {
        dim.max(HI_DIM_RERANK_MIN_DIM)
    } else {
        dim
    };
    let apply = match mode {
        HiDimRerankMode::Off => false,
        HiDimRerankMode::On => true,
        HiDimRerankMode::Auto => {
            // Auto: only for high-dim (or any 1-bit index, via
            // effective_dim), AND only if the user hasn't already asked
            // for a wider window than the floor would give (defaults are
            // search_k=32, oversample=1.0 => user_count=32; any
            // hand-raise past the floor wins).
            effective_dim >= HI_DIM_RERANK_MIN_DIM
        }
    };
    if !apply {
        return user_count;
    }
    // S4: window scales with the REQUESTED k, not dim. A `LIMIT 10` /
    // search_k=32 query reranks `32 * rerank_multiplier` candidates,
    // not ~dim. RERANK_MIN_FLOOR keeps a sane absolute minimum for a
    // tiny search_k (the high-dim quantized ranking still needs a few
    // dozen survivors to recover the true top-k); 1024 is the measured
    // upper knee (past it the recheck cost outweighs marginal recall).
    let mult = if rerank_multiplier.is_finite() && rerank_multiplier >= 1.0 {
        rerank_multiplier
    } else {
        1.0
    };
    let scaled = (user_count as f64 * mult).ceil();
    let floor = (scaled as usize).clamp(RERANK_MIN_FLOOR, 1024);
    user_count.max(floor)
}

/// Decide whether coarse-cell selection should build/use the
/// [`crate::index::ivf::CentroidGraph`] for an index with `lists`
/// cells. Factored out of the live GUC read so the threshold logic is
/// unit-testable.
pub fn coarse_graph_enabled(lists: usize) -> bool {
    coarse_graph_decide(COARSE_GRAPH.get(), lists)
}

/// Pure decision used by [`coarse_graph_enabled`] (factored out so it
/// can be unit-tested without touching the live GUC).
fn coarse_graph_decide(mode: CoarseGraphMode, lists: usize) -> bool {
    match mode {
        CoarseGraphMode::Off => false,
        CoarseGraphMode::On => true,
        CoarseGraphMode::Auto => lists >= crate::index::ivf::GRAPH_MIN_LISTS,
    }
}

/// Live-GUC entry: resolve the partitioned-graph-build shard count
/// `P` for a corpus of `n` rows, given the resolved build-pool thread
/// count. Returns `1` (single-pass) or `>= 2` (partitioned). Factored
/// through the pure [`graph_build_partitions_decide`] so the policy is
/// unit-testable without a live GUC or rayon pool.
pub fn graph_build_partitions(n: usize, pool_threads: usize) -> usize {
    graph_build_partitions_decide(GRAPH_BUILD_PARTITIONS.get(), n, pool_threads)
}

/// Pure decision for [`graph_build_partitions`]. `setting` is the raw
/// `turbovec.graph_build_partitions` GUC value:
/// - `-1` = auto: single-pass below
///   [`crate::index::graph::GRAPH_PARTITION_MIN_ROWS`], else
///   `clamp(n / GRAPH_TARGET_SHARD_ROWS, 2, pool_threads * K)`.
/// - `0`/`1` = force single-pass (returns `1`).
/// - `N >= 2` = force `N` shards, but still capped so a shard never
///   holds fewer than a sane minimum (a corpus too small to split into
///   `N` non-trivial shards falls back toward single-pass / fewer
///   shards) — `min(N, max(1, n / GRAPH_MIN_SHARD_ROWS))`.
///
/// Never returns 0. `P == 1` means "single-pass".
pub fn graph_build_partitions_decide(setting: i32, n: usize, pool_threads: usize) -> usize {
    use crate::index::graph::{
        GRAPH_MIN_SHARD_ROWS, GRAPH_PARTITION_MIN_ROWS, GRAPH_TARGET_SHARD_ROWS,
    };
    // A corpus that can't even fill two minimum shards is single-pass
    // regardless of the knob (splitting it just adds stitch overhead
    // for no parallel win, and tiny shards under-recall).
    let max_shards_by_size = (n / GRAPH_MIN_SHARD_ROWS).max(1);
    match setting {
        // Force single-pass.
        0 | 1 => 1,
        // Auto.
        -1 => {
            if n < GRAPH_PARTITION_MIN_ROWS {
                return 1;
            }
            let pool = pool_threads.max(1);
            let by_target = (n / GRAPH_TARGET_SHARD_ROWS).max(2);
            // Cap by both the pool budget (K=4: oversharding past the
            // core count keeps the pool busy while shards finish
            // unevenly AND makes each shard's single-pass build cheaper
            // per row — the measured sweet spot is ~2*cores, K=4 gives
            // headroom) and the corpus size.
            by_target.min(pool * 4).min(max_shards_by_size).max(1)
        }
        // Explicit N < 0 other than -1 is nonsensical; treat as auto.
        n_neg if n_neg < 0 => graph_build_partitions_decide(-1, n, pool_threads),
        // Force exactly N shards, capped so shards stay non-trivial.
        n_forced => (n_forced as usize).min(max_shards_by_size).max(1),
    }
}

/// Decide whether an IVF scan should be served cell-scoped given the
/// mode and the index's codes size. `auto` goes cell-scoped when the
/// codes exceed [`AUTO_OOC_FRACTION`] of `turbovec.cache_size_mb`
/// (the codes are the `O(n)` term the whole-load path would make
/// resident; everything else cached cell-scoped is bounded).
pub fn out_of_core_cell_scoped(codes_bytes: u64) -> bool {
    let budget_bytes = (CACHE_SIZE_MB.get() as u64).saturating_mul(1024 * 1024);
    out_of_core_decide(OUT_OF_CORE.get(), codes_bytes, budget_bytes)
}

/// Pure decision used by [`out_of_core_cell_scoped`] (factored out so
/// it can be unit-tested without touching the live GUCs). `auto`
/// goes cell-scoped when the codes exceed [`AUTO_OOC_FRACTION`] of
/// the cache budget; the codes are the `O(n)` term the whole-load
/// path would make resident.
pub fn out_of_core_decide(mode: OutOfCoreMode, codes_bytes: u64, budget_bytes: u64) -> bool {
    match mode {
        OutOfCoreMode::Off => false,
        OutOfCoreMode::On => true,
        OutOfCoreMode::Auto => {
            let threshold = (budget_bytes as f64 * AUTO_OOC_FRACTION) as u64;
            codes_bytes > threshold
        }
    }
}

/// Fraction of `turbovec.cache_size_mb` above which `auto` switches
/// an IVF index to cell-scoped serving. 0.5 means: if the codes
/// alone are more than half the cache budget, prefer the memory
/// bound over the warm-latency win.
const AUTO_OOC_FRACTION: f64 = 0.5;

/// Differentiator #5 (oversampling): candidate-set widener for tunable
/// recall, matching Qdrant's `oversampling` / VectorChord's rerank knob.
///
/// turbovec's ANN search ranks candidates by the *quantized* (2-4 bit
/// TurboQuant) distance, which is lossy. The executor's reorder queue
/// (`xs_recheckorderby = true`) already re-ranks whatever candidates we
/// return by the *exact* full-precision distance — but it can only
/// re-rank the candidates we hand it. If the true nearest neighbour
/// ranked just outside `search_k` by quantized distance, no amount of
/// reorder-queue rescoring recovers it.
///
/// `oversample` is the lever that fixes THAT: the scan fetches
/// `ceil(search_k * oversample)` quantized candidates instead of
/// `search_k`, so a true neighbour the lossy ranking placed at, say,
/// #150 enters the candidate set at `oversample >= 1.5` and the reorder
/// queue then floats it to its correct exact rank. We still only feed
/// the executor up to its `LIMIT`; oversampling only widens the pool
/// the exact re-rank draws from.
///
/// Default `1.0` is exactly the pre-feature behaviour (no oversampling).
/// Modelled as a float GUC (pgrx 0.17 `define_float_guc`), range
/// `1.0 ..= 100.0`, clamped on read.
///
/// Composition with iterative scan: `ceil(search_k * oversample)` is the
/// *initial* `k`. Iterative refill (triggered by a selective `WHERE`
/// filter draining the batch) still doubles from that starting point,
/// capped by [`MAX_SCAN_TUPLES`]. So oversample sets the floor of the
/// candidate set; iterative scan grows it from there.
pub static OVERSAMPLE: GucSetting<f64> = GucSetting::<f64>::new(1.0);

// REMOVED (v1.22.0): `MMAP_STATIC_BLOCKED` / `turbovec.mmap_static_blocked`
// was a deprecated no-op since v1.19.0 (pg_turbovec's relfile mmap was
// deleted that release) and has been removed per the documented
// one-minor deprecation window. See CHANGELOG.md.

/// Iterative-scan mode, modelled on pgvector's `hnsw.iterative_scan`.
///
/// * `Off` (**default since v1.20.1** — see the perf note below) —
///   single fixed-`search_k` batch (pre-v1.8.0 behaviour).
///   `amgettuple` returns false as soon as that batch drains, which
///   under-returns under a selective `WHERE` filter + `ORDER BY dist
///   LIMIT k`.
/// * `RelaxedOrder` — when the batch drains and the executor asks
///   for more, re-run the turbovec search with a doubled `k` and
///   feed the new candidates, capped by [`MAX_SCAN_TUPLES`]. Results
///   across refill batches are only approximately distance-ordered;
///   the executor's reorder queue (`xs_recheckorderby = true`)
///   restores exact per-tuple ordering. Opt in for selective
///   `WHERE` filters where `off` under-returns.
///
/// # Why the default flipped in v1.20.1 (critical perf fix, no wire
/// change)
///
/// Because we advertise `f64::NEG_INFINITY` as every tuple's
/// order-by value (opclass-agnostic safety; see the comment at the
/// `xs_orderbyvals` write site in `index/scan.rs`), PostgreSQL's
/// `IndexNextWithReorder` (`nodeIndexscan.c`) can *never* prove a
/// tuple is `was_exact`, so it can never pop its reorder queue
/// early — it keeps calling `amgettuple` until the AM itself
/// signals end-of-scan. Under the old default (`RelaxedOrder`),
/// that meant the AM's OWN iterative-widening schedule
/// (`max_probes`, doubling `k` up to [`MAX_SCAN_TUPLES`] = 20,000)
/// ran to completion on **every** `ORDER BY dist LIMIT n` query,
/// no matter how small `n` was — the executor's `LIMIT` node never
/// gets a chance to short-circuit the AM because index AMs aren't
/// LIMIT-aware in the `amgettuple` API (a general PG constraint, not
/// specific to us). Measured on SIFT-1M/128d IVF: **~2 ms with `off`
/// vs ~900 ms with the old default `relaxed_order`** — a 450×
/// regression paid by every default-configuration KNN query since
/// `relaxed_order` first shipped (v1.8.0). Every prior pg_turbovec
/// benchmark in this repo explicitly set `turbovec.iterative_scan =
/// off`, which is why this went undetected until a benchmark frontier
/// run used the untouched default. `off` is safe as the default
/// because it matches pgvector's own `hnsw.iterative_scan` default
/// and only under-returns on a *selective* `WHERE` filter (rare, and
/// the fully-tested opt-in `relaxed_order` path handles it). This is
/// a scan-side behaviour fix — the wire format and SQL surface are
/// untouched, so it ships as a patch release per the versioning
/// policy.
#[derive(Copy, Clone, Debug, PartialEq, Eq, PostgresGucEnum)]
pub enum IterativeScanMode {
    #[name = c"off"]
    Off,
    #[name = c"relaxed_order"]
    RelaxedOrder,
}

pub static ITERATIVE_SCAN: GucSetting<IterativeScanMode> =
    GucSetting::<IterativeScanMode>::new(IterativeScanMode::Off);

/// Hard ceiling on the total number of candidates a single scan may
/// examine when iterative refill is enabled. Matches pgvector's
/// `hnsw.max_scan_tuples` default of 20000.
pub static MAX_SCAN_TUPLES: GucSetting<i32> = GucSetting::<i32>::new(20_000);

/// v2.17.0 filter column: the most heap rows a filter-column lookup may
/// collect before the scan gives up narrowing and lets the executor
/// post-filter (`index/filter.rs`).  Bounds the per-scan TID set (8 bytes
/// plus hash overhead per row) on a filter that matches most of the table,
/// where narrowing buys little anyway.
pub static FILTER_MAX_MATCHES: GucSetting<i32> = GucSetting::<i32>::new(1_000_000);

/// v2.17.0 filter column: a filtered scan whose matches number at most this
/// many scores and exactly reranks all of them (recall 1.0, `exact` mode in
/// `turbovec.last_filter_mode()`); more matches are masked into the kernel
/// with IVF probes widened by 1/selectivity (`masked`).  The rerank costs a
/// heap fetch and an exact distance per match, so this bounds that cost.
pub static FILTER_EXACT_MAX: GucSetting<i32> = GucSetting::<i32>::new(1024);

/// Parity gap #2 (v1.8.0): caps the rayon thread pool `ambuild`
/// uses for the CPU-heavy quantize + SIMD-repack phases. turbovec's
/// `encode` and `pack::repack` are embarrassingly parallel per-row,
/// and pgvector parallelises its HNSW/IVFFlat builds across
/// `max_parallel_maintenance_workers`; this GUC is pg_turbovec's
/// equivalent knob.
///
/// `0` (the default) means "derive from `max_parallel_maintenance_workers`":
/// `ambuild` uses `max_parallel_maintenance_workers + 1` threads (the
/// leader plus its worker budget), matching how PG accounts a parallel
/// maintenance op. A positive value pins the pool size directly.
///
/// This does NOT change the on-disk bytes: rayon's parallel iterators
/// write each row's codes/scales to a fixed output index, so the
/// result is independent of thread count. The heap scan stays serial,
/// so slot ordering and the TQ+ calibration source (the first chunk)
/// are identical to a single-threaded build. The byte-for-byte
/// equality is asserted by the `build_parts_are_pool_size_invariant`
/// unit test; query-level equivalence by the
/// `parallel_build_matches_serial_query` `#[pg_test]`.
pub static BUILD_PARALLELISM: GucSetting<i32> = GucSetting::<i32>::new(0);

/// IVF coarse-centroid trainer. `true` (the default) trains cells with
/// e-means (Bessa et al., Meta FAIR, arXiv 2611.09501, 2026): mini-batch
/// EMA k-means with scaling-law batch/step, cosine annealing, and
/// dead-cluster revival, via `turbovec::cluster::cluster_emeans`.
/// `false` falls back to classic k-means++-seeded Lloyd
/// (`cluster_lloyd`). e-means trains ~5x faster and, measured on SIFT1M
/// IVF recall@10, lands slightly HIGHER recall than Lloyd-25 at matched
/// probes (k=256: 0.959 vs 0.936; k=1024: 0.987 vs 0.976), despite a
/// marginally higher quantization MSE. A build-time choice only: it
/// changes the trained centroids (and therefore the on-disk bytes of a
/// NEW build), never the wire format or the scan path. Both trainers
/// are byte-deterministic for a given sample + `lists`.
pub static IVF_USE_EMEANS: GucSetting<bool> = GucSetting::<bool>::new(true);

/// Epoch budget for the e-means IVF trainer (one epoch = one pass over
/// the training sample). The paper's sweet spot is a handful of epochs;
/// 4 is the default. More epochs cost build time with diminishing
/// recall return. Ignored when `turbovec.ivf_use_emeans` is off.
pub static IVF_EMEANS_EPOCHS: GucSetting<i32> = GucSetting::<i32>::new(4);

/// Phase G-2d(a): number of partitions/shards for the parallel
/// (partition -> build shards -> stitch) graph-kind build
///. Single-pass Vamana is
/// inherently serial (each node's greedy search navigates the graph
/// every prior insertion left, and the per-hop candidate batches are
/// too small to amortise rayon fork-join — the measured G-2c finding),
/// so it does not scale to 5M+ rows (>2.5h, incomplete — the G-2d gate
/// couldn't run). The partitioned build is embarrassingly parallel:
/// split the shuffled insertion order into `P` contiguous shards,
/// build each shard's sub-graph IN PARALLEL, then a cross-shard
/// refinement pass stitches them into one navigable graph.
///
/// `0`/`1` force the single-pass [`crate::index::graph::build_vamana`]
/// (the reference build, kept intact for small corpora + determinism
/// debugging). `auto` (the default) derives `P` from the corpus size:
/// single-pass below
/// [`crate::index::graph::GRAPH_PARTITION_MIN_ROWS`], else
/// `P = clamp(n / GRAPH_TARGET_SHARD_ROWS, 2, pool * K)` so each
/// shard's single-pass build is minutes not hours. A positive `N`
/// forces exactly `N` shards (still falling back to single-pass if `N
/// <= 1` or the corpus is too small to shard).
///
/// No wire-format change: the partitioned build emits the SAME on-disk
/// CSR shape the single-pass build does. Deterministic for a fixed
/// (corpus, seed, P) — the partition assignment, per-shard builds
/// (index-ordered `par_iter` collect) and the stitch (fixed id order,
/// staged-then-applied writes) are all functions of the input, not
/// thread scheduling. See [`graph_build_partitions_decide`].
pub static GRAPH_BUILD_PARTITIONS: GucSetting<i32> = GucSetting::<i32>::new(-1);

/// Scan-time beam width (`ef_search`) for the graph index kind — the
/// graph's recall/latency dial, the direct analogue of
/// `hnsw.ef_search` / `turbovec.probes`.
///
/// `0` (the default) = auto =
/// [`crate::index::graph::GRAPH_SCAN_EF_DEFAULT`]; a positive `N`
/// pins the beam at `N`. Always clamped up to the query's candidate
/// count (a beam narrower than the candidate count cannot fill it)
/// and down to the live corpus size.
///
/// **Why this is its own knob (v2.2.0).** Through v2.1.0 the beam was
/// `(k * 4).max(64)`, i.e. a function of the candidate count
/// `scan.rs` computed — which meant `turbovec.hi_dim_rerank = auto`
/// (whose actual job is widening the flat/IVF *exact-rerank window*
/// for `dim >= 256`) silently set the graph's beam as a SIDE EFFECT.
/// The visible symptom was an inverted recall "cliff": with
/// `hi_dim_rerank = auto` the graph's WORST recall was at LOW dim
/// (128d R@10 0.720, because 128d is below the rerank threshold so
/// the beam stayed at the 64 floor) while 384/512d looked great
/// (0.99/1.00, because the inflated candidate count multiplied the
/// beam up); with `hi_dim_rerank = off` recall collapsed at EVERY dim
/// (~0.40). Recall was never dim-dependent at all — it was
/// beam-dependent, and the beam was being set by an unrelated knob.
/// Making it absolute and explicit fixes both halves.
pub static GRAPH_EF: GucSetting<i32> = GucSetting::<i32>::new(0);

/// Live-GUC entry: resolve the graph kind's scan-time beam width for
/// a query asking for `k` candidates against an `n`-row graph.
/// Factored through the pure [`graph_scan_ef_decide`] so the policy is
/// unit-testable without a live GUC.
pub fn graph_scan_ef(k: usize, n: usize) -> usize {
    graph_scan_ef_decide(GRAPH_EF.get(), k, n)
}

/// Pure decision for [`graph_scan_ef`]. `setting` is the raw
/// `turbovec.graph_ef` value: `<= 0` = auto
/// ([`crate::index::graph::GRAPH_SCAN_EF_DEFAULT`]), `N > 0` = pin the
/// beam at `N`. The result is clamped to `[k, n]` (never narrower
/// than the candidate count it must fill, never wider than the
/// corpus) — except for `n == 0`, where it is 0.
pub fn graph_scan_ef_decide(setting: i32, k: usize, n: usize) -> usize {
    let want = if setting > 0 {
        setting as usize
    } else {
        crate::index::graph::GRAPH_SCAN_EF_DEFAULT
    };
    want.max(k).min(n)
}

/// IVF fine-scan intra-query parallelism (item #2 of the IVF-scaling
/// work). The IVF out-of-core scan gathers the probed cells into one
/// compact contiguous code buffer on the backend thread, then fine-
/// scans it. At high dim and high `probes` that fine-scan is the
/// dominant per-query cost (e.g. GIST-960d, ~64k vectors at
/// probes=64) and it runs SINGLE-THREADED in one backend on one core.
/// The compact buffer is a plain `&[u8]` of contiguous rows, so the
/// scan splits it into `T` disjoint row chunks, runs the SIMD LUT
/// top-`k` per chunk in a bounded rayon pool (pure compute over owned
/// bytes — no buffer-manager / catalog / `pg_sys` access inside the
/// threads; the gather already ran on the backend thread), then
/// merges the `T` local top-`k` heaps into the global top-`k`.
///
/// Because the merge unions per-chunk top-`k` lists (a true top-`k`
/// row is always in its own chunk's top-`k`), the returned top-`k`
/// SET is identical to a serial scan of the same compact rows; the
/// executor's reorder queue (`xs_recheckorderby`) re-ranks by exact
/// distance regardless, so tie order at the k-th boundary is immaterial.
/// Asserted by `ivf_parallel_scan_matches_serial`.
///
/// **Values:** `1` = serial (no fan-out); `>1` = pin the chunk/thread
/// count; `0` (the default) = auto. **Since 2.14.0 auto resolves to 1**
/// (one core per query) — Phase S1 of the scale roadmap
/// (`docs/SCALE_PLAN.md`). The old auto was `min(cores, 4)`, which cut
/// single-query latency but, under pooled high concurrency, let ~N
/// concurrent queries × 4 threads oversubscribe the host and collapse
/// aggregate QPS (the measured oversubscription collapse,
/// `.agent/notes/SCALE_RESEARCH_concurrency.md` §1). One core per query is
/// the throughput-optimal default for the stated target market (thousands
/// of pooled clients); multi-thread is now an **explicit low-concurrency
/// latency knob** — set it to the core count for single-query latency,
/// e.g. `SET turbovec.scan_parallelism = 8`. `1` is the default and
/// means serial.
///
/// **Since 2.13.0 it bounds every scan kind**, not just this out-of-core
/// fine-scan: flat, whole-load IVF, ColBERT's ANN stage and 1-bit searches
/// run on the same per-backend pool ([`scan_threads`],
/// `cache::ScanHandle::search`). It still has no effect on `ambuild` (that
/// is `turbovec.build_parallelism`). Never touches the wire format; this
/// is a pure scan-time compute knob.
pub static SCAN_PARALLELISM: GucSetting<i32> = GucSetting::<i32>::new(0);

/// Below this many compact rows the per-thread top-k + merge overhead
/// swamps the parallel IVF fine-scan; keep it serial. Used by
/// [`resolve_scan_parallelism`] to cap the chunk count so a tiny
/// compact set is never split into thread-startup-dominated slivers.
const MIN_ROWS_PER_SCAN_CHUNK: usize = 2048;

/// Resolve the IVF fine-scan chunk/thread count for a compact scan of
/// `n_compact` rows. `1` (or a compact set too small to bother
/// splitting) means run inline/serial. Auto (`0`) resolves to 1 since
/// 2.14.0 (Phase S1, [`scan_threads`]); an explicit `>1` is still
/// capped by a floor of [`MIN_ROWS_PER_SCAN_CHUNK`] rows per chunk so
/// a tiny compact set isn't split into thread-startup-dominated
/// slivers.
pub fn resolve_scan_parallelism(n_compact: usize) -> usize {
    cap_scan_chunks(scan_threads(), n_compact)
}

/// Threads one query's scan may use, from `turbovec.scan_parallelism`:
/// the configured value, or for `0` (auto) **1** since 2.14.0 (Phase S1,
/// one core per query). Applies to every scan kind since 2.13.0
/// (flat, whole-load IVF, out-of-core IVF, ColBERT's ANN stage, 1-bit).
/// Before 2.13.0 only the out-of-core IVF fine-scan was bounded, and flat
/// and whole-load IVF ran each query on rayon's global pool, one thread
/// per core: measured on a 96-vCPU host, ~100 CPU-ms per 7 ms query, ~58%
/// of it work-stealing bookkeeping. 2.13.0 bounded them to `min(cores, 4)`;
/// S1 (2.14.0) drops the auto default to 1, because under pooled
/// concurrency ~N concurrent queries × 4 threads oversubscribe the host
/// and collapse aggregate QPS — one core per query is throughput-optimal
/// for the target market. Multi-thread stays an explicit latency knob
/// (`SET turbovec.scan_parallelism = <cores>`). The out-of-core path
/// additionally caps an explicit value by its rows-per-chunk floor
/// ([`resolve_scan_parallelism`]); the whole-index paths leave the split
/// to turbovec, which runs serially below 1,024 blocks.
pub fn scan_threads() -> usize {
    // Plain `#[test]`s run in the cargo test harness, not a backend, on many
    // threads at once; pgrx allows a GUC read from only one thread per
    // process, so they would panic here. They get the auto value. (The
    // extension `.so` that `#[pg_test]`s run in is not built with
    // `cfg(test)`; `flat_scan_threads_are_bounded_by_scan_parallelism`
    // asserts this reads the real GUC there.)
    #[cfg(test)]
    let configured = 0;
    #[cfg(not(test))]
    let configured = SCAN_PARALLELISM.get();
    if configured > 0 {
        configured as usize
    } else {
        // S1 (one core per query): auto = 1, independent of core count.
        // The old `min(cores, 4)` oversubscribed under pooled concurrency.
        1
    }
}

/// Cap the desired chunk count `want` by how many chunks the compact
/// set can usefully sustain (at least [`MIN_ROWS_PER_SCAN_CHUNK`] rows
/// each), never below 1. Factored out of [`resolve_scan_parallelism`]
/// so the boundary math is unit-testable without a live GUC.
fn cap_scan_chunks(want: usize, n_compact: usize) -> usize {
    let by_rows = n_compact / MIN_ROWS_PER_SCAN_CHUNK;
    want.min(by_rows).max(1)
}

/// Phase C operator-path allowlist: a pre-materialized id-set the
/// user `SET`s before an `ORDER BY emb <=> q LIMIT k` query to
/// restrict the scan to those rows — the operator-path analogue of
/// `turbovec.knn(..., allowed => ...)`. CSV of **heap TIDs** encoded
/// as bigint (`(block << 32) | offset`, the
/// `pgrx::itemptr::item_pointer_to_u64` layout). The index AM keys
/// every vector by its heap TID (it never sees a heap `id` column),
/// so the allowlist is in TID space; callers materialize it from
/// `ctid` (see docs/FILTERING.md § 3.5). Whitespace is tolerated;
/// empty tokens are ignored. Empty / unset (the default `""`) =
/// unfiltered = exact prior behaviour, zero hot-path cost.
///
/// The scan parses this ONCE per scan into a `HashSet<u64>` and ANDs
/// a by-slot bool into the slot mask before `search_masked`, so the
/// blocked kernel's 32-vector block-skip applies (the in-kernel
/// pushdown, on BOTH flat and IVF indexes; IVF-aware: the skip is
/// scoped to probed cells AND the allowlist). This is still a
/// pre-materialized id-set channel, NOT arbitrary-`WHERE` pushdown:
/// the AM never interprets scan keys. A non-integer token ERRORs the
/// scan clearly. Modelled as a string GUC (pgrx 0.17
/// `define_string_guc`), `GucContext::Userset` so it's a per-session
/// knob `SET`/`RESET` around the query.
pub static ALLOWLIST: GucSetting<Option<CString>> = GucSetting::<Option<CString>>::new(None);

/// Register all `turbovec.*` GUCs with PostgreSQL.
///
/// Called from `_PG_init`. Safe to call exactly once per backend.
pub fn register_gucs() {
    GucRegistry::define_int_guc(
        c_str(b"turbovec.bit_width_default\0"),
        c_str(b"Default bit width for turbovec indexes (2, 3, or 4).\0"),
        c_str(
            b"Number of bits per coordinate used by the TurboQuant scalar quantizer when an index is created without an explicit `bit_width` reloption. Lower values save memory at the cost of recall. NOTE: the name is `turbovec.bit_width_default`, not `turbovec.bit_width` -- PostgreSQL silently accepts `SET turbovec.<anything>` as a no-op placeholder custom GUC if it doesn't match a name this extension actually registered, so a typo'd `SET turbovec.bit_width = N` does not error and does not change anything (a benchmark driver hit exactly this once; see CHANGELOG.md's v1.21.0 Phase G-1 entry). To override bit width at index-creation time use the `bit_width` INDEX RELOPTION instead: `CREATE INDEX ... WITH (bit_width = N)`.\0",
        ),
        &BIT_WIDTH_DEFAULT,
        2,
        4,
        GucContext::Userset,
        GucFlags::default(),
    );

    GucRegistry::define_int_guc(
        c_str(b"turbovec.cache_size_mb\0"),
        c_str(b"Backend-local cache size for materialised turbovec indexes (MiB).\0"),
        c_str(
            b"Each backend keeps recently scanned turbovec indexes in memory. When this cap is exceeded the LRU entries are evicted. Set to 0 to disable caching (forces a rebuild on every scan).\0",
        ),
        &CACHE_SIZE_MB,
        0,
        65_536,
        GucContext::Userset,
        GucFlags::default(),
    );

    GucRegistry::define_bool_guc(
        c_str(b"turbovec.warn_on_rebuild\0"),
        c_str(b"Emit a NOTICE when a turbovec index is materialised from the heap.\0"),
        c_str(
            b"Phase 2 turbovec indexes are rebuilt from the heap on first use after a server restart. Setting this on surfaces those events so operators can decide whether to issue an explicit REINDEX.\0",
        ),
        &WARN_ON_REBUILD,
        GucContext::Userset,
        GucFlags::default(),
    );

    GucRegistry::define_bool_guc(
        c_str(b"turbovec.normalize_on_insert\0"),
        c_str(b"Unit-normalise vectors before adding them to a turbovec index.\0"),
        c_str(
            b"TurboQuant assumes unit-norm inputs; with this on (the default) we apply that normalisation transparently. Turn off only if you have a calibrated upstream that already emits unit vectors.\0",
        ),
        &NORMALIZE_ON_INSERT,
        GucContext::Userset,
        GucFlags::default(),
    );

    GucRegistry::define_int_guc(
        c_str(b"turbovec.search_k\0"),
        c_str(b"Max candidates to fetch from the index per scan (default 32).\0"),
        c_str(
            b"The kernel ranks all corpus rows; this caps how many top-scoring candidates the index returns from one amgettuple sweep. The executor then drains them under LIMIT, re-ranking by exact distance (xs_recheckorderby). Latency scales with this count: every returned candidate costs a heap-tuple fetch + an exact full-precision distance recompute in the reorder queue, which is the dominant per-query cost (the IVF scan itself is a minority of the time). The recall-vs-search_k frontier (benches/results/searchk_recall_frontier_*.json) shows recall@10 PLATEAUS by ~search_k=25 -- 25/50/100/200 give identical recall -- so the pre-v1.18 default of 100 over-provisioned the recheck ~3x for no recall gain. The default is now 32 (above the recall plateau with margin, ~3x less recheck work). RAISE it when your query's LIMIT exceeds ~20 (you need at least LIMIT candidates), or to push recall on a hard corpus; LOWER it (toward 16) for the lowest latency on small-LIMIT queries that accept slightly worse recall. Composes with turbovec.oversample (which widens the candidate set) and iterative_scan (which grows search_k on refill).\0",
        ),
        &SEARCH_K,
        1,
        100_000,
        GucContext::Userset,
        GucFlags::default(),
    );

    GucRegistry::define_int_guc(
        c_str(b"turbovec.probes\0"),
        c_str(b"IVF cells to scan per query (default 16); ignored by flat indexes.\0"),
        c_str(
            b"For an index built WITH (lists = N), amgettuple coarse-searches the N cell centroids, picks the `probes` nearest cells, and fine-searches only those cells' contiguous code ranges. This is the IVF latency/recall dial (analogous to ivfflat.probes / hnsw.ef_search): lower = faster, lower recall; higher = slower, higher recall. probes >= lists reduces to the exact flat scan. Clamped to [1, lists] at scan time. No effect on flat (lists = 0) or vacuum-degraded indexes, which always scan the whole corpus.\0",
        ),
        &PROBES,
        1,
        65_536,
        GucContext::Userset,
        GucFlags::default(),
    );

    GucRegistry::define_int_guc(
        c_str(b"turbovec.max_probes\0"),
        c_str(b"IVF iterative-scan cap on probe-set widening (default 64); ignored by flat indexes.\0"),
        c_str(
            b"For an index built WITH (lists = N) under turbovec.iterative_scan = relaxed_order, when the currently-probed cells drain and the executor still wants tuples, the refill WIDENS the probe set (probes, 2*probes, 4*probes, ...) and re-runs the cell-restricted search, recovering true neighbours whose cell was not in the initial `probes` nearest set. This is the IVF analogue of ivfflat.max_probes: it caps that widening at min(max_probes, lists). Clamped to lists at scan time. No effect on flat (lists = 0) or vacuum-degraded indexes (no cells to widen; they keep the k-growth refill). turbovec.max_scan_tuples still caps total candidate work.\0",
        ),
        &MAX_PROBES,
        1,
        65_536,
        GucContext::Userset,
        GucFlags::default(),
    );

    GucRegistry::define_int_guc(
        c_str(b"turbovec.ivf_max_delta_pct\0"),
        c_str(b"Largest IVF append region, as a percent of cell-partitioned rows, searched exhaustively before degrading to flat (default 10; 0 disables).\0"),
        c_str(
            b"An aminsert cannot place a row into its IVF cell without an O(n) reshuffle, so appended rows land at the tail, outside every cell. Before Phase Z5 the first insert discarded the cell layout and the index became an O(n) flat scan until REINDEX. It now keeps the cells and additionally sweeps the tail: the sweep is EXHAUSTIVE, so results stay exact, and its cost is linear in the tail's size. This GUC bounds that size as a percent of the cell-partitioned row count; past the bound the index degrades to flat exactly as before (reported via turbovec.index_is_degraded and turbovec.index_degradation). 0 disables the delta entirely, restoring pre-Z5 behaviour. Raising it trades scan latency for a longer interval between REINDEXes. No effect on flat (lists = 0) indexes.\0",
        ),
        &IVF_MAX_DELTA_PCT,
        0,
        100,
        GucContext::Userset,
        GucFlags::default(),
    );

    GucRegistry::define_enum_guc(
        c_str(b"turbovec.out_of_core\0"),
        c_str(b"Serve large IVF indexes cell-scoped so an index larger than RAM can be queried (off | auto | on; default auto).\0"),
        c_str(
            b"Controls out-of-core IVF serving. auto (the default) serves an IVF index (built WITH (lists > 0)) cell-scoped ONLY when its codes are large relative to turbovec.cache_size_mb (codes > 0.5 * cache_size_mb): the backend then caches only bounded metadata (coarse centroids, cell directory, rotation, codebook, per-slot scales/ids) and per query gathers only the probed cells' contiguous code ranges through PostgreSQL's buffer manager into a compact throwaway sub-index, so the per-backend resident set is O(probes * cell_size) instead of O(n) and a >RAM IVF index can be served (only the probed cells' pages are read; the buffer manager + OS cache hold hot pages, cold pages are read on demand). An IVF index that fits the cache budget loads whole under auto (no per-query gather/reblock cost). on forces cell-scoped regardless of size (pays the per-query reblock tax even on small indexes); off forces the whole-index load into a per-backend Arc (lowest warm latency, O(n) resident, must fit in RAM). No effect on flat (lists = 0) or vacuum-degraded indexes (no cells to scope; always O(n)-resident \xe2\x80\x94 use IVF for >RAM), nor on the post-insert / dirty-fallback paths. Results are identical to the whole-load IVF path.\0",
        ),
        &OUT_OF_CORE,
        GucContext::Userset,
        GucFlags::default(),
    );

    GucRegistry::define_enum_guc(
        c_str(b"turbovec.coarse_graph\0"),
        c_str(b"Navigate an in-memory centroid graph for IVF coarse-cell selection instead of a linear scan (off | auto | on; default auto).\0"),
        c_str(
            b"Phase G-1: IVF coarse-cell selection (coarse_probe) can navigate a small fixed-out-degree graph over the coarse centroids (a Vamana/HNSW-lite greedy beam search) instead of scoring every centroid. The graph is built ONCE PER BACKEND, IN-MEMORY, from the already-persisted coarse centroids -- it is never written to the relfile, so this is purely additive (no wire-format change, no REINDEX). auto (the default) builds/uses the graph only when lists is large enough that the linear scan's O(lists*dim) cost is worth avoiding; below that threshold the plain scan is already cheap and a graph's build + per-query overhead isn't worth paying. on forces the graph regardless of lists (mostly for testing); off always uses the exact linear scan. The graph search returns the same (nprobe nearest cells, ascending distance, deterministic tie-break) contract as the linear scan and is verified to match or exceed its recall at matched probes.\0",
        ),
        &COARSE_GRAPH,
        GucContext::Userset,
        GucFlags::default(),
    );

    GucRegistry::define_enum_guc(
        c_str(b"turbovec.hi_dim_rerank\0"),
        c_str(b"Auto-widen the exact-L2 rerank candidate window for high-dimension indexes (off | auto | on; default auto).\0"),
        c_str(
            b"Gap-B fix. At high dimension the lossy quantized score is noisy enough that a true nearest neighbour often sits at rank ~200-800 WITHIN the probed cells, below a small search_k -- so end-to-end recall caps well below the retrieval ceiling (e.g. GIST-1M/960d ~0.86). This is an in-cell quantized-RANKING loss, NOT a retrieval one (the true NNs ARE in the probed cells; measured cell recall 0.98-0.996 at probes 64-128). The cure is scan-side only: fetch a WIDER candidate set so the executor's exact-L2 reorder-queue recheck (xs_recheckorderby) re-ranks enough survivors to recover the true top-k -- measured to lift an SQ4 analog from R@10=0.666 to 0.978 at 960-dim by reranking ~800 candidates. This must not blanket-widen: at low dim recall already plateaus by search_k~=25, so widening there is pure latency tax. auto (the default) therefore applies a candidate floor ONLY for indexes with dim >= 256 (or any 1-bit index), and only ever RAISES the count -- an explicit search_k/oversample override past the floor always wins. Since 2.14.0 (Phase S4) that floor is a function of the REQUESTED k, not the index dim: clamp(ceil(search_k*oversample) * turbovec.rerank_multiplier, 64..=1024) (was clamp(dim, 256..=1024)). on applies the floor regardless of dim; off honours search_k/oversample exactly (pre-fix behaviour). No wire-format change, no REINDEX; identical result set to setting search_k/oversample by hand to the same candidate count.\0",
        ),
        &HI_DIM_RERANK,
        GucContext::Userset,
        GucFlags::default(),
    );

    // REMOVED (v1.22.0): `turbovec.mmap_static_blocked` was a
    // deprecated no-op since v1.19.0 (pg_turbovec stopped mmapping
    // the relfile that release) and has now been removed per the
    // documented one-minor deprecation window. `SET
    // turbovec.mmap_static_blocked = ...` now errors like any other
    // unknown GUC. See CHANGELOG.md and docs/BUFFER_CACHE_ONLY_DESIGN.md.

    GucRegistry::define_enum_guc(
        c_str(b"turbovec.iterative_scan\0"),
        c_str(b"Iterative index scan mode (off | relaxed_order).\0"),
        c_str(
            b"When relaxed_order, amgettuple re-runs the search with a doubled k and feeds new candidates if the executor exhausts the current batch under a selective WHERE filter + ORDER BY dist LIMIT k, capped by turbovec.max_scan_tuples. off (the default since v1.20.1) restores the single-batch behaviour -- the reorder queue can never pop a tuple early when the AM advertises NEG_INFINITY, so relaxed_order otherwise drove the full iterative-refill schedule to completion on every ORDER BY ... LIMIT regardless of LIMIT size (a large latency tax; see docs/UPGRADING.md). Set relaxed_order only if you specifically want the doubled-k refill under a selective filter. The reorder queue already restores exact ordering on top of either mode.\0",
        ),
        &ITERATIVE_SCAN,
        GucContext::Userset,
        GucFlags::default(),
    );

    GucRegistry::define_int_guc(
        c_str(b"turbovec.max_scan_tuples\0"),
        c_str(b"Max candidates examined per iterative scan (default 20000).\0"),
        c_str(
            b"Hard ceiling on the total number of candidates a single iterative scan may examine before returning false. Matches pgvector's hnsw.max_scan_tuples. Only consulted when turbovec.iterative_scan != off. Raise for very selective filters over large indexes; lower to bound worst-case scan work.\0",
        ),
        &MAX_SCAN_TUPLES,
        1,
        10_000_000,
        GucContext::Userset,
        GucFlags::default(),
    );

    GucRegistry::define_int_guc(
        c_str(b"turbovec.filter_max_matches\0"),
        c_str(b"Max rows a filter-column lookup collects before falling back to post-filtering (default 1000000).\0"),
        c_str(
            b"A turbovec index with a filter column (CREATE INDEX ... USING turbovec (emb, col)) narrows the vector search to the rows matching WHERE col = v, looked up in a btree on col. Past this many matches the scan stops narrowing and the executor filters after the vector search instead, bounding the per-scan memory.\0",
        ),
        &FILTER_MAX_MATCHES,
        1,
        i32::MAX,
        GucContext::Userset,
        GucFlags::default(),
    );

    GucRegistry::define_int_guc(
        c_str(b"turbovec.filter_exact_max\0"),
        c_str(b"Max filter-column matches scored and reranked exactly (recall 1.0) (default 1024).\0"),
        c_str(
            b"A filtered scan (CREATE INDEX ... USING turbovec (emb, col), WHERE col = v) whose matches number at most this many scores all of them and reranks them exactly against the heap, so the filtered top-k is exact. Above it the matches are masked into the vector search and IVF probes widen by 1/selectivity. Each exact candidate costs a heap fetch and a distance; raise for exactness on larger filters, lower to bound that cost.\0",
        ),
        &FILTER_EXACT_MAX,
        0,
        10_000_000,
        GucContext::Userset,
        GucFlags::default(),
    );

    GucRegistry::define_float_guc(
        c_str(b"turbovec.oversample\0"),
        c_str(b"Quantized-candidate oversampling multiplier for tunable recall (default 1.0).\0"),
        c_str(
            b"The scan fetches ceil(search_k * oversample) candidates ranked by the lossy quantized distance, then the executor's reorder queue (xs_recheckorderby) re-ranks them by exact full-precision distance and the LIMIT trims to the true top-k. Widening the candidate set recovers true neighbours the quantized ranking placed just outside search_k, turning quantization from a fixed accuracy point into a tunable recall frontier (matches Qdrant oversampling / VectorChord rerank). 1.0 (the default) is the pre-feature behaviour. Composes with iterative_scan: this sets the initial k, iterative refill grows it from there. Latency scales roughly linearly with the candidate count.\0",
        ),
        &OVERSAMPLE,
        1.0,
        100.0,
        GucContext::Userset,
        GucFlags::default(),
    );

    GucRegistry::define_float_guc(
        c_str(b"turbovec.rerank_multiplier\0"),
        c_str(b"Exact-rerank candidate window as a multiple of the requested k (default 16.0).\0"),
        c_str(
            b"S4. When turbovec.hi_dim_rerank engages (high-dim or 1-bit indexes), the scan widens the exact-L2 reorder-queue recheck beyond the user's search_k*oversample so the executor re-ranks enough quantized survivors to recover the true top-k (Gap-B). Before 2.13 that window was floored at clamp(dim, 256..=1024) -- a function of the index dimension, so a search_k=32 / LIMIT 10 query at 1024-d exact-rechecked ~1024 heap tuples no matter how few rows it asked for, the single biggest per-query CPU term. This knob makes the window a function of the REQUESTED k instead: the floor is clamp(ceil(search_k*oversample) * rerank_multiplier, 64..=1024). Default 16.0 (search_k=32 => a 512-candidate rerank window), measured recall@10-neutral (mean and min 1.000) at 1024-d vs the old ~1024 window while HALVING the per-query exact rechecks (48ms -> 24ms at scan_parallelism=1 on a clustered 20k x 1024-d corpus). Raise it toward the old behaviour for more recall head-room, lower it for less CPU; hi_dim_rerank=off disables the widening entirely and honours search_k/oversample exactly. Changes only the candidate COUNT, never the scoring kernels (bit-identical), so it is a recall/latency trade, not a wire change -- no REINDEX.\0",
        ),
        &RERANK_MULTIPLIER,
        1.0,
        1024.0,
        GucContext::Userset,
        GucFlags::default(),
    );

    GucRegistry::define_int_guc(
        c_str(b"turbovec.build_parallelism\0"),
        c_str(b"OS threads used to quantize + repack vectors during CREATE INDEX / REINDEX (0 = auto).\0"),
        c_str(
            b"ambuild's encode and SIMD-repack phases are embarrassingly parallel per vector. This caps the rayon thread pool sizing those phases. 0 (the default) derives the pool size from max_parallel_maintenance_workers + 1 (leader + worker budget). A positive value pins the thread count. The on-disk index bytes are identical regardless of this value. NOTE: this is also a MEMORY knob, not only a speed knob \xe2\x80\x94 the GEMM kernels allocate thread-local packing buffers, measured at ~0.27 GiB per thread on a 2M x 1024-d IVF build (16 threads 16.24 GiB vs 1 thread 12.16 GiB peak private). Lower it if CREATE INDEX is memory-constrained; maintenance_work_mem does NOT bound this.\0",
        ),
        &BUILD_PARALLELISM,
        0,
        128,
        GucContext::Userset,
        GucFlags::default(),
    );

    GucRegistry::define_int_guc(
        c_str(b"turbovec.graph_build_partitions\0"),
        c_str(b"Shards for the parallel graph-kind build: -1 = auto, 0/1 = single-pass, N = force N shards.\0"),
        c_str(
            b"Phase G-2d(a). The single-pass Vamana graph build is inherently serial (each node's greedy search navigates the graph every prior insertion left) and does not scale to millions of rows. This partitioned build splits the shuffled insertion order into P contiguous shards, builds each shard's sub-graph in parallel across turbovec.build_parallelism's pool, then a cross-shard refinement pass stitches them into one navigable graph. -1 (the default) derives P from the corpus size (single-pass below a threshold, else clamp(n / target_shard_rows, 2, pool*4)); 0 or 1 force the serial single-pass build (kept for small corpora and determinism debugging); a positive N forces N shards. Deterministic for a fixed (corpus, seed, P). The on-disk CSR bytes are the same shape a single-pass build emits (no wire change, no REINDEX) \xe2\x80\x94 only build wall-clock and the graph's exact adjacency change.\0",
        ),
        &GRAPH_BUILD_PARTITIONS,
        -1,
        4096,
        GucContext::Userset,
        GucFlags::default(),
    );

    GucRegistry::define_int_guc(
        c_str(b"turbovec.scan_parallelism\0"),
        c_str(b"OS threads one index scan may use (0 = auto = 1 one core per query; set to core count for single-query latency).\0"),
        c_str(
            b"The out-of-core IVF scan gathers the probed cells into one compact contiguous code buffer on the backend thread, then fine-scans it for the top-k. At high dim and high probes that fine-scan dominates single-query latency and runs single-threaded on one core; this GUC can split the compact rows into N disjoint chunks, run the SIMD LUT top-k per chunk in a bounded rayon pool (pure compute over owned bytes; no buffer-manager access inside threads), and merge the per-chunk top-k heaps into the global top-k. 1 = serial (no fan-out); a positive value pins the chunk/thread count; 0 (the default) = auto = 1 (one core per query) since 2.14.0 (Phase S1). The old auto was min(cores, 4): intra-query parallelism cuts single-query latency, but under pooled high concurrency ~N concurrent queries each fanning to several cores oversubscribe the host and collapse aggregate QPS, so one core per query is the throughput-optimal default for the pooled target market. For a latency-bound low-concurrency deployment set it to the core count (e.g. SET turbovec.scan_parallelism = 8). The returned top-k SET is identical regardless of thread count (the executor re-ranks by exact distance). Since 2.13.0 the same bound applies to every scan kind (flat, whole-load IVF, ColBERT, 1-bit), which before ran each query on one thread per core; it does not affect ambuild (that is turbovec.build_parallelism). Never changes on-disk bytes.\0",
        ),
        &SCAN_PARALLELISM,
        0,
        128,
        GucContext::Userset,
        GucFlags::default(),
    );

    GucRegistry::define_int_guc(
        c_str(b"turbovec.graph_ef\0"),
        c_str(b"Scan-time beam width (ef_search) for graph-kind indexes (0 = auto = 512).\0"),
        c_str(
            b"The graph kind's recall/latency dial, the direct analogue of hnsw.ef_search (and of turbovec.probes for IVF). A graph query is a greedy beam search: it keeps the `ef` best candidates seen so far and stops once the best unexpanded candidate can no longer improve that set, so `ef` is how much of the graph one query is allowed to explore. Higher = better recall, more scoring work per query; lower = faster, lower recall. 0 (the default) = auto = 512, chosen from the measured recall-vs-latency frontier at 1M scale on SIFT-128 and GIST-960 (R@10 is a pure function of the beam and plateaus by ~512 on both). Always clamped up to the query's candidate count (turbovec.search_k * oversample, and turbovec.hi_dim_rerank's floor where it applies -- a beam narrower than the candidate count could not fill it) and down to the live corpus size. This knob is ABSOLUTE and independent of the candidate count on purpose: through v2.1.0 the beam was (k * 4).max(64), so turbovec.hi_dim_rerank = auto (whose real job is the flat/IVF exact-rerank window at dim >= 256) set the graph's beam as a side effect, which showed up as an INVERTED recall cliff (128d, below the rerank threshold, was the WORST at R@10 0.720 while 512d looked perfect) and as a recall collapse at every dim with hi_dim_rerank = off. No effect on flat or IVF indexes, and never changes on-disk bytes -- this is a pure scan-time knob, so a graph index built by any 2.x binary honours it with no REINDEX.\0",
        ),
        &GRAPH_EF,
        0,
        1_000_000,
        GucContext::Userset,
        GucFlags::default(),
    );

    GucRegistry::define_string_guc(
        c_str(b"turbovec.allowlist\0"),
        c_str(b"Per-query allowlist of heap TIDs for ORDER BY scans (CSV of bigints; empty = unfiltered).\0"),
        c_str(
            b"A pre-materialized id-set the operator-path scan restricts to, the ORDER BY analogue of turbovec.knn(..., allowed). The index AM keys vectors by heap TID (it never sees a heap id column), so the allowlist is a CSV of heap TIDs encoded as bigint via (block << 32) | offset (the pgrx item_pointer_to_u64 layout); build it from ctid. SET it before an ORDER BY emb <=> q LIMIT k query and the scan returns only those rows, with the same in-kernel 32-vector-block short-circuit pushdown the knn() function gets, on both flat and IVF indexes (IVF-aware: scoped to probed cells AND the allowlist). Whitespace is tolerated; empty tokens are ignored; a non-integer token ERRORs the scan. Empty / unset (the default) is unfiltered with zero added cost. This is NOT arbitrary-WHERE pushdown: the AM never interprets scan keys, it only honours this pre-materialized TID set. RESET turbovec.allowlist after the query.\0",
        ),
        &ALLOWLIST,
        GucContext::Userset,
        GucFlags::default(),
    );

    GucRegistry::define_bool_guc(
        c_str(b"turbovec.ivf_use_emeans\0"),
        c_str(b"Train IVF coarse centroids with e-means (on) or classic Lloyd (off).\0"),
        c_str(
            b"When on (the default), `WITH (lists = N)` index builds train their coarse centroids with e-means (Bessa et al., Meta FAIR, arXiv 2611.09501): mini-batch EMA k-means with scaling-law batch/step, cosine annealing, and dead-cluster revival. e-means trains about 5x faster than the previous k-means++-seeded Lloyd and, measured on SIFT1M IVF recall@10 at matched probes, reaches slightly higher recall (k=256: 0.959 vs 0.936; k=1024: 0.987 vs 0.976). Set off to fall back to Lloyd. This is a build-time choice: it changes the trained centroids of a NEW build, never the wire format (stays v8) or the scan path, so existing indexes are unaffected and a REINDEX is optional. Both trainers are byte-deterministic for a given sample and `lists`.\0",
        ),
        &IVF_USE_EMEANS,
        GucContext::Userset,
        GucFlags::default(),
    );

    GucRegistry::define_int_guc(
        c_str(b"turbovec.ivf_emeans_epochs\0"),
        c_str(b"Epoch budget for the e-means IVF trainer (passes over the training sample).\0"),
        c_str(
            b"One epoch is one pass over the coarse-training sample. e-means reaches a lower loss than Lloyd in a handful of epochs; 4 is the default sweet spot. Higher values cost build time with diminishing recall return. Ignored when turbovec.ivf_use_emeans is off.\0",
        ),
        &IVF_EMEANS_EPOCHS,
        1,
        64,
        GucContext::Userset,
        GucFlags::default(),
    );
}

/// Const-fold a `&'static [u8]` containing a trailing NUL into a
/// `&'static CStr`. Pgrx 0.17 wants `&CStr` for GUC names.
#[inline]
const fn c_str(bytes: &'static [u8]) -> &'static CStr {
    match CStr::from_bytes_with_nul(bytes) {
        Ok(s) => s,
        Err(_) => panic!("missing trailing NUL in GUC string"),
    }
}

#[cfg(test)]
mod graph_ef_tests {
    use super::graph_scan_ef_decide;
    use crate::index::graph::GRAPH_SCAN_EF_DEFAULT;

    /// `0` (and any non-positive) = auto = the measured default beam.
    #[test]
    fn auto_uses_the_measured_default() {
        let n = 1_000_000;
        assert_eq!(graph_scan_ef_decide(0, 10, n), GRAPH_SCAN_EF_DEFAULT);
        assert_eq!(graph_scan_ef_decide(-1, 10, n), GRAPH_SCAN_EF_DEFAULT);
    }

    /// A positive setting pins the beam exactly.
    #[test]
    fn positive_setting_pins_the_beam() {
        let n = 1_000_000;
        assert_eq!(graph_scan_ef_decide(64, 10, n), 64);
        assert_eq!(graph_scan_ef_decide(2048, 10, n), 2048);
    }

    /// The beam is floored at the candidate count: a beam narrower
    /// than `k` could never hold `k` results.
    #[test]
    fn floored_at_the_candidate_count() {
        let n = 1_000_000;
        assert_eq!(graph_scan_ef_decide(64, 500, n), 500);
        assert_eq!(graph_scan_ef_decide(0, 5_000, n), 5_000);
    }

    /// The beam never exceeds the corpus.
    #[test]
    fn capped_at_the_corpus() {
        assert_eq!(graph_scan_ef_decide(0, 10, 100), 100);
        assert_eq!(graph_scan_ef_decide(4096, 10, 50), 50);
        // Degenerate: an empty corpus yields a zero beam, not a panic.
        assert_eq!(graph_scan_ef_decide(0, 10, 0), 0);
    }

    /// The whole POINT of the v2.2.0 decoupling: the resolved beam is
    /// a function of `(setting, k, n)` ONLY -- there is no
    /// `hi_dim_rerank` or `dim` input, so no rerank mode and no
    /// dimensionality can move it. Through v2.1.0 the beam WAS a
    /// function of the candidate count, which `hi_dim_rerank = auto`
    /// inflated for `dim >= 256`.
    #[test]
    fn beam_signature_admits_no_dim_or_rerank_input() {
        // Repeated identical calls are the strongest statement the
        // type system lets us make here: whatever the session's
        // hi_dim_rerank / index dim, this is the resolved beam.
        for k in [1usize, 10, 32, 100] {
            let a = graph_scan_ef_decide(0, k, 1_000_000);
            let b = graph_scan_ef_decide(0, k, 1_000_000);
            assert_eq!(a, b);
            assert_eq!(a, GRAPH_SCAN_EF_DEFAULT.max(k));
        }
    }
}

#[cfg(test)]
mod scan_parallelism_tests {
    use super::{MIN_ROWS_PER_SCAN_CHUNK, cap_scan_chunks, scan_threads};

    /// Phase S1 (one core per query): the auto default
    /// (`turbovec.scan_parallelism = 0`) resolves to a SINGLE thread,
    /// independent of the machine's core count. Under `#[cfg(test)]`
    /// `scan_threads()` reads the auto value (it can't touch a GUC off the
    /// backend thread), so this exercises exactly the auto branch.
    ///
    /// FAILS on v2.13.0, where auto was `min(cores, 4)` (so 2–4 on any
    /// multi-core CI host); PASSES after S1 drops the default to 1. This is
    /// the fails-before/passes-after anchor for the one-core-per-query
    /// default change. The old fan-out collapsed aggregate QPS under pooled
    /// concurrency (oversubscription); multi-thread is now an explicit
    /// latency knob (`SET turbovec.scan_parallelism = <cores>`).
    #[test]
    fn auto_scan_parallelism_is_one_core_per_query() {
        assert_eq!(
            scan_threads(),
            1,
            "S1: auto scan_parallelism must resolve to 1 (one core per query), \
             not min(cores, 4); got {}",
            scan_threads()
        );
    }

    /// The chunk-count cap: never split below MIN_ROWS_PER_SCAN_CHUNK
    /// rows per chunk, never drop below 1, and honour the ceiling.
    #[test]
    fn cap_respects_row_floor_and_ceiling() {
        let m = MIN_ROWS_PER_SCAN_CHUNK;
        // Tiny compact set -> serial regardless of want.
        assert_eq!(cap_scan_chunks(8, 0), 1);
        assert_eq!(cap_scan_chunks(8, m - 1), 1);
        // Exactly one chunk's worth -> still 1 (can't sustain 2).
        assert_eq!(cap_scan_chunks(8, m), 1);
        // Two chunks' worth -> at most 2.
        assert_eq!(cap_scan_chunks(8, 2 * m), 2);
        // want below the row-supported count wins (the ceiling).
        assert_eq!(cap_scan_chunks(4, 100 * m), 4);
        // want=1 always serial.
        assert_eq!(cap_scan_chunks(1, 100 * m), 1);
    }
}

#[cfg(test)]
mod coarse_graph_tests {
    use super::{CoarseGraphMode, coarse_graph_decide};
    use crate::index::ivf::GRAPH_MIN_LISTS;

    /// `off` never builds the graph, `on` always does, `auto` gates
    /// on the `GRAPH_MIN_LISTS` threshold — the small-`lists`
    /// fallback contract (G-1 requirement #4).
    #[test]
    fn decide_matches_mode_and_threshold() {
        assert!(!coarse_graph_decide(
            CoarseGraphMode::Off,
            GRAPH_MIN_LISTS * 10
        ));
        assert!(coarse_graph_decide(CoarseGraphMode::On, 1));
        assert!(!coarse_graph_decide(
            CoarseGraphMode::Auto,
            GRAPH_MIN_LISTS - 1
        ));
        assert!(coarse_graph_decide(CoarseGraphMode::Auto, GRAPH_MIN_LISTS));
        assert!(coarse_graph_decide(
            CoarseGraphMode::Auto,
            GRAPH_MIN_LISTS + 1
        ));
    }
}

#[cfg(test)]
mod graph_build_partitions_tests {
    use super::graph_build_partitions_decide;
    use crate::index::graph::{
        GRAPH_MIN_SHARD_ROWS, GRAPH_PARTITION_MIN_ROWS, GRAPH_TARGET_SHARD_ROWS,
    };

    #[test]
    fn zero_and_one_force_single_pass() {
        assert_eq!(graph_build_partitions_decide(0, 10_000_000, 32), 1);
        assert_eq!(graph_build_partitions_decide(1, 10_000_000, 32), 1);
    }

    #[test]
    fn auto_is_single_pass_below_threshold() {
        assert_eq!(
            graph_build_partitions_decide(-1, GRAPH_PARTITION_MIN_ROWS - 1, 32),
            1
        );
    }

    #[test]
    fn auto_shards_above_threshold_and_respects_pool_and_size_caps() {
        // Big corpus, big pool: bounded by n / target and by pool*2.
        let n = 5_000_000;
        let pool = 32;
        let p = graph_build_partitions_decide(-1, n, pool);
        assert!(p >= 2, "auto must shard a 5M corpus, got {p}");
        assert!(p <= pool * 4, "P={p} exceeded pool*4 cap");
        assert!(
            p <= (n / GRAPH_TARGET_SHARD_ROWS).max(2),
            "P={p} exceeded n/target cap"
        );
        // Small pool caps harder.
        let p2 = graph_build_partitions_decide(-1, n, 2);
        assert!(p2 <= 8, "small pool should cap P low, got {p2}");
        assert!(p2 >= 2);
    }

    #[test]
    fn forced_n_is_capped_by_corpus_size() {
        // Ask for 100 shards on a corpus that can only fill a few
        // minimum shards -> capped down.
        let n = GRAPH_MIN_SHARD_ROWS * 3;
        let p = graph_build_partitions_decide(100, n, 32);
        assert_eq!(p, 3, "forced N must cap at n / GRAPH_MIN_SHARD_ROWS");
        // A tiny corpus forced to shard collapses to single-pass.
        assert_eq!(
            graph_build_partitions_decide(100, GRAPH_MIN_SHARD_ROWS - 1, 32),
            1
        );
    }

    #[test]
    fn forced_n_honored_when_corpus_is_large() {
        let n = GRAPH_MIN_SHARD_ROWS * 50;
        assert_eq!(graph_build_partitions_decide(8, n, 4), 8);
    }

    #[test]
    fn never_returns_zero() {
        for setting in [-5, -1, 0, 1, 2, 1000] {
            for n in [0usize, 1, 100, 10_000, 5_000_000] {
                assert!(graph_build_partitions_decide(setting, n, 8) >= 1);
            }
        }
    }
}

#[cfg(test)]
mod hi_dim_rerank_tests {
    use super::{
        HI_DIM_RERANK_MIN_DIM, HiDimRerankMode, RERANK_MIN_FLOOR, hi_dim_rerank_candidate_count,
    };

    // Default multiplier (matches `turbovec.rerank_multiplier`'s GUC default).
    const M: f64 = 16.0;

    /// off honours the user's search_k*oversample exactly, at any dim.
    #[test]
    fn off_never_widens() {
        for dim in [128usize, 960, 1536] {
            assert_eq!(
                hi_dim_rerank_candidate_count(HiDimRerankMode::Off, dim, 2, 32, 1.0, M),
                32
            );
        }
        // off means off even for a 1-bit index.
        assert_eq!(
            hi_dim_rerank_candidate_count(HiDimRerankMode::Off, 128, 1, 32, 1.0, M),
            32
        );
    }

    /// auto leaves low-dim 2/4-bit untouched (below the threshold the
    /// recall plateau holds; widening is pure latency tax).
    #[test]
    fn auto_does_not_touch_low_dim() {
        assert_eq!(
            hi_dim_rerank_candidate_count(
                HiDimRerankMode::Auto,
                HI_DIM_RERANK_MIN_DIM - 1,
                2,
                32,
                1.0,
                M
            ),
            32
        );
        assert_eq!(
            hi_dim_rerank_candidate_count(HiDimRerankMode::Auto, 128, 2, 32, 1.0, M),
            32
        );
    }

    /// **S4 — the fails-before/passes-after guarantee.** The exact-rerank
    /// window is a function of the REQUESTED k (search_k*oversample), NOT
    /// the index `dim`. On v2.13.0 a search_k=32 query at 1024-d floored
    /// at `clamp(dim, 256..=1024) == 1024` candidates; the S4 policy floors
    /// at `clamp(32*16, 64..=1024) == 512`. This asserts the bounded,
    /// k-driven window and will FAIL on the pre-S4 (dim-floored) code.
    #[test]
    fn s4_rerank_window_scales_with_k_not_dim() {
        // search_k=32 at 1024-d: 32*16 = 512, NOT ~dim (1024 pre-S4).
        let c = hi_dim_rerank_candidate_count(HiDimRerankMode::Auto, 1024, 2, 32, 1.0, M);
        assert_eq!(
            c, 512,
            "search_k=32 at 1024-d must rerank 512 (k-driven), not ~dim 1024"
        );
        assert!(
            c < 1024,
            "must NOT exact-recheck ~dim candidates for a small k"
        );

        // The window is independent of dim: 512-d and 1536-d give the
        // SAME window for the same requested k (pre-S4 gave 512 and 1024).
        let c512 = hi_dim_rerank_candidate_count(HiDimRerankMode::Auto, 512, 2, 32, 1.0, M);
        let c1536 = hi_dim_rerank_candidate_count(HiDimRerankMode::Auto, 1536, 2, 32, 1.0, M);
        assert_eq!(c512, 512);
        assert_eq!(c1536, 512);
        assert_eq!(c512, c1536, "window must not depend on dim");

        // A smaller requested k gives a proportionally smaller window
        // (clamped at the modest RERANK_MIN_FLOOR, never ~dim).
        let c_k8 = hi_dim_rerank_candidate_count(HiDimRerankMode::Auto, 1024, 2, 8, 1.0, M);
        assert_eq!(c_k8, 128, "8*16=128");
        // search_k=2 => 2*16=32 < floor 64 => clamped UP to 64.
        let c_k2 = hi_dim_rerank_candidate_count(HiDimRerankMode::Auto, 1024, 2, 2, 1.0, M);
        assert_eq!(c_k2, RERANK_MIN_FLOOR);

        // A larger requested k widens proportionally, up to the 1024 cap.
        let c_k200 = hi_dim_rerank_candidate_count(HiDimRerankMode::Auto, 1024, 2, 200, 1.0, M);
        assert_eq!(c_k200, 1024, "200*16=3200 caps at 1024");
    }

    /// The multiplier is the recall head-room dial: raising it widens the
    /// window proportionally (so an operator can recover the old wide
    /// window), lowering it narrows it.
    #[test]
    fn s4_multiplier_dials_the_window() {
        // mult 32 at search_k=32 => 1024 (the old wide window, now opt-in).
        assert_eq!(
            hi_dim_rerank_candidate_count(HiDimRerankMode::Auto, 1024, 2, 32, 1.0, 32.0),
            1024
        );
        // mult 2 at search_k=32 => 64 (narrow, min-floor).
        assert_eq!(
            hi_dim_rerank_candidate_count(HiDimRerankMode::Auto, 1024, 2, 32, 1.0, 2.0),
            64
        );
        // A sub-1.0 / NaN multiplier is treated as 1.0 (never shrinks
        // below the requested count), then the min-floor still applies.
        assert_eq!(
            hi_dim_rerank_candidate_count(HiDimRerankMode::Auto, 1024, 2, 100, 1.0, 0.5),
            100,
            "mult<1 => 1.0: window never drops below user_count"
        );
    }

    /// A 1-bit (sign-BQ) index widens under `auto` at ANY dim: 1-bit is
    /// lossy even below the high-dim threshold. The window is still
    /// k-driven, not dim-driven.
    #[test]
    fn auto_widens_onebit_regardless_of_dim() {
        // SIFT-128 at 1-bit: 2/4-bit would NOT widen (dim < 256), but
        // 1-bit engages the floor: 32*16 = 512.
        assert_eq!(
            hi_dim_rerank_candidate_count(HiDimRerankMode::Auto, 128, 1, 32, 1.0, M),
            512
        );
        // 1536-d at 1-bit: still k-driven (512), not dim.
        assert_eq!(
            hi_dim_rerank_candidate_count(HiDimRerankMode::Auto, 1536, 1, 32, 1.0, M),
            512
        );
        // Contrast: 2-bit at dim 128 does NOT widen.
        assert_eq!(
            hi_dim_rerank_candidate_count(HiDimRerankMode::Auto, 128, 2, 32, 1.0, M),
            32
        );
    }

    /// The floor only ever RAISES the count: an explicit user override
    /// past the floor always wins (search_k or oversample).
    #[test]
    fn user_override_past_floor_wins() {
        // user asks for 2000 via search_k on a 1024-d index: floor 256
        // does not lower it.
        assert_eq!(
            hi_dim_rerank_candidate_count(HiDimRerankMode::Auto, 1024, 2, 2000, 1.0, M),
            2000
        );
        // user asks for a wide window via oversample (search_k=32, os=32
        // => user_count=1024): 1024 >= floor, user wins.
        assert_eq!(
            hi_dim_rerank_candidate_count(HiDimRerankMode::Auto, 1024, 2, 32, 32.0, M),
            1024
        );
    }

    /// on applies the k-driven floor regardless of dim (even low dim).
    #[test]
    fn on_floors_regardless_of_dim() {
        // low dim under `on`: 32*16 = 512 window.
        assert_eq!(
            hi_dim_rerank_candidate_count(HiDimRerankMode::On, 64, 2, 32, 1.0, M),
            512
        );
    }
}
