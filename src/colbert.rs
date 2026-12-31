//! Phase F-1 — index-native late interaction (ColBERT MaxSim), first
//! cut..
//!
//! ColBERT scores a (query, doc) pair as
//! `MaxSim(Q, D) = sum_{q in Q} max_{d in D} sim(q, d)` over per-token
//! vectors. pg_turbovec already ships the **stage-2** half: Phase D's
//! `turbovec.max_sim(query vector[], doc vector[])` (`src/hybrid.rs`)
//! computes MaxSim exactly. What Phase D cannot do is **stage-1
//! recall**: its candidate set is capped by the *pooled* (mean)
//! document vector, so a doc retrieved only if its mean token vector
//! is near the query. The queries ColBERT was built for — rare
//! entities, specific terms, long docs where one passage matters —
//! need retrieval by *best single token*, which this function adds.
//!
//! `turbovec.colbert_search` is a two-stage SET-returning function
//! (the `turbovec.knn` model — no index AM, no `ORDER BY` operator,
//! no `amrescan` rewrite):
//!
//!   1. **Stage 1 (index-accelerated candidate generation).** Build /
//!      load a backend-cached flat token index — ONE slot per token
//!      across all docs, the slot's id being the token's **doc id**
//!      (many slots share a doc id; `IdMapIndex` is fed synthetic
//!      unique slot-ids and the real doc-ids are kept separately, the
//!      same trick the IVF build uses for soft-assign duplicates).
//!      Run ONE batched search of all |Q| query tokens against the
//!      token index, union the hit doc-ids into a candidate set.
//!   2. **Stage 2 (exact re-rank).** For each candidate doc, compute
//!      exact MaxSim against the doc's full token array read from the
//!      heap (reusing Phase D's kernel). Return the top-`k` docs.
//!
//! No relfile, no wire-format change (the token index lives only in
//! the backend cache, like `turbovec.knn`). The on-disk
//! `MetaPageData::version` is untouched. The persistent token-index
//! AM (Phase F-2) is gated on F-1's measured recall delta — see the
//! plan doc.
//!
//! ```sql
//! turbovec.colbert_search(
//!     rel         regclass,
//!     id_col      text,        -- bigint doc key
//!     token_col   text,        -- a turbovec.vector[] column (per-doc tokens)
//!     query       turbovec.vector[],   -- the query's token vectors
//!     k           integer,     -- final top-k docs
//!     per_token_k integer DEFAULT 64,   -- stage-1 hits per query token
//!     candidate_n integer DEFAULT 256,  -- max candidate docs into stage 2
//!     bit_width   integer DEFAULT 4
//! ) RETURNS TABLE(id bigint, score double precision)
//! ```
//!
//! `STABLE PARALLEL SAFE`: deterministic within a snapshot.

use std::collections::HashMap;

use pgrx::PgRelation;
use pgrx::prelude::*;
use turbovec::IdMapIndex;

use crate::cache::{self, CacheKey};
use crate::guc;
use crate::index::relfile;
use crate::kernels;
use crate::relation::{attnum_for, qualified_name, row_signature, select_each};
use crate::vec::Vector;

/// Upper bound for `per_token_k` and `candidate_n`, the same as for
/// `turbovec.search_k`.  Both size result buffers.
const MAX_CANDIDATES: i32 = 100_000;

