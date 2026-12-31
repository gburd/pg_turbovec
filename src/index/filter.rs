//! Filter column: a `WHERE` condition on one column pushed into a turbovec scan.
//!
//! A turbovec index may name ONE plain column after the vector column:
//!
//! ```sql
//! CREATE INDEX ON items USING turbovec (emb vec_cosine_ops, tenant_id);
//! CREATE INDEX ON items (tenant_id);            -- the btree we consult
//! ```
//!
//! The second column is a key column the turbovec index never stores.  It
//! exists so the planner hands `tenant_id = v`, `tenant_id = ANY (...)`, and
//! range conditions on it to this index as scan keys.
//! At the first `amgettuple` the scan resolves the matching heap TIDs from a
//! btree on that column ([`collect_matches`]) and restricts the vector search
//! to them, so a selective filter is answered exactly and a broad one keeps
//! its recall instead of post-filtering most candidates away.
//!
//! Nothing is persisted, so no relfile writer, VACUUM path, or wire format is
//! involved.  The executor rechecks the qual against every returned heap
//! tuple (`xs_recheck = true`), so a TID set that is wider than the true
//! match set can only cost time, never correctness.  The match set must
//! never be NARROWER than the rows the scan's snapshot can see.  A
//! scan of a full (not partial) btree on the column returns every index
//! entry whose key matches, live or dead, so it is a superset of the visible
//! matches, including this transaction's own inserts; `usable_btree` lists
//! the conditions that keep it complete.  Dead entries inflate the match
//! count until VACUUM, which only moves the exact/masked choice.

use std::cell::RefCell;
use std::collections::HashSet;

use pgrx::pg_sys;
use pgrx::prelude::*;

use crate::cache::TidSet;

/// What the filtered scan did, for `turbovec.last_filter_mode()`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FilterMode {
    /// No filter key reached the index.
    None,
    /// No row matches the filter.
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

/// The filter-column scan keys of one scan, as `amrescan` received them.
/// Their arguments stay valid until the next `amrescan`.
#[derive(Clone)]
pub(crate) enum FilterKeys {
    /// A row must satisfy every key: `col OP value`, or `col OP ANY (array)`
    /// when the key has `SK_SEARCHARRAY` set.
    All(Vec<pg_sys::ScanKeyData>),
    /// Nothing can match (a NULL argument).
    Never,
}

/// Pick the filter column's keys (attribute 2) out of the scan keys
/// `amrescan` received, or `None` if there are none.
///
/// # Safety
/// `keys` points at `nkeys` initialised `ScanKeyData`.
pub(crate) unsafe fn decode_keys(keys: pg_sys::ScanKey, nkeys: i32) -> Option<FilterKeys> {
    if keys.is_null() || nkeys <= 0 {
        return None;
    }
    let keys: Vec<pg_sys::ScanKeyData> = std::slice::from_raw_parts(keys, nkeys as usize)
        .iter()
        .filter(|k| k.sk_attno == 2)
        .copied()
        .collect();
    if keys.is_empty() {
        return None;
    }
    if keys
        .iter()
        .any(|k| k.sk_flags as u32 & pg_sys::SK_ISNULL != 0)
    {
        return Some(FilterKeys::Never);
    }
    Some(FilterKeys::All(keys))
}

/// The query's operator behind `key`: the member of the filter column's
/// operator family with the key's strategy number and right-hand type.
unsafe fn key_operator(index_rel: pg_sys::Relation, key: &pg_sys::ScanKeyData) -> pg_sys::Oid {
    let opfamily = *(*index_rel).rd_opfamily.add(1);
    let lefttype = *(*index_rel).rd_opcintype.add(1);
    let righttype = if key.sk_subtype == pg_sys::InvalidOid {
        lefttype
    } else {
        key.sk_subtype
    };
    pg_sys::get_opfamily_member(opfamily, lefttype, righttype, key.sk_strategy as i16)
}

