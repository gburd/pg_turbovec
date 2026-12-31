//! Filter column: `WHERE col = v` pushed into a turbovec scan.
//!
//! A turbovec index may name ONE plain column after the vector column:
//!
//! ```sql
//! CREATE INDEX ON items USING turbovec (emb vec_cosine_ops, tenant_id);
//! CREATE INDEX ON items (tenant_id);            -- the btree we consult
//! ```
//!
//! The second column is a key column the turbovec index never stores.  It
//! exists so the planner hands `tenant_id = v` to this index as a scan key.
//! At the first `amgettuple` the scan resolves the matching heap TIDs from a
//! btree on that column ([`collect_matches`]) and restricts the vector search
//! to them, so a selective filter is answered exactly and a broad one keeps
//! its recall instead of post-filtering most candidates away.
//!
//! Nothing is persisted, so no relfile writer, VACUUM path, or wire format is
//! involved.  The executor rechecks the qual against every returned heap
//! tuple (`xs_recheck = true`), so a TID set that is wider than the true
//! match set can only cost time, never correctness.  The match set must
//! never be NARROWER than the rows the scan's snapshot can see.  A bitmap
//! scan of a full (not partial) btree on the column returns every index
//! entry whose key matches, live or dead, so it is a superset of the visible
//! matches, including this transaction's own inserts; `usable_btree` lists
//! the conditions that keep it complete.  Dead entries inflate the match
//! count until VACUUM, which only moves the exact/masked choice.

use std::cell::RefCell;
use std::collections::HashSet;

use pgrx::pg_sys;
use pgrx::prelude::*;

/// What the filtered scan did, for `turbovec.last_filter_mode()`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FilterMode {
    /// No filter key reached the index.
    None,
    /// A `= NULL` key or contradictory keys: nothing can match.
    Empty,
    /// Every match was a candidate; the rerank is exact (recall 1.0).
    Exact,
    /// The match set was ANDed into the kernel's slot mask.
    Masked,
    /// No usable btree, or too many matches: the executor post-filters.
    PostFilter,
}

impl FilterMode {
    fn name(self) -> &'static str {
        match self {
            FilterMode::None => "none",
            FilterMode::Empty => "empty",
            FilterMode::Exact => "exact",
            FilterMode::Masked => "masked",
            FilterMode::PostFilter => "postfilter",
        }
    }
}

/// The last filtered scan's outcome in this backend.
#[derive(Clone, Copy, Debug)]
pub(crate) struct FilterReport {
    pub(crate) mode: FilterMode,
    pub(crate) matches: u64,
    pub(crate) probes: u64,
}

thread_local! {
    static LAST_REPORT: RefCell<FilterReport> = const {
        RefCell::new(FilterReport { mode: FilterMode::None, matches: 0, probes: 0 })
    };
    /// `(index oid, reason)` pairs already warned about, so each post-filter
    /// fallback warns once per backend per index.
    static WARNED_NO_BTREE: RefCell<HashSet<(pg_sys::Oid, u8)>> = RefCell::new(HashSet::new());
}

pub(crate) fn record(report: FilterReport) {
    LAST_REPORT.with(|r| *r.borrow_mut() = report);
}

/// Record that this backend's latest scan had no filter key.
pub(crate) fn record_unfiltered() {
    record(FilterReport {
        mode: FilterMode::None,
        matches: 0,
        probes: 0,
    });
}

/// `turbovec.last_filter_mode()`: how this backend's most recent turbovec
/// scan used its filter column.  `mode` is one of `none`, `empty`, `exact`,
/// `masked`, `postfilter`; `matches` is the number of heap rows the btree
/// returned; `probes` is the IVF cell count the scan started from (0 when it
/// probed every cell, and on a flat index, where it is unused).  Meant for
/// tests, benchmarks, and EXPLAIN-adjacent debugging.
#[pg_extern(volatile, parallel_restricted)]
fn last_filter_mode()
-> TableIterator<'static, (name!(mode, String), name!(matches, i64), name!(probes, i64))> {
    let r = LAST_REPORT.with(|r| *r.borrow());
    TableIterator::once((r.mode.name().to_string(), r.matches as i64, r.probes as i64))
}