#[allow(clippy::too_many_arguments)]
#[pg_extern(stable, parallel_safe)]
fn colbert_search(
    rel: pg_sys::Oid,
    id_col: &str,
    token_col: &str,
    query: Vec<Vector>,
    k: i32,
    per_token_k: default!(i32, 64),
    candidate_n: default!(i32, 256),
    bit_width: default!(i32, 4),
) -> TableIterator<'static, (name!(id, i64), name!(score, f64))> {
    if k <= 0 {
        error!("turbovec.colbert_search: k must be positive (got {})", k);
    }
    for (name, value) in [("per_token_k", per_token_k), ("candidate_n", candidate_n)] {
        if !(1..=MAX_CANDIDATES).contains(&value) {
            error!(
                "turbovec.colbert_search: {name} must be between 1 and {MAX_CANDIDATES} (got {value})"
            );
        }
    }
    if !(2..=4).contains(&bit_width) {
        error!(
            "turbovec.colbert_search: bit_width must be 2, 3, or 4 (got {})",
            bit_width
        );
    }
    // Empty query: nothing to match -> no candidates (ColBERT
    // convention, mirrors Phase D max_sim).
    if query.is_empty() {
        return TableIterator::new(Vec::<(i64, f64)>::new());
    }

    // All query tokens must share one dimension (and it must be a
    // multiple of 8 for the turbovec kernel).
    let dim = query[0].dim();
    for (i, q) in query.iter().enumerate() {
        if q.dim() != dim {
            error!(
                "turbovec.colbert_search: query token {} has dim {} but token 0 has dim {} \
                 (all query tokens must share one dimension)",
                i,
                q.dim(),
                dim
            );
        }
    }
    if dim == 0 || dim % 8 != 0 {
        error!(
            "turbovec.colbert_search: query token dim must be a positive multiple of 8 \
             (turbovec constraint), got {}",
            dim
        );
    }

    let normalise = guc::NORMALIZE_ON_INSERT.get();

    // ---- Phase F-2: persistent token index fast path ----
    // If the table has a persistent ColBERT index on `token_col`
    // (CREATE INDEX ... USING turbovec (token_col vec_colbert_ops)),
    // stage 1 reads it from the relfile (via the AM cache / mmap
    // path) INSTEAD of rebuilding the backend-cached token index
    // every call. The persisted ids chain holds each token slot's doc
    // TID, so the candidate doc TIDs come straight off the index with
    // NO per-call SLOT_DOC rebuild — this is the F-1 ~28 MB/call leak
    // fix (the leak was the per-call build + the thread-local
    // slot→doc map; both are gone on this path). Stage 2 stays
    // heap-reread MaxSim (here keyed by ctid, since the index returns
    // TIDs). When no persistent index exists we fall through to the
    // F-1 backend-cache rebuild below.
    if let Some(scored) = colbert_search_persistent(
        rel,
        id_col,
        token_col,
        &query,
        dim,
        normalise,
        k as usize,
        per_token_k as usize,
        candidate_n as usize,
    ) {
        return TableIterator::new(scored);
    }

    // ---- Stage 1 (F-1 fallback): candidate doc-ids from a
    //      backend-cached token index rebuilt from the heap ----
    let candidates = stage1_candidates(
        rel,
        id_col,
        token_col,
        &query,
        dim,
        bit_width,
        per_token_k as usize,
        candidate_n as usize,
        normalise,
    );
    if candidates.is_empty() {
        return TableIterator::new(Vec::<(i64, f64)>::new());
    }

    // ---- Stage 2: exact MaxSim re-rank from the heap token arrays ----
    let doc_tokens = fetch_doc_tokens(rel, id_col, token_col, dim, &candidates);

    // Normalise the query tokens once if configured (so stage-2 dot ==
    // cosine, matching the stage-1 index which was built normalised).
    let q_norm: Vec<Vec<f32>> = query
        .iter()
        .map(|q| {
            if normalise {
                kernels::normalise_to_vec(q.as_slice())
            } else {
                q.as_slice().to_vec()
            }
        })
        .collect();

    let mut scored: Vec<(i64, f64)> = doc_tokens
        .into_iter()
        .map(|(doc_id, tokens)| {
            let score = max_sim_dot(&q_norm, &tokens, dim);
            (doc_id, score)
        })
        .collect();

    // Top-k by score descending; deterministic tie-break by doc id so
    // the ranking is reproducible.
    scored.sort_unstable_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.0.cmp(&b.0))
    });
    scored.truncate(k as usize);

    TableIterator::new(scored)
}

/// Phase F-2 persistent-index flow. Returns `Some(top-k (id, score))`
/// when a persistent ColBERT index exists on `(rel, token_col)` and
/// was used; returns `None` (caller falls back to the F-1 backend-
/// cache rebuild) when no such index exists.
///
/// Stage 1 reads the persistent token index from the relfile (warm
/// from the shared cache after the first call), batch-searches the
/// query tokens, and unions the hit doc TIDs into a candidate set
/// capped at `candidate_n` (best stage-1 token score first). Stage 2
/// fetches each candidate doc's full token array from the heap BY
/// CTID (the index keys slots by TID, not by the bigint id column)
/// and exact-MaxSim-reranks, returning the top-`k` `(id, score)`.
///
/// The table stays locked from before the index is read until the docs are
/// fetched, so that VACUUM cannot truncate away a page a TID points to.
#[allow(clippy::too_many_arguments)]
fn colbert_search_persistent(
    rel: pg_sys::Oid,
    id_col: &str,
    token_col: &str,
    query: &[Vector],
    dim: usize,
    normalise: bool,
    k: usize,
    per_token_k: usize,
    candidate_n: usize,
) -> Option<Vec<(i64, f64)>> {
    let heap = unsafe { PgRelation::with_lock(rel, pg_sys::AccessShareLock as pg_sys::LOCKMODE) };
    let indexoid = unsafe { find_colbert_index(&heap, attnum_for(rel, token_col))? };

    // Load (or warm-hit) the persistent token index as a read-only
    // handle, plus its per-slot tombstone bitmap (VACUUM-deleted
    // slots). `None` ⇒ the index exists in the catalog but isn't a
    // usable colbert relfile (empty / not-yet-built / wrong kind);
    // fall back to the F-1 rebuild.
    let (handle, tombstones) = load_persistent_colbert(indexoid)?;
    if handle.is_empty() {
        // Empty persistent index: no candidates. Return an explicit
        // empty result (the index WAS used) rather than falling back
        // to a full heap rebuild.
        return Some(Vec::new());
    }

    // Flatten + normalise the query tokens row-major (nq * dim).
    let nq = query.len();
    let mut q_flat: Vec<f32> = Vec::with_capacity(nq * dim);
    for q in query {
        if normalise {
            q_flat.extend_from_slice(&kernels::normalise_to_vec(q.as_slice()));
        } else {
            q_flat.extend_from_slice(q.as_slice());
        }
    }

    // Stage 1: one batched search of all query tokens. The handle maps
    // each result slot through the persisted ids chain (= the token's
    // doc TID, with duplicates), so `ids` are doc TIDs directly. No
    // SLOT_DOC thread-local, no per-call index build.
    //
    // VACUUM masking: a deleted doc's TID kills ALL its token slots
    // (every token slot carries that doc's TID), so they are tombstoned
    // by `ivf_tombstone_dead`. We build a keep-mask that excludes the
    // tombstoned slots and route through `search_masked` so dead
    // tokens are never scored or returned. With no tombstones the mask
    // is all-true and the result equals the unmasked search.
    let take = per_token_k.min(handle.len()).max(1);
    let (scores, tids) = if tombstones.is_empty() {
        handle.search(&q_flat, take)
    } else {
        let n_live = handle.len();
        let mut mask = vec![true; n_live];
        for (slot, m) in mask.iter_mut().enumerate() {
            let byte = slot / 8;
            if byte < tombstones.len() && (tombstones[byte] >> (slot % 8)) & 1 != 0 {
                *m = false;
            }
        }
        match handle.search_masked(&q_flat, take, &mask) {
            Some(r) => r,
            // A Mutable/Ooc handle has no slot mask; colbert load only
            // ever installs a ReadOnly handle, so this is unreachable
            // in practice. Fall back to the unmasked search.
            None => handle.search(&q_flat, take),
        }
    };

    // Union by doc TID, keeping the best (max) stage-1 token score per
    // doc, then cap at candidate_n by that score (deterministic:
    // score desc, then TID asc).
    let mut best: HashMap<u64, f32> = HashMap::new();
    for (tid, score) in tids.iter().zip(scores.iter()) {
        best.entry(*tid)
            .and_modify(|s| {
                if *score > *s {
                    *s = *score;
                }
            })
            .or_insert(*score);
    }
    let mut docs: Vec<(u64, f32)> = best.into_iter().collect();
    docs.sort_unstable_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.0.cmp(&b.0))
    });
    docs.truncate(candidate_n);
    let candidate_tids = unsafe { visible_versions(&heap, docs.into_iter().map(|(t, _)| t)) };

    // Stage 2: exact MaxSim rerank from the heap token arrays, fetched
    // by ctid.
    let doc_tokens = fetch_doc_tokens_by_ctid(rel, id_col, token_col, dim, candidate_tids);
    let q_norm: Vec<Vec<f32>> = query
        .iter()
        .map(|q| {
            if normalise {
                kernels::normalise_to_vec(q.as_slice())
            } else {
                q.as_slice().to_vec()
            }
        })
        .collect();
    let mut scored: Vec<(i64, f64)> = doc_tokens
        .into_iter()
        .map(|(doc_id, tokens)| (doc_id, max_sim_dot(&q_norm, &tokens, dim)))
        .collect();
    scored.sort_unstable_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.0.cmp(&b.0))
    });
    scored.truncate(k);
    Some(scored)
}

