//! `ambulkdelete` / `amvacuumcleanup`.
//!
//! ## In-place page walk (Phase L hardening item 6)
//!
//! Earlier relfile builds rebuilt the entire `IdMapIndex` from
//! disk, removed dead ids in memory, and rewrote every chain page
//! via `relfile::write_full`. That cost O(n_vectors) of disk I/O
//! and WAL on every VACUUM regardless of how few rows died — a
//! single dead row in a 1 M-vector index rewrote ~200 MiB.
//!
//! The current implementation walks the existing chain pages and
//! does in-place swap-removes (analogue of `IdMapIndex::remove`):
//!
//! 1. Read the ids chain only (~8 MiB on 1 M rows) and ask the
//!    callback for each id; collect the dead slot indices.
//! 2. Sort dead slots **descending** and process from the back.
//!    For each dead slot `s` with `last = alive_count - 1`:
//!    - if `s == last`: nothing to copy, just decrement.
//!    - else: copy slot `last` → slot `s` on the codes / scales /
//!      ids chains (3 page writes per swap, each WAL-logged via
//!      `GenericXLog`), then decrement.
//!    Descending order guarantees the source `last` row is always
//!    a still-live row whose data hasn't been moved by an earlier
//!    iteration.
//! 3. Rewrite the meta page with the smaller `n_vectors` and a
//!    bumped `am_version` (drives the cache freshness check in
//!    `scan.rs`).
//!
//! The file keeps its size and later inserts reuse the free pages, as in a
//! btree; REINDEX gives them back.  Truncating here would need
//! AccessExclusiveLock, which a standby holds until the VACUUM ends, and
//! which cannot be taken under a parallel VACUUM.
//!
//! Cost: O(deleted) page writes + 1 meta write, vs.
//! the old O(total) full rewrite. WAL volume scales the same way.
//!
//! ## IVF indexes tombstone instead of swap-removing (Phase E-2)
//!
//! Swap-remove moves the global last live slot into a deleted hole.
//! For an IVF index (`lists > 0`) the codes/scales/ids chains are
//! cell-contiguous, so that move crosses cell boundaries and breaks
//! the cell directory's `[code_offset .. +n_vectors)` partition. The
//! pre-E-2 code blanked the v4 IVF meta fields after a swap-remove,
//! silently degrading the index to an O(n) flat scan — a production
//! latency landmine for a churning index.
//!
//! The IVF path instead leaves every row in place, leaves
//! `n_vectors` and the cell directory untouched, and ORs the dead
//! slots into a persisted per-slot tombstone bitmap (a new v4-additive
//! chain). Cells stay contiguous, the directory stays valid,
//! `has_ivf()` stays true, and the scan masks the tombstoned slots
//! out of its cell-restriction mask so dead rows are never returned.
//! A REINDEX compacts the dead space. See `docs/PRODUCTION.md`.

use pgrx::pg_sys;
use pgrx::prelude::*;

use crate::index::page::MetaPageData;
use crate::index::relfile;

/// `ambulkdelete`: process dead-tuple removal.
#[pgrx::pg_guard]
pub(crate) unsafe extern "C-unwind" fn ambulkdelete(
    info: *mut pg_sys::IndexVacuumInfo,
    stats: *mut pg_sys::IndexBulkDeleteResult,
    callback: pg_sys::IndexBulkDeleteCallback,
    callback_state: *mut std::ffi::c_void,
) -> *mut pg_sys::IndexBulkDeleteResult {
    let stats = if stats.is_null() {
        pg_sys::palloc0(std::mem::size_of::<pg_sys::IndexBulkDeleteResult>())
            as *mut pg_sys::IndexBulkDeleteResult
    } else {
        stats
    };
    if stats.is_null() {
        error!("turbovec: failed to allocate IndexBulkDeleteResult");
    }

    ambulkdelete_relfile((*info).index, stats, callback, callback_state)
}