/// The decoded filter scan keys of one scan.
#[derive(Clone, Copy, Debug)]
pub(crate) enum FilterKey {
    /// `col = value`: `op` is the query's `=` operator (from the turbovec
    /// filter opfamily), `subtype` its right-hand type, `collation` the
    /// comparison's collation.
    Eq {
        value: pg_sys::Datum,
        subtype: pg_sys::Oid,
        collation: pg_sys::Oid,
        op: pg_sys::Oid,
    },
    /// Nothing can match (`= NULL`).
    Never,
}

/// Decode the scan keys `amrescan` received into at most one filter key.
///
/// Only attribute 2 (the filter column) carries keys; the planner only
/// matches operators of the filter opfamily, all of which are equality.  Two
/// equality keys on the column (`col = 1 AND col = 2`) normally reach the
/// planner's constant folding first; if both still arrive we keep the first
/// and let the executor's recheck enforce the second, which is correct
/// because the match set is then a superset.
///
/// # Safety
/// `index_rel` is the open turbovec index; `keys` points at `nkeys`
/// initialised `ScanKeyData`.
pub(crate) unsafe fn decode_keys(
    index_rel: pg_sys::Relation,
    keys: pg_sys::ScanKey,
    nkeys: i32,
) -> Option<FilterKey> {
    let mut out = None;
    for i in 0..nkeys.max(0) as usize {
        let key = &*keys.add(i);
        if key.sk_attno != 2 {
            continue;
        }
        if (key.sk_flags as u32) & pg_sys::SK_ISNULL != 0 {
            return Some(FilterKey::Never);
        }
        if out.is_none() {
            out = Some(FilterKey::Eq {
                value: key.sk_argument,
                subtype: key.sk_subtype,
                collation: key.sk_collation,
                op: filter_operator(index_rel, key.sk_subtype),
            });
        }
    }
    out
}

/// The `=` operator the planner matched on the index's filter column: the
/// strategy-1 member of column 2's opfamily for `(column type, subtype)`.
unsafe fn filter_operator(index_rel: pg_sys::Relation, subtype: pg_sys::Oid) -> pg_sys::Oid {
    let opfamily = *(*index_rel).rd_opfamily.add(1);
    let lefttype = *(*index_rel).rd_opcintype.add(1);
    let righttype = if subtype == pg_sys::InvalidOid {
        lefttype
    } else {
        subtype
    };
    pg_sys::get_opfamily_member(opfamily, lefttype, righttype, 1)
}

/// Heap TIDs (in the turbovec slot-id encoding) of the rows matching `key`,
/// read from a btree on the filter column under `snapshot`.
///
/// Returns `None` when there is no usable btree, or when more than `cap`
/// rows match; the caller then lets the executor post-filter.  A usable
/// btree is valid and ready, is not partial and has no expressions, has the
/// filter column as its FIRST key column, and has an equality operator for
/// `(column type, key subtype)` in its operator family.
///
/// # Safety
/// `index_rel` is the open turbovec index; `snapshot` is a registered or
/// active MVCC snapshot that outlives the call.
pub(crate) unsafe fn collect_matches(
    index_rel: pg_sys::Relation,
    key: FilterKey,
    snapshot: pg_sys::Snapshot,
    cap: usize,
) -> Option<HashSet<u64>> {
    let FilterKey::Eq {
        value,
        subtype,
        collation,
        op,
    } = key
    else {
        return Some(HashSet::new());
    };
    let heap_attno = filter_heap_attno(index_rel)?;
    let heap_oid = (*(*index_rel).rd_index).indrelid;
    let heap = pg_sys::table_open(heap_oid, pg_sys::AccessShareLock as i32);
    let found = find_btree(heap, heap_attno, op, collation);
    pg_sys::table_close(heap, pg_sys::AccessShareLock as i32);
    let Some((btree_oid, eq_proc)) = found else {
        warn_fallback(index_rel, heap_attno, Fallback::NoBtree);
        return None;
    };
    let btree = pg_sys::index_open(btree_oid, pg_sys::AccessShareLock as i32);
    let set = scan_btree(btree, eq_proc, subtype, collation, value, snapshot, cap);
    pg_sys::index_close(btree, pg_sys::AccessShareLock as i32);
    if set.is_none() {
        warn_fallback(index_rel, heap_attno, Fallback::TooMany);
    }
    set
}