/// Find a persistent ColBERT index on column `attnum` of `heap` that covers
/// all of the table's docs. We confirm the colbert KIND by reading the index
/// meta in [`load_persistent_colbert`].
///
/// An invalid or partial index may lack docs, and so does one on a table
/// with inheritance children, whose rows it does not cover. Any relation but
/// a plain heap table has no TIDs an index could return.
///
/// # Safety
/// The caller holds a lock on `heap`.
unsafe fn find_colbert_index(heap: &PgRelation, attnum: i16) -> Option<pg_sys::Oid> {
    if !(heap.is_table() || heap.is_matview())
        || (*heap.rd_rel).relam != pg_sys::HEAP_TABLE_AM_OID
        || pg_sys::has_subclass(heap.oid())
    {
        return None;
    }
    let am = pg_sys::get_index_am_oid(c"turbovec".as_ptr(), false);
    let lock = pg_sys::AccessShareLock as pg_sys::LOCKMODE;
    let indexes = pg_sys::RelationGetIndexList(heap.as_ptr());
    (0..pg_sys::list_length(indexes))
        .map(|i| PgRelation::with_lock(pg_sys::list_nth_oid(indexes, i), lock))
        .find(|index| {
            let form = &*index.rd_index;
            (*index.rd_rel).relam == am
                && form.indisvalid
                && form.indnatts == 1
                && form.indkey.values.as_slice(1)[0] == attnum
                && pg_sys::RelationGetIndexPredicate(index.as_ptr()).is_null()
        })
        .map(|index| index.oid())
}

/// The TIDs of the row versions the active snapshot sees, for the rows whose
/// index entries have the given TIDs. The two differ after a HOT update: the
/// index keeps the TID of the row's first version.
///
/// # Safety
/// `heap` is a heap table, locked since before the index was read.
unsafe fn visible_versions(
    heap: &PgRelation,
    tids: impl Iterator<Item = u64>,
) -> Vec<pg_sys::ItemPointerData> {
    let snapshot = pg_sys::GetActiveSnapshot();
    let mut visible = Vec::new();
    for tid in tids {
        let (block, offset) = pgrx::itemptr::u64_to_item_pointer_parts(tid);
        let mut tid = pg_sys::ItemPointerData::default();
        pgrx::itemptr::item_pointer_set_all(&mut tid, block, offset);
        let mut tuple = pg_sys::HeapTupleData::default();

        let buffer = pg_sys::ReadBuffer(heap.as_ptr(), block);
        pg_sys::LockBuffer(buffer, relfile::lock_buffer_mode(pg_sys::BUFFER_LOCK_SHARE));
        let found = pg_sys::heap_hot_search_buffer(
            &mut tid,
            heap.as_ptr(),
            buffer,
            snapshot,
            &mut tuple,
            std::ptr::null_mut(),
            true,
        );
        pg_sys::UnlockReleaseBuffer(buffer);
        if found {
            visible.push(tid);
        }
    }
    visible
}

