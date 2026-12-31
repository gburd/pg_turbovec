//! Looking up and reading the relations our SQL functions are given.
//!
//! These functions run as whoever calls them, under a search_path that others
//! may be able to create objects in.  So every query built here and by the
//! callers names each function, type, and catalog with its schema and writes
//! operators as `OPERATOR(pg_catalog.=)`.  pgrx's `type_oid()` for one of our
//! own types looks the bare type name up in the search_path as well, so a
//! `Vector` is never bound as a query argument.
//!
//! Queries run read-only under the active snapshot, as those of a STABLE
//! function should: that works on a standby, assigns no transaction ID, and
//! lets the queries of one call agree on which rows exist.

use std::cell::RefCell;
use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::ffi::{CStr, CString};
use std::hash::{Hash, Hasher};

use pgrx::PgRelation;
use pgrx::datum::DatumWithOid;
use pgrx::prelude::*;

/// PostgreSQL's macro of this name, which pgrx does not bind.
const INVALID_SUB_TRANSACTION_ID: pg_sys::SubTransactionId = 0;

/// The quoted `schema.name` of `rel`.
pub(crate) fn qualified_name(rel: pg_sys::Oid) -> String {
    unsafe {
        let name = pg_sys::get_rel_name(rel);
        let schema = pg_sys::get_namespace_name(pg_sys::get_rel_namespace(rel));
        if name.is_null() || schema.is_null() {
            error!(
                "turbovec: relation with OID {} does not exist",
                rel.to_u32()
            );
        }
        CStr::from_ptr(pg_sys::quote_qualified_identifier(schema, name))
            .to_string_lossy()
            .into_owned()
    }
}

/// The attribute number of column `col` of `rel`.
pub(crate) fn attnum_for(rel: pg_sys::Oid, col: &str) -> i16 {
    let name = CString::new(col).expect("a text argument holds no NUL byte");
    let attnum = unsafe { pg_sys::get_attnum(rel, name.as_ptr()) };
    if attnum == pg_sys::InvalidAttrNumber as i16 {
        ereport!(
            ERROR,
            PgSqlErrorCode::ERRCODE_UNDEFINED_COLUMN,
            format!(
                "column \"{col}\" of relation {} does not exist",
                qualified_name(rel)
            )
        );
    }
    attnum
}

/// One row of a query result.
pub(crate) struct Row {
    tuple: pg_sys::HeapTuple,
    desc: pg_sys::TupleDesc,
}

impl Row {
    /// Column `column`, counting from 1, or `None` if it is NULL.
    ///
    /// # Safety
    /// `T` must match the type of the column, and must own its data: the row
    /// is freed when [`select_each`] returns.
    pub(crate) unsafe fn get<T: FromDatum>(&self, column: i32) -> Option<T> {
        let mut is_null = false;
        let datum = pg_sys::SPI_getbinval(self.tuple, self.desc, column, &mut is_null);
        let typoid = pg_sys::SPI_gettypeid(self.desc, column);
        T::from_polymorphic_datum(datum, is_null, typoid)
    }
}

