//! `ambeginscan` / `amrescan` / `amgettuple` / `amendscan` - the
//! query path. Lazily loads the persisted IdMapIndex on first
//! `amgettuple`, runs a single batch search, then drains results
//! one TID per call.

use std::collections::{HashMap, HashSet};
use std::ffi::c_int;

use pgrx::pg_sys;
use pgrx::prelude::*;

use crate::cache::{self, CacheKey};
use crate::guc;
use crate::index::relfile;
use crate::kernels;
use crate::vec::Vector;

thread_local! {
    /// Index oids this backend has already warned about being
    /// degraded (Phase E-2). Throttles the scan-time WARNING to once
    /// per backend per index so a churning deployment gets a clear
    /// signal without flooding the log on every query.
    static DEGRADED_WARNED: std::cell::RefCell<HashSet<pg_sys::Oid>> =
        std::cell::RefCell::new(HashSet::new());

    /// Issue #8: the IVF block-Hadamard rotation matrix is a pure
    /// function of `dim` and identical for every query (and every
    /// index) on this backend, but was rebuilt per query via
    /// `materialize_rotation_matrix` (O(dim^2): ~4.8 ms at 1024-d,
    /// ~9.8 ms at 1536-d; 5-10% of IVF query CPU at 1024-d). Memoize
    /// it per backend keyed by `dim`. Bit-identical to the per-query
    /// build (same pure function), so this is scoring-neutral. One
    /// `Rc` per distinct `dim` seen; a backend serves one or a few
    /// dims, so the map stays tiny.
    static ROTATION_CACHE: std::cell::RefCell<HashMap<usize, std::rc::Rc<Vec<f32>>>> =
        std::cell::RefCell::new(HashMap::new());
}

/// Return this backend's cached block-Hadamard rotation matrix for
/// `dim`, materializing and caching it on first use (issue #8). The
/// matrix is a pure function of `dim`, so the cached value is
/// bit-identical to `ivf::materialize_rotation_matrix(dim)`.
fn cached_rotation_matrix(dim: usize) -> std::rc::Rc<Vec<f32>> {
    ROTATION_CACHE.with(|c| {
        if let Some(r) = c.borrow().get(&dim) {
            return std::rc::Rc::clone(r);
        }
        let r = std::rc::Rc::new(crate::index::ivf::materialize_rotation_matrix(dim));
        c.borrow_mut().insert(dim, std::rc::Rc::clone(&r));
        r
    })
}

/// Read an index relation's own name for use in a HINT.
/// `RelationGetRelationName` is a C macro (`NameStr(rd_rel->relname)`)
/// with no FFI binding, so read `rd_rel->relname` directly.
///
/// # Safety
/// `rel` must be a live `Relation` for the duration of the call.
pub(crate) unsafe fn index_relname(rel: pg_sys::Relation) -> String {
    if rel.is_null() {
        return "<index>".to_string();
    }
    let rd_rel = (*rel).rd_rel;
    if rd_rel.is_null() {
        return "<index>".to_string();
    }
    let name_ptr = std::ptr::addr_of!((*rd_rel).relname) as *const std::os::raw::c_char;
    std::ffi::CStr::from_ptr(name_ptr)
        .to_string_lossy()
        .into_owned()
}

/// Pure predicate: the first id that appears more than once in
/// `ids`, or `None` if every id is unique. Factored out of
/// [`assert_ids_unique_or_reindex`] so the bijection check is
/// unit-testable without a live `Relation`.
pub(crate) fn first_duplicate_id(ids: &[u64]) -> Option<u64> {
    let mut seen = HashSet::with_capacity(ids.len());
    for &id in ids {
        if !seen.insert(id) {
            return Some(id);
        }
    }
    None
}

/// Detect a duplicate-id corrupted `.tvim` relfile at read/open time
/// and ERROR with a `REINDEX` HINT, instead of silently serving
/// mis-mapped results.
///
/// The on-disk `slot_to_id` table must be a bijection: one id per
/// slot, no id repeated. If a slot's id repeats, two slots map to the
/// same logical row and the id->slot direction is ambiguous. The
/// WRITE path already rejects this (turbovec's `from_id_map_parts`
/// checks `id_to_slot.len() == slot_to_id.len()`), but the READ path
/// (`ReadOnlyIndex::from_parts`, which only needs `slot_to_id`) did
/// not — so a corrupt index could report `indisvalid = true`, fail
/// 100% of inserts, and STILL answer scans (with duplicated / mis-
/// ranked ids). This closes that asymmetry: a corrupt `.tvim` now
/// fails loudly on the read path too, with the same actionable HINT
/// the pre-v7 legacy gate gives. Reported 2026-07-30 (agora /
/// pg.ddx.io) after crash-recovery/`pg_resetwal` cycles left an
/// index with duplicate ids that rejected every write for ~1.5 days
/// while still reporting valid.
///
/// O(n) once per (backend, am_version) at cache-install; warm scans
/// never repay it.
///
/// # Safety
/// `rel` must be a live `Relation` for the duration of the call.
pub(crate) unsafe fn assert_ids_unique_or_reindex(rel: pg_sys::Relation, ids: &[u64]) {
    if let Some(id) = first_duplicate_id(ids) {
        let idx_name = index_relname(rel);
        ereport!(
            PgLogLevel::ERROR,
            PgSqlErrorCode::ERRCODE_DATA_CORRUPTED,
            format!(
                "turbovec index \"{idx_name}\" has a corrupt relfile: duplicate ids in the .tvim id table (id {id} appears in more than one slot)"
            ),
            format!(
                "Run `REINDEX INDEX {idx_name};` to rebuild it from the heap. Duplicate ids can be left by an unclean shutdown or `pg_resetwal`; the rebuilt index is a clean bijection. See docs/UPGRADING.md."
            )
        );
    }
}

/// Emit a throttled WARNING that an IVF index has degraded to a flat
/// O(n) scan (Phase E-2). Fires at most once per backend per index.
///
/// # Safety
///
/// `rel` must be a live index relation reference.
unsafe fn warn_index_degraded(rel: pg_sys::Relation, indexrelid: pg_sys::Oid) {
    let already = DEGRADED_WARNED.with(|s| !s.borrow_mut().insert(indexrelid));
    if already {
        return;
    }
    let name = {
        let rd_rel = (*rel).rd_rel;
        if rd_rel.is_null() {
            "<unknown>".to_string()
        } else {
            // relname is a NameData (fixed-size, NUL-terminated char
            // array). RelationGetRelationName is a C macro
            // (NameStr(rel->rd_rel->relname)) with no FFI binding, so
            // read the field directly.
            let name_ptr = std::ptr::addr_of!((*rd_rel).relname) as *const std::os::raw::c_char;
            std::ffi::CStr::from_ptr(name_ptr)
                .to_string_lossy()
                .into_owned()
        }
    };
    ereport!(
        PgLogLevel::WARNING,
        PgSqlErrorCode::ERRCODE_WARNING,
        format!(
            "turbovec index \"{name}\" was built WITH (lists > 0) but has degraded to a flat scan after VACUUM"
        ),
        "REINDEX INDEX to restore IVF (cell-restricted) query performance. See docs/PRODUCTION.md."
    );
}

/// Scan-private state. Lives in the scan's memory context (allocated
/// by `palloc0` so all fields start zeroed).
#[repr(C)]
pub(crate) struct ScanOpaque {
    /// Cached query vector - set by `amrescan`, consumed by the
    /// first `amgettuple`.
    query: Vec<f32>,
    /// Search results, populated lazily on first `amgettuple`.
    /// Each entry is a u64 in pgrx's canonical CTID encoding.
    results: Vec<u64>,
    /// Per-result distance scores in the same order as `results`.
    /// Used to populate `scan->xs_orderbyvals` so the executor can
    /// pipeline the order-by under `amcanorderbyop = true`.
    distances: Vec<f64>,
    /// Cursor into `results` / `distances`.
    cursor: usize,
    /// Whether the search has been executed yet.
    fetched: bool,
    /// Iterative-scan state. The materialised index handle is cached
    /// on the first search so refills don't re-do the cache lookup /
    /// relfile load. `None` until the first `amgettuple` populates it.
    arc: Option<cache::ScanHandle>,
    /// The `k` used for the most recent `arc.search(query, k)`. Starts
    /// at `search_k` and doubles on each refill, capped at
    /// `min(max_scan_tuples, n_live)`.
    current_k: usize,
    /// Number of live vectors in the index (`arc.read().len()`),
    /// cached so refills don't re-lock.
    n_live: usize,
    /// TIDs already emitted to the executor, across all refill
    /// batches. Used to dedup: `search(query, 2k)` re-ranks the whole
    /// corpus with `sort_unstable`, so the top-`2k` is NOT guaranteed
    /// to contain the previous top-`k` as a stable prefix when scores
    /// tie at the boundary. The set is robust regardless; it is
    /// bounded by `max_scan_tuples` (default 20k entries).
    emitted: HashSet<u64>,
    /// IVF-2/IVF-3 cell-restriction context. `Some(ctx)` when this is
    /// an IVF index (`meta.has_ivf()`) backed by a read-only handle
    /// whose slot order matches the on-disk cell directory: every
    /// `arc.search*` for this scan goes through `search_masked` so
    /// turbovec's blocked kernel skips the unprobed (contiguous) cell
    /// ranges, and the cached coarse-search state lets an iterative
    /// refill WIDEN the probe set (IVF-3) without re-reading the
    /// relfile. `None` for flat indexes, vacuum-degraded IVF indexes
    /// (`has_ivf() == false`), or a mutable handle (slot order
    /// diverged from the cell directory) — all of which use the flat
    /// `arc.search` path unchanged.
    ivf: Option<IvfScanCtx>,
    /// v2.14.1: VACUUM tombstone bitmap for a flat scan of an index that
    /// carries one (an IVF index degraded to a flat scan). Read once when the
    /// flat fallback is chosen and re-applied on every iterative refill. Empty
    /// for plain flat indexes, which swap-remove and never tombstone.
    flat_tombstones: Vec<u8>,
    /// Phase C operator-path allowlist: the parsed `turbovec.allowlist`
    /// id-set for this scan, or `None` when the GUC is empty/unset
    /// (the unfiltered hot path — zero added work). Parsed ONCE on
    /// the first `amgettuple` (not re-parsed per refill) and reused
    /// for every (re)built mask, so the slot-bool build is the only
    /// per-search cost and only when an allowlist is active.
    allow: Option<HashSet<u64>>,
    /// v2.17.0: the filter-column key from `amrescan` (`filter.rs`), or
    /// `None` when the query has no `WHERE col = v` on the filter column.
    /// Resolved to a TID set on the first `amgettuple` and merged into
    /// `allow`.
    filter: Option<crate::index::filter::FilterKey>,
}

/// IVF coarse-search state cached across an iterative scan so a
/// probe-widening refill (IVF-3) doesn't re-read the relfile. Built
/// once by [`ivf_setup_and_search`] on the first `amgettuple`.
struct IvfScanCtx {
    /// Row-major `lists * dim` coarse centroids (rotated space).
    centroids: Vec<f32>,
    /// The cell directory (`code_offset` + `n_vectors` per cell).
    directory: crate::index::ivf::CellDirectory,
    /// Query already normalised + rotated into the clustering space,
    /// so a refill re-runs `coarse_probe` without re-rotating.
    q_rot: Vec<f32>,
    /// Number of coarse cells in the index.
    lists: usize,
    /// Current probe-set width. Starts at `turbovec.probes` (clamped
    /// to `lists`) and doubles on each widening refill, capped at
    /// `min(max_probes, lists)`.
    probes: usize,
    /// The current slot mask for the `probes` nearest cells, with any
    /// tombstoned (vacuum-deleted) slots already excluded. Rebuilt
    /// each time `probes` widens.
    mask: Vec<bool>,
    /// Per-slot tombstone bitmap (LSB-first, bit set ⇒ slot is dead),
    /// `ceil(n_live / 8)` bytes, or empty when no rows have been
    /// vacuum-deleted. ANDed into every (re)built probe mask so a
    /// tombstoned row is never scored or returned (Phase E-2). Cached
    /// here so a probe-widening refill doesn't re-read the chain.
    tombstones: Vec<u8>,
    /// Phase B-1/B-2: when `Some`, this is the out-of-core
    /// cell-scoped IVF index. The fine search goes through
    /// [`cache::OocIvfIndex::search_ooc`] (gather probed cells off
    /// the mmap) instead of `arc.search_masked` over a whole-index
    /// handle, so the resident set stays O(probes*cell_size). The
    /// `mask` field is unused on this path (the gather applies the
    /// probe/tombstone restriction directly); we keep the probed
    /// cell list in `probed_cells` for the refill.
    ooc: Option<std::sync::Arc<cache::OocIvfIndex>>,
    /// The probed cell ids for the current `probes` width (OOC path
    /// only). Re-derived on each widen.
    probed_cells: Vec<u32>,
}