/// Load the persistent ColBERT token index as a read-only scan
/// handle: a warm hit from the shared cache, or a cold relfile read
/// that builds + installs a [`cache::ReadOnlyIndex`]. Returns `None`
/// when the index relfile isn't a usable colbert index (empty,
/// not-yet-built, or — defensively — not kind=colbert). The handle is
/// cached keyed by `(indexoid, attnum=0, relfilenode, am_version)`,
/// so repeated `colbert_search` calls in a backend reuse the SAME
/// resident index instead of rebuilding one per call (the F-1 leak
/// fix). The cache entry is dropped/reloaded automatically when the
/// relfile changes (REINDEX) or am_version bumps (VACUUM).
///
/// # Safety note
/// Opens the index relation under AccessShareLock for the duration of
/// the read, then closes it (the cached `ReadOnlyIndex` owns copies
/// of all the bytes it needs, so nothing borrows the relation after
/// close).
fn load_persistent_colbert(indexoid: pg_sys::Oid) -> Option<(cache::ScanHandle, Vec<u8>)> {
    unsafe {
        let index_rel = pg_sys::index_open(indexoid, pg_sys::AccessShareLock as i32);
        if index_rel.is_null() {
            return None;
        }
        // RAII-ish: ensure index_close runs on every return path.
        let result = load_persistent_colbert_inner(index_rel, indexoid);
        pg_sys::index_close(index_rel, pg_sys::AccessShareLock as i32);
        result
    }
}