/// The heap attribute number of the index's filter column, or `None` for a
/// single-column index.
unsafe fn filter_heap_attno(index_rel: pg_sys::Relation) -> Option<i16> {
    let form = (*index_rel).rd_index;
    if form.is_null() || (*form).indnkeyatts < 2 {
        return None;
    }
    let keys = (*form).indkey.values.as_slice((*form).indnatts as usize);
    let attno = keys[1];
    (attno > 0).then_some(attno)
}

/// Find a btree on `heap` usable for an equality lookup on `attno`, for the
/// query's `=` operator `query_op` under `collation`.  Returns `(index oid,
/// equality procedure oid)`.
unsafe fn find_btree(
    heap: pg_sys::Relation,
    attno: i16,
    query_op: pg_sys::Oid,
    collation: pg_sys::Oid,
) -> Option<(pg_sys::Oid, pg_sys::Oid)> {
    let list = pg_sys::RelationGetIndexList(heap);
    let n = pg_sys::list_length(list);
    let mut found = None;
    for i in 0..n {
        let oid = pg_sys::list_nth_oid(list, i);
        let rel = pg_sys::index_open(oid, pg_sys::AccessShareLock as i32);
        found = usable_btree(rel, attno, query_op, collation).map(|proc| (oid, proc));
        pg_sys::index_close(rel, pg_sys::AccessShareLock as i32);
        if found.is_some() {
            break;
        }
    }
    pg_sys::list_free(list);
    found
}

/// The equality procedure to scan `rel` with, when `rel` holds EVERY row of
/// the heap ordered so that the query's `col = v` finds all of its matches.
///
/// A btree whose match set could be narrower than the rows the query sees
/// would silently drop rows, so each condition below is a correctness
/// requirement, not a heuristic:
/// * a valid, ready, live btree whose first key column is `attno`;
/// * not partial and no expression columns (read from the catalog tuple,
///   since `rd_indpred` / `rd_indexprs` are filled lazily and may be NIL on
///   a partial index whose relcache entry was just rebuilt);
/// * not still `indcheckxmin`-young for this transaction (the planner's own
///   rule, `plancat.c`: it may lack entries for rows this snapshot sees);
/// * the query's `=` operator is a member of the btree's opfamily, so the
///   tree is ordered by the comparison that operator agrees with;
/// * the btree's collation matches the query's, so equal values sort
///   together under the comparison the scan positions with.
unsafe fn usable_btree(
    rel: pg_sys::Relation,
    attno: i16,
    query_op: pg_sys::Oid,
    collation: pg_sys::Oid,
) -> Option<pg_sys::Oid> {
    let form = (*rel).rd_index;
    let rd_rel = (*rel).rd_rel;
    if form.is_null() || rd_rel.is_null() || (*rd_rel).relam != pg_sys::BTREE_AM_OID {
        return None;
    }
    if !(*form).indisvalid || !(*form).indisready || !(*form).indislive {
        return None;
    }
    if !pg_sys::RelationGetIndexPredicate(rel).is_null()
        || !pg_sys::RelationGetIndexExpressions(rel).is_null()
    {
        return None;
    }
    if (*form).indcheckxmin && !index_xmin_is_old_enough(rel) {
        return None;
    }
    let keys = (*form).indkey.values.as_slice((*form).indnatts as usize);
    if keys.first() != Some(&attno) {
        return None;
    }
    let opfamily = *(*rel).rd_opfamily;
    if !pg_sys::op_in_opfamily(query_op, opfamily) {
        return None;
    }
    if pg_sys::get_op_opfamily_strategy(query_op, opfamily) != pg_sys::BTEqualStrategyNumber as i32
    {
        return None;
    }
    let index_coll = *(*rel).rd_indcollation;
    if index_coll != collation {
        return None;
    }
    let proc = pg_sys::get_opcode(query_op);
    (proc != pg_sys::InvalidOid).then_some(proc)
}