/// `ambeginscan`: allocate the IndexScanDesc and attach our opaque.
#[pgrx::pg_guard]
pub(crate) unsafe extern "C-unwind" fn ambeginscan(
    index_relation: pg_sys::Relation,
    nkeys: c_int,
    norderbys: c_int,
) -> pg_sys::IndexScanDesc {
    let scan = pg_sys::RelationGetIndexScan(index_relation, nkeys, norderbys);
    if scan.is_null() {
        error!("turbovec: RelationGetIndexScan returned null");
    }

    // Phase Q-0 (v1.27.0): hard migration boundary. We refuse to
    // serve scans against an index built under ANY pre-v7 wire
    // format. Cases:
    //   (a) main fork is empty / never initialised (built under
    //       v1.0.x..v1.2, or a binary that bailed before writing).
    //   (b) main fork is populated but the meta page is a pre-v7
    //       layout (v1..v6). Every pre-v7 version persisted the
    //       SIMD-blocked codes chain that Phase Q-0 dropped to halve
    //       on-disk size; a v7 binary cannot read those relfiles
    //       (the chain offsets it expects don't line up). This is a
    //       deliberate, maintainer-approved wire break — REINDEX is
    //       required. See docs/UPGRADING.md.
    // Both are unrecoverable from the running binary. We emit ERROR
    // (not NOTICE) so a half-broken state can't silently return zero
    // rows. The error NAMES the index so the user knows exactly what
    // to REINDEX.
    {
        let relfile_meta = relfile::read_meta(index_relation);
        // Read the index's own name once for the HINT (RelationGetRelationName
        // is a C macro with no FFI binding; read rd_rel->relname directly).
        let idx_name = {
            let rd_rel = (*index_relation).rd_rel;
            if rd_rel.is_null() {
                "<index>".to_string()
            } else {
                let name_ptr = std::ptr::addr_of!((*rd_rel).relname) as *const std::os::raw::c_char;
                std::ffi::CStr::from_ptr(name_ptr)
                    .to_string_lossy()
                    .into_owned()
            }
        };
        match &relfile_meta {
            None => {
                ereport!(
                    PgLogLevel::ERROR,
                    PgSqlErrorCode::ERRCODE_FEATURE_NOT_SUPPORTED,
                    format!(
                        "turbovec index \"{idx_name}\" has an empty main fork (built under pg_turbovec ≤ 1.2)"
                    ),
                    format!(
                        "Run `REINDEX INDEX {idx_name};` to migrate the index to the v1.27.0 wire format."
                    )
                );
            }
            // Phase Q-0: any pre-v7 index (v1..v6) is unreadable. This
            // subsumes the old is_legacy_v1 / is_legacy_v2 gates.
            // pg_turbovec 2.0.0: any pre-v8 index (v1..v7) is
            // unreadable (turbovec 1.0.0 changed the codebook/rotation
            // representation). This subsumes the old is_legacy_v1 /
            // is_legacy_v2 / is_legacy_v6 gates.
            Some(m) if m.is_legacy_v7() && m.n_vectors > 0 => {
                ereport!(
                    PgLogLevel::ERROR,
                    PgSqlErrorCode::ERRCODE_FEATURE_NOT_SUPPORTED,
                    format!(
                        "turbovec index \"{idx_name}\" uses a pre-v8 relfile layout (wire version {}); pg_turbovec 2.0.0 adopted turbovec 1.0.0's block-Hadamard rotation + TQ+ codebook and cannot read it",
                        m.version
                    ),
                    format!(
                        "Run `REINDEX INDEX {idx_name};` to rebuild it under the v8 wire format (rebuilt from the heap; there is no in-place migration). See docs/UPGRADING.md."
                    )
                );
            }
            // Phase F-2: a ColBERT / multivector token index (kind = 1)
            // has NO single-vector order-by semantics. Its opclass
            // registers no order-by operator, so the planner should
            // never pick it for `ORDER BY ... <=> q`; but a forced
            // index scan (or a future planner change) could still reach
            // the AM scan path. We REJECT it here with a clear HINT
            // rather than crash or return garbage. The ColBERT query
            // path is `turbovec.colbert_search(...)`, which reads the
            // persistent index directly (cache / relfile) and never
            // enters `ambeginscan`.
            Some(m) if m.is_colbert() => {
                ereport!(
                    PgLogLevel::ERROR,
                    PgSqlErrorCode::ERRCODE_FEATURE_NOT_SUPPORTED,
                    "this is a ColBERT (multivector) turbovec index; it has no ORDER BY semantics",
                    "Query it with turbovec.colbert_search(rel, id_col, token_col, query, k), not an ORDER BY <=> scan."
                );
            }
            _ => {}
        }
    }

    // PostgreSQL leaves xs_orderbyvals / xs_orderbynulls null when
    // RelationGetIndexScan returns; AMs that advertise
    // `amcanorderbyop = true` must allocate them themselves.
    if norderbys > 0 {
        (*scan).xs_orderbyvals =
            pg_sys::palloc0(std::mem::size_of::<pg_sys::Datum>() * (norderbys as usize))
                as *mut pg_sys::Datum;
        (*scan).xs_orderbynulls =
            pg_sys::palloc0(std::mem::size_of::<bool>() * (norderbys as usize)) as *mut bool;
        for i in 0..(norderbys as usize) {
            *(*scan).xs_orderbynulls.add(i) = true;
        }
    }

    // Allocate ScanOpaque inside the scan's memory context.
    let opaque_ptr = pg_sys::palloc0(std::mem::size_of::<ScanOpaque>()) as *mut ScanOpaque;
    if opaque_ptr.is_null() {
        error!("turbovec: failed to palloc ScanOpaque");
    }
    std::ptr::write(
        opaque_ptr,
        ScanOpaque {
            query: Vec::new(),
            results: Vec::new(),
            distances: Vec::new(),
            cursor: 0,
            fetched: false,
            arc: None,
            current_k: 0,
            n_live: 0,
            emitted: HashSet::new(),
            ivf: None,
            allow: None,
            filter: None,
            flat_tombstones: Vec::new(),
        },
    );

    (*scan).opaque = opaque_ptr as *mut std::ffi::c_void;
    scan
}

/// `amrescan`: pull the order-by query out of `orderbys[0]` and
/// stash it in our opaque.
#[pgrx::pg_guard]
pub(crate) unsafe extern "C-unwind" fn amrescan(
    scan: pg_sys::IndexScanDesc,
    keys: pg_sys::ScanKey,
    nkeys: c_int,
    orderbys: pg_sys::ScanKey,
    norderbys: c_int,
) {
    if !keys.is_null() && nkeys > 0 {
        // Copy scan keys into the IndexScanDesc's pre-allocated slot.
        // Keys on attribute 2 are the filter column (`filter.rs`); the
        // vector column has no search operator, so it never has keys.
        //
        // NB: `copy_nonoverlapping::<T>(src, dst, count)` takes `count`
        // in **elements of T**, not bytes. Passing
        // `nkeys * size_of::<ScanKeyData>()` (as v0.4..v1.0-rc.1 did)
        // overruns the destination by ~`nkeys * sizeof(ScanKeyData)`
        // *extra* bytes, smashing the IndexScanDesc and any heap
        // chunks that follow it. That was the root cause of the
        // `munmap_chunk(): invalid pointer` abort tracked through
        // Phase 17 as the "forced-index-scan crash". The other 39
        // tests never tripped it because the planner kept
        // small-table queries on a sequential scan, never calling
        // `amrescan` with `norderbys > 0`.
        std::ptr::copy_nonoverlapping(keys, (*scan).keyData, nkeys as usize);
    }

    if !orderbys.is_null() && norderbys > 0 {
        std::ptr::copy_nonoverlapping(orderbys, (*scan).orderByData, norderbys as usize);
    }

    let opaque = (*scan).opaque as *mut ScanOpaque;
    if opaque.is_null() {
        error!("turbovec amrescan: opaque is null");
    }
    (*opaque).filter = if keys.is_null() {
        None
    } else {
        crate::index::filter::decode_keys((*scan).indexRelation, keys, nkeys)
    };
    if (*opaque).filter.is_none() {
        crate::index::filter::record_unfiltered();
    }

    // If the planner chose us without an ORDER BY operator (e.g. a
    // count(*) over an indexed column), produce an empty result
    // rather than ERROR. The executor falls through to whatever else
    // can satisfy the query; fetched=true on entry to amgettuple
    // short-circuits to an immediate `false` return.
    //
    // v2.17.0: with a filter column, `WHERE col = v` alone is an index
    // clause, so the planner can build such a path (costed at
    // disable_cost, it wins only when every alternative is disabled, e.g.
    // `enable_seqscan = off` on PG 18+, where disabled nodes are counted).
    // An empty result would then be WRONG: the rows exist.  Refuse instead.
    if (norderbys < 1 || orderbys.is_null()) && (*opaque).filter.is_some() {
        ereport!(
            PgLogLevel::ERROR,
            PgSqlErrorCode::ERRCODE_FEATURE_NOT_SUPPORTED,
            "a turbovec index can serve its filter column only together with ORDER BY on the vector column",
            "Create a btree index on the filter column, or re-enable the plan types you disabled (e.g. enable_seqscan)."
        );
    }
    if norderbys < 1 || orderbys.is_null() {
        (*opaque).query.clear();
        (*opaque).results.clear();
        (*opaque).distances.clear();
        (*opaque).cursor = 0;
        (*opaque).fetched = true;
        (*opaque).arc = None;
        (*opaque).current_k = 0;
        (*opaque).n_live = 0;
        (*opaque).emitted.clear();
        (*opaque).allow = None;
        (*opaque).flat_tombstones = Vec::new();
        return;
    }
    let order = orderbys.add(0);
    let datum = (*order).sk_argument;
    let isnull = ((*order).sk_flags as u32) & pg_sys::SK_ISNULL != 0;
    if isnull {
        error!("turbovec: ORDER BY query datum is NULL");
    }

    let query: Vector = match pgrx::FromDatum::from_datum(datum, false) {
        Some(v) => v,
        None => error!("turbovec: ORDER BY datum did not decode to vector"),
    };

    let normalise = guc::NORMALIZE_ON_INSERT.get();
    (*opaque).query = if normalise {
        kernels::normalise_to_vec(query.as_slice())
    } else {
        query.as_slice().to_vec()
    };
    (*opaque).results.clear();
    (*opaque).distances.clear();
    (*opaque).cursor = 0;
    (*opaque).fetched = false;
    (*opaque).arc = None;
    (*opaque).current_k = 0;
    (*opaque).n_live = 0;
    (*opaque).emitted.clear();
    (*opaque).ivf = None;
    (*opaque).allow = None;
    (*opaque).flat_tombstones = Vec::new();
}