/// Inner body of [`load_persistent_colbert`] with the index relation
/// already open. Split out so the caller can guarantee `index_close`
/// on every path.
///
/// # Safety
/// `index_rel` is a live, locked index relation; `indexoid` is its
/// oid.
unsafe fn load_persistent_colbert_inner(
    index_rel: pg_sys::Relation,
    indexoid: pg_sys::Oid,
) -> Option<(cache::ScanHandle, Vec<u8>)> {
    let meta = relfile::read_meta(index_rel)?;
    // Only a genuinely-colbert relfile with rows is usable here.
    if !meta.is_colbert() || meta.n_vectors == 0 {
        return None;
    }
    // Per-slot tombstone bitmap (VACUUM-deleted token slots). Empty
    // when nothing has been deleted. Read each call (it's small and
    // can change between calls without an am_version bump path that
    // the handle cache keys on — actually a VACUUM DOES bump
    // am_version, but reading it here is cheap and keeps the masking
    // correct even on a warm handle hit).
    let tombstones = relfile::read_tombstones(index_rel, &meta);
    let relfile_node = cache::relfilenode_from_relation(index_rel);
    let version_as_i64 = meta.am_version as i64;
    let key = CacheKey {
        rel_oid: indexoid,
        attnum: 0,
        bit_width: meta.bit_width,
        dim: meta.dim,
    };
    // Warm hit: reuse the resident index (the leak fix — no per-call
    // build, no growing thread-local).
    if cache::scan_needs_rebase(key, relfile_node, version_as_i64) {
        cache::rebase_dirty_entry(index_rel, key);
    }
    if let Some(h) = cache::scan_lookup(key, relfile_node, version_as_i64) {
        return Some((h, tombstones));
    }
    // Cold: read the relfile parts and build a ReadOnlyIndex. We read
    // the WHOLE index (codes/scales/ids + prepared blocked + rotation)
    // rather than the OOC cell-scoped path — colbert_search is a
    // function call, not a planner scan; the whole-load path is the
    // simplest correct reuse and the cache keeps it warm across calls.
    let (meta, codes, scales, ids) = relfile::read_full_consistent(index_rel, &meta);
    let stored = if meta.has_prepared_layout() {
        // wire v8 / turbovec 1.0.0: codebook + rotation derived from
        // (bit_width, dim); the SIMD-blocked layout is recomputed inside
        // `from_prepared_parts`. Only the per-index TQ+ pair is read
        // back (empty = identity today).
        let (tqplus_shift, tqplus_scale) = relfile::read_tqplus(index_rel, &meta);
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
    let bytes_per_vec = (meta.dim as usize * meta.bit_width as usize) / 8 + 4 + 64;
    let total_bytes = bytes_per_vec * (meta.n_vectors as usize).max(1);
    let version_as_i64 = meta.am_version as i64;
    let handle = cache::scan_install(key, stored, total_bytes, relfile_node, version_as_i64);
    Some((handle, tombstones))
}

/// Stage-2 token fetch for the persistent path: like [`fetch_doc_tokens`],
/// but for the row versions at `tids`.
fn fetch_doc_tokens_by_ctid(
    rel: pg_sys::Oid,
    id_col: &str,
    token_col: &str,
    dim: usize,
    tids: Vec<pg_sys::ItemPointerData>,
) -> Vec<(i64, Vec<f32>)> {
    let condition = "d.ctid OPERATOR(pg_catalog.=) ANY ($1)";
    let args = [tids.into()];
    read_docs(rel, id_col, token_col, dim, condition, &args, "d.ctid")
}

/// Read the docs of `rel` (aliased `d`) that satisfy the SQL `condition`, as
/// `(doc_id, flat n_tok*dim token buffer)`, in the given `order`. Skips a doc
/// with a token that is not `dim` finite values: it cannot be scored.
fn read_docs(
    rel: pg_sys::Oid,
    id_col: &str,
    token_col: &str,
    dim: usize,
    condition: &str,
    args: &[pgrx::datum::DatumWithOid<'_>],
    order: &str,
) -> Vec<(i64, Vec<f32>)> {
    let table = qualified_name(rel);
    let id_q = pgrx::spi::quote_identifier(id_col);
    let tok_q = pgrx::spi::quote_identifier(token_col);
    // One row per token. The order keeps the tokens of a doc together, and
    // the ordinality keeps them in array order (determinism).
    let sql = format!(
        "SELECT (d.{id_q})::bigint, u.token::turbovec.vector::real[] \
         FROM   {table} AS d, \
                pg_catalog.unnest(d.{tok_q}) WITH ORDINALITY AS u(token, ord) \
         WHERE  {condition} \
         ORDER  BY {order}, u.ord"
    );

    let mut docs: Vec<(i64, Vec<f32>)> = Vec::new();
    // Set while the doc at the end of `docs` turned out to be unusable.
    let mut bad = false;
    select_each(&sql, args, |row| {
        let (id, token) = unsafe { (row.get::<i64>(1), row.get::<Vec<Option<f32>>>(2)) };
        let (Some(id), Some(token)) = (id, token) else {
            return;
        };
        if docs.last().is_none_or(|(last, _)| *last != id) {
            if bad {
                docs.pop();
            }
            bad = false;
            docs.push((id, Vec::new()));
        }
        bad |= token.len() != dim || token.iter().any(|v| !v.is_some_and(f32::is_finite));
        if !bad {
            let (_, tokens) = docs.last_mut().expect("pushed above");
            tokens.extend(token.into_iter().flatten());
        }
    });
    if bad {
        docs.pop();
    }
    docs
}

/// Stage 1: build/load the backend-cached flat token index and return
/// the candidate doc-ids (union of the per-query-token nearest docs,
/// capped at `candidate_n`, ordered by best stage-1 token score so the
/// cap keeps the most promising docs).
#[allow(clippy::too_many_arguments)]
fn stage1_candidates(
    rel: pg_sys::Oid,
    id_col: &str,
    token_col: &str,
    query: &[Vector],
    dim: usize,
    bit_width: i32,
    per_token_k: usize,
    candidate_n: usize,
    normalise: bool,
) -> Vec<i64> {
    // Token-index cache key: NEGATE the token column's attnum so the
    // entry can never collide with a single-vector `turbovec.knn`
    // entry (positive attnum) or the index-AM entry (attnum = 0). The
    // token index is a fundamentally different shape (n_tokens slots,
    // not n_docs), so it must not share a key with a per-doc index on
    // the same column.
    let attnum = attnum_for(rel, token_col);
    let key = CacheKey {
        rel_oid: rel,
        attnum: -attnum.max(1),
        bit_width: bit_width as u8,
        dim: dim as u32,
    };
    let relfile = cache::current_relfilenode(rel);
    let signature = row_signature(rel, attnum_for(rel, id_col), normalise);

    // Flatten the query tokens into the row-major buffer the kernel
    // wants: nq * dim, normalised if configured.
    let nq = query.len();
    let mut q_flat: Vec<f32> = Vec::with_capacity(nq * dim);
    for q in query {
        if normalise {
            q_flat.extend_from_slice(&kernels::normalise_to_vec(q.as_slice()));
        } else {
            q_flat.extend_from_slice(q.as_slice());
        }
    }

    // Run the batched stage-1 search against the (cached or freshly
    // built) token index, returning slot->doc-id hits and their
    // scores. The slot->doc map lives process-local in SLOT_DOC,
    // keyed identically to the index cache, so a warm hit reuses it.
    let warm = signature.and_then(|s| cache::lookup(key, relfile, s));
    let warm_map = SLOT_DOC.with(|m| m.borrow().get(&key).cloned());
    let hits: Vec<(i64, f32)> = match (warm, warm_map) {
        // Warm cache hit AND we still have the slot->doc map: reuse both.
        (Some(idx_arc), Some(slot_doc)) => {
            let guard = idx_arc.read();
            search_tokens(&guard, &slot_doc, &q_flat, nq, per_token_k)
        }
        // Either the index or its slot->doc map is missing (cold, or
        // the thread-local was cleared / a different backend warmed
        // the index). Rebuild from the heap so the two stay paired.
        _ => {
            let (idx, slot_doc, n_tokens) =
                build_token_index(rel, id_col, token_col, dim, bit_width, normalise);
            if n_tokens == 0 {
                return Vec::new();
            }
            let hits = search_tokens(&idx, &slot_doc, &q_flat, nq, per_token_k);
            if let Some(signature) = signature {
                // Approximate resident bytes for the cache budget: per-token
                // packed codes + scale + the slot->doc map (8 B/slot) +
                // id-map overhead heuristic.
                let bytes_per_tok = (dim * bit_width as usize) / 8 + 4 + 8 + 64;
                let total_bytes = bytes_per_tok * n_tokens;
                cache::insert(key, idx, total_bytes, relfile, signature);
                // The LRU cache cannot evict from SLOT_DOC, so hold only the
                // latest map: one per corpus would pile up for as long as
                // the backend lives.
                SLOT_DOC.with_borrow_mut(|m| {
                    m.clear();
                    m.insert(key, slot_doc);
                });
            }
            hits
        }
    };

    // Union hits by doc-id, keeping the BEST (max) stage-1 token score
    // per doc. Then take the top `candidate_n` docs by that score so a
    // large per_token_k * nq hit set is capped to the most promising
    // candidates before the (more expensive) exact stage-2 rerank.
    let mut best: HashMap<i64, f32> = HashMap::new();
    for (doc_id, score) in hits {
        best.entry(doc_id)
            .and_modify(|s| {
                if score > *s {
                    *s = score;
                }
            })
            .or_insert(score);
    }
    let mut docs: Vec<(i64, f32)> = best.into_iter().collect();
    // Deterministic: best score desc, then doc id asc.
    docs.sort_unstable_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.0.cmp(&b.0))
    });
    docs.truncate(candidate_n);
    docs.into_iter().map(|(id, _)| id).collect()
}