/// For an `indcheckxmin` index: true once its `pg_index` row's xmin precedes
/// this transaction's xmin, i.e. no snapshot of ours can see rows the index
/// was built without.  The planner applies the same test (`plancat.c`).
pub(crate) unsafe fn index_xmin_is_old_enough(rel: pg_sys::Relation) -> bool {
    let tup = (*rel).rd_indextuple;
    if tup.is_null() || (*tup).t_data.is_null() {
        return false;
    }
    let xmin = pg_sys::submodules::htup::HeapTupleHeaderGetXmin((*tup).t_data);
    pg_sys::TransactionIdPrecedes(xmin, pg_sys::TransactionXmin)
}

/// Run `btree_col = value` over `btree` and collect the heap TIDs, or `None`
/// once more than `cap` match.  Uses the bitmap interface, which returns
/// every TID whose index entry matches without fetching heap tuples; a
/// bitmap that went lossy past `work_mem` cannot list its TIDs, so that also
/// reports `None` (post-filter).
unsafe fn scan_btree(
    btree: pg_sys::Relation,
    eq_proc: pg_sys::Oid,
    subtype: pg_sys::Oid,
    collation: pg_sys::Oid,
    value: pg_sys::Datum,
    snapshot: pg_sys::Snapshot,
    cap: usize,
) -> Option<HashSet<u64>> {
    let mut key: pg_sys::ScanKeyData = std::mem::zeroed();
    pg_sys::ScanKeyEntryInitialize(
        &mut key,
        0,
        1,
        pg_sys::BTEqualStrategyNumber as u16,
        subtype,
        collation,
        eq_proc,
        value,
    );
    let scan = begin_bitmap_scan(btree, snapshot);
    pg_sys::index_rescan(scan, &mut key, 1, std::ptr::null_mut(), 0);
    let tbm = pg_sys::tbm_create(
        (pg_sys::work_mem as usize * 1024) as _,
        std::ptr::null_mut(),
    );
    pg_sys::index_getbitmap(scan, tbm);
    pg_sys::index_endscan(scan);
    let set = bitmap_tids(tbm, cap);
    pg_sys::tbm_free(tbm);
    set
}

#[cfg(any(feature = "pg18", feature = "pg19"))]
unsafe fn begin_bitmap_scan(
    btree: pg_sys::Relation,
    snapshot: pg_sys::Snapshot,
) -> pg_sys::IndexScanDesc {
    pg_sys::index_beginscan_bitmap(btree, snapshot, std::ptr::null_mut(), 1)
}

#[cfg(not(any(feature = "pg18", feature = "pg19")))]
unsafe fn begin_bitmap_scan(
    btree: pg_sys::Relation,
    snapshot: pg_sys::Snapshot,
) -> pg_sys::IndexScanDesc {
    pg_sys::index_beginscan_bitmap(btree, snapshot, 1)
}

/// Drain a TID bitmap into slot ids; `None` past `cap` or on a lossy page.
#[cfg(any(feature = "pg18", feature = "pg19"))]
unsafe fn bitmap_tids(tbm: *mut pg_sys::TIDBitmap, cap: usize) -> Option<HashSet<u64>> {
    let mut set = HashSet::new();
    let iter = pg_sys::tbm_begin_private_iterate(tbm);
    let mut res: pg_sys::TBMIterateResult = std::mem::zeroed();
    // `MaxHeapTuplesPerPage` is a C macro pgrx does not bind; one line
    // pointer is 4 bytes, so a page cannot list more than `BLCKSZ / 4`.
    let mut offsets = [0 as pg_sys::OffsetNumber; pg_sys::BLCKSZ as usize / 4];
    let mut ok = true;
    while pg_sys::tbm_private_iterate(iter, &mut res) {
        if res.lossy {
            ok = false;
            break;
        }
        let n =
            pg_sys::tbm_extract_page_tuple(&mut res, offsets.as_mut_ptr(), offsets.len() as u32);
        if !push_page(&mut set, res.blockno, &offsets[..n.max(0) as usize], cap) {
            ok = false;
            break;
        }
    }
    pg_sys::tbm_end_private_iterate(iter);
    ok.then_some(set)
}