/// `amgettuple`: on first call run the search and cache results;
/// subsequent calls drain one TID at a time.
#[allow(clippy::too_many_lines)] // single linear flow; splitting hides logic
#[pgrx::pg_guard]
pub(crate) unsafe extern "C-unwind" fn amgettuple(
    scan: pg_sys::IndexScanDesc,
    _direction: pg_sys::ScanDirection::Type,
) -> bool {
    let opaque = (*scan).opaque as *mut ScanOpaque;
    if opaque.is_null() {
        error!("turbovec amgettuple: opaque is null");
    }

    // P0 (managed-PG readiness): poll for cancel/die on every
    // tuple-fetch entry. No buffer lock is held here. This makes the
    // iterative-scan refill loop (multiple search batches) promptly
    // cancellable; the single large flat `search()` call remains
    // internally uninterruptible pending a turbovec block-scoring API
    // (tracked follow-up), but the executor still checks between the
    // amgettuple calls that drain the batch.
    pg_sys::check_for_interrupts!();

    if !(*opaque).fetched {
        let indexrelid = (*(*scan).indexRelation).rd_id;

        // Read the meta page directly from the index relation's
        // main fork via the buffer manager. shared_buffers caches
        // it cluster-wide; subsequent backends pay only the
        // buffer-pool hit cost.
        let (bit_width_u8, dim_u32, n_vectors_u64, am_version_u32) = {
            let m = match relfile::read_meta((*scan).indexRelation) {
                Some(m) => m,
                None => {
                    (*opaque).fetched = true;
                    return false;
                }
            };
            // Phase E-2: surface a silent IVF->flat degradation. An
            // index built WITH (lists > 0) whose IVF metadata was
            // invalidated (the pre-E-2 vacuum landmine, or any future
            // safety-net path) scans O(n) flat instead of
            // cell-restricted. Warn the operator ONCE per backend per
            // index so a churning deployment notices the latency
            // cliff instead of eating it silently. The queryable
            // signal is `turbovec.index_is_degraded(regclass)`.
            if m.is_degraded() {
                warn_index_degraded((*scan).indexRelation, indexrelid);
            }
            // v2.14.1: an index that carries a VACUUM tombstone bitmap (an
            // IVF index, possibly degraded to a flat scan) needs it on the flat
            // fallback too. Read it here, under the same meta read, only when
            // the meta says one exists; plain flat indexes never pay for it.
            // Only a DEGRADED TurboQuant IVF index scans flat while carrying a
            // bitmap: a healthy IVF index masks tombstones on its cell path,
            // graph and 1-bit BQ apply their own, and plain flat indexes never
            // tombstone. Keeping it this narrow leaves every other scan
            // byte-for-byte as in 2.14.0.
            if m.tombstone_bytes > 0 && m.is_degraded() && !m.is_bq() && !m.is_graph() {
                (*opaque).flat_tombstones = relfile::read_tombstones((*scan).indexRelation, &m);
            }
            (m.bit_width, m.dim, m.n_vectors, m.am_version)
        };

        let dim = dim_u32 as usize;
        let n_in_index = n_vectors_u64 as usize;

        // Deferred-commit fallback: an aminsert in the same xact
        // mutated the in-memory cache but the relfile meta page
        // reflects the pre-mutation state. If the on-disk meta
        // says empty (or doesn't match our query dim) but the
        // cache holds a dirty mirror, use that instead.
        let dirty_fallback = (n_in_index == 0 || dim != (*opaque).query.len())
            .then(|| cache::am_find_dirty_by_rel(indexrelid))
            .flatten();

        if dirty_fallback.is_none() {
            // NEW BUG #1 fix: an EMPTY index (meta.dim == 0, n_in_index
            // == 0) can answer ANY query with the empty set, so the
            // n==0 early-return must come BEFORE the dim check — the
            // "create index, backfill later" pattern otherwise ERRORs
            // "query dim N != index dim 0" on every query until the
            // first row lands.
            if n_in_index == 0 {
                (*opaque).fetched = true;
                return false;
            }
            if (*opaque).query.len() != dim {
                error!(
                    "turbovec amgettuple: query dim {} != index dim {}",
                    (*opaque).query.len(),
                    dim
                );
            }
        }

        // Cache lookup. The AM path uses `attnum = 0` by convention
        // (the index relation owns a single attribute and we don't
        // disambiguate further); the kernel path uses positive heap
        // attnums, so the namespaces never collide. The freshness
        // tuple is `(relfilenode, am_version)` so the cache
        // invalidates whenever the relfile changes (REINDEX) or the
        // version is bumped (aminsert / ambulkdelete).
        let key = CacheKey {
            rel_oid: indexrelid,
            attnum: 0,
            bit_width: bit_width_u8,
            dim: dim_u32,
        };
        let relfile_node = cache::relfilenode_from_relation((*scan).indexRelation);
        let version_as_i64 = am_version_u32 as i64;

        // This transaction's own dirty entry predates rows another session
        // has since committed.  Rebase it onto disk so this statement sees
        // them.
        if dirty_fallback.is_none() && cache::scan_needs_rebase(key, relfile_node, version_as_i64) {
            cache::rebase_dirty_entry((*scan).indexRelation, key);
        }
        let arc: cache::ScanHandle = match dirty_fallback {
            Some((_, a, _)) => cache::ScanHandle::Mutable(a),
            None => match cache::scan_lookup(key, relfile_node, version_as_i64) {
                Some(a) => a,
                None => {
                    // Cache miss: build the read-only handle from the
                    // relfile via the buffer manager (all index data is
                    // read through `ReadBufferExtended`; see
                    // docs/BUFFER_CACHE_ONLY_DESIGN.md).
                    //
                    // We materialise a read-only `ReadOnlyIndex` here,
                    // NOT a full `IdMapIndex`: the scan path only needs
                    // slot->id translation (a `Vec` index), so we skip
                    // the O(n) `id_to_slot` `HashMap` build. The first
                    // `aminsert` in this backend rebuilds a full
                    // `IdMapIndex` via `am_install` (deferred HashMap).
                    let meta = relfile::read_meta((*scan).indexRelation)
                        .expect("meta disappeared mid-scan");

                    // Phase B-1/B-2: out-of-core cell-scoped IVF. When
                    // `turbovec.out_of_core` selects it AND this is a
                    // live IVF index (lists > 0, not vacuum-degraded),
                    // install a bounded-resident `OocIvfIndex` instead
                    // of the whole-index `ReadOnlyIndex`. The codes
                    // buffer is gathered per probed cell through the
                    // buffer manager (`gather_codes_ranges`), so the
                    // resident set is O(probes*cell_size) not O(n) — a
                    // >RAM index can be served. Flat / degraded indexes
                    // fall through to the whole-index load (they have no
                    // cells to scope). `auto` (default) goes cell-scoped
                    // only when the codes are large vs
                    // turbovec.cache_size_mb; `on` always, `off` never.
                    let codes_bytes = (meta.n_vectors as u64)
                        .saturating_mul(((meta.dim as u64) * (meta.bit_width as u64)) / 8);
                    if meta.is_bq() {
                        // 1-bit sign-BQ: its own chain shape (no scales,
                        // codebook, rotation or blocked chain) and its own
                        // Hamming scorer, so it must be dispatched before
                        // every TurboQuant-shaped path below. Mutually
                        // exclusive with graph/IVF by construction (the
                        // reloption validator rejects graph + 1-bit, and
                        // ambuild rejects lists + 1-bit).
                        install_bq_index(
                            (*scan).indexRelation,
                            &meta,
                            key,
                            relfile_node,
                            version_as_i64,
                        )
                    } else if meta.has_graph() {
                        // Phase G-2a: a graph index is never IVF (a
                        // build never sets both), so this branch is
                        // mutually exclusive with the out_of_core_
                        // cell_scoped branch below. Always installs
                        // the RAM-resident GraphIndex — G-2a is
                        // explicitly a RAM-resident design (see
                        // ); there is no
                        // out-of-core graph path to fall back to.
                        install_graph_index(
                            (*scan).indexRelation,
                            &meta,
                            key,
                            relfile_node,
                            version_as_i64,
                            n_in_index,
                            dim_u32,
                            bit_width_u8,
                        )
                    } else if guc::out_of_core_cell_scoped(codes_bytes)
                        && meta.has_ivf()
                        // wire v8: the OOC path needs a recorded codebook to
                        // reconstruct the compact per-cell sub-indexes; the
                        // rotation is DERIVED from dim (not persisted) so the
                        // old `has_prepared_layout()` gate (which required a
                        // persisted rotation chain, absent under v8's identity
                        // TQ+) wrongly disabled OOC for every v8 index. Gate on
                        // the codebook presence instead.
                        && meta.codebook_n_levels > 0
                    {
                        if let Some(handle) = try_install_ooc(
                            (*scan).indexRelation,
                            &meta,
                            key,
                            relfile_node,
                            version_as_i64,
                        ) {
                            handle
                        } else {
                            install_whole_index(
                                (*scan).indexRelation,
                                &meta,
                                key,
                                relfile_node,
                                version_as_i64,
                                n_in_index,
                                dim_u32,
                                bit_width_u8,
                            )
                        }
                    } else {
                        install_whole_index(
                            (*scan).indexRelation,
                            &meta,
                            key,
                            relfile_node,
                            version_as_i64,
                            n_in_index,
                            dim_u32,
                            bit_width_u8,
                        )
                    }
                }
            },
        };
        let n_live = arc.len();
        if n_live == 0 {
            (*opaque).fetched = true;
            return false;
        }

        // The K knob: how many candidates to fetch per scan. v1.0
        // shipped a hard 1024 which made every ORDER BY on a million-
        // row index ~17 s. Default lowered to 100, then to 32 in
        // v1.18 (turbovec.search_k GUC) once the recall-vs-search_k
        // frontier showed recall@10 plateaus by ~25 (the per-query
        // floor is the reorder-recheck of all search_k candidates:
        // a heap fetch + exact recompute each). Tune up for high
        // LIMITs or higher recall, down (toward 16) for lower latency.
        //
        // Iterative scan (v1.8.0): `search_k` is only the *first*
        // batch. When the executor drains it and asks for more (and
        // turbovec.iterative_scan != off), the drain block below
        // doubles k and refills. We stash the arc + n_live so refills
        // don't repeat the cache lookup / relfile load.
        //
        // Oversampling (differentiator #5): `turbovec.oversample`
        // widens the *initial* candidate set to ceil(search_k *
        // oversample). The lossy quantized ranking can place a true
        // neighbour just outside search_k; oversampling pulls it back
        // into the candidate set, and the reorder queue
        // (xs_recheckorderby) re-ranks the whole set by exact distance.
        // Default 1.0 = no oversampling = pre-feature behaviour.
        // Iterative refill still doubles from this oversampled floor.
        let k_pref = crate::guc::SEARCH_K.get() as usize;
        let oversample = crate::guc::OVERSAMPLE.get().clamp(1.0, 100.0);
        // ceil(k_pref * oversample) without float-rounding surprises;
        // k_pref <= 100_000 and oversample <= 100 so the product fits
        // an f64 exactly well within u64 range.
        //
        // Gap-B: at high
        // dim the quantized ranking places true neighbours at rank
        // ~200-800 within the probed cells, below a small search_k, so
        // recall caps below the retrieval ceiling. turbovec.hi_dim_rerank
        // (auto by default) applies a dim-scaled candidate FLOOR for
        // dim >= 256, recovering that recall via a wider exact-L2
        // recheck. It only ever RAISES the count -- an explicit
        // search_k/oversample override past the floor always wins --
        // and does nothing at low dim (where recall already plateaus).
        // The user's own candidate count, before any hi_dim_rerank
        // widening -- what the graph kind uses (see the graph arm
        // below); `ceil(k_pref * oversample)`.
        let k_user = ((k_pref as f64) * oversample).ceil() as usize;
        let k_oversampled = crate::guc::hi_dim_rerank_candidate_count(
            crate::guc::HI_DIM_RERANK.get(),
            dim,
            bit_width_u8,
            k_pref,
            oversample,
            crate::guc::RERANK_MULTIPLIER.get(),
        );
        let k = k_oversampled.min(n_live.max(1)).max(1);
        let mut k_used = k;

        // Phase C operator-path allowlist: parse turbovec.allowlist
        // ONCE per scan (not per refill). None = unfiltered hot path.
        (*opaque).allow = parse_allowlist();

        // v2.17.0 filter column: resolve `WHERE col = v` to its heap TIDs
        // and narrow the search to them (see `filter.rs`).  `k` and the
        // probe count are widened so the scan keeps as many qualifying
        // candidates as an unfiltered scan would.
        let mut probes = crate::guc::PROBES.get().max(1) as usize;
        let mut k = k;
        if let Some(key) = (*opaque).filter {
            match apply_filter(scan, opaque, key, n_live, k, probes) {
                FilterPlan::Empty => {
                    (*opaque).fetched = true;
                    return false;
                }
                FilterPlan::Search { k: fk, probes: fp } => {
                    k = fk;
                    k_used = fk;
                    probes = fp;
                }
            }
        }

        // IVF-2: if this is an IVF index (has_ivf() == true, i.e.
        // lists > 0 AND the v4 cell metadata is present — NOT a
        // vacuum-degraded index, which blanks those fields), do the
        // coarse search and build a cell-restriction mask. The mask
        // is true for exactly the slots in the `probes` nearest cells;
        // turbovec's blocked kernel skips the contiguous unprobed
        // ranges. The Phase C allowlist (when active) is ANDed into
        // that mask so the block-skip also drops blocks with no
        // allowed slot. Falls back to the flat path when:
        //   - the index is flat or vacuum-degraded (has_ivf() false),
        //   - the handle is Mutable (post-insert / dirty-xact mirror,
        //     whose slot order has diverged from the cell directory —
        //     search_masked returns None and we drop the mask).
        //
        // Phase G-2a: a graph handle takes its own dedicated path
        // (greedy beam search, not a cell mask) — checked first since
        // it is mutually exclusive with the IVF/flat paths below.
        let (scores, ids) = if let Some(g) = arc.graph() {
            (*opaque).ivf = None;
            // v2.2.0 decoupling: the graph kind takes the user's own
            // candidate count, NOT `hi_dim_rerank`'s dim-scaled floor.
            // `hi_dim_rerank` widens the flat/IVF *exact-rerank
            // window* over a cell scan's quantized ranking; the graph
            // has no cell scan, and through v2.1.0 that floor's only
            // effect here was to multiply the graph's BEAM (`ef =
            // (k * 4).max(64)`) at dim >= 256, i.e. the beam was set
            // by an unrelated knob and left at the bare 64 floor
            // below 128d. The beam is now `turbovec.graph_ef`
            // (resolved in `GraphIndex::search`), so the graph's
            // recall no longer depends on `hi_dim_rerank` at all.
            k_used = k_user.min(n_live.max(1)).max(1);
            g.search(&(*opaque).query, k_used)
        } else {
            let ivf_results = ivf_setup_and_search(
                scan,
                &arc,
                &(*opaque).query,
                k,
                n_live,
                (*opaque).allow.as_ref(),
                probes,
            );
            match ivf_results {
                Some((ctx, scores, ids)) => {
                    (*opaque).ivf = Some(ctx);
                    (scores, ids)
                }
                None => {
                    (*opaque).ivf = None;
                    // v2.14.1: an IVF index degraded to a flat scan is still
                    // tombstoned by VACUUM; mask its tombstones here too.
                    flat_search_live(
                        &arc,
                        &(*opaque).query,
                        k,
                        (*opaque).allow.as_ref(),
                        &(*opaque).flat_tombstones,
                    )
                }
            }
        };
        (*opaque).arc = Some(arc);
        (*opaque).n_live = n_live;
        // `k_used` differs from `k` only on the graph path, which
        // searches with the user's own candidate count rather than
        // `hi_dim_rerank`'s floor; the iterative-refill schedule must
        // double from what was ACTUALLY searched.
        (*opaque).current_k = k_used;
        populate_batch(opaque, &scores, &ids);
        (*opaque).cursor = 0;
        (*opaque).fetched = true;
    }

    // Drain / refill loop. We may have to refill several times before
    // we either find an unemitted candidate or exhaust the index, so
    // loop rather than tail-recurse.
    loop {
        if (*opaque).cursor < (*opaque).results.len() {
            break;
        }
        // Current batch drained. Try to refill if iterative scan is on
        // and we haven't hit the caps.
        if !try_refill(scan, opaque) {
            return false;
        }
        // try_refill either appended new candidates (loop continues to
        // the break above) or appended nothing because every new
        // candidate was already emitted; in the latter case cursor is
        // still == results.len() and we'll attempt another refill with
        // a larger k. try_refill returns false once k is maxed out.
    }
    let id = {
        let cursor = (*opaque).cursor;
        (&(*opaque).results)[cursor]
    };
    let dist = {
        let cursor = (*opaque).cursor;
        (&(*opaque).distances)[cursor]
    };
    (*opaque).cursor += 1;
    (*opaque).emitted.insert(id);
    pgrx::itemptr::u64_to_item_pointer(id, &mut (*scan).xs_heaptid);

    // The executor's reorder-queue path (`IndexNextWithReorder` in
    // `nodeIndexscan.c`) compares our advertised orderby distance
    // against the recomputed exact distance and `elog(ERROR,
    // "index returned tuples in wrong order")` if the recomputed
    // value is *less than* what we claimed. To be robust across
    // every operator class - cosine (range [0, 2]), inner-product
    // (-dot, unbounded) and any future addition - we advertise
    // `f64::NEG_INFINITY`, a universal lower bound. This forces
    // every tuple onto the reorder queue and drains it in exact
    // order at end-of-scan. The performance cost is negligible
    // because we only return up to `k` tuples per scan anyway.
    //
    // Tier-1 #1b (investigated 2026-06, REJECTED as a no-op): we
    // considered advertising a TIGHTER valid lower bound (e.g. 0.0
    // for cosine/L2, which are non-negative) so the executor could
    // skip rechecking some candidates. It cannot. Under
    // `xs_recheckorderby = true`, `IndexNextWithReorder`
    // UNCONDITIONALLY fetches the heap tuple (in
    // `index_getnext_slot` -> `index_fetch_heap`, before it reads
    // our advertised value) and recomputes the exact distance
    // (`EvalOrderByExpressions`) for EVERY tuple `amgettuple`
    // returns. The advertised value only governs the wrong-order
    // ERROR and the final drain ordering, never whether a recheck
    // happens. So a tighter bound is legal but buys nothing; the
    // ONLY lever that cuts the per-query recheck floor (heap fetch +
    // exact recompute per candidate) is returning fewer candidates,
    // i.e. `turbovec.search_k` (Tier-1 #1a, default lowered to 32).
    // (Behaviour is identical across PG 13-18.) Keep NEG_INFINITY:
    // simplest, opclass-agnostic, provably safe.
    if !(*scan).xs_orderbyvals.is_null() && !(*scan).xs_orderbynulls.is_null() {
        let lb_bits = f64::NEG_INFINITY.to_bits();
        *(*scan).xs_orderbyvals.add(0) = pg_sys::Datum::from(lb_bits);
        *(*scan).xs_orderbynulls.add(0) = false;
    }
    let _ = dist;

    // Force the executor to recheck - our quantised distance is
    // approximate. The recheck recomputes the orderby expression
    // against the heap tuple, restoring exact distances.
    //
    // BUG#6 / known UPSTREAM limitation (do not "fix" by flipping this
    // to false): setting `xs_recheckorderby = true` routes tuples
    // through the executor's reorder queue, and core's
    // `reorderqueue_pop` re-stores them with
    // `ExecForceStoreHeapTuple`, whose TTS_IS_BUFFERTUPLE branch
    // clears `slot->tts_tid` (via `ItemPointerSetInvalid`) and never
    // restores it from `tuple->t_self`. Since the projected `ctid`
    // system column reads `tts_tid`, `SELECT ctid ... ORDER BY emb
    // <=> q LIMIT k` yields the sentinel `(4294967295,0)`. Our
    // `xs_heaptid` below/above is correct, so all row DATA is correct;
    // only the projected ctid is affected. It reproduces on core GiST
    // with no turbovec loaded and is present in every PG major 13..19,
    // so the AM cannot fix it. Flipping this flag to false WOULD
    // restore the ctid but would abandon the exact re-rank of our
    // lossy quantized distances, i.e. return a WRONG ORDER BY --
    // strictly worse. Users chain on their id column or
    // `turbovec.knn()` instead; see docs/FILTERING.md and the
    // `knn_scan_ctid_projection_upstream_limitation` test.
    (*scan).xs_recheckorderby = true;
    // A filter-column key (`filter.rs`) is an index qual, which the executor
    // only re-evaluates when the AM asks.  The candidates may not satisfy it
    // (post-filter fallback, dead btree entries whose TID now holds another
    // row), so every filtered row is rechecked against the heap tuple.
    (*scan).xs_recheck = (*opaque).filter.is_some();
    true
}