thread_local! {
    /// Process-local slot->doc-id map for each cached token index. The
    /// `IdMapIndex` stores synthetic slot-ids (0..n_tokens); the real
    /// per-token doc-ids are kept here, parallel to the cache entry,
    /// so a warm cache hit doesn't have to rebuild the index just to
    /// recover the mapping. Keyed identically to the index cache.
    static SLOT_DOC: std::cell::RefCell<HashMap<CacheKey, Vec<i64>>> =
        std::cell::RefCell::new(HashMap::new());
}

/// Run a batched search of `nq` query tokens (row-major `q_flat`,
/// length `nq*dim`) against the token index, returning `(doc_id,
/// score)` for every hit, mapping each result slot through
/// `slot_doc`. The kernel returns `nq * k` results row-major per
/// query; a slot id out of range of `slot_doc` (shouldn't happen) is
/// skipped.
fn search_tokens(
    idx: &IdMapIndex,
    slot_doc: &[i64],
    q_flat: &[f32],
    nq: usize,
    per_token_k: usize,
) -> Vec<(i64, f32)> {
    if idx.is_empty() || nq == 0 || slot_doc.is_empty() {
        return Vec::new();
    }
    let take = per_token_k.min(idx.len());
    if take == 0 {
        return Vec::new();
    }
    // The index was built with synthetic slot-ids 0..n_tokens, so the
    // ids the kernel returns ARE slot indices into `slot_doc`.
    let (scores, slot_ids) = crate::cache::bounded(|| idx.search(q_flat, take));
    let mut out: Vec<(i64, f32)> = Vec::with_capacity(scores.len());
    for (slot, score) in slot_ids.iter().zip(scores.iter()) {
        let s = *slot as usize;
        if s < slot_doc.len() {
            out.push((slot_doc[s], *score));
        }
    }
    out
}

/// Build the flat token index from the heap: unnest each doc's
/// `token_col` array into per-token slots. Returns the index (keyed by
/// synthetic slot-ids 0..n_tokens), the parallel slot->doc-id map, and
/// the token count.
fn build_token_index(
    rel: pg_sys::Oid,
    id_col: &str,
    token_col: &str,
    dim: usize,
    bit_width: i32,
    normalise: bool,
) -> (IdMapIndex, Vec<i64>, usize) {
    let rows = collect_token_rows(rel, id_col, token_col, dim);
    if rows.is_empty() {
        let empty = IdMapIndex::new(dim, bit_width as usize)
            .expect("turbovec.colbert_search: invalid (dim, bit_width)");
        return (empty, Vec::new(), 0);
    }

    let mut flat: Vec<f32> = Vec::new();
    let mut slot_doc: Vec<i64> = Vec::new();
    for (doc_id, tokens) in &rows {
        // `tokens` is a flat n_tok*dim buffer for this doc.
        let n_tok = tokens.len() / dim;
        for t in 0..n_tok {
            let tok = &tokens[t * dim..(t + 1) * dim];
            if normalise {
                flat.extend_from_slice(&kernels::normalise_to_vec(tok));
            } else {
                flat.extend_from_slice(tok);
            }
            slot_doc.push(*doc_id);
        }
    }
    let n_tokens = slot_doc.len();
    if n_tokens == 0 {
        let empty = IdMapIndex::new(dim, bit_width as usize)
            .expect("turbovec.colbert_search: invalid (dim, bit_width)");
        return (empty, Vec::new(), 0);
    }

    // Synthetic unique slot-ids 0..n_tokens (the IVF/soft-assign trick:
    // IdMapIndex requires unique ids, the real doc-ids live in
    // slot_doc with duplicates).
    let synthetic: Vec<u64> = (0..n_tokens as u64).collect();
    let mut idx = IdMapIndex::new(dim, bit_width as usize)
        .expect("turbovec.colbert_search: invalid (dim, bit_width)");
    idx.add_with_ids(&flat, &synthetic)
        .unwrap_or_else(|e| error!("turbovec.colbert_search: add_with_ids failed: {:?}", e));

    (idx, slot_doc, n_tokens)
}

/// Exact stage-2 MaxSim using dot similarity (the Phase D kernel,
/// inlined to avoid re-wrapping `Vector`). `q_norm` is the list of
/// (already-normalised-if-configured) query token slices; `doc` is the
/// doc's flat n_tok*dim token buffer.
fn max_sim_dot(q_norm: &[Vec<f32>], doc: &[f32], dim: usize) -> f64 {
    if q_norm.is_empty() || doc.is_empty() {
        return 0.0;
    }
    let n_tok = doc.len() / dim;
    let mut total = 0.0_f64;
    for q in q_norm {
        let mut best = f64::NEG_INFINITY;
        for t in 0..n_tok {
            let d = &doc[t * dim..(t + 1) * dim];
            let s = kernels::dot(q, d);
            if s > best {
                best = s;
            }
        }
        // An empty doc (n_tok == 0) leaves best = -inf; guard to 0.
        if best.is_finite() {
            total += best;
        }
    }
    total
}