unsafe fn ambulkdelete_relfile(
    index: pg_sys::Relation,
    stats: *mut pg_sys::IndexBulkDeleteResult,
    callback: pg_sys::IndexBulkDeleteCallback,
    callback_state: *mut std::ffi::c_void,
) -> *mut pg_sys::IndexBulkDeleteResult {
    let meta = match relfile::read_meta(index) {
        Some(m) if m.n_vectors > 0 => m,
        _ => return stats,
    };

    let Some(cb) = callback else {
        // No callback supplied (cleanup pass without dead
        // tuples) — nothing to remove.
        (*stats).num_index_tuples = meta.n_vectors as f64;
        return stats;
    };

    // v1.29.1 corruption fix #3 (VACUUM stale-snapshot race): take
    // the EXCLUSIVE relfile-rewrite lock BEFORE reading the ids chain
    // and hold it across the ENTIRE bulkdelete (read ids -> compute
    // dead slots -> swap-remove -> shrink). Previously
    // VACUUM read the ids (releasing its ShareLock), computed dead
    // slots, and only THEN took the write lock for the swap — using
    // the `meta`/`dead_slots` captured before the lock. A concurrent
    // insert-flush completing in that unlocked window rewrote the
    // relfile (new n_vectors / new ids order / new offsets), leaving
    // VACUUM's swap-remove operating on stale slot indices against
    // the just-rewritten chains — the true id-0 / duplicate-id
    // WRITE (not just a torn read). Now every read below uses the
    // meta RE-READ under the held lock, and no rewrite can interleave.
    // Released on every return path; auto-released on any error/abort.
    relfile::lock_relfile_write(index);
    let meta = match relfile::read_meta(index) {
        Some(m) if m.n_vectors > 0 => m,
        _ => {
            relfile::unlock_relfile_write(index);
            (*stats).num_index_tuples = 0.0;
            return stats;
        }
    };

    // Pass 1: read the ids chain only (cheap — 8 bytes per row
    // vs. stride_bytes for codes) and collect dead slot indices.
    // `read_ids_only` takes the ShareLock again; same-xact ShareLock
    // nested under our held ExclusiveLock does not self-conflict, and
    // it re-reads meta under that lock so it sees exactly the meta we
    // just read.
    let ids = relfile::read_ids_only(index, &meta);
    debug_assert_eq!(ids.len() as u64, meta.n_vectors);

    let tombstones = relfile::read_tombstones(index, &meta);
    let mut dead_slots: Vec<usize> = Vec::new();
    for (slot, &id) in ids.iter().enumerate() {
        // A retired slot holds no row.  The write that retired it also set its
        // tombstone bit, unless it was cut short in between.
        if relfile::is_retired_id(id) {
            if tombstones
                .get(slot / 8)
                .is_none_or(|b| b >> (slot % 8) & 1 == 0)
            {
                dead_slots.push(slot);
            }
            continue;
        }
        let mut tid = pg_sys::ItemPointerData::default();
        pgrx::itemptr::u64_to_item_pointer(id, &mut tid);
        let is_dead = (cb)(&mut tid as *mut _, callback_state);
        if is_dead {
            dead_slots.push(slot);
        }
    }

    let dead_count = dead_slots.len();
    if dead_count == 0 {
        // Nothing to remove. Don't bump am_version (no on-disk
        // change) and don't rewrite the meta page — we want a
        // pure read-only VACUUM pass to avoid emitting WAL.
        relfile::unlock_relfile_write(index);
        (*stats).num_index_tuples = meta.n_vectors as f64;
        return stats;
    }

    // Phase E-2: IVF indexes TOMBSTONE instead of swap-removing.
    //
    // Swap-remove (the flat path below) moves the global last live
    // slot into a deleted hole. For an IVF index the slots are
    // cell-contiguous, so that move crosses cell boundaries and
    // breaks the cell directory's `[code_offset .. +n_vectors)`
    // partition. The pre-E-2 code "fixed" this by blanking the v4
    // IVF meta fields, silently degrading the index to an O(n) flat
    // scan — a production latency landmine for a churning index.
    //
    // Instead we leave every row exactly where it is, leave
    // `n_vectors` and the cell directory untouched, and OR the newly
    // dead slots into a persisted per-slot tombstone bitmap. The
    // cells stay contiguous, the directory stays valid, `has_ivf()`
    // stays true, and the scan masks the tombstoned slots out. A
    // future REINDEX compacts the dead space.
    if meta.has_ivf() {
        let next_version = meta.am_version.saturating_add(1);
        let total_dead = ivf_tombstone_dead(index, &meta, &dead_slots, next_version);
        // n_vectors is unchanged (dead rows stay on disk as
        // tombstones); report the live count for the planner.
        let live = meta.n_vectors.saturating_sub(total_dead);
        relfile::unlock_relfile_write(index);
        (*stats).num_index_tuples = live as f64;
        (*stats).tuples_removed += dead_count as f64;
        return stats;
    }

    // Phase G-2b: graph indexes tombstone exactly like IVF (see the
    // module doc's "IVF indexes tombstone instead of swap-removing"
    // section above, and 's "VACUUM (all
    // graph phases)" note). Swap-remove would move the last live
    // slot into a deleted hole, silently invalidating every
    // adjacency-chain neighbor id that pointed at the moved-from or
    // moved-to slot (the graph has no notion of "this slot's
    // identity changed"). Instead we leave every row and the whole
    // adjacency chain untouched and OR the newly dead slots into the
    // SAME per-slot tombstone bitmap chain IVF uses (the storage
    // helpers in relfile.rs are already generic over slot index,
    // not IVF-specific). The scan path (`scan.rs` / `graph.rs`)
    // excludes tombstoned slots from traversal and results.
    // A 1-bit sign-BQ index takes the same tombstone-only path as the
    // graph kind, for the same reason: compacting would mean rewriting the
    // whole packed codes chain and renumbering every slot, and
    // `graph_tombstone_dead` is already generic over slot index (it does
    // pure bitmap arithmetic, nothing graph-specific). Naming it `graph_*`
    // is now a misnomer, kept to avoid churning the graph paths while that
    // kind is being deprecated.
    if meta.is_graph() || meta.is_bq() {
        let next_version = meta.am_version.saturating_add(1);
        let total_dead = graph_tombstone_dead(index, &meta, &dead_slots, next_version);
        let live = meta.n_vectors.saturating_sub(total_dead);
        relfile::unlock_relfile_write(index);
        (*stats).num_index_tuples = live as f64;
        (*stats).tuples_removed += dead_count as f64;
        return stats;
    }

    // Pass 2 (FLAT path only): swap-remove from the back. dead_slots is built in
    // ascending order (we walked slot 0..n); reverse-iterate to
    // process highest-index dead first. This invariant lets us
    // copy from `alive - 1` (which is always either an unmoved
    // original live row, or a row that was moved into a position
    // still > current dead slot — either way the data is the
    // canonical live data we want to preserve).
    //
    // v1.29.1 corruption fix #3: the write lock is already held from
    // the top of this function (across the ids read + dead-slot
    // computation), so the in-place swap-remove below runs on a
    // snapshot no concurrent flush could have moved out from under
    // us. (Previously the lock was taken only HERE, after an
    // unlocked ids read.) The in-place swap-remove overwrites
    // codes/scales/ids pages and then shrinks the meta,
    // all across many separate GenericXLog records.
    // Swap-remove, atomically per step. Each dead hole is filled by the
    // current last live slot, and the meta's `n_vectors` is lowered in
    // the SAME GenericXLog record as the move (see
    // `relfile::swap_remove_slot_and_shrink`). This is the crash- and
    // cancel-safe shape: `check_for_interrupts!()` can raise between
    // steps, but every durable image is bijective -- a row is either
    // moved AND uncounted at its old tail, or neither. The pre-fix code
    // moved the three chains in separate records and lowered `n_vectors`
    // only after the loop, so a cancel (routinely, an autovacuum
    // lock-conflict cancellation) or a crash between a move and the
    // post-loop shrink left the moved row counted twice -- the
    // "id N appears in more than one slot" corruption (operator report
    // 2026-11-13). dead_slots is ascending; reverse-iterate so we always
    // pull from the live tail.
    //
    // v1.29.1 corruption fix #3: the exclusive relfile-rewrite lock is
    // held from the top of this function (across the ids read + dead-
    // slot computation), so no concurrent flush can move a slot under us.
    let mut version = meta.am_version;
    let mut alive: u64 = meta.n_vectors;
    #[cfg(any(test, feature = "pg_test"))]
    let mut steps_done: u64 = 0;
    for &dead_slot in dead_slots.iter().rev() {
        pg_sys::check_for_interrupts!();
        let s = dead_slot as u64;
        let last = alive - 1;
        // Move `last -> s` (a no-op move when s == last) AND shrink to
        // `last` in one atomic record. `read_ids_only`/`read_chain` for
        // the next pass still see a consistent table at every point.
        // Each step gets its own version: on a standby, a reader can cache
        // the state between two of them.
        version = version.saturating_add(1);
        relfile::swap_remove_slot_and_shrink(index, &meta, last, s, last, version);
        alive -= 1;
        // TEST-ONLY: simulate a cancel landing mid-loop. The swap-remove
        // steps already done are durable; bail out exactly as a
        // check_for_interrupts!() longjmp would, leaving the on-disk
        // image for the test to inspect. With the per-step atomic shrink
        // that image is a clean bijection; the pre-fix code left a dup.
        #[cfg(any(test, feature = "pg_test"))]
        {
            steps_done += 1;
            if relfile::ABORT_SWAP_REMOVE_AFTER.with(|c| c.get()) == Some(steps_done) {
                relfile::unlock_relfile_write(index);
                (*stats).num_index_tuples = alive as f64;
                return stats;
            }
        }
    }
    debug_assert_eq!(alive, meta.n_vectors - dead_count as u64);

    // M-NEW-5: the flat swap-remove path is the one whole-relfile
    // mutation that does NOT route through `write_full_inner`, so the
    // id-0/duplicate persist guard never ran on its output. Re-read the
    // surviving ids under the still-held exclusive lock and assert the
    // bijection before committing the shrink — so VACUUM aborts loudly
    // (like every write path) instead of silently preserving/moving a
    // pre-existing dup/id-0. Flat kind only (`lists == 0`); IVF uses
    // the tombstone path below and legitimately repeats ids.
    if meta.lists == 0 && alive > 0 {
        let ids_bytes = relfile::read_chain(
            index,
            meta.ids_first,
            std::mem::size_of::<u64>() as u32,
            meta.rows_per_ids_page,
            alive,
        );
        let surviving: Vec<u64> = ids_bytes
            .chunks_exact(8)
            .map(|c| u64::from_le_bytes([c[0], c[1], c[2], c[3], c[4], c[5], c[6], c[7]]))
            .collect();
        if let Some(bad) = crate::index::scan::first_duplicate_id(&surviving) {
            relfile::unlock_relfile_write(index);
            let idx_name = crate::index::scan::index_relname(index);
            pgrx::ereport!(
                pgrx::PgLogLevel::ERROR,
                pgrx::PgSqlErrorCode::ERRCODE_DATA_CORRUPTED,
                format!(
                    "turbovec VACUUM: refusing to shrink a corrupt .tvim id table in index \"{idx_name}\" (id {bad} appears in more than one slot after swap-remove)"
                ),
                format!("Run `REINDEX INDEX {idx_name};` to rebuild it from the heap.")
            );
        }
    }

    // Pass 3: the meta already carries the shrunk `n_vectors` and the
    // bumped `am_version` -- `swap_remove_slot_and_shrink` lowered the
    // count in the same atomic record as each move, so no separate
    // shrink write is needed (and issuing one would be a redundant WAL
    // record). `new_n` is the final live count for the stats.
    let new_n = alive;

    // v1.29.1 corruption fix: shrink complete + internally
    // consistent; release the exclusive rewrite lock.
    relfile::unlock_relfile_write(index);

    (*stats).num_index_tuples = new_n as f64;
    (*stats).tuples_removed += dead_count as f64;
    stats
}

