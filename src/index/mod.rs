//! Phase 4 — `turbovec` PostgreSQL index access method.
//!
//! Module map:
//! - `mod.rs` (this file) — `IndexAmRoutine` builder, the
//!   `turbovec_index_handler` SQL function, and the `extension_sql!`
//!   block that creates the access method and operator classes.
//! - `options.rs` — `bit_width` / `dim` / `lists` reloption parser
//!   (`amoptions` callback).
//! - `ivf.rs` — IVF coarse-quantizer k-means + cell-directory types
//!   (Postgres-free, IVF-1).
//! - `page.rs` — meta-page byte layout for the relfile main fork.
//! - `relfile.rs` — buffer-manager I/O for the relfile pages (the
//!   single path for all index reads; see
//!   docs/ARCHITECTURE.md § 8.1).
//! - `build.rs` — `ambuild` / `ambuildempty`.
//! - `insert.rs` — `aminsert`.
//! - `scan.rs` — `ambeginscan` / `amrescan` / `amgettuple` /
//!   `amendscan` (and the per-scan `ScanOpaque`).
//! - `vacuum.rs` — `ambulkdelete` / `amvacuumcleanup`.
//! - `cost.rs` — `amcostestimate`.
//! - `validate.rs` — `amvalidate`.
//!
//! ## SQL surface
//!
//! ```sql
//! CREATE FUNCTION turbovec_index_handler(internal)
//!     RETURNS index_am_handler
//!     LANGUAGE c AS '$libdir/pg_turbovec', 'turbovec_index_handler';
//!
//! CREATE ACCESS METHOD turbovec
//!     TYPE INDEX HANDLER turbovec_index_handler;
//!
//! CREATE OPERATOR CLASS vec_ip_ops ...
//! CREATE OPERATOR CLASS vec_cosine_ops ...
//! ```

use pgrx::prelude::*;

mod build;
pub(crate) mod build_pool;
mod cost;
pub(crate) mod filter;
pub(crate) mod insert;
pub(crate) mod ivf;
pub(crate) mod onebit;
mod options;
pub(crate) mod page;
pub(crate) mod relfile;
pub(crate) mod scan;
pub(crate) mod vacuum;
mod validate;

/// Strategy number for the order-by operator inside both
/// `vec_ip_ops` (`<#>`) and `vec_cosine_ops` (`<=>`).
#[allow(dead_code)]
pub(crate) const STRAT_ORDER_BY: u16 = 1;

/// Number of support functions per operator class. We expose:
/// 1. The distance function used to evaluate the order-by clause.
pub(crate) const SUPPORT_FN_COUNT: u16 = 1;