/// `amendscan`: drop the Rust-owned state in `ScanOpaque`.
///
/// `ScanOpaque` lives in palloc'd memory (freed by the scan memory context),
/// but it OWNS heap allocations PostgreSQL knows nothing about: `Vec`s, the
/// `emitted` / `allow` `HashSet`s, the IVF context, and -- the expensive one --
/// `arc`, an `Arc` clone of the backend cache's whole-index handle. Freeing the
/// palloc chunk never runs their destructors, so before this fix every scan
/// leaked them. The `Arc` leak is the dangerous part: while the cache entry is
/// current the leaked clone just shares the entry's allocation, but once another
/// session commits, the next scan evicts the stale entry and installs a fresh
/// one, and the leaked clone keeps the OLD index alive forever. A long-lived
/// backend scanning an index under concurrent writes therefore grew by ~one
/// whole in-memory index per commit it observed, until the OOM killer took it
/// -- and with it the postmaster (crash recovery). Found by the v2.11.0
/// sustained-insert soak; present since the scan opaque first held an `Arc`
/// (v1.8.0). Repro: `amendscan_releases_cached_index_handle`.
///
/// `std::ptr::read` moves the struct out (the palloc'd bytes are left as-is
/// and freed with the context); nulling `opaque` makes a second call a no-op.
///
/// ponytail: an ERROR/cancel mid-scan aborts without calling `amendscan`, so
/// that scan's opaque still leaks (bounded: one per errored scan, vs. one per
/// scan before). Closing it fully means a `MemoryContextRegisterResetCallback`
/// guard registered in `ambeginscan`; add it if statement_timeout-heavy
/// workloads show backend RSS growth.
#[pgrx::pg_guard]
pub(crate) unsafe extern "C-unwind" fn amendscan(scan: pg_sys::IndexScanDesc) {
    if scan.is_null() || (*scan).opaque.is_null() {
        return;
    }
    let opaque = (*scan).opaque as *mut ScanOpaque;
    (*scan).opaque = std::ptr::null_mut();
    drop(std::ptr::read(opaque));
}