/// Fetch the full token arrays for the given candidate doc-ids from
/// the heap. Returns `(doc_id, flat n_tok*dim buffer)` per doc.
fn fetch_doc_tokens(
    rel: pg_sys::Oid,
    id_col: &str,
    token_col: &str,
    dim: usize,
    candidates: &[i64],
) -> Vec<(i64, Vec<f32>)> {
    let id_q = pgrx::spi::quote_identifier(id_col);
    let condition = format!("(d.{id_q}) OPERATOR(pg_catalog.=) ANY ($1)");
    let args = [candidates.to_vec().into()];
    read_docs(rel, id_col, token_col, dim, &condition, &args, "1")
}

/// Pull `(doc_id, flat token buffer)` rows for building the token
/// index: every doc of the table.
fn collect_token_rows(
    rel: pg_sys::Oid,
    id_col: &str,
    token_col: &str,
    dim: usize,
) -> Vec<(i64, Vec<f32>)> {
    let id_q = pgrx::spi::quote_identifier(id_col);
    let condition = format!("(d.{id_q}) IS NOT NULL");
    read_docs(rel, id_col, token_col, dim, &condition, &[], "1")
}

#[cfg(any(test, feature = "pg_test"))]
#[pgrx::pg_schema]
mod tests {
    #[allow(unused_imports)]
    use super::*;

    /// The ids `colbert_search()` returns for the one-token query
    /// `[1,0,0,0,0,0,0,0]`, best first.
    fn colbert_ids(rel: &str, id_col: &str, k: i32, extra: &str) -> Vec<i64> {
        Spi::connect(|client| {
            client
                .select(
                    &format!(
                        "SELECT id FROM turbovec.colbert_search('{rel}'::regclass, '{id_col}', \
                         'tokens', ARRAY['[1,0,0,0,0,0,0,0]']::turbovec.vector[], {k}{extra}) \
                         ORDER BY score DESC, id"
                    ),
                    None,
                    &[],
                )
                .unwrap()
                .map(|row| row.get::<i64>(1).unwrap().unwrap())
                .collect()
        })
    }

    /// Three docs at increasing angles from the query of [`colbert_ids`].
    fn three_docs(table: &str) {
        Spi::run(&format!(
            "CREATE TABLE {table} (id bigint, legacy_id bigint, lang text, views int, note int, \
               tokens turbovec.vector[]) WITH (fillfactor = 50); \
             INSERT INTO {table} VALUES \
               (1, 101, 'de', 0, 0, ARRAY['[1,0,0,0,0,0,0,0]','[0,0,1,0,0,0,0,0]']::turbovec.vector[]), \
               (2, 102, 'en', 0, 0, ARRAY['[0.6,0.8,0,0,0,0,0,0]']::turbovec.vector[]), \
               (3, 103, 'en', 0, 0, ARRAY['[0,1,0,0,0,0,0,0]']::turbovec.vector[])"
        ))
        .unwrap();
    }

    fn index_docs(table: &str, predicate: &str) {
        Spi::run(&format!(
            "CREATE INDEX {table}_i ON {table} \
             USING turbovec (tokens turbovec.vec_colbert_ops) {predicate}"
        ))
        .unwrap();
    }

    /// Without a ColBERT index: the cached token index follows the id column
    /// and an UPDATE that leaves the row count alone.
    #[pg_test]
    fn colbert_fallback_cache_is_not_stale() {
        three_docs("cc_stale");
        assert_eq!(colbert_ids("cc_stale", "id", 3, ""), [1, 2, 3]);
        assert_eq!(colbert_ids("cc_stale", "legacy_id", 3, ""), [101, 102, 103]);
        Spi::run(
            "UPDATE cc_stale SET tokens = ARRAY['[0,0,0,1,0,0,0,0]']::turbovec.vector[] WHERE id = 1; \
             UPDATE cc_stale SET tokens = ARRAY['[1,0,0,0,0,0,0,0]']::turbovec.vector[] WHERE id = 3",
        )
        .unwrap();
        assert_eq!(colbert_ids("cc_stale", "id", 1, ", per_token_k => 1"), [3]);
    }

    /// A HOT update leaves the index pointing at the root of the chain.  (An
    /// UPDATE that were not HOT would insert into the ColBERT index.)
    #[pg_test]
    fn colbert_finds_hot_updated_docs() {
        three_docs("cc_hot");
        index_docs("cc_hot", "");
        assert_eq!(colbert_ids("cc_hot", "id", 3, ""), [1, 2, 3]);
        Spi::run("UPDATE cc_hot SET views = views + 1 WHERE id = 1").unwrap();
        Spi::run("UPDATE cc_hot SET views = views + 1 WHERE id = 1").unwrap();
        let moved: Option<bool> =
            Spi::get_one("SELECT ctid <> '(0,1)' FROM cc_hot WHERE id = 1").unwrap();
        assert_eq!(moved, Some(true), "the UPDATE must have made a new version");
        assert_eq!(colbert_ids("cc_hot", "id", 3, ""), [1, 2, 3]);
        Spi::run("DELETE FROM cc_hot WHERE id = 1").unwrap();
        assert_eq!(colbert_ids("cc_hot", "id", 3, ""), [2, 3]);
    }

    /// A partial index lacks the docs outside its predicate.
    #[pg_test]
    fn colbert_skips_a_partial_index() {
        three_docs("cc_part");
        index_docs("cc_part", "WHERE lang = 'en'");
        assert_eq!(colbert_ids("cc_part", "id", 3, ""), [1, 2, 3]);
    }