/// Build the `IndexAmRoutine` PostgreSQL hands back from
/// `turbovec_index_handler`. The returned pointer must be allocated
/// in `CurrentMemoryContext` per the
/// [Index Access Method Interface](https://www.postgresql.org/docs/17/indexam.html#INDEX-AM-FUNCTIONS).
///
/// # Safety
///
/// Caller must be running inside a Postgres backend (this is invoked
/// only via the `turbovec_index_handler(internal)` SQL function
/// during `CREATE ACCESS METHOD` resolution and thereafter on every
/// connection that touches a `turbovec` index).
unsafe fn make_routine() -> *mut pg_sys::IndexAmRoutine {
    let routine = pg_sys::palloc0(std::mem::size_of::<pg_sys::IndexAmRoutine>())
        as *mut pg_sys::IndexAmRoutine;
    if routine.is_null() {
        error!("turbovec: failed to allocate IndexAmRoutine");
    }

    (*routine).type_ = pg_sys::NodeTag::T_IndexAmRoutine;
    // Strategy 1 is the order-by operator on the vector column and the
    // equality operator on the optional filter column (`filter.rs`), whose
    // range operators are 2 to 5.
    (*routine).amstrategies = 5;
    (*routine).amsupport = SUPPORT_FN_COUNT;
    (*routine).amoptsprocnum = 0;

    // Capabilities — see comments above each flag for rationale.
    (*routine).amcanorder = false;
    (*routine).amcanorderbyop = true;
    (*routine).amcanbackward = false;
    (*routine).amcanunique = false;
    // A second key column is the optional filter column (`filter.rs`):
    // the planner then hands the conditions on it to the scan as keys.
    (*routine).amcanmulticol = true;
    (*routine).amoptionalkey = true;
    // The filter column's btree looks arrays up.
    (*routine).amsearcharray = true;
    (*routine).amsearchnulls = false;
    (*routine).amstorage = true;
    (*routine).amclusterable = false;
    (*routine).ampredlocks = false;
    (*routine).amcanparallel = false;
    (*routine).amcaninclude = false;
    (*routine).amusemaintenanceworkmem = true;
    // `amsummarizing` was added in PG 16 (BRIN summarising indexes).
    #[cfg(any(feature = "pg16", feature = "pg17", feature = "pg18"))]
    {
        (*routine).amsummarizing = false;
    }
    (*routine).amparallelvacuumoptions = 0;
    (*routine).amkeytype = pg_sys::InvalidOid;

    // Fields that only exist on pg17+. Feature-gate so the same
    // module compiles cleanly across pgrx's pg13…pg18 features.
    #[cfg(any(feature = "pg17", feature = "pg18"))]
    {
        (*routine).amcanbuildparallel = false;
    }

    (*routine).ambuild = Some(build::ambuild);
    (*routine).ambuildempty = Some(build::ambuildempty);
    (*routine).aminsert = Some(insert::aminsert);
    #[cfg(any(feature = "pg17", feature = "pg18"))]
    {
        (*routine).aminsertcleanup = None;
    }
    (*routine).ambulkdelete = Some(vacuum::ambulkdelete);
    (*routine).amvacuumcleanup = Some(vacuum::amvacuumcleanup);
    (*routine).amcanreturn = None;
    (*routine).amcostestimate = Some(cost::amcostestimate);
    (*routine).amoptions = Some(options::amoptions);
    (*routine).amproperty = None;
    (*routine).ambuildphasename = None;
    (*routine).amvalidate = Some(validate::amvalidate);
    // `amadjustmembers` was added in PG 14 (op family adjust callback).
    #[cfg(not(feature = "pg13"))]
    {
        (*routine).amadjustmembers = None;
    }
    (*routine).ambeginscan = Some(scan::ambeginscan);
    (*routine).amrescan = Some(scan::amrescan);
    (*routine).amgettuple = Some(scan::amgettuple);
    (*routine).amgetbitmap = None;
    (*routine).amendscan = Some(scan::amendscan);
    (*routine).ammarkpos = None;
    (*routine).amrestrpos = None;
    (*routine).amestimateparallelscan = None;
    (*routine).aminitparallelscan = None;
    (*routine).amparallelrescan = None;

    routine
}

/// `turbovec_index_handler(internal) RETURNS index_am_handler` — the
/// SQL-callable hook PostgreSQL invokes to fetch the routine.
///
/// We expose it via a raw `extern "C-unwind"` wrapper rather than
/// pgrx's `#[pg_extern]` because the return type is a Postgres
/// `Datum` carrying an `IndexAmRoutine *`, which pgrx's higher-level
/// SQL machinery doesn't model directly. The companion
/// `pg_finfo_turbovec_index_handler_wrapper` is what PG looks up
/// during `CREATE FUNCTION ... LANGUAGE c` resolution.
#[pg_guard]
#[unsafe(no_mangle)]
pub extern "C-unwind" fn turbovec_index_handler_wrapper(
    _fcinfo: pg_sys::FunctionCallInfo,
) -> pg_sys::Datum {
    unsafe { pg_sys::Datum::from(make_routine()) }
}

/// PG_FUNCTION_INFO_V1 companion (auto-generated by pgrx for normal
/// `#[pg_extern]` functions; emitted manually here because we side-
/// stepped pg_extern).
#[unsafe(no_mangle)]
#[doc(hidden)]
pub extern "C" fn pg_finfo_turbovec_index_handler_wrapper() -> &'static pg_sys::Pg_finfo_record {
    const V1: pg_sys::Pg_finfo_record = pg_sys::Pg_finfo_record { api_version: 1 };
    &V1
}