/// Build and install the whole-index `ReadOnlyIndex` cache entry
/// (the pre-Phase-B-1 behaviour: O(n) resident). Used for flat
/// indexes, vacuum-degraded IVF, and as the IVF fallback when
/// out-of-core is off or the mmap is unavailable. Returns the
/// installed [`cache::ScanHandle`].
///
/// # Safety
///
/// `rel` holds a live index relation reference; `meta` came from
/// `relfile::read_meta(rel)` on the same relation.
#[allow(clippy::too_many_arguments)]
unsafe fn install_whole_index(
    rel: pg_sys::Relation,
    meta: &crate::index::page::MetaPageData,
    key: CacheKey,
    relfile_node: u32,
    version_as_i64: i64,
    n_in_index: usize,
    dim_u32: u32,
    bit_width_u8: u8,
) -> cache::ScanHandle {
    // v1.29.1 corruption fix #1 (read_rotation-window race): take the
    // shared relfile-rewrite lock ONCE around the WHOLE install —
    // read_full_consistent (meta + codes/scales/ids chains) AND the
    // read_rotation below. `read_full_consistent`'s own ShareLock is
    // re-entrant (same-xact ShareLock never self-conflicts), so
    // nesting is safe; the point is that the rotation chain is read
    // under the SAME held lock, so a concurrent insert-flush /
    // vacuum-shrink can't move or truncate the rotation chain in the
    // gap between read_full_consistent releasing its lock and
    // read_rotation running. Before this outer bracket, that gap let
    // read_rotation walk a truncated tail block. Released on every
    // return path (success below; auto-released on any `error!`
    // longjmp / abort, since the lock manager frees page locks at
    // xact end).
    relfile::lock_relfile_read(rel);
    // Size the index from the RETURNED (freshly re-read) meta — NOT
    // the caller's `meta` snapshot, which may pre-date a concurrent
    // insert-flush / vacuum-shrink that completed between
    // `ambeginscan`'s `read_meta` and here.
    let (meta, codes, scales, ids) = relfile::read_full_consistent(rel, meta);
    let meta = &meta;

    // Fail loudly on a duplicate-id corrupt relfile (see
    // `assert_ids_unique_or_reindex`) instead of silently serving
    // mis-mapped scan results. ONLY for bijective kinds: a flat
    // (`lists == 0`) or graph index has exactly one slot per id, so a
    // repeat is corruption. An IVF index (`lists > 0`) LEGITIMATELY
    // stores the same id in multiple slots (soft-assignment /
    // `assign_dups` places a vector in several cells), so uniqueness
    // must NOT be asserted there.
    if meta.lists == 0 {
        assert_ids_unique_or_reindex(rel, &ids);
    }

    // All index data is read through PostgreSQL's buffer manager
    // (`ReadBufferExtended`) — there is no direct relfile mmap. Heap
    // visibility + `xs_recheckorderby` remain the correctness
    // backstops; the buffer manager is the single source of truth
    // for page access (consistent pinning/locking, crash + streaming-
    // replication semantics). See docs/BUFFER_CACHE_ONLY_DESIGN.md.
    let stored_index: cache::ReadOnlyIndex = if meta.has_prepared_layout() {
        // Prepared layout: read the persisted rotation + inline
        // codebook through the buffer manager, and RECOMPUTE the
        // SIMD-blocked layout from the packed codes via
        // `pack::repack` (Phase Q-0 / v7 no longer persists the
        // blocked chain — halving the on-disk footprint). The
        // recompute is the same O(n) one-time cost a pre-Phase-P
        // index paid lazily on first search; it's paid once per
        // (backend, am_version) at cache-install, and the result is
        // cached in this per-backend `ReadOnlyIndex`, so warm
        // queries never repay it.
        // wire v8 / turbovec 1.0.0: the codebook + rotation are derived
        // from (bit_width, dim) at index-open, and the SIMD-blocked
        // layout is recomputed from the packed codes inside
        // `from_prepared_parts`' `prepare()` (no longer persisted). Only
        // the per-index TQ+ calibration is read back (empty = identity
        // for a pg_turbovec index, which never calibrates today).
        let (tqplus_shift, tqplus_scale) = relfile::read_tqplus(rel, meta);
        cache::ReadOnlyIndex::from_prepared_parts(
            meta.bit_width as usize,
            meta.dim as usize,
            meta.n_vectors as usize,
            codes,
            scales,
            ids,
            tqplus_shift,
            tqplus_scale,
        )
    } else {
        // No prepared layout (legacy path; should be unreachable
        // post-Phase Q because ambeginscan ERRORs on legacy_v1 /
        // legacy_v2 up-front, but keep the fall-through for
        // defence in depth).
        cache::ReadOnlyIndex::from_parts(
            meta.bit_width as usize,
            meta.dim as usize,
            meta.n_vectors as usize,
            codes,
            scales,
            ids,
        )
    };
    let bytes_per_vec = (dim_u32 as usize * bit_width_u8 as usize) / 8 + 4 + 64;
    let total_bytes = bytes_per_vec * (n_in_index.max(1));
    // v1.29.1 corruption fix #1: release the outer shared rewrite
    // lock now that meta + all chains + rotation have been read
    // atomically. The `stored_index` above already owns copies of
    // every byte, so nothing below still reads the relfile.
    relfile::unlock_relfile_read(rel);
    cache::scan_install(key, stored_index, total_bytes, relfile_node, version_as_i64)
}

/// Phase G-2a: build and install a RAM-resident [`cache::GraphIndex`]
/// for a `kind = KIND_GRAPH` index. The vector storage half is built
/// EXACTLY like [`install_whole_index`] (a graph node's codes/
/// scales/ids are identical to a flat index's row); the only new
/// read is the adjacency chain.
///
/// # Safety
///
/// `rel` holds a live index relation reference; `meta` came from
/// `relfile::read_meta(rel)` on the same relation and has
/// `meta.has_graph() == true`.
#[allow(clippy::too_many_arguments)]
/// Build and install a RAM-resident [`cache::BqIndex`] for a 1-bit
/// sign-BQ index (`kind = KIND_BQ`).
///
/// Reads the packed sign codes, the ids chain, the persisted corpus mean
/// and the tombstone bitmap under ONE outer shared rewrite lock -- the
/// v1.29.1 monitor-consistency invariant, same as `install_whole_index`
/// and `install_graph_index`, so the four reads are one snapshot.
///
/// # Safety
/// `rel` holds a live index relation reference; `meta` came from
/// `relfile::read_meta(rel)` on the same relation. Caller holds at least
/// `AccessShareLock`.
unsafe fn install_bq_index(
    rel: pg_sys::Relation,
    meta: &crate::index::page::MetaPageData,
    key: CacheKey,
    relfile_node: u32,
    version_as_i64: i64,
) -> cache::ScanHandle {
    relfile::lock_relfile_read(rel);
    // Re-read the meta under the lock so the chains we read below belong
    // to the same snapshot (see read_full_consistent's rationale).
    let meta_consistent = relfile::read_meta(rel).unwrap_or(*meta);
    let meta = &meta_consistent;
    let n = meta.n_vectors as usize;
    let codes = relfile::read_chain(
        rel,
        meta.codes_first,
        meta.stride_bytes,
        meta.rows_per_codes_page,
        meta.n_vectors,
    );
    let ids = relfile::read_ids_only(rel, meta);
    let mean = relfile::read_bq_mean(rel, meta);
    let tombstones = relfile::read_tombstones(rel, meta);
    relfile::unlock_relfile_read(rel);

    // A BQ index without its mean cannot be queried correctly: the query
    // must be centred by the SAME vector the corpus was. Refuse rather
    // than silently return garbage (the documented R@10 = 0.0 footgun).
    if n > 0 && mean.len() != meta.dim as usize {
        ereport!(
            PgLogLevel::ERROR,
            PgSqlErrorCode::ERRCODE_DATA_CORRUPTED,
            "turbovec: this 1-bit (binary quantization) index is missing its corpus-mean vector",
            "The index cannot be scanned without it. Run REINDEX INDEX on this index to rebuild it from the heap."
        );
    }
    let bq = cache::BqIndex::new(codes, ids, mean, meta.dim as usize, tombstones);
    let bytes = bq.bytes();
    cache::scan_install_bq(key, bq, bytes, relfile_node, version_as_i64)
}

unsafe fn install_graph_index(
    rel: pg_sys::Relation,
    meta: &crate::index::page::MetaPageData,
    key: CacheKey,
    relfile_node: u32,
    version_as_i64: i64,
    n_in_index: usize,
    dim_u32: u32,
    bit_width_u8: u8,
) -> cache::ScanHandle {
    // v1.29.1 corruption fix #1: bracket the WHOLE graph install
    // (read_full_consistent + read_rotation + read_graph_adjacency +
    // read_tombstones) under ONE outer shared rewrite lock, same as
    // install_whole_index. Released just before scan_install_graph.
    relfile::lock_relfile_read(rel);
    let (meta, codes, scales, ids) = relfile::read_full_consistent(rel, meta);
    let meta = &meta;
    // Graph indexes are bijective (one slot per node id), so a repeat
    // is corruption. (IVF's legitimate soft-assign dups never reach
    // this graph path.)
    assert_ids_unique_or_reindex(rel, &ids);
    let stored_index: cache::ReadOnlyIndex = if meta.has_prepared_layout() {
        // Phase Q-0 (v7): recompute the SIMD-blocked layout from the
        // packed codes (no longer persisted); see install_whole_index.
        // wire v8 / turbovec 1.0.0: the codebook + rotation are derived
        // from (bit_width, dim) at index-open, and the SIMD-blocked
        // layout is recomputed from the packed codes inside
        // `from_prepared_parts`' `prepare()` (no longer persisted). Only
        // the per-index TQ+ calibration is read back (empty = identity
        // for a pg_turbovec index, which never calibrates today).
        let (tqplus_shift, tqplus_scale) = relfile::read_tqplus(rel, meta);
        cache::ReadOnlyIndex::from_prepared_parts(
            meta.bit_width as usize,
            meta.dim as usize,
            meta.n_vectors as usize,
            codes,
            scales,
            ids,
            tqplus_shift,
            tqplus_scale,
        )
    } else {
        cache::ReadOnlyIndex::from_parts(
            meta.bit_width as usize,
            meta.dim as usize,
            meta.n_vectors as usize,
            codes,
            scales,
            ids,
        )
    };
    let adjacency = relfile::read_graph_adjacency(rel, meta)
        .expect("install_graph_index: has_graph() was true but the adjacency chain is missing");
    // Phase G-2b: read the per-slot tombstone bitmap ONCE at
    // cache-install time, same as the IVF path reads it once per
    // scan-open (`ivf_setup_and_search`). Empty when nothing has
    // been vacuumed. A `GraphIndex` is busted out of the cache on
    // any `am_version` bump (VACUUM bumps it), so a stale bitmap can
    // never outlive the vacuum that produced it.
    let tombstones = relfile::read_tombstones(rel, meta);
    let graph_index = cache::GraphIndex::new(
        std::sync::Arc::new(stored_index),
        adjacency,
        meta.graph_entry_point,
        tombstones,
    );
    let bytes_per_vec = (dim_u32 as usize * bit_width_u8 as usize) / 8 + 4 + 64;
    let adjacency_bytes =
        (meta.graph_offsets_bytes + meta.graph_neighbors_bytes) as usize / n_in_index.max(1);
    let total_bytes = (bytes_per_vec + adjacency_bytes) * (n_in_index.max(1));
    // v1.29.1 corruption fix #1: release the outer shared rewrite
    // lock; graph_index owns copies of every byte read above.
    relfile::unlock_relfile_read(rel);
    cache::scan_install_graph(key, graph_index, total_bytes, relfile_node, version_as_i64)
}