    /// An invalid index (a CREATE INDEX CONCURRENTLY that failed) may lack
    /// any doc; here, one added while the index was not ready for inserts.
    #[pg_test]
    fn colbert_skips_an_invalid_index() {
        three_docs("cc_inval");
        index_docs("cc_inval", "");
        Spi::run(
            "UPDATE pg_index SET indisvalid = false, indisready = false \
               WHERE indexrelid = 'cc_inval_i'::regclass; \
             INSERT INTO cc_inval VALUES \
               (4, 104, 'fr', 0, 0, ARRAY['[1,0,0,0,0,0,0,0]']::turbovec.vector[])",
        )
        .unwrap();
        assert_eq!(colbert_ids("cc_inval", "id", 4, ""), [1, 4, 2, 3]);
    }

    /// A partitioned table's own index has no storage to read.
    #[pg_test]
    fn colbert_searches_a_partitioned_table() {
        Spi::run(
            "CREATE TABLE cc_parent (id bigint, tokens turbovec.vector[]) PARTITION BY LIST (id); \
             CREATE TABLE cc_parent_1 PARTITION OF cc_parent FOR VALUES IN (1); \
             CREATE TABLE cc_parent_2 PARTITION OF cc_parent FOR VALUES IN (2); \
             INSERT INTO cc_parent VALUES \
               (1, ARRAY['[1,0,0,0,0,0,0,0]']::turbovec.vector[]), \
               (2, ARRAY['[0.6,0.8,0,0,0,0,0,0]']::turbovec.vector[])",
        )
        .unwrap();
        index_docs("cc_parent", "");
        assert_eq!(colbert_ids("cc_parent", "id", 2, ""), [1, 2]);
    }

    /// The caller's column names cannot clash with the names in our SQL.
    #[pg_test]
    fn colbert_allows_any_column_name() {
        three_docs("cc_names");
        Spi::run(
            "ALTER TABLE cc_names RENAME views TO t; ALTER TABLE cc_names RENAME note TO ord; \
             ALTER TABLE cc_names ADD token int, ADD d int, ADD u int",
        )
        .unwrap();
        assert_eq!(colbert_ids("cc_names", "id", 3, ""), [1, 2, 3]);
        index_docs("cc_names", "");
        assert_eq!(colbert_ids("cc_names", "id", 3, ""), [1, 2, 3]);
    }

    /// The index covers the table alone, not the tables that inherit from it.
    #[pg_test]
    fn colbert_searches_inheritance_children() {
        three_docs("cc_inh");
        index_docs("cc_inh", "");
        Spi::run(
            "CREATE TABLE cc_inh_child () INHERITS (cc_inh); \
             INSERT INTO cc_inh_child VALUES \
               (4, 104, 'fr', 0, 0, ARRAY['[0.8,0.6,0,0,0,0,0,0]']::turbovec.vector[])",
        )
        .unwrap();
        assert_eq!(colbert_ids("cc_inh", "id", 4, ""), [1, 4, 2, 3]);
    }

    #[pg_test]
    #[should_panic(expected = "per_token_k must be between 1 and 100000 (got 2147483647)")]
    fn colbert_rejects_a_huge_per_token_k() {
        three_docs("cc_ptk");
        colbert_ids("cc_ptk", "id", 3, ", per_token_k => 2147483647");
    }

    #[pg_test]
    #[should_panic(expected = "candidate_n must be between 1 and 100000 (got 2147483647)")]
    fn colbert_rejects_a_huge_candidate_n() {
        three_docs("cc_cand");
        colbert_ids("cc_cand", "id", 3, ", candidate_n => 2147483647");
    }

    /// Search as the owner, so that the index is cached, then as a role that
    /// may not read the table.
    fn search_without_privileges(table: &str) {
        assert_eq!(colbert_ids(table, "id", 3, ""), [1, 2, 3]);
        Spi::run(&format!(
            "CREATE ROLE {table}_role; GRANT USAGE ON SCHEMA turbovec TO {table}_role; \
             SET ROLE {table}_role"
        ))
        .unwrap();
        colbert_ids(table, "id", 3, "");
    }

    #[pg_test]
    #[should_panic(expected = "permission denied for table cc_priv")]
    fn warm_colbert_fallback_needs_select() {
        three_docs("cc_priv");
        search_without_privileges("cc_priv");
    }

    #[pg_test]
    #[should_panic(expected = "permission denied for table cc_priv_ix")]
    fn warm_colbert_index_needs_select() {
        three_docs("cc_priv_ix");
        index_docs("cc_priv_ix", "");
        search_without_privileges("cc_priv_ix");
    }

    /// Nothing `colbert_search()` runs may resolve through the caller's
    /// search_path, with an index or without.
    #[pg_test]
    fn colbert_ignores_shadowing_objects() {
        three_docs("cc_evil");
        three_docs("cc_evil_ix");
        index_docs("cc_evil_ix", "");
        crate::relation::shadow_everything();
        assert_eq!(colbert_ids("public.cc_evil", "id", 3, ""), [1, 2, 3]);
        assert_eq!(colbert_ids("public.cc_evil", "id", 3, ""), [1, 2, 3]);
        assert_eq!(colbert_ids("public.cc_evil_ix", "id", 3, ""), [1, 2, 3]);
    }
}