/// The handler that the catalog of 2.19.0 and later refers to.
///
/// A library older than the operators in the catalog would misread a range
/// condition on the filter column as equality and lose rows.  Such a library
/// lacks this symbol, so its sessions get an error instead.  Rename it again
/// whenever new catalog entries need a new library.
#[pg_guard]
#[unsafe(no_mangle)]
pub extern "C-unwind" fn turbovec_index_handler_v2_19(
    fcinfo: pg_sys::FunctionCallInfo,
) -> pg_sys::Datum {
    turbovec_index_handler_wrapper(fcinfo)
}

#[unsafe(no_mangle)]
#[doc(hidden)]
pub extern "C" fn pg_finfo_turbovec_index_handler_v2_19() -> &'static pg_sys::Pg_finfo_record {
    pg_finfo_turbovec_index_handler_wrapper()
}

/// `forget_index_handler(index oid)`: makes every session look up the handler
/// of this index again.  The upgrade script calls it after changing ours,
/// since a session keeps the handler's answer with each index it has open.
///
/// The lock waits for open scans to end (on a standby, it cancels them),
/// because PostgreSQL keeps the old answer for an index that is in use.
#[pg_guard]
#[unsafe(no_mangle)]
pub extern "C-unwind" fn turbovec_forget_index_handler(
    fcinfo: pg_sys::FunctionCallInfo,
) -> pg_sys::Datum {
    unsafe {
        let index = pgrx::fcinfo::pg_getarg::<pg_sys::Oid>(fcinfo, 0)
            .unwrap_or_else(|| error!("turbovec: forget_index_handler needs an index"));
        pg_sys::LockRelationOid(index, pg_sys::AccessExclusiveLock as i32);
        pg_sys::CacheInvalidateRelcacheAll();
    }
    pg_sys::Datum::from(0)
}

#[unsafe(no_mangle)]
#[doc(hidden)]
pub extern "C" fn pg_finfo_turbovec_forget_index_handler() -> &'static pg_sys::Pg_finfo_record {
    pg_finfo_turbovec_index_handler_wrapper()
}

extension_sql!(
    r"
    CREATE FUNCTION turbovec_index_handler(internal) RETURNS index_am_handler
        AS 'MODULE_PATHNAME', 'turbovec_index_handler_v2_19'
        LANGUAGE c;
    ",
    name = "turbovec_index_handler_decl",
);