/// IVF tombstone path (Phase E-2). Reads any existing tombstone
/// bitmap, ORs in the `dead_slots` (slot indices into the
/// cell-contiguous chains), and persists the merged bitmap via
/// [`relfile::write_tombstones_and_meta`] — without moving a single
/// row or touching `n_vectors`, the cell directory, or the coarse
/// centroids. The index stays IVF across the VACUUM.
///
/// Returns the TOTAL number of tombstoned (dead) slots after the
/// merge, so the caller can report the live count
/// (`n_vectors - total_dead`) to the planner.
///
/// # Safety
///
/// Caller holds an exclusive relation lock (VACUUM does).
unsafe fn ivf_tombstone_dead(
    index: pg_sys::Relation,
    meta: &MetaPageData,
    dead_slots: &[usize],
    new_am_version: u32,
) -> u64 {
    // One bit per slot, LSB-first. ceil(n_vectors / 8) bytes.
    let n_bytes = (meta.n_vectors as usize).div_ceil(8);
    let mut bitmap = relfile::read_tombstones(index, meta);
    if bitmap.len() < n_bytes {
        // First vacuum (empty) or a grown corpus: size up, preserving
        // any bits already set.
        bitmap.resize(n_bytes, 0u8);
    }
    for &slot in dead_slots {
        if slot >= meta.n_vectors as usize {
            continue; // defensive: ignore out-of-range slot
        }
        bitmap[slot / 8] |= 1u8 << (slot % 8);
    }
    let total_dead: u64 = bitmap.iter().map(|b| b.count_ones() as u64).sum();
    relfile::write_tombstones_and_meta(index, meta, &bitmap, new_am_version);
    total_dead
}