#[cfg(not(any(feature = "pg18", feature = "pg19")))]
unsafe fn bitmap_tids(tbm: *mut pg_sys::TIDBitmap, cap: usize) -> Option<HashSet<u64>> {
    let mut set = HashSet::new();
    let iter = pg_sys::tbm_begin_iterate(tbm);
    let mut ok = true;
    loop {
        let res = pg_sys::tbm_iterate(iter);
        if res.is_null() {
            break;
        }
        // A lossy page reports ntuples = -1: its TIDs are not listed.
        if (*res).ntuples < 0 {
            ok = false;
            break;
        }
        let offsets = (*res).offsets.as_slice((*res).ntuples as usize);
        if !push_page(&mut set, (*res).blockno, offsets, cap) {
            ok = false;
            break;
        }
    }
    pg_sys::tbm_end_iterate(iter);
    ok.then_some(set)
}

/// Add one heap page's TIDs to `set`; false once it would exceed `cap`.
fn push_page(
    set: &mut HashSet<u64>,
    block: u32,
    offsets: &[pg_sys::OffsetNumber],
    cap: usize,
) -> bool {
    if set.len() + offsets.len() > cap {
        return false;
    }
    for &off in offsets {
        set.insert(tid_id(block, off));
    }
    true
}

/// The turbovec slot id of heap TID `(block, offset)`: the same encoding as
/// `pgrx::itemptr::item_pointer_to_u64`, which every turbovec writer uses.
pub(crate) fn tid_id(block: u32, offset: u16) -> u64 {
    (u64::from(block) << 32) | u64::from(offset)
}

/// Why a filtered scan could not narrow and post-filters instead.
#[derive(Clone, Copy)]
enum Fallback {
    NoBtree,
    TooMany,
}

/// Warn, once per backend per index and reason, that the filter column is
/// being applied after the vector search.  The result rows stay correct
/// (the executor rechecks the qual) but may be fewer than the LIMIT.
unsafe fn warn_fallback(index_rel: pg_sys::Relation, heap_attno: i16, why: Fallback) {
    let oid = (*index_rel).rd_id;
    let first = WARNED_NO_BTREE.with(|w| w.borrow_mut().insert((oid, why as u8)));
    if !first {
        return;
    }
    let name = crate::index::scan::index_relname(index_rel);
    let heap_oid = (*(*index_rel).rd_index).indrelid;
    let col = pg_sys::get_attname(heap_oid, heap_attno, true);
    let col = if col.is_null() {
        format!("#{heap_attno}")
    } else {
        std::ffi::CStr::from_ptr(col).to_string_lossy().into_owned()
    };
    let (msg, hint) = match why {
        Fallback::NoBtree => (
            format!(
                "turbovec index \"{name}\" has a filter column \"{col}\" but no valid, non-partial \
                 btree index leads on it; the filter is applied after the vector search"
            ),
            format!("CREATE INDEX ON <table> ({col}); then the filter narrows the vector search."),
        ),
        Fallback::TooMany => (
            format!(
                "turbovec index \"{name}\": the filter on \"{col}\" matches more rows than \
                 turbovec.filter_max_matches (or than work_mem can list); it is applied after the \
                 vector search"
            ),
            "Raise turbovec.filter_max_matches or work_mem if this filter should narrow the search."
                .to_string(),
        ),
    };
    ereport!(
        PgLogLevel::WARNING,
        PgSqlErrorCode::ERRCODE_WARNING,
        msg,
        hint
    );
}

#[cfg(any(test, feature = "pg_test"))]
#[pgrx::pg_schema]
mod tests {
    use super::*;
    use crate::tests::{
        assert_distinct_ids, assert_same_ids, fetch_ids, filter_exact_topk, filter_make_corpus,
        use_turbovec,
    };

    fn last_report() -> (FilterMode, u64) {
        LAST_REPORT.with(|r| (r.borrow().mode, r.borrow().matches))
    }

    /// Build `WITH (<with>)` with a filter column over `filter_make_corpus`,
    /// then query tenant 7 (100 of 4,000 rows, spread over every cell) with
    /// two probes.  The exact path must return the heap's filtered top-10;
    /// the masked path must return ten rows of tenant 7.  Returns the cache
    /// entry variant that served the scans.
    fn check_filtered(table: &str, with: &str) -> &'static str {
        use_turbovec();
        filter_make_corpus(table);
        Spi::run(&format!(
            "CREATE INDEX {table}_idx ON {table} \
             USING turbovec (emb vec_cosine_ops, tenant) WITH ({with})"
        ))
        .unwrap();
        let q = format!("(SELECT emb FROM {table} WHERE id = 1234)");
        let want = filter_exact_topk(table, 7, &q, 10);
        Spi::run("SET enable_seqscan = off").unwrap();
        Spi::run("SET enable_bitmapscan = off").unwrap();
        Spi::run("SET turbovec.probes = 2").unwrap();
        crate::cache::invalidate_all();
        let sql = format!("SELECT id FROM {table} WHERE tenant = 7 ORDER BY emb <=> {q} LIMIT 10");