/// Phase B-1/B-2: build and install an out-of-core cell-scoped
/// [`cache::OocIvfIndex`] for a live IVF index. Returns
/// `Some(handle)` on success, or `None` (caller falls back to
/// [`install_whole_index`]) if the mmap can't be opened, the static
/// regions disagree with the buffer-managed meta page (a concurrent
/// rewrite raced our `AccessShareLock`), or any bounded region is
/// missing / inconsistent.
///
/// Only the BOUNDED regions are read here: coarse centroids, cell
/// directory, rotation, codebook, and the small per-slot scales /
/// ids tables. The big codes chain is NOT read — it's faulted per
/// probed cell off the mmap at query time. That is what bounds the
/// resident set to O(probes*cell_size) and lets a >RAM index be
/// served.
///
/// # Safety
///
/// `rel` holds a live index relation reference; `meta` came from
/// `relfile::read_meta(rel)` on the same relation. Caller holds at
/// least `AccessShareLock`.
unsafe fn try_install_ooc(
    rel: pg_sys::Relation,
    meta: &crate::index::page::MetaPageData,
    key: CacheKey,
    relfile_node: u32,
    version_as_i64: i64,
) -> Option<cache::ScanHandle> {
    let dim = meta.dim as usize;
    let lists = meta.lists as usize;
    let n_vectors = meta.n_vectors as usize;
    if dim == 0 || lists == 0 || n_vectors == 0 {
        return None;
    }

    // All index data is read through the buffer manager. The
    // per-query gather (`OocIvfIndex::search_ooc` ->
    // `relfile::gather_codes_ranges`) reads ONLY the probed cells'
    // code pages via `ReadBufferExtended`, so the resident set stays
    // bounded at O(probes * cell_size) — out-of-core serving needs
    // cell-contiguous layout + range-scoped reads, NOT mmap. See
    // docs/BUFFER_CACHE_ONLY_DESIGN.md.

    // Bounded regions: coarse centroids + cell directory. wire v8:
    // the rotation is NOT read from disk anymore (turbovec 1.0.0
    // derives it from `dim`); we materialize the block-Hadamard
    // `Rotation::new(dim)` as a dense `dim*dim` matrix so the coarse
    // GEMM probe (`rotate_query`) stays in the SAME rotated space the
    // per-vector codes were encoded in. See P1_PROGRESS.md
    // D-ivf-rotation.
    let coarse_centroids = relfile::read_coarse_centroids(rel, meta);
    if coarse_centroids.len() != lists * dim {
        return None;
    }
    let rotation_rc = cached_rotation_matrix(dim);
    if rotation_rc.len() != dim * dim {
        return None;
    }
    let rotation = (*rotation_rc).clone();
    let directory = relfile::read_cell_directory(rel, meta)?;
    // Phase Z5: the directory may partition FEWER slots than the index holds
    // -- the difference is the append region (`aminsert` appends at the tail,
    // outside every cell), which `probe_mask` sweeps exhaustively. MORE is
    // still an inconsistency: rows cannot vanish from a cell without a
    // rewrite, so a mask built from it would be wrong. Fall back to flat.
    if directory.total_vectors() > n_vectors as u64 {
        return None;
    }

    // TQ+ calibration for the compact sub-index searches (empty =
    // identity; the inline codebook is no longer read — turbovec 1.0.0
    // derives it from (bit_width, dim)).
    let (tqplus_shift, tqplus_scale) = relfile::read_tqplus(rel, meta);

    // Small per-slot tables (scales 4 B/vec, ids 8 B/vec). These are
    // O(n) but tiny next to the codes (e.g. 768 B/vec at 1536-d
    // 4-bit); keeping them resident lets the per-query gather pull
    // only the codes off the mmap. The codes chain itself is NOT
    // read here — that is what bounds the resident set.
    let scales = relfile::read_scales_only(rel, meta);
    let ids = relfile::read_ids_only(rel, meta);
    if scales.len() != n_vectors || ids.len() != n_vectors {
        return None;
    }
    // NOTE: no duplicate-id check here — this is the out-of-core IVF
    // path (`lists > 0`), where the same id LEGITIMATELY appears in
    // multiple slots (soft-assignment across cells). Uniqueness is
    // only required for the flat/graph kinds; see
    // `scan::assert_ids_unique_or_reindex`.

    let ooc = cache::OocIvfIndex::new(
        meta.bit_width as usize,
        dim,
        n_vectors,
        meta.codes_first,
        meta.stride_bytes,
        meta.rows_per_codes_page,
        coarse_centroids,
        lists,
        rotation,
        directory,
        tqplus_shift,
        tqplus_scale,
        scales,
        ids,
    );

    // Bounded resident-byte estimate for the LRU cap: centroids +
    // rotation + directory + scales + ids (NOT O(n) codes).
    let bytes = lists * dim * 4 + dim * dim * 4 + lists * 12 + n_vectors * 4 + n_vectors * 8 + 4096;
    Some(cache::scan_install_ooc(
        key,
        ooc,
        bytes,
        relfile_node,
        version_as_i64,
    ))
}

/// IVF-2/IVF-3 coarse search + cell-restricted fine search. Returns
/// `Some((ctx, scores, ids))` when the index is a live IVF index
/// (`meta.has_ivf()`) backed by a read-only handle whose slot order
/// matches the on-disk cell directory; the caller stashes `ctx`
/// (centroids + directory + rotated query + current probes/mask) for
/// iterative **probe-widening** refills (IVF-3) and uses `(scores,
/// ids)` as the first batch.
///
/// Returns `None` — signalling the caller to take the flat
/// `arc.search` path — when:
///   - the index is flat (`lists == 0`) or vacuum-degraded
///     (`has_ivf()` is false because the v4 cell fields were blanked
///     by `write_meta_shrink_in_place`),
///   - the coarse centroids / rotation / cell directory are missing
///     or inconsistent (defensive; should not happen for a healthy
///     IVF index),
///   - the handle is [`cache::ScanHandle::Mutable`] (slot order has
///     diverged from the build-time cell layout; `search_masked`
///     returns `None`).
///
/// # Safety
///
/// `scan` holds a live index relation reference for the duration.
unsafe fn ivf_setup_and_search(
    scan: pg_sys::IndexScanDesc,
    arc: &cache::ScanHandle,
    query: &[f32],
    k: usize,
    n_live: usize,
    allow: Option<&HashSet<u64>>,
    probes: usize,
) -> Option<(IvfScanCtx, Vec<f32>, Vec<u64>)> {
    // Phase B-1/B-2: out-of-core cell-scoped path. The handle owns
    // the cached centroids / directory / rotation / codebook + the
    // mmap; coarse-probe, then gather only the probed cells off the
    // mmap (no whole-index buffer). Results match the whole-load
    // IVF path exactly: same coarse_probe, same cells, same fine
    // ranking over the same codes (just gathered into a compact
    // buffer instead of masked in place).
    if let Some(ooc) = arc.ooc() {
        return ivf_setup_and_search_ooc(scan, &ooc, query, k, allow, probes);
    }

    let meta = relfile::read_meta((*scan).indexRelation)?;
    if !meta.has_ivf() {
        return None;
    }
    let dim = meta.dim as usize;
    let lists = meta.lists as usize;
    // A degraded/empty IVF index whose column dim was never pinned has
    // `dim == 0` (issue #1): it was built WITH (lists > 0) over an empty
    // table, so `has_ivf()` is true, but there are no cells, no
    // rotation, and `Rotation::new(0)` would ERROR. The flat fallback
    // handles an empty/degraded index correctly, so bail to it. (A real
    // IVF index always has `dim > 0`; this cannot mask a healthy one.)
    if dim == 0 {
        return None;
    }

    // Coarse centroids + cell directory.
    //
    // SPACE: a TurboQuant index's cells were trained in the ROTATED space
    // (that is the space its fine quantizer encodes in, so coarse and
    // fine must agree), and wire v8 materializes the rotation from `dim`
    // rather than reading it (see the OOC path + P1_PROGRESS.md
    // D-ivf-rotation). A 1-bit sign-BQ index has NO rotated fine space --
    // its code is the sign of the centred raw coordinate -- so
    // `build::bq_ivf_build_and_write` trains cells in the raw
    // L2-NORMALISED space and this must probe in that same space, i.e.
    // skip the rotation entirely. Rotating a BQ query here would probe
    // the wrong cells and silently collapse recall.
    let centroids = relfile::read_coarse_centroids((*scan).indexRelation, &meta);
    if centroids.len() != lists * dim {
        return None;
    }
    let is_bq = arc.is_bq();
    let rotation = if is_bq {
        Vec::new()
    } else {
        let r = cached_rotation_matrix(dim);
        if r.len() != dim * dim {
            return None;
        }
        (*r).clone()
    };
    let directory = relfile::read_cell_directory((*scan).indexRelation, &meta)?;
    // Phase Z5: the directory may partition FEWER slots than are live -- the
    // remainder is the append region, which `probe_mask` sweeps exhaustively
    // so results stay exact. Partitioning MORE than exist is a real
    // inconsistency (a mask built from it would address slots that are not
    // there), so that still falls back to flat.
    if directory.total_vectors() > n_live as u64 {
        return None;
    }

    // Phase E-2: per-slot tombstone bitmap from VACUUM. Empty when
    // nothing has been deleted. ANDed into the probe mask below so a
    // vacuum-deleted (tombstoned) row is never scored or returned.
    let tombstones = relfile::read_tombstones((*scan).indexRelation, &meta);

    // Coarse search: normalise + rotate the query into the clustering
    // space the build used, then pick the `probes` nearest cells.
    // The build always normalises before assigning to a cell (see
    // ivf_build_and_write), so the coarse search must normalise too,
    // regardless of turbovec.normalize_on_insert.
    //
    // Phase G-1 scoping note: the whole-load path re-reads
    // `centroids` fresh from the relfile on every scan-open (there is
    // no per-backend cache of THIS struct today), so building an
    // O(lists^2) `CentroidGraph` here per scan would not be the
    // "build once per backend" amortised cost the plan requires --
    // it would be pure overhead on every query. The whole-load path
    // is also gated to comfortably-RAM-resident indexes
    // (`turbovec.out_of_core`), i.e. the SMALL-`lists` regime where
    // the linear scan is already cheap. G-1's graph therefore only
    // backs the OOC path (`OocIvfIndex::coarse_probe_cells`, cached
    // once per backend by the existing scan-install machinery), which
    // is also the >RAM / large-`lists` regime the plan targets. This
    // path keeps the exact linear `coarse_probe`.
    let unit = kernels::normalise_to_vec(query);
    // See the SPACE note above: no rotation for a BQ index (cells live in
    // the normalised space); `q_rot` then IS the normalised query, which
    // is exactly what a probe-widening refill needs to re-run
    // `coarse_probe` against the same centroids.
    let q_rot = if is_bq {
        unit
    } else {
        crate::index::ivf::rotate_query(&rotation, &unit, dim)
    };
    let probes = probes.clamp(1, lists);
    let probed = crate::index::ivf::coarse_probe(&centroids, lists, dim, &q_rot, probes);

    // Build the slot mask for the probed cells and run the
    // cell-restricted fine search. search_masked returns None for a
    // Mutable handle (slot order diverged) → flat fallback.
    let mut mask = directory.probe_mask(&probed, n_live);
    apply_tombstones(&mut mask, &tombstones);
    // Phase C: AND the operator-path allowlist into the probe mask
    // (alongside tombstones) BEFORE search_masked, so the blocked
    // kernel's 32-vector block-skip drops blocks with no
    // probed+allowed+live slot — the real latency win on a selective
    // allowlist. Built only when an allowlist is active.
    apply_allowlist(&mut mask, arc, allow);
    let (scores, ids) = arc.search_masked(query, k, &mask)?;
    let ctx = IvfScanCtx {
        centroids,
        directory,
        q_rot,
        lists,
        probes,
        mask,
        tombstones,
        ooc: None,
        probed_cells: Vec::new(),
    };
    Some((ctx, scores, ids))
}

/// Out-of-core (Phase B-1/B-2) IVF setup + first cell-scoped search.
/// The [`cache::OocIvfIndex`] owns the cached centroids / directory /
/// rotation / codebook + the relfile mmap; this coarse-probes the
/// cells and gathers ONLY the probed cells off the mmap to score
/// them, so the resident set stays O(probes*cell_size). The
/// per-slot tombstone bitmap (Phase E-2) is read here (small) and
/// applied during the gather so dead rows are never scored.
///
/// Returns `None` (caller falls back to the flat `arc.search` path)
/// only on a defensive gather failure (corrupt index / post-truncate
/// race) — but since the OOC handle has no whole-index buffer, that
/// fallback would be an empty `arc.search`; in practice the gather
/// succeeds for a healthy index.
///
/// # Safety
///
/// `scan` holds a live index relation reference for the duration.
unsafe fn ivf_setup_and_search_ooc(
    scan: pg_sys::IndexScanDesc,
    ooc: &std::sync::Arc<cache::OocIvfIndex>,
    query: &[f32],
    k: usize,
    allow: Option<&HashSet<u64>>,
    probes: usize,
) -> Option<(IvfScanCtx, Vec<f32>, Vec<u64>)> {
    let meta = relfile::read_meta((*scan).indexRelation)?;
    let lists = ooc.lists();
    // Per-slot tombstone bitmap (small). Applied during the gather.
    let tombstones = relfile::read_tombstones((*scan).indexRelation, &meta);

    // Coarse search: normalise + rotate the query, pick the probed
    // cells — IDENTICAL to the whole-load path (same coarse_probe,
    // same centroids, same rotation) so results match.
    let unit = kernels::normalise_to_vec(query);
    let probes = probes.clamp(1, lists);
    let probed = ooc.coarse_probe_cells(&unit, probes);

    // Phase C: the allowlist is masked INSIDE search_ooc (it builds a
    // compact-slot mask over the gathered cells and pushes it into
    // the blocked kernel, so the block-skip applies on the OOC path
    // too — not just a post-filter).
    let (scores, ids) =
        ooc.search_ooc((*scan).indexRelation, query, k, &probed, &tombstones, allow)?;
    let ctx = IvfScanCtx {
        // Unused on the OOC path (the OOC index holds its own copies);
        // kept empty to avoid duplicating the O(lists*dim) centroids.
        centroids: Vec::new(),
        directory: crate::index::ivf::CellDirectory {
            entries: Vec::new(),
        },
        q_rot: Vec::new(),
        lists,
        probes,
        mask: Vec::new(),
        tombstones,
        ooc: Some(ooc.clone()),
        probed_cells: probed,
    };
    Some((ctx, scores, ids))
}