/// Heap TIDs (in the turbovec slot-id encoding) of the rows matching `keys`,
/// read from a btree on the filter column under `snapshot`.
///
/// Returns `None` when there is no usable btree (see [`usable_btree`]), or
/// when more than `cap` rows match; the caller then lets the executor
/// post-filter.  `btree` remembers the btree found for the later rescans of
/// the same scan.
///
/// # Safety
/// `index_rel` is the open turbovec index; `snapshot` is a registered or
/// active MVCC snapshot that outlives the call.
pub(crate) unsafe fn collect_matches(
    index_rel: pg_sys::Relation,
    keys: &FilterKeys,
    snapshot: pg_sys::Snapshot,
    cap: usize,
    btree: &mut Option<pg_sys::Oid>,
) -> Option<TidSet> {
    let FilterKeys::All(keys) = keys else {
        return Some(TidSet::default());
    };
    let heap_attno = filter_heap_attno(index_rel)?;
    let ops: Vec<pg_sys::Oid> = keys.iter().map(|k| key_operator(index_rel, k)).collect();
    let heap = pg_sys::table_open(
        (*(*index_rel).rd_index).indrelid,
        pg_sys::AccessShareLock as i32,
    );
    let Some(rel) = open_btree(heap, heap_attno, keys, &ops, *btree) else {
        pg_sys::table_close(heap, pg_sys::AccessShareLock as i32);
        warn_fallback(index_rel, heap_attno, Fallback::NoBtree);
        return None;
    };
    *btree = Some((*rel).rd_id);
    let set = scan_btree(heap, rel, keys, &ops, snapshot, cap);
    pg_sys::index_close(rel, pg_sys::AccessShareLock as i32);
    pg_sys::table_close(heap, pg_sys::AccessShareLock as i32);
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

/// Open and lock a btree that can look `keys` up on column `attno` of
/// `heap`; `ops` holds each key's operator.  Tries `last`,
/// the one an earlier scan of this query used, first.  It must pass the same
/// test again, since a REINDEX may have rebuilt it meanwhile.
unsafe fn open_btree(
    heap: pg_sys::Relation,
    attno: i16,
    keys: &[pg_sys::ScanKeyData],
    ops: &[pg_sys::Oid],
    last: Option<pg_sys::Oid>,
) -> Option<pg_sys::Relation> {
    let open_if_usable = |oid| {
        let rel = pg_sys::index_open(oid, pg_sys::AccessShareLock as i32);
        if usable_btree(rel, attno, keys, ops) {
            return Some(rel);
        }
        pg_sys::index_close(rel, pg_sys::AccessShareLock as i32);
        None
    };
    if let Some(rel) = last.and_then(open_if_usable) {
        return Some(rel);
    }
    let list = pg_sys::RelationGetIndexList(heap);
    let found =
        (0..pg_sys::list_length(list)).find_map(|i| open_if_usable(pg_sys::list_nth_oid(list, i)));
    pg_sys::list_free(list);
    found
}

/// True when `rel` holds EVERY row of the heap, ordered so that a scan with
/// `keys` finds all of their matches.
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
/// * each key's operator is a member of the btree's opfamily, so the tree is
///   ordered by the comparison that operator agrees with;
/// * the btree's collation matches each key's, so values sort under the
///   comparison the scan positions with.
unsafe fn usable_btree(
    rel: pg_sys::Relation,
    attno: i16,
    keys: &[pg_sys::ScanKeyData],
    ops: &[pg_sys::Oid],
) -> bool {
    let form = (*rel).rd_index;
    let rd_rel = (*rel).rd_rel;
    if form.is_null() || rd_rel.is_null() || (*rd_rel).relam != pg_sys::BTREE_AM_OID {
        return false;
    }
    if !(*form).indisvalid || !(*form).indisready || !(*form).indislive {
        return false;
    }
    if !pg_sys::RelationGetIndexPredicate(rel).is_null()
        || !pg_sys::RelationGetIndexExpressions(rel).is_null()
    {
        return false;
    }
    if (*form).indcheckxmin && !index_xmin_is_old_enough(rel) {
        return false;
    }
    let columns = (*form).indkey.values.as_slice((*form).indnatts as usize);
    if columns.first() != Some(&attno) {
        return false;
    }
    let opfamily = *(*rel).rd_opfamily;
    let collation = *(*rel).rd_indcollation;
    ops.iter().all(|&op| pg_sys::op_in_opfamily(op, opfamily))
        && keys.iter().all(|k| k.sk_collation == collation)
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

/// Run `keys` over the first column of `btree` and collect the heap TIDs, or
/// `None` once more than `cap` match.  Reads index entries only, dead ones
/// included; no heap tuple is fetched.
unsafe fn scan_btree(
    heap: pg_sys::Relation,
    btree: pg_sys::Relation,
    keys: &[pg_sys::ScanKeyData],
    ops: &[pg_sys::Oid],
    snapshot: pg_sys::Snapshot,
    cap: usize,
) -> Option<TidSet> {
    let opfamily = *(*btree).rd_opfamily;
    let mut btree_keys: Vec<pg_sys::ScanKeyData> = Vec::with_capacity(keys.len());
    for (key, &op) in keys.iter().zip(ops) {
        let mut out: pg_sys::ScanKeyData = std::mem::zeroed();
        pg_sys::ScanKeyEntryInitialize(
            &mut out,
            key.sk_flags & pg_sys::SK_SEARCHARRAY as i32,
            1,
            pg_sys::get_op_opfamily_strategy(op, opfamily) as u16,
            key.sk_subtype,
            key.sk_collation,
            pg_sys::get_opcode(op),
            key.sk_argument,
        );
        btree_keys.push(out);
    }
    let nkeys = btree_keys.len() as i32;
    let scan = begin_scan(heap, btree, snapshot, nkeys);
    pg_sys::index_rescan(
        scan,
        btree_keys.as_mut_ptr(),
        nkeys,
        std::ptr::null_mut(),
        0,
    );
    let mut set = TidSet::default();
    while set.len() <= cap {
        let tid = pg_sys::index_getnext_tid(scan, pg_sys::ScanDirection::ForwardScanDirection);
        if tid.is_null() {
            break;
        }
        set.insert(pgrx::itemptr::item_pointer_to_u64(*tid));
    }
    pg_sys::index_endscan(scan);
    (set.len() <= cap).then_some(set)
}

unsafe fn begin_scan(
    heap: pg_sys::Relation,
    btree: pg_sys::Relation,
    snapshot: pg_sys::Snapshot,
    nkeys: i32,
) -> pg_sys::IndexScanDesc {
    #[cfg(feature = "pg19")]
    return pg_sys::index_beginscan(heap, btree, snapshot, std::ptr::null_mut(), nkeys, 0, 0);
    #[cfg(feature = "pg18")]
    return pg_sys::index_beginscan(heap, btree, snapshot, std::ptr::null_mut(), nkeys, 0);
    #[cfg(not(any(feature = "pg18", feature = "pg19")))]
    return pg_sys::index_beginscan(heap, btree, snapshot, nkeys, 0);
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
                 turbovec.filter_max_matches; it is applied after the \
                 vector search"
            ),
            "Raise turbovec.filter_max_matches if this filter should narrow the search."
                .to_string(),
        ),
    };
    crate::report_with_hint(
        PgLogLevel::WARNING,
        PgSqlErrorCode::ERRCODE_WARNING,
        msg,
        hint,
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

    /// `SELECT id` of the nearest ten rows to `q` satisfying `cond`, served by
    /// the filtered index scan and compared with a sort of the heap.
    /// `matches` is the number of rows that satisfy `cond`.
    fn check_condition(table: &str, cond: &str, q: &str, matches: u64) {
        Spi::run("SET enable_indexscan = off; SET enable_seqscan = on").unwrap();
        let want = fetch_ids(&format!(
            "SELECT id FROM {table} WHERE {cond} ORDER BY emb <=> {q}, id LIMIT 10"
        ));
        Spi::run("SET enable_indexscan = on; SET enable_seqscan = off").unwrap();
        let sql = format!("SELECT id FROM {table} WHERE {cond} ORDER BY emb <=> {q} LIMIT 10");
        let plan = Spi::connect(|c| {
            c.select(&format!("EXPLAIN (COSTS OFF) {sql}"), None, &[])
                .unwrap()
                .map(|r| r.get::<String>(1).unwrap().unwrap())
                .collect::<Vec<_>>()
                .join("\n")
        });
        assert!(
            plan.contains(&format!("using {table}_idx")) && plan.contains("Index Cond"),
            "{cond} is not an index condition:\n{plan}"
        );
        let got = fetch_ids(&sql);
        let mode = if matches == 0 {
            FilterMode::Empty
        } else {
            FilterMode::Exact
        };
        assert_eq!(last_report(), (mode, matches), "{cond}");
        assert_same_ids(&got, &want, cond);
    }

    fn no_other_plans() {
        Spi::run("SET enable_bitmapscan = off; SET enable_sort = off").unwrap();
    }

    /// Arrays and ranges reach the index, alone and combined, and narrow the
    /// search to exactly the rows they match.
    #[pg_test]
    fn filter_column_arrays_and_ranges() {
        use_turbovec();
        for (table, with) in [
            ("fc_flat", "bit_width = 4"),
            ("fc_ivf", "bit_width = 4, lists = 64"),
        ] {
            filter_make_corpus(table);
            Spi::run(&format!(
                "CREATE INDEX {table}_idx ON {table} \
                 USING turbovec (emb vec_cosine_ops, tenant) WITH ({with})"
            ))
            .unwrap();
            no_other_plans();
            let q = format!("(SELECT emb FROM {table} WHERE id = 1234)");
            for (cond, matches) in [
                ("tenant = ANY ('{7,9,11,NULL}')", 300),
                ("tenant IN (7, 9)", 200),
                ("tenant = ANY ('{7,7,99}'::bigint[])", 100),
                ("tenant = ANY ('{}'::int[])", 0),
                ("tenant < 3", 300),
                ("tenant <= 3", 400),
                ("tenant > 37::bigint", 200),
                ("tenant >= 37", 300),
                ("tenant BETWEEN 5 AND 8", 400),
                ("tenant > 8 AND tenant < 5", 0),
                ("tenant = ANY ('{3,7,30}') AND tenant >= 7", 200),
                ("tenant = 7 AND tenant < 5", 0),
            ] {
                check_condition(table, cond, &q, matches);
            }
        }
    }

    /// Ranges follow the column's own order: the collation of a text column,
    /// and time.
    #[pg_test]
    fn filter_column_ranges_on_other_types() {
        use_turbovec();
        filter_make_corpus("fc_ty");
        for (column, value, cond, matches) in [
            (
                "tag text COLLATE \"C\"",
                "chr(65 + (id % 40)::int)",
                "tag >= 'a' AND tag < 'c'",
                200,
            ),
            (
                "at timestamptz",
                "'2026-01-01 00:00+00'::timestamptz + id * interval '1 hour'",
                "at > '2026-01-02 00:00+00' AND at <= '2026-01-05 00:00+00'",
                72,
            ),
            (
                "ts timestamp",
                "'2026-01-01'::timestamp + id * interval '1 hour'",
                "ts < '2026-01-02'",
                23,
            ),
            (
                "day date",
                "'2026-01-01'::date + (id / 100)::int",
                "day >= '2026-02-09'",
                101,
            ),
            // Before PostgreSQL 16 the planner makes an index condition of a
            // bare boolean column only for the built-in access methods.
            #[cfg(not(any(feature = "pg13", feature = "pg14", feature = "pg15")))]
            ("flag bool", "id % 40 = 7", "flag", 100),
        ] {
            let name = column.split(' ').next().unwrap();
            Spi::run(&format!("ALTER TABLE fc_ty ADD COLUMN {column}")).unwrap();
            Spi::run(&format!("UPDATE fc_ty SET {name} = {value}")).unwrap();
            Spi::run(&format!("CREATE INDEX fc_ty_bt ON fc_ty ({name})")).unwrap();
            Spi::run(&format!(
                "CREATE INDEX fc_ty_idx ON fc_ty USING turbovec (emb vec_cosine_ops, {name})"
            ))
            .unwrap();
            no_other_plans();
            let q = "(SELECT emb FROM fc_ty WHERE id = 1234)";
            check_condition("fc_ty", cond, q, matches);
            Spi::run("DROP INDEX fc_ty_bt, fc_ty_idx").unwrap();
        }
    }

    /// An index built `WITH (assign_dups > 1)` holds a row in several cells.
    /// A scan must return each row once, and with a filter every match.
    #[pg_test]
    fn filter_column_soft_assignment_returns_each_row_once() {
        use_turbovec();
        filter_make_corpus("fc_dup");
        Spi::run(
            "CREATE INDEX fc_dup_idx ON fc_dup USING turbovec (emb vec_cosine_ops, tenant) \
             WITH (bit_width = 4, lists = 64, assign_dups = 3)",
        )
        .unwrap();
        no_other_plans();
        Spi::run("SET enable_seqscan = off").unwrap();
        for out_of_core in ["off", "on"] {
            Spi::run(&format!("SET turbovec.out_of_core = {out_of_core}")).unwrap();
            crate::cache::invalidate_all();
            let q = "(SELECT emb FROM fc_dup WHERE id = 1234)";
            let all = fetch_ids(&format!(
                "SELECT id FROM fc_dup WHERE tenant = 7 ORDER BY emb <=> {q}"
            ));
            assert_eq!(all.len(), 100, "out_of_core = {out_of_core}");
            assert_distinct_ids(&all);
            let nearest = fetch_ids(&format!(
                "SELECT id FROM fc_dup ORDER BY emb <=> {q} LIMIT 10"
            ));
            assert_eq!(nearest.len(), 10);
            assert_distinct_ids(&nearest);
        }
    }

    /// Every rescan of a nested loop brings a new key; each must be answered
    /// for its own tenant.
    #[pg_test]
    fn filter_column_rescans_with_new_keys() {
        use_turbovec();
        filter_make_corpus("fc_re");
        Spi::run("CREATE INDEX fc_re_idx ON fc_re USING turbovec (emb vec_cosine_ops, tenant)")
            .unwrap();
        no_other_plans();
        Spi::run("SET enable_seqscan = off").unwrap();
        let got = Spi::connect(|c| {
            c.select(
                "SELECT t, count(*), count(*) FILTER (WHERE tenant = t OR tenant = t + 1), \
                        min(dist) \
                 FROM generate_series(0, 38, 2) t, LATERAL ( \
                     SELECT tenant, emb <=> (SELECT emb FROM fc_re WHERE id = 1234) AS dist \
                     FROM fc_re WHERE tenant = ANY (ARRAY[t, t + 1]) \
                     ORDER BY emb <=> (SELECT emb FROM fc_re WHERE id = 1234) LIMIT 5) s \
                 GROUP BY t",
                None,
                &[],
            )
            .unwrap()
            .map(|r| {
                (
                    r.get::<i64>(2).unwrap().unwrap(),
                    r.get::<i64>(3).unwrap().unwrap(),
                )
            })
            .collect::<Vec<_>>()
        });
        assert_eq!(got, vec![(5, 5); 20]);
        assert_eq!(last_report(), (FilterMode::Exact, 200));
    }
}