extension_sql!(
    r"
    -- Phase Q (v1.3.0): the side-table `turbovec.am_storage` is
    -- gone. All index state lives in the index relation's main
    -- fork via the relfile path (the only storage strategy).
    -- Drop any leftover row from a v1.0.x..v1.2.0 install. Users
    -- with existing turbovec indexes must `REINDEX INDEX <name>;`
    -- after upgrade — `ambeginscan` errors loudly otherwise.
    DROP TABLE IF EXISTS turbovec.am_storage CASCADE;

    -- Register the access method.
    CREATE ACCESS METHOD turbovec
        TYPE INDEX HANDLER turbovec_index_handler;

    -- Operator classes. Strategy 1 is the order-by operator.
    CREATE OPERATOR CLASS vec_ip_ops
        DEFAULT FOR TYPE vector USING turbovec AS
            OPERATOR 1 <#> (vector, vector) FOR ORDER BY float_ops,
            FUNCTION 1 negative_inner_product(vector, vector);

    CREATE OPERATOR CLASS vec_cosine_ops
        FOR TYPE vector USING turbovec AS
            OPERATOR 1 <=> (vector, vector) FOR ORDER BY float_ops,
            FUNCTION 1 cosine_distance(vector, vector);

    -- L2 / L1 operator classes. The TurboQuant kernel ranks by
    -- inner-product internally, but our amgettuple sets
    -- xs_recheckorderby = true so the executor recomputes the
    -- exact distance against the heap tuple. For unit-norm
    -- vectors (the recommended insert mode), inner-product and L2
    -- ranking are equivalent (L2 = sqrt(2 - 2*IP)), so the
    -- candidate set quality matches the cosine path. For L1 the
    -- candidate set is noisier but recheck guarantees exact final
    -- ordering.
    CREATE OPERATOR CLASS vec_l2_ops
        FOR TYPE vector USING turbovec AS
            OPERATOR 1 <-> (vector, vector) FOR ORDER BY float_ops,
            FUNCTION 1 l2_distance(vector, vector);

    CREATE OPERATOR CLASS vec_l1_ops
        FOR TYPE vector USING turbovec AS
            OPERATOR 1 <+> (vector, vector) FOR ORDER BY float_ops,
            FUNCTION 1 l1_distance(vector, vector);

    -- Phase F-2: the ColBERT / multivector token index kind. The
    -- opclass is over the ARRAY type `turbovec.vector[]` (a column of
    -- per-doc token arrays). It registers NO order-by operator and NO
    -- `<=>`-style binary operator: ColBERT has no single-vector
    -- orderby semantics, so the planner has nothing to match and will
    -- NEVER pick this index for an `ORDER BY ... <=> q` scan (the
    -- forbidden amrescan path). The opclass exists purely so
    --   CREATE INDEX ... USING turbovec (tokens vec_colbert_ops)
    -- is accepted and routes to the v5 persistent-token-index build.
    -- Reads go through turbovec.colbert_search(), not the planner;
    -- ambeginscan/amrescan REJECT an ORDER BY scan on a kind=colbert
    -- index with a HINT to use colbert_search. Support function 1 is
    -- max_sim (the Phase D MaxSim kernel) purely to satisfy the AM's
    -- amsupport = 1; it is never invoked by the (rejected) scan path.
    CREATE OPERATOR CLASS vec_colbert_ops
        FOR TYPE vector[] USING turbovec AS
            FUNCTION 1 max_sim(vector[], vector[]);

    -- v2.17.0: filter-column opclasses.  A turbovec index may name one
    -- plain column after the vector column; a condition on it then reaches
    -- the scan as a key and narrows the vector search (src/index/filter.rs).
    -- The value is not stored in the index: it is looked up in a btree on
    -- the column.  Function 1 is the btree comparison proc, only to fill
    -- the AM's single support slot; the scan never calls it.  The integer
    -- types share one family with the cross-type `=` operators, as btree's
    -- integer_ops does, so `bigint_col = 5` (int8 = int4) is a key too.
    CREATE OPERATOR FAMILY filter_integer_ops USING turbovec;
    CREATE OPERATOR CLASS filter_int2_ops
        DEFAULT FOR TYPE int2 USING turbovec FAMILY filter_integer_ops AS
            OPERATOR 1 = (int2, int2),
            FUNCTION 1 btint2cmp(int2, int2);
    CREATE OPERATOR CLASS filter_int4_ops
        DEFAULT FOR TYPE int4 USING turbovec FAMILY filter_integer_ops AS
            OPERATOR 1 = (int4, int4),
            FUNCTION 1 btint4cmp(int4, int4);
    CREATE OPERATOR CLASS filter_int8_ops
        DEFAULT FOR TYPE int8 USING turbovec FAMILY filter_integer_ops AS
            OPERATOR 1 = (int8, int8),
            FUNCTION 1 btint8cmp(int8, int8);
    ALTER OPERATOR FAMILY filter_integer_ops USING turbovec ADD
        OPERATOR 1 = (int2, int4),
        OPERATOR 1 = (int2, int8),
        OPERATOR 1 = (int4, int2),
        OPERATOR 1 = (int4, int8),
        OPERATOR 1 = (int8, int2),
        OPERATOR 1 = (int8, int4);
    CREATE OPERATOR CLASS filter_text_ops
        DEFAULT FOR TYPE text USING turbovec AS
            OPERATOR 1 = (text, text),
            FUNCTION 1 bttextcmp(text, text);
    CREATE OPERATOR CLASS filter_uuid_ops
        DEFAULT FOR TYPE uuid USING turbovec AS
            OPERATOR 1 = (uuid, uuid),
            FUNCTION 1 uuid_cmp(uuid, uuid);
    CREATE OPERATOR CLASS filter_bool_ops
        DEFAULT FOR TYPE bool USING turbovec AS
            OPERATOR 1 = (bool, bool),
            FUNCTION 1 btboolcmp(bool, bool);
    CREATE OPERATOR CLASS filter_date_ops
        DEFAULT FOR TYPE date USING turbovec AS
            OPERATOR 1 = (date, date),
            FUNCTION 1 date_cmp(date, date);

    -- v2.19.0: range conditions, and the timestamp types.
    ALTER OPERATOR FAMILY filter_integer_ops USING turbovec ADD
        OPERATOR 2 < (int2, int2),
        OPERATOR 2 < (int2, int4),
        OPERATOR 2 < (int2, int8),
        OPERATOR 2 < (int4, int2),
        OPERATOR 2 < (int4, int4),
        OPERATOR 2 < (int4, int8),
        OPERATOR 2 < (int8, int2),
        OPERATOR 2 < (int8, int4),
        OPERATOR 2 < (int8, int8),
        OPERATOR 3 <= (int2, int2),
        OPERATOR 3 <= (int2, int4),
        OPERATOR 3 <= (int2, int8),
        OPERATOR 3 <= (int4, int2),
        OPERATOR 3 <= (int4, int4),
        OPERATOR 3 <= (int4, int8),
        OPERATOR 3 <= (int8, int2),
        OPERATOR 3 <= (int8, int4),
        OPERATOR 3 <= (int8, int8),
        OPERATOR 4 >= (int2, int2),
        OPERATOR 4 >= (int2, int4),
        OPERATOR 4 >= (int2, int8),
        OPERATOR 4 >= (int4, int2),
        OPERATOR 4 >= (int4, int4),
        OPERATOR 4 >= (int4, int8),
        OPERATOR 4 >= (int8, int2),
        OPERATOR 4 >= (int8, int4),
        OPERATOR 4 >= (int8, int8),
        OPERATOR 5 > (int2, int2),
        OPERATOR 5 > (int2, int4),
        OPERATOR 5 > (int2, int8),
        OPERATOR 5 > (int4, int2),
        OPERATOR 5 > (int4, int4),
        OPERATOR 5 > (int4, int8),
        OPERATOR 5 > (int8, int2),
        OPERATOR 5 > (int8, int4),
        OPERATOR 5 > (int8, int8);
    ALTER OPERATOR FAMILY filter_text_ops USING turbovec ADD
        OPERATOR 2 < (text, text),
        OPERATOR 3 <= (text, text),
        OPERATOR 4 >= (text, text),
        OPERATOR 5 > (text, text);
    ALTER OPERATOR FAMILY filter_uuid_ops USING turbovec ADD
        OPERATOR 2 < (uuid, uuid),
        OPERATOR 3 <= (uuid, uuid),
        OPERATOR 4 >= (uuid, uuid),
        OPERATOR 5 > (uuid, uuid);
    ALTER OPERATOR FAMILY filter_bool_ops USING turbovec ADD
        OPERATOR 2 < (bool, bool),
        OPERATOR 3 <= (bool, bool),
        OPERATOR 4 >= (bool, bool),
        OPERATOR 5 > (bool, bool);
    ALTER OPERATOR FAMILY filter_date_ops USING turbovec ADD
        OPERATOR 2 < (date, date),
        OPERATOR 3 <= (date, date),
        OPERATOR 4 >= (date, date),
        OPERATOR 5 > (date, date);
    CREATE OPERATOR CLASS filter_timestamptz_ops
        DEFAULT FOR TYPE timestamptz USING turbovec AS
            OPERATOR 1 = (timestamptz, timestamptz),
            OPERATOR 2 < (timestamptz, timestamptz),
            OPERATOR 3 <= (timestamptz, timestamptz),
            OPERATOR 4 >= (timestamptz, timestamptz),
            OPERATOR 5 > (timestamptz, timestamptz),
            FUNCTION 1 timestamptz_cmp(timestamptz, timestamptz);
    CREATE OPERATOR CLASS filter_timestamp_ops
        DEFAULT FOR TYPE timestamp USING turbovec AS
            OPERATOR 1 = (timestamp, timestamp),
            OPERATOR 2 < (timestamp, timestamp),
            OPERATOR 3 <= (timestamp, timestamp),
            OPERATOR 4 >= (timestamp, timestamp),
            OPERATOR 5 > (timestamp, timestamp),
            FUNCTION 1 timestamp_cmp(timestamp, timestamp);
    ",
    name = "turbovec_index_am",
    requires = ["turbovec_index_handler_decl", "vec_operators", max_sim]
);