/// Run the SELECT `sql` read-only under the active snapshot and pass each row
/// to `each`.  (pgrx's own `select()` is read-only only until the transaction
/// has an ID; after that, every query takes a new snapshot.)
pub(crate) fn select_each(sql: &str, args: &[DatumWithOid<'_>], mut each: impl FnMut(&Row)) {
    let sql = CString::new(sql).expect("a query holds no NUL byte");
    let mut types: Vec<pg_sys::Oid> = args.iter().map(DatumWithOid::oid).collect();
    let mut values: Vec<pg_sys::Datum> = args
        .iter()
        .map(|a| a.datum().expect("no argument is NULL").sans_lifetime())
        .collect();
    unsafe {
        pg_sys::SPI_connect();
        let status = pg_sys::SPI_execute_with_args(
            sql.as_ptr(),
            args.len() as i32,
            types.as_mut_ptr(),
            values.as_mut_ptr(),
            std::ptr::null(),
            true,
            0,
        );
        if status != pg_sys::SPI_OK_SELECT as i32 {
            error!("turbovec: query failed with SPI status {status}");
        }
        let table = pg_sys::SPI_tuptable;
        for i in 0..pg_sys::SPI_processed as usize {
            each(&Row {
                tuple: *(*table).vals.add(i),
                desc: (*table).tupdesc,
            });
        }
        pg_sys::SPI_finish();
    }
}

/// A number that stands for the rows of `rel` the caller can see and for how
/// an index over them is built: from which id column, and normalised or not.
/// It changes with any INSERT, UPDATE, or DELETE that the active snapshot
/// sees, so it is the freshness value of an index cached over those rows.
///
/// Returns `None` if no cached index may be used: for a relation with rows from
/// anywhere but heap tables, which has no such number, and for a caller
/// without SELECT on the whole table.  Reading the table is then what raises
/// the permission error, before anything about the cached rows gets out.
///
/// The number is a sum over all rows, so it costs a table scan.  The scan is
/// skipped when nothing can have changed since the previous call.
pub(crate) fn row_signature(rel: pg_sys::Oid, id_attnum: i16, normalised: bool) -> Option<i64> {
    let user = unsafe { pg_sys::GetUserId() };
    let may_select = unsafe {
        pg_sys::pg_class_aclcheck(rel, user, pg_sys::ACL_SELECT as pg_sys::AclMode)
            == pg_sys::AclResult::ACLCHECK_OK
    };
    if !may_select {
        return None;
    }
    let storage = heap_storage(rel)?;
    let row_security = unsafe {
        pg_sys::check_enable_rls(rel, pg_sys::InvalidOid, true)
            == pg_sys::CheckEnableRlsResult::RLS_ENABLED as i32
    };
    let serializable =
        unsafe { pg_sys::XactIsoLevel } == pg_sys::XACT_SERIALIZABLE as std::ffi::c_int;

    // The snapshot does not tell the whole story if a policy can depend on a
    // setting, or if TRUNCATE can empty the table in place.  A serializable
    // transaction must scan to take its predicate locks.
    let rows = if row_security || storage.is_new || serializable {
        hash_rows(rel, storage.is_new)
    } else {
        hash_rows_once_per_view(rel, storage.id, user)
    };

    // Without row security every role sees the same rows, so roles share the
    // cached index.
    let role = row_security.then_some(user);
    let mut hasher = DefaultHasher::new();
    (rows, storage.id, id_attnum, normalised, role).hash(&mut hasher);
    Some(hasher.finish() as i64)
}

/// The files that hold the rows of a table, its partitions, and its
/// inheritance children.
struct Storage {
    /// Changes when a table is added, removed, or gets a new file.
    id: u64,
    /// The current transaction created at least one of the files.
    is_new: bool,
}

/// The [`Storage`] of `rel`, or `None` if part of it is not a heap table.
/// Keeps the tables locked until the end of the transaction, like a query.
fn heap_storage(rel: pg_sys::Oid) -> Option<Storage> {
    let mut hasher = DefaultHasher::new();
    let mut is_new = false;
    unsafe {
        let lock = pg_sys::AccessShareLock as pg_sys::LOCKMODE;
        pg_sys::LockRelationOid(rel, lock);
        let tables = pg_sys::find_all_inheritors(rel, lock, std::ptr::null_mut());
        for i in 0..pg_sys::list_length(tables) {
            let oid = pg_sys::list_nth_oid(tables, i);
            let table = PgRelation::with_lock(oid, pg_sys::NoLock as pg_sys::LOCKMODE);
            if table.is_partitioned_table() {
                continue;
            }
            let is_heap = (table.is_table() || table.is_matview())
                && (*table.rd_rel).relam == pg_sys::HEAP_TABLE_AM_OID;
            if !is_heap {
                return None;
            }
            (oid, crate::cache::relfilenode_from_relation(table.as_ptr())).hash(&mut hasher);
            #[cfg(any(feature = "pg13", feature = "pg14", feature = "pg15"))]
            let new_file = table.rd_firstRelfilenodeSubid;
            #[cfg(not(any(feature = "pg13", feature = "pg14", feature = "pg15")))]
            let new_file = table.rd_firstRelfilelocatorSubid;
            is_new |= table.rd_createSubid != INVALID_SUB_TRANSACTION_ID
                || new_file != INVALID_SUB_TRANSACTION_ID;
        }
    }
    Some(Storage {
        id: hasher.finish(),
        is_new,
    })
}

/// Hash the identity of every visible row of `rel`.
///
/// A row version is its table, its ctid, and the transaction that wrote it.
/// That is not enough for storage this transaction created: TRUNCATE empties
/// it in place, and the rows inserted next can repeat all three.  Those differ
/// in cmin.
fn hash_rows(rel: pg_sys::Oid, new_storage: bool) -> i64 {
    let table = qualified_name(rel);
    let mut writer = "pg_catalog.hash_array_extended(ARRAY[xmin], tableoid::bigint)".to_string();
    if new_storage {
        writer = format!("pg_catalog.hash_array_extended(ARRAY[cmin], {writer})");
    }
    let mut hash = None;
    select_each(
        &format!(
            "SELECT pg_catalog.hash_numeric_extended( \
               pg_catalog.sum(pg_catalog.hashtidextended(ctid, {writer})), \
               pg_catalog.count(*)) FROM {table}"
        ),
        &[],
        |row| hash = unsafe { row.get::<i64>(1) },
    );
    // The sum over no rows is NULL.
    hash.unwrap_or(0)
}

/// What decides which row versions a query sees in a table without row
/// security.  Two equal values see the same rows: a transaction that is
/// neither running nor in the future has ended, so its outcome is final, and
/// the rest covers the caller's own changes.
///
/// `running` holds the snapshot's `xip` and `subxip`; on a standby, all
/// running transactions are in the latter.  The subtransaction ID tells apart
/// the states before and after ROLLBACK TO SAVEPOINT, which need not differ
/// in anything else.
#[derive(PartialEq)]
struct View {
    user: pg_sys::Oid,
    xid: pg_sys::TransactionId,
    subxid: pg_sys::SubTransactionId,
    command: pg_sys::CommandId,
    xmin: pg_sys::TransactionId,
    xmax: pg_sys::TransactionId,
    in_recovery: bool,
    overflowed: bool,
    top_level_running: usize,
    running: Vec<pg_sys::TransactionId>,
}

impl View {
    fn current(user: pg_sys::Oid) -> View {
        unsafe {
            let snapshot = &*pg_sys::GetActiveSnapshot();
            let top_level_running = snapshot.xcnt as usize;
            let mut running = Vec::new();
            for i in 0..top_level_running {
                running.push(*snapshot.xip.add(i));
            }
            // CopySnapshot() drops an overflowed array but keeps its count.
            // Nothing is lost: a subtransaction of a running transaction is
            // as invisible as its parent, which is in `xip`.
            if !snapshot.subxip.is_null() {
                for i in 0..snapshot.subxcnt.max(0) as usize {
                    running.push(*snapshot.subxip.add(i));
                }
            }
            View {
                user,
                xid: pg_sys::GetTopTransactionIdIfAny(),
                subxid: pg_sys::GetCurrentSubTransactionId(),
                command: snapshot.curcid,
                xmin: snapshot.xmin,
                xmax: snapshot.xmax,
                in_recovery: snapshot.takenDuringRecovery,
                overflowed: snapshot.suboverflowed,
                top_level_running,
                running,
            }
        }
    }
}

/// [`hash_rows`] results by table and [`Storage::id`].
type RowHashes = HashMap<(pg_sys::Oid, u64), i64>;

thread_local! {
    /// The latest [`View`] and the results obtained under it.
    static HASHED: RefCell<Option<(View, RowHashes)>> = const { RefCell::new(None) };
}

/// [`hash_rows`], or its previous result if `user` still sees the same rows.
///
/// The key includes the storage because partitions can come and go under an
/// unchanged snapshot.
fn hash_rows_once_per_view(rel: pg_sys::Oid, storage: u64, user: pg_sys::Oid) -> i64 {
    let view = View::current(user);
    let key = (rel, storage);
    let known = HASHED.with_borrow(|hashed| match hashed {
        Some((v, hashes)) if *v == view => hashes.get(&key).copied(),
        _ => None,
    });
    if let Some(hash) = known {
        return hash;
    }
    let hash = hash_rows(rel, false);
    HASHED.with_borrow_mut(|hashed| match hashed {
        Some((v, hashes)) if *v == view => {
            hashes.insert(key, hash);
        }
        _ => *hashed = Some((view, HashMap::from([(key, hash)]))),
    });
    hash
}

/// Test-only: put a schema first on the search_path whose objects shadow every
/// built-in our SQL could use by its bare name, and raise when they are used.
#[cfg(any(test, feature = "pg_test"))]
pub(crate) fn shadow_everything() {
    use std::fmt::Write;

    let mut sql = String::from("CREATE SCHEMA evil;");
    for (name, args, result) in [
        ("format", "text, name, name", "text"),
        ("unnest", "turbovec.vector[]", "SETOF turbovec.vector"),
        ("sum_state", "int8, int8", "int8"),
        ("count_state", "int8", "int8"),
        ("vector_dims", "turbovec.vector", "int4"),
        ("hashtidextended", "tid, int8", "int8"),
        ("hash_array_extended", "xid[], int8", "int8"),
        ("hash_numeric_extended", "numeric, int8", "int8"),
        ("eq_oid", "oid, oid", "bool"),
        ("eq_int8", "int8, int8", "bool"),
        ("eq_int4", "int4, int4", "bool"),
        ("eq_tid", "tid, tid", "bool"),
        ("eq_name", "name, text", "bool"),
        ("eq_name2", "name, name", "bool"),
    ] {
        write!(
            sql,
            "CREATE FUNCTION evil.{name}({args}) RETURNS {result} LANGUAGE plpgsql AS \
             $f$ BEGIN RAISE EXCEPTION 'hijacked through {name}'; END $f$;"
        )
        .unwrap();
    }
    for (function, left, right) in [
        ("eq_oid", "oid", "oid"),
        ("eq_int8", "int8", "int8"),
        ("eq_int4", "int4", "int4"),
        ("eq_tid", "tid", "tid"),
        ("eq_name", "name", "text"),
        ("eq_name2", "name", "name"),
    ] {
        write!(
            sql,
            "CREATE OPERATOR evil.= (LEFTARG = {left}, RIGHTARG = {right}, \
             FUNCTION = evil.{function});"
        )
        .unwrap();
    }
    sql.push_str(
        "CREATE AGGREGATE evil.sum(int8) (SFUNC = evil.sum_state, STYPE = int8, INITCOND = 0); \
         CREATE AGGREGATE evil.count(*) (SFUNC = evil.count_state, STYPE = int8, INITCOND = 0); \
         CREATE DOMAIN evil.vector AS text CHECK (false); \
         CREATE DOMAIN evil.int8 AS text CHECK (false); \
         CREATE DOMAIN evil.float4 AS text CHECK (false); \
         CREATE DOMAIN evil.oid AS text CHECK (false); \
         CREATE DOMAIN evil.tid AS text CHECK (false); \
         CREATE VIEW evil.pg_class AS SELECT NULL::oid AS oid WHERE false; \
         CREATE VIEW evil.pg_index AS SELECT NULL::oid AS indexrelid WHERE false; \
         CREATE VIEW evil.pg_inherits AS SELECT NULL::oid AS inhrelid WHERE false; \
         SET search_path = evil, pg_catalog",
    );
    Spi::run(&sql).unwrap();
}

#[cfg(any(test, feature = "pg_test"))]
#[pgrx::pg_schema]
mod tests {
    #[allow(unused_imports)]
    use super::*;

    /// The number of rows `turbovec.knn()` finds in `table`.
    fn knn_count(table: &str) -> Option<i64> {
        Spi::get_one(&format!(
            "SELECT count(*) FROM turbovec.knn('{table}'::regclass, 'id', 'emb', \
             '[1,0,0,0,0,0,0,0]', 1000)"
        ))
        .unwrap()
    }

    /// A table of three vectors, searched twice so that both the index and
    /// the signature are cached, and a role `<table>_role` that may use the
    /// extension but not the table.
    fn warm_table(table: &str) {
        Spi::run(&format!(
            "CREATE TABLE {table} (id bigint, emb turbovec.vector); \
             INSERT INTO {table} VALUES (1, '[1,0,0,0,0,0,0,0]'), \
               (2, '[1,1,0,0,0,0,0,0]'), (3, '[0,1,0,0,0,0,0,0]'); \
             CREATE ROLE {table}_role; GRANT USAGE ON SCHEMA turbovec TO {table}_role"
        ))
        .unwrap();
        assert_eq!(knn_count(table), Some(3));
        assert_eq!(knn_count(table), Some(3));
    }

    #[pg_test]
    #[should_panic(expected = "permission denied for table rs_table")]
    fn warm_cache_needs_select_on_the_table() {
        warm_table("rs_table");
        Spi::run("SET ROLE rs_table_role").unwrap();
        knn_count("rs_table");
    }

    /// An allowlist must not become a way to probe for ids: an id that is not
    /// in the table gives the same error as one that is.
    #[pg_test]
    #[should_panic(expected = "permission denied for table rs_probe")]
    fn warm_cache_does_not_reveal_ids() {
        warm_table("rs_probe");
        Spi::run("SET ROLE rs_probe_role").unwrap();
        Spi::run(
            "SELECT * FROM turbovec.knn('rs_probe'::regclass, 'id', 'emb', \
             '[1,0,0,0,0,0,0,0]', 1, 4, ARRAY[42::bigint])",
        )
        .unwrap();
    }

    #[pg_test]
    #[should_panic(expected = "permission denied for table rs_column")]
    fn warm_cache_needs_select_on_the_columns() {
        warm_table("rs_column");
        Spi::run("GRANT SELECT (id) ON rs_column TO rs_column_role; SET ROLE rs_column_role")
            .unwrap();
        knn_count("rs_column");
    }

    /// The same role loses access while its own result is still cached.
    #[pg_test]
    #[should_panic(expected = "permission denied for table rs_revoked")]
    fn warm_cache_notices_a_revoke() {
        warm_table("rs_revoked");
        Spi::run("GRANT SELECT ON rs_revoked TO rs_revoked_role; SET ROLE rs_revoked_role")
            .unwrap();
        assert_eq!(knn_count("rs_revoked"), Some(3));
        Spi::run(
            "RESET ROLE; REVOKE SELECT ON rs_revoked FROM rs_revoked_role; \
             SET ROLE rs_revoked_role",
        )
        .unwrap();
        knn_count("rs_revoked");
    }

    /// With row_security = off, a query that a policy would filter is an
    /// error, and a cached index must not get around it.
    #[pg_test]
    #[should_panic(expected = "query would be affected by row-level security policy")]
    fn warm_cache_honours_row_security_off() {
        warm_table("rs_policy");
        Spi::run(
            "GRANT SELECT ON rs_policy TO rs_policy_role; \
             ALTER TABLE rs_policy ENABLE ROW LEVEL SECURITY; \
             CREATE POLICY p ON rs_policy USING (id < 3); SET ROLE rs_policy_role",
        )
        .unwrap();
        assert_eq!(knn_count("rs_policy"), Some(2));
        assert_eq!(knn_count("rs_policy"), Some(2));
        Spi::run("SET row_security = off").unwrap();
        knn_count("rs_policy");
    }

    /// A policy added, bypassed by the owner, and dropped under one role.
    #[pg_test]
    fn warm_cache_follows_policy_changes() {
        warm_table("rs_toggle");
        Spi::run("GRANT SELECT ON rs_toggle TO rs_toggle_role; SET ROLE rs_toggle_role").unwrap();
        assert_eq!(knn_count("rs_toggle"), Some(3));
        Spi::run(
            "RESET ROLE; ALTER TABLE rs_toggle ENABLE ROW LEVEL SECURITY; \
             CREATE POLICY p ON rs_toggle USING (id < 3)",
        )
        .unwrap();
        assert_eq!(knn_count("rs_toggle"), Some(3), "the owner bypasses it");
        Spi::run("SET ROLE rs_toggle_role").unwrap();
        assert_eq!(knn_count("rs_toggle"), Some(2));
        Spi::run(
            "RESET ROLE; ALTER TABLE rs_toggle DISABLE ROW LEVEL SECURITY; \
             SET ROLE rs_toggle_role",
        )
        .unwrap();
        assert_eq!(knn_count("rs_toggle"), Some(3));
        Spi::run("RESET ROLE").unwrap();
    }

    fn signature(table: &str) -> i64 {
        let rel = Spi::get_one::<pg_sys::Oid>(&format!("SELECT '{table}'::regclass::oid"))
            .unwrap()
            .unwrap();
        unsafe {
            pg_sys::CommandCounterIncrement();
            pg_sys::PushActiveSnapshot(pg_sys::GetTransactionSnapshot());
            let signature = row_signature(rel, 1, true);
            pg_sys::PopActiveSnapshot();
            signature.unwrap()
        }
    }

    /// The signature follows the visible rows: each change gives a new one,
    /// and undoing a change gives the old one back.
    #[pg_test]
    fn signature_follows_the_visible_rows() {
        // A catalog table, because this transaction did not create it.
        let table = "pg_catalog.pg_description";
        let before = signature(table);
        assert_eq!(signature(table), before);
        let mut seen = std::collections::HashSet::from([before]);
        for change in [
            "INSERT INTO pg_description VALUES (4000000001, 1, 0, 'x')",
            "UPDATE pg_description SET description = 'y' WHERE objoid = 4000000001",
            "DELETE FROM pg_description WHERE objoid = 4000000001; \
             INSERT INTO pg_description VALUES (4000000002, 1, 0, 'x')",
        ] {
            Spi::run(change).unwrap();
            assert!(seen.insert(signature(table)), "{change}");
        }
        Spi::run("DELETE FROM pg_description WHERE objoid = 4000000002").unwrap();
        assert_eq!(signature(table), before);

        // A rolled-back subtransaction leaves nothing behind.
        Spi::run(
            "DO $$ BEGIN \
               INSERT INTO pg_description VALUES (4000000003, 1, 0, 'x'); RAISE EXCEPTION 'undo'; \
             EXCEPTION WHEN raise_exception THEN NULL; END $$",
        )
        .unwrap();
        assert_eq!(signature(table), before);
    }

    /// The scan is skipped while nothing changed, and only then.
    #[pg_test]
    fn signature_is_reused_under_an_unchanged_view() {
        let rel = pg_sys::Oid::from(2609); // pg_description
        let user = unsafe { pg_sys::GetUserId() };
        let real = hash_rows_once_per_view(rel, 0, user);
        HASHED.with_borrow_mut(|hashed| {
            let (_, hashes) = hashed.as_mut().unwrap();
            hashes.insert((rel, 0), 42);
        });
        assert_eq!(hash_rows_once_per_view(rel, 0, user), 42);
        assert_eq!(hash_rows_once_per_view(rel, 1, user), real, "other storage");
        let other = pg_sys::Oid::from(user.to_u32() + 1);
        assert_eq!(hash_rows_once_per_view(rel, 0, other), real, "other user");
    }
}