/// Graph tombstone path (Phase G-2b). Identical shape to
/// [`ivf_tombstone_dead`] — reads any existing tombstone bitmap, ORs
/// in the newly `dead_slots`, and persists the merged bitmap via
/// [`relfile::write_tombstones_and_meta`] without moving a row or
/// touching the adjacency chain.
///
/// One graph-specific wrinkle: if the tombstoned set includes the
/// current `graph_entry_point` (the slot `graph_search` starts every
/// traversal from), a dead entry point would leave the scan path
/// starting from a node it must never return or expand through. We
/// pick a fallback here — the first still-live slot (ascending slot
/// order) — and stamp it onto the meta page in the SAME write as the
/// tombstone bitmap, so there is never a moment where a persisted
/// meta page points at a dead entry point. If every slot is dead the
/// entry point is left at 0 (meaningless but harmless: any query
/// against a fully-dead corpus is degenerate regardless).
///
/// Returns the TOTAL number of tombstoned (dead) slots after the
/// merge.
///
/// # Safety
///
/// Caller holds an exclusive relation lock (VACUUM does).
unsafe fn graph_tombstone_dead(
    index: pg_sys::Relation,
    meta: &MetaPageData,
    dead_slots: &[usize],
    new_am_version: u32,
) -> u64 {
    let n_bytes = (meta.n_vectors as usize).div_ceil(8);
    let mut bitmap = relfile::read_tombstones(index, meta);
    if bitmap.len() < n_bytes {
        bitmap.resize(n_bytes, 0u8);
    }
    for &slot in dead_slots {
        if slot >= meta.n_vectors as usize {
            continue;
        }
        bitmap[slot / 8] |= 1u8 << (slot % 8);
    }
    let total_dead: u64 = bitmap.iter().map(|b| b.count_ones() as u64).sum();

    let is_dead = |slot: usize| -> bool {
        let byte = slot / 8;
        byte < bitmap.len() && (bitmap[byte] >> (slot % 8)) & 1 != 0
    };
    // Robustness fix for a real degenerate case in the entry-point
    // fallback: checking ONLY "is the entry point itself dead" is
    // not enough. `graph_search` starts its FIRST hop by expanding
    // the entry point's out-edges; if the entry point survives but
    // EVERY one of its neighbors is now tombstoned, that first
    // expansion yields zero live candidates and the search
    // terminates immediately, returning (at best) just the entry
    // point itself. Treat "entry point has no live out-neighbor" as
    // equally disqualifying as "entry point itself is dead".
    // (Discovered while chasing a separate test-data-generation bug
    // -- an uncorrelated `random()` subquery that made every test
    // row identical -- but this guard stands on its own: a
    // low-degree entry point whose only edges get tombstoned is a
    // genuine dead-end regardless of the corpus.)
    let adjacency = relfile::read_graph_adjacency(index, meta);
    let entry_has_live_neighbor = adjacency.as_ref().is_some_and(|adj| {
        let ep = meta.graph_entry_point as usize;
        ep < adj.n() && adj.neighbors_of(ep).iter().any(|&nb| !is_dead(nb as usize))
    });
    let entry_needs_fallback = is_dead(meta.graph_entry_point as usize) || !entry_has_live_neighbor;
    let entry_meta = if entry_needs_fallback {
        // Fallback candidate: the first live slot that ALSO has at
        // least one live out-neighbor (so the new entry point can
        // actually expand on its first hop), falling back further to
        // just "the first live slot" if no such node exists (a
        // heavily-fragmented graph -- still better than a
        // provably-dead-end entry point, and `graph_search` itself
        // degrades gracefully to "just the entry point" rather than
        // panicking either way).
        let fallback = adjacency
            .as_ref()
            .and_then(|adj| {
                (0..meta.n_vectors as usize).find(|&s| {
                    !is_dead(s) && adj.neighbors_of(s).iter().any(|&nb| !is_dead(nb as usize))
                })
            })
            .or_else(|| (0..meta.n_vectors as usize).find(|&s| !is_dead(s)))
            .unwrap_or(0) as u32;
        MetaPageData {
            graph_entry_point: fallback,
            ..*meta
        }
    } else {
        *meta
    };
    relfile::write_tombstones_and_meta(index, &entry_meta, &bitmap, new_am_version);
    total_dead
}

/// `amvacuumcleanup`: nothing to do beyond what `ambulkdelete`
/// already wrote.
#[pgrx::pg_guard]
pub(crate) unsafe extern "C-unwind" fn amvacuumcleanup(
    _info: *mut pg_sys::IndexVacuumInfo,
    stats: *mut pg_sys::IndexBulkDeleteResult,
) -> *mut pg_sys::IndexBulkDeleteResult {
    stats
}