        let got = fetch_ids(&sql);
        assert_eq!(last_report(), (FilterMode::Exact, 100), "{with}");
        assert_same_ids(&got, &want, with);

        // The masked path needs more matches than candidates; the rerank floor
        // alone gives a 1-bit scan 512 candidates.
        Spi::run("SET turbovec.filter_exact_max = 0").unwrap();
        Spi::run("SET turbovec.hi_dim_rerank = off").unwrap();
        let got = fetch_ids(&sql);
        assert_eq!(last_report(), (FilterMode::Masked, 100), "{with}");
        assert_eq!(got.len(), 10, "{with}: masked path returned {got:?}");
        assert!(got.iter().all(|id| id % 40 == 7), "{with}: {got:?}");
        assert_distinct_ids(&got);

        let oid = Spi::get_one::<pg_sys::Oid>(&format!("SELECT '{table}_idx'::regclass::oid"));
        crate::cache::am_entry_variant(oid.unwrap().unwrap()).unwrap()
    }

    /// Out-of-core IVF gathers and masks cells in its own search function.
    #[pg_test]
    fn filter_column_out_of_core_ivf() {
        Spi::run("SET turbovec.out_of_core = on").unwrap();
        assert_eq!(check_filtered("fc_ooc", "bit_width = 4, lists = 64"), "ooc");
    }

    #[pg_test]
    fn filter_column_onebit_flat() {
        assert_eq!(check_filtered("fc_bq", "bit_width = 1"), "bq");
    }

    #[pg_test]
    fn filter_column_onebit_ivf() {
        assert_eq!(check_filtered("fc_bqi", "bit_width = 1, lists = 64"), "bq");
    }

    /// Past `turbovec.filter_max_matches` the executor filters after the
    /// vector search: the rows are still correct.
    #[pg_test]
    fn filter_column_over_max_matches_post_filters() {
        use_turbovec();
        filter_make_corpus("fc_max");
        Spi::run(
            "CREATE INDEX fc_max_idx ON fc_max \
             USING turbovec (emb vec_cosine_ops, tenant) WITH (bit_width = 4)",
        )
        .unwrap();
        let q = "(SELECT emb FROM fc_max WHERE id = 1234)";
        let want = filter_exact_topk("fc_max", 7, q, 10);
        Spi::run("SET enable_seqscan = off").unwrap();
        Spi::run("SET enable_bitmapscan = off").unwrap();
        Spi::run("SET turbovec.search_k = 4000").unwrap();
        for (max, mode) in [(99, FilterMode::PostFilter), (100, FilterMode::Exact)] {
            Spi::run(&format!("SET turbovec.filter_max_matches = {max}")).unwrap();
            let got = fetch_ids(&format!(
                "SELECT id FROM fc_max WHERE tenant = 7 ORDER BY emb <=> {q} LIMIT 10"
            ));
            assert_eq!(last_report().0, mode, "filter_max_matches = {max}");
            assert_same_ids(&got, &want, "filter_max_matches");
        }
    }

    #[test]
    fn tid_id_matches_pgrx_encoding() {
        let mut tid = pg_sys::ItemPointerData::default();
        pgrx::itemptr::u64_to_item_pointer(tid_id(70_000, 12), &mut tid);
        assert_eq!(pgrx::itemptr::item_pointer_get_both(tid), (70_000, 12));
    }

    #[test]
    fn push_page_stops_at_cap() {
        let mut set = HashSet::new();
        assert!(push_page(&mut set, 1, &[1, 2, 3], 4));
        assert!(!push_page(&mut set, 2, &[1, 2], 4));
        assert_eq!(set.len(), 3);
    }
}