/// Clear (set to `false`) every mask slot whose tombstone bit is set,
/// so a vacuum-deleted row never contributes to the top-k. `tombstones`
/// is the LSB-first per-slot bitmap (`bit set ⇒ dead`); an empty slice
/// means no rows have been deleted and the mask is left unchanged.
/// Phase E-2.
#[inline]
fn apply_tombstones(mask: &mut [bool], tombstones: &[u8]) {
    if tombstones.is_empty() {
        return;
    }
    for (slot, m) in mask.iter_mut().enumerate() {
        if !*m {
            continue;
        }
        let byte = slot / 8;
        if byte < tombstones.len() && (tombstones[byte] >> (slot % 8)) & 1 != 0 {
            *m = false;
        }
    }
}

/// AND the Phase C operator-path allowlist into a (probe+tombstone)
/// slot mask in place. A `None` allowlist (the unfiltered hot path)
/// leaves the mask untouched and costs nothing. For an allowlist over
/// a [`cache::ScanHandle::ReadOnly`] handle, clear every mask slot
/// whose external id is not in the allowlist; the blocked kernel then
/// skips blocks with no surviving slot. The `arc.allow_slot_mask`
/// returns `None` for non-ReadOnly handles (Mutable / Ooc), which the
/// IVF path never reaches with a mask (Mutable falls back to flat;
/// Ooc masks inside `search_ooc`).
#[inline]
fn apply_allowlist(mask: &mut [bool], arc: &cache::ScanHandle, allow: Option<&HashSet<u64>>) {
    let Some(set) = allow else {
        return;
    };
    let Some(allow_slot) = arc.allow_slot_mask(set) else {
        return;
    };
    for (m, a) in mask.iter_mut().zip(allow_slot.iter()) {
        *m = *m && *a;
    }
}

/// What the filtered first search should do (see [`apply_filter`]).
enum FilterPlan {
    /// Nothing can match: return no rows.
    Empty,
    /// Search with this candidate count and IVF probe count.
    Search { k: usize, probes: usize },
}

/// Resolve the scan's filter key to heap TIDs, merge them into the scan's
/// allow set, and pick the first search's `k` and IVF probe count.
///
/// * No usable btree (or more than `turbovec.filter_max_matches` rows): keep
///   `k` and `probes`; the executor rechecks the qual, i.e. post-filters.
/// * The match set fits the candidate window or `turbovec.filter_exact_max`:
///   score ALL of it.  Every match is a candidate and the executor reranks
///   exactly, so the top-k is exact (recall 1.0).  IVF probes every cell so
///   no match is out of reach.
/// * Otherwise: the kernel scores only matching slots, so an unfiltered
///   scan's `probes` cells would hold `selectivity` times fewer
///   candidates.  Scale `probes` and the candidate window by
///   `1 / selectivity` (probes capped at `lists`, the window at the matches
///   and at `turbovec.filter_exact_max`), so the scan draws its candidates
///   from about as many qualifying rows as an unfiltered scan draws from
///   the whole index.
///
/// # Safety
/// `scan` and `opaque` are this scan's live descriptor and state.
unsafe fn apply_filter(
    scan: pg_sys::IndexScanDesc,
    opaque: *mut ScanOpaque,
    key: crate::index::filter::FilterKey,
    n_live: usize,
    k: usize,
    probes: usize,
) -> FilterPlan {
    use crate::index::filter::{FilterMode, FilterReport, collect_matches, record};

    let cap = (crate::guc::FILTER_MAX_MATCHES.get().max(1)) as usize;
    let snapshot = (*scan).xs_snapshot;
    let Some(matches) = collect_matches((*scan).indexRelation, key, snapshot, cap) else {
        record(FilterReport {
            mode: FilterMode::PostFilter,
            matches: 0,
            probes: probes as u64,
        });
        return FilterPlan::Search { k, probes };
    };
    // Intersect with a `turbovec.allowlist` the session also set.
    let allow = match (*opaque).allow.take() {
        Some(guc) => matches.intersection(&guc).copied().collect(),
        None => matches,
    };
    let n_match = allow.len();
    if n_match == 0 {
        record(FilterReport {
            mode: FilterMode::Empty,
            matches: 0,
            probes: 0,
        });
        return FilterPlan::Empty;
    }
    (*opaque).allow = Some(allow);
    let exact_max = crate::guc::FILTER_EXACT_MAX.get().max(0) as usize;
    let (mode, k, probes) = filtered_search_shape(n_match, n_live, k, probes, exact_max);
    record(FilterReport {
        mode,
        matches: n_match as u64,
        // `usize::MAX` means every cell; report it as 0 ("all").
        probes: if probes == usize::MAX {
            0
        } else {
            probes as u64
        },
    });
    FilterPlan::Search { k, probes }
}

/// The `(mode, k, probes)` a filtered first search uses for `n_match`
/// qualifying rows out of `n_live`.  Pure, so the policy is unit-tested.
/// `probes` is clamped to the index's `lists` later, where that is known;
/// `usize::MAX` means "every cell".
fn filtered_search_shape(
    n_match: usize,
    n_live: usize,
    k: usize,
    probes: usize,
    exact_max: usize,
) -> (crate::index::filter::FilterMode, usize, usize) {
    use crate::index::filter::FilterMode;
    // Score every match when they fit the candidate window or the
    // `turbovec.filter_exact_max` budget: the executor then reranks all of
    // them exactly, so the top-k is exact (recall 1.0).  Past it, rerank
    // cost would grow with the match count, so mask and widen instead.
    if n_match <= k.max(exact_max) {
        return (FilterMode::Exact, n_match, usize::MAX);
    }
    // Masked: the kernel scores only matching slots, so widen both axes by
    // 1/selectivity.  Probes, so the scan reaches as many matching rows as
    // an unfiltered scan would; and `k`, the candidate count among them,
    // which an unfiltered scan's `k` would have drawn from `scale` times as
    // many rows.  Measured on 200k x 64-d IVF: at 10% selectivity a 32-row
    // window recalled 0.754 of the filtered top-10, 256 rows 0.976.
    // `k` is capped at the matches and at `exact_max` (the rerank budget).
    let scale = n_live.max(1).div_ceil(n_match.max(1));
    let k = k.saturating_mul(scale).min(n_match).min(exact_max.max(k));
    (FilterMode::Masked, k, probes.saturating_mul(scale))
}

#[cfg(any(test, feature = "pg_test"))]
pub(crate) fn filtered_search_shape_for_test(
    n_match: usize,
    n_live: usize,
    k: usize,
    probes: usize,
    exact_max: usize,
) -> (crate::index::filter::FilterMode, usize, usize) {
    filtered_search_shape(n_match, n_live, k, probes, exact_max)
}

/// Parse the `turbovec.allowlist` GUC (a CSV of heap TIDs) into a
/// `HashSet<u64>` for this scan (Phase C operator-path allowlist).
///
/// The index AM keys every vector by its heap **TID** (the
/// `pgrx::itemptr::item_pointer_to_u64` encoding, `(block << 32) |
/// offset`), not by any heap `id` column — the index only ever sees
/// item pointers. So the allowlist is a set of those TID-encoded
/// bigints; the scan ANDs them into the slot mask by matching against
/// the slot→TID table the read path keeps. Callers build the set from
/// `ctid` (see docs/FILTERING.md § 3.5 for the SQL).
///
/// Returns `None` when the GUC is unset or empty (after trimming) —
/// the unfiltered hot path, so the caller pays nothing. Whitespace
/// around tokens is tolerated; empty tokens (e.g. a trailing comma)
/// are ignored. A non-integer token ERRORs the scan clearly. Tokens
/// are parsed as `i64` (the SQL bigint domain) then reinterpreted as
/// the `u64` TID domain.
fn parse_allowlist() -> Option<HashSet<u64>> {
    let raw = guc::ALLOWLIST.get()?;
    let s = raw.to_string_lossy();
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    let mut set = HashSet::new();
    for tok in s.split(',') {
        let tok = tok.trim();
        if tok.is_empty() {
            continue;
        }
        match tok.parse::<i64>() {
            Ok(v) => {
                set.insert(v as u64);
            }
            Err(_) => error!(
                "turbovec.allowlist: '{}' is not a valid bigint id (allowlist must be a CSV of bigint ids)",
                tok
            ),
        }
    }
    if set.is_empty() { None } else { Some(set) }
}

/// Encode a heap `ctid` into the bigint TID domain the
/// `turbovec.allowlist` GUC expects (Phase C operator-path
/// allowlist). This is the ergonomic front door for building an
/// allowlist from `ctid`: instead of the `(block << 32) | offset`
/// `split_part` incantation, write
///
/// ```sql
/// SELECT set_config('turbovec.allowlist',
///     (SELECT string_agg(turbovec.tid_to_bigint(ctid)::text, ',')
///      FROM items WHERE tenant_id = $1), false);
/// ```
///
/// The encoding matches `pgrx::itemptr::item_pointer_to_u64`
/// (`(block << 32) | offset`), i.e. exactly the value the AM stores
/// per slot, so the scan's allow-mask match is exact. Reinterpreted
/// as `i64` for the SQL `bigint` domain (TIDs never set the high
/// bit in practice, but the round-trip is bit-preserving either
/// way: the GUC parser reads `i64` then casts back to `u64`).
#[pg_extern(immutable, parallel_safe)]
fn tid_to_bigint(ctid: pg_sys::ItemPointerData) -> i64 {
    pgrx::itemptr::item_pointer_to_u64(ctid) as i64
}

/// Flat (non-IVF) top-`k` search, honouring the Phase C operator-path
/// allowlist. When `allow` is `None` this is exactly `arc.search` —
/// the unfiltered hot path, zero added work. When `allow` is `Some`:
///   - On a [`cache::ScanHandle::ReadOnly`] handle, build a by-slot
///     allowlist mask and route through `search_masked`, so the
///     blocked kernel skips 32-vector blocks with no allowed slot
///     (the in-kernel block-skip, on the operator path).
///   - On a `Mutable` handle (post-insert / dirty-xact mirror, whose
///     slot order has diverged so no slot mask applies), fall back to
///     a plain search and post-filter the returned ids by the
///     allowlist — a correctness backstop (the rarer path). To keep
///     the post-filtered top-`k` correct, the unfiltered search is
///     widened so the allowlisted neighbours that would survive aren't
///     starved by non-allowed ids ranking ahead of them.
/// [`flat_search`] that also excludes VACUUM-tombstoned slots, for an index
/// that carries a tombstone bitmap (an IVF index scanned flat). The bitmap is
/// indexed by ON-DISK slot, so it is applied only as an in-kernel slot mask on
/// a handle whose slot order IS the on-disk order (`ReadOnly`, `Bq`). The
/// writer's own `Mutable` copy is not masked: `IdMapIndex::remove`
/// swap-removes on an ON CONFLICT re-add, so its slots can diverge from disk
/// and a slot-position filter could drop a live row. That copy is short-lived:
/// `cache::clear_dirty` drops it at commit whenever the index carries
/// tombstones, so other backends and this backend's later transactions always
/// scan a freshly loaded `ReadOnly` copy. Within the writing transaction its
/// tombstoned candidates are still rejected by the heap fetch unless their TID
/// was reused (the pre-existing in-transaction gap, unchanged).
fn flat_search_live(
    arc: &cache::ScanHandle,
    query: &[f32],
    k: usize,
    allow: Option<&HashSet<u64>>,
    tombstones: &[u8],
) -> (Vec<f32>, Vec<u64>) {
    if tombstones.iter().all(|&b| b == 0) {
        return flat_search(arc, query, k, allow);
    }
    let mask = match allow {
        Some(set) => arc.allow_slot_mask(set),
        None => arc.allow_all_slot_mask(),
    };
    if let Some(mut m) = mask {
        apply_tombstones(&mut m, tombstones);
        if let Some(res) = arc.search_masked(query, k, &m) {
            return res;
        }
    }
    flat_search(arc, query, k, allow)
}

fn flat_search(
    arc: &cache::ScanHandle,
    query: &[f32],
    k: usize,
    allow: Option<&HashSet<u64>>,
) -> (Vec<f32>, Vec<u64>) {
    let Some(set) = allow else {
        return arc.search(query, k);
    };
    if let Some(mask) = arc.allow_slot_mask(set) {
        // ReadOnly: in-kernel block-skip over the allowlist mask.
        if let Some(res) = arc.search_masked(query, k, &mask) {
            return res;
        }
    }
    // Mutable: this transaction's own copy, searched over exactly the
    // allowed ids, so a selective set is not starved by unfiltered
    // neighbours ranking ahead of it.
    if let Some(res) = arc.search_allowed_ids(query, k, set) {
        return res;
    }
    // Ooc fallback: search wide, then post-filter by the
    // allowlist. Widen so allowed neighbours ranked behind non-allowed
    // ids still surface (cap at the live corpus).
    let n = arc.len();
    let wide = k.saturating_mul(8).min(n.max(1)).max(k);
    let (scores, ids) = arc.search(query, wide);
    let mut out_s = Vec::with_capacity(k);
    let mut out_i = Vec::with_capacity(k);
    for (s, id) in scores.iter().zip(ids.iter()) {
        if set.contains(id) {
            out_s.push(*s);
            out_i.push(*id);
            if out_i.len() == k {
                break;
            }
        }
    }
    (out_s, out_i)
}

/// Append the candidates in `(scores, ids)` that haven't already been
/// emitted to the current batch (`results` / `distances`), converting
/// turbovec cosine scores to executor-facing distances. Used for both
/// the initial search and every iterative refill. Skipping
/// already-emitted TIDs is what makes refills dedup-safe regardless of
/// turbovec's `search(q, 2k)` prefix (in)stability.
#[inline]
unsafe fn populate_batch(opaque: *mut ScanOpaque, scores: &[f32], ids: &[u64]) {
    for (s, id) in scores.iter().zip(ids.iter()) {
        if (*opaque).emitted.contains(id) {
            continue;
        }
        (*opaque).results.push(*id);
        let dist = (1.0 - f64::from(*s)).clamp(0.0, 2.0);
        (*opaque).distances.push(dist);
    }
}

/// Iterative refill (`turbovec.iterative_scan != off`).
///
/// **Flat indexes (v1.8.0 behaviour, unchanged):** grow `k`
/// (doubling, capped at `min(max_scan_tuples, n_live)`), re-run the
/// flat search, append the newly-seen candidates.
///
/// **IVF indexes (IVF-3):** WIDEN the probe set first — double the
/// number of probed cells (`probes`, `2*probes`, `4*probes`, …) up to
/// `min(max_probes, lists)`, re-run the coarse search to pick that
/// many nearest cells, rebuild the cell mask, and re-run the
/// cell-restricted fine search. `k` (the candidate count *within* the
/// probed cells) also grows so the wider cell set can surface more
/// candidates. This is the IVF analogue of `ivfflat.max_probes`: it
/// fixes under-return when a selective `WHERE` filter's matches live
/// in cells that weren't in the initial `probes` nearest set —
/// growing `k` alone (IVF-2) could never reach them because they
/// weren't in the probed cells at all. When `probes` reaches `lists`
/// the whole corpus has been scanned; once `k` is also maxed the scan
/// is exhausted. `max_scan_tuples` still caps `k` as a backstop.
///
/// Dedup across widening batches reuses the existing emitted-TID set
/// in [`populate_batch`], so re-probing a wider cell set that includes
/// already-returned ids never double-emits.
///
/// Returns `true` if the caller should keep draining (new candidates
/// appended, or another widening/k-growth is still possible). Returns
/// `false` only when the scan is exhausted: iterative scan is off, or
/// the probe set is at its cap AND `k` has reached its ceiling.
unsafe fn try_refill(scan: pg_sys::IndexScanDesc, opaque: *mut ScanOpaque) -> bool {
    if crate::guc::ITERATIVE_SCAN.get() == crate::guc::IterativeScanMode::Off {
        return false;
    }
    let arc = match &(*opaque).arc {
        Some(a) => a.clone(),
        None => return false,
    };
    let n_live = (*opaque).n_live;
    let max_scan = (crate::guc::MAX_SCAN_TUPLES.get() as usize).max(1);
    // Hard ceiling on k: never look past the live corpus, never past
    // the max_scan_tuples budget.
    let k_ceiling = n_live.min(max_scan);
    let old_k = (*opaque).current_k;

    // IVF path: widen the probe set, then re-run the cell-restricted
    // search. Borrow-check: take the ctx out, mutate, put it back.
    if (*opaque).ivf.is_some() {
        let mut ctx = (*opaque).ivf.take().unwrap();
        // Cap on probe widening: min(max_probes, lists).
        let max_probes = (crate::guc::MAX_PROBES.get() as usize).clamp(1, ctx.lists);
        let can_widen = ctx.probes < max_probes;
        let can_grow_k = old_k < k_ceiling;
        if !can_widen && !can_grow_k {
            // Probe set is at its cap and k is maxed — exhausted.
            // (When max_probes == lists this means the whole corpus
            // has been scanned.) Put the ctx back so a later call
            // sees a consistent state.
            (*opaque).ivf = Some(ctx);
            return false;
        }

        // Phase B-1/B-2 out-of-core refill: widen the probe set (the
        // OOC index re-coarse-probes from its cached centroids),
        // then gather the wider cell set off the mmap. Same widening
        // schedule + same k-growth as the whole-load path, so the
        // iterative results match.
        if let Some(ooc) = ctx.ooc.clone() {
            if can_widen {
                let new_probes = (ctx.probes.saturating_mul(2))
                    .min(max_probes)
                    .max(ctx.probes + 1);
                let unit = kernels::normalise_to_vec(&(*opaque).query);
                ctx.probed_cells = ooc.coarse_probe_cells(&unit, new_probes);
                ctx.probes = new_probes;
            }
            let new_k = (old_k.saturating_mul(2)).min(k_ceiling).max(old_k + 1);
            let before = (*opaque).results.len();
            let (scores, ids) = ooc
                .search_ooc(
                    (*scan).indexRelation,
                    &(*opaque).query,
                    new_k,
                    &ctx.probed_cells,
                    &ctx.tombstones,
                    (*opaque).allow.as_ref(),
                )
                .unwrap_or_else(|| (Vec::new(), Vec::new()));
            (*opaque).current_k = new_k;
            let probes_now = ctx.probes;
            (*opaque).ivf = Some(ctx);
            populate_batch(opaque, &scores, &ids);
            if (*opaque).results.len() > before {
                return true;
            }
            return probes_now < max_probes || (*opaque).current_k < k_ceiling;
        }

        // Widen probes (double, capped). Rebuild the mask only when
        // the probe set actually grew.
        if can_widen {
            let new_probes = (ctx.probes.saturating_mul(2))
                .min(max_probes)
                .max(ctx.probes + 1);
            let probed = crate::index::ivf::coarse_probe(
                &ctx.centroids,
                ctx.lists,
                ctx.q_rot.len(),
                &ctx.q_rot,
                new_probes,
            );
            ctx.mask = ctx.directory.probe_mask(&probed, n_live);
            apply_tombstones(&mut ctx.mask, &ctx.tombstones);
            // Phase C: re-AND the allowlist into the rebuilt mask so
            // the widened probe set stays restricted to allowed slots.
            apply_allowlist(&mut ctx.mask, &arc, (*opaque).allow.as_ref());
            ctx.probes = new_probes;
        }
        // Grow k within the (possibly wider) cell set so the extra
        // cells can contribute candidates. Floor at old_k + 1 to
        // guarantee forward progress even when probes alone widened.
        let new_k = (old_k.saturating_mul(2)).min(k_ceiling).max(old_k + 1);
        let before = (*opaque).results.len();
        let (scores, ids) = arc
            .search_masked(&(*opaque).query, new_k, &ctx.mask)
            // Defensive: the ReadOnly arm this ctx came from always
            // returns Some; fall back to flat only if that ever
            // changes (e.g. handle swapped mid-scan).
            .unwrap_or_else(|| {
                flat_search_live(
                    &arc,
                    &(*opaque).query,
                    new_k,
                    (*opaque).allow.as_ref(),
                    &(*opaque).flat_tombstones,
                )
            });
        (*opaque).current_k = new_k;
        (*opaque).ivf = Some(ctx);
        populate_batch(opaque, &scores, &ids);
        if (*opaque).results.len() > before {
            return true;
        }
        // Nothing new this round. Keep going only if the probe set or
        // k can still grow on the next attempt.
        let ctx_ref = (*opaque).ivf.as_ref().unwrap();
        let max_probes2 = (crate::guc::MAX_PROBES.get() as usize).clamp(1, ctx_ref.lists);
        return ctx_ref.probes < max_probes2 || (*opaque).current_k < k_ceiling;
    }

    // Flat path (v1.8.0): grow k only.
    if old_k >= k_ceiling {
        // Already examined as many candidates as we're allowed to.
        return false;
    }
    let new_k = (old_k.saturating_mul(2)).min(k_ceiling).max(old_k + 1);
    let before = (*opaque).results.len();
    let (scores, ids) = flat_search_live(
        &arc,
        &(*opaque).query,
        new_k,
        (*opaque).allow.as_ref(),
        &(*opaque).flat_tombstones,
    );
    (*opaque).current_k = new_k;
    populate_batch(opaque, &scores, &ids);
    if (*opaque).results.len() > before {
        // New candidates appended; caller can drain them.
        true
    } else {
        // The larger search surfaced nothing we hadn't already
        // emitted (heavy tie clustering, or the corpus is exhausted).
        // If k can still grow, signal the caller to try again with a
        // bigger k; otherwise we're done.
        new_k < k_ceiling
    }
}

#[cfg(test)]
mod duplicate_id_tests {
    use super::first_duplicate_id;

    // The bijection check behind assert_ids_unique_or_reindex (the
    // 2026-07-30 duplicate-id-corrupt-.tvim fix). A clean slot_to_id
    // table has no repeats; a corrupt one (e.g. left by pg_resetwal)
    // repeats an id across two slots, which we must detect at open
    // and turn into a REINDEX hint rather than silently mis-serve.
    #[test]
    fn detects_duplicate_ids() {
        // Clean / bijective tables: no duplicate.
        assert_eq!(first_duplicate_id(&[]), None);
        assert_eq!(first_duplicate_id(&[42]), None);
        assert_eq!(first_duplicate_id(&[1, 2, 3, 4, 5]), None);
        // ids need not be dense or sorted, just unique.
        assert_eq!(first_duplicate_id(&[9, 0, 100, 7, 2821253]), None);

        // Corrupt tables: a repeated id is reported (the first one hit).
        assert_eq!(first_duplicate_id(&[1, 2, 2, 3]), Some(2));
        assert_eq!(first_duplicate_id(&[5, 5]), Some(5)); // adjacent
        assert_eq!(first_duplicate_id(&[1, 2, 3, 1]), Some(1)); // far apart
        // The exact id the reporter saw fail (num 2821253) duplicated.
        assert_eq!(
            first_duplicate_id(&[10, 2821253, 11, 2821253, 12]),
            Some(2821253)
        );
    }
}
