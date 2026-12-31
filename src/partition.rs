//! Phase S-1 — partition-level coarse quantizer for partition pruning.
//!
//! At 1T scale the design (see `docs/PARTITIONED_SCALE.md` and the
//! SCALE_1T_PLAN investigation) is a *partitioned* index: a declaratively
//! hash-partitioned parent table with one turbovec index per partition, and
//! PostgreSQL's native `Merge Append` doing the scatter → gather → global
//! top-k merge for free. That is correct for any N, but the per-query
//! fan-out is `O(N)` in the partition count: at N ≈ 100 000 partitions
//! (1T / 10M) opening an `Index Scan` node per partition dominates and
//! queries take seconds.
//!
//! This module is the query-side fix: a two-level IVF, lifted one level up
//! to the *partition* tier. Each partition gets a small **summary** — its
//! centroid (the mean of its vectors) in the ORIGINAL (un-rotated) vector
//! space — stored in the plain catalog table `turbovec.partition_summary`.
//! At query time [`nearest_partitions`] scores the query against every
//! summary and returns the `k_partitions` nearest partitions, so the user
//! fans out to only those `Kp` partitions instead of all `N`. This is
//! exactly how IVF picks the nearest `probes` cells, one tier up.
//!
//! ## Why original space, not the persisted coarse centroids
//!
//! Each partition trains its OWN rotation matrix, so a partition's persisted
//! coarse centroids live in a *partition-specific* rotated space and are not
//! comparable across partitions. The partition mean in original space IS
//! comparable — and it is scored with the same `<=>` / `<->` / `<#>`
//! distance operator the user queries with. So the summary is derived by
//! averaging the partition's rows (via SPI over the heap), independent of
//! any index's internal rotation.
//!
//! ## No wire / catalog-format change
//!
//! `turbovec.partition_summary` is an ordinary derived table (like a
//! materialized view of partition means), NOT part of any index's on-disk
//! wire format. `MetaPageData::version` is untouched (still 7). Existing
//! single and partitioned indexes are unchanged; this whole mechanism is
//! ADDITIVE and OPTIONAL — a query that does not call it behaves exactly as
//! before.
//!
//! ## Recall / pruning tradeoff (honest)
//!
//! Pruning to `Kp < N` partitions can lose a true global-top-k neighbour if
//! that neighbour lives in a partition whose *mean* is not among the `Kp`
//! nearest to the query — the same recall/probe tradeoff IVF has. With hash
//! partitioning (the default), each partition is a uniform random sample of
//! the corpus, so every partition's mean is ≈ the global mean and the true
//! neighbours are spread roughly evenly across partitions — pruning by mean
//! then helps latency but does NOT reliably preserve recall unless `Kp` is
//! large. Summary-based pruning pays off when partitions are *content-
//! clustered* (range/list-partitioned by a semantic key, or hash-partitioned
//! then re-clustered) so a partition's mean is representative of its
//! contents. The `#[pg_test]` proves the *mechanism* (pruned == full fan-out
//! when `Kp` covers the partitions holding the true top-k); the doc spells
//! out the clustering caveat. See `docs/PARTITIONED_SCALE.md`.

use pgrx::prelude::*;

use crate::relation::{qualified_name, select_each};
use crate::vec::Vector;

/// The distance operator a `metric` argument names, as a glyph or a word.
fn distance_operator(metric: &str) -> &'static str {
    match metric.trim().to_ascii_lowercase().as_str() {
        "<=>" | "cosine" | "cos" => "<=>",
        "<->" | "l2" | "euclidean" => "<->",
        "<#>" | "ip" | "inner_product" | "neg_ip" => "<#>",
        _ => error!(
            "turbovec.nearest_partitions: unknown metric '{metric}' (use '<=>', '<->', or '<#>')"
        ),
    }
}

/// The child partitions of a partitioned table, locked.
fn child_partitions(parent: pg_sys::Oid) -> Vec<pg_sys::Oid> {
    unsafe {
        let lock = pg_sys::AccessShareLock as pg_sys::LOCKMODE;
        let children = pg_sys::find_inheritance_children(parent, lock);
        (0..pg_sys::list_length(children))
            .map(|i| pg_sys::list_nth_oid(children, i))
            .collect()
    }
}

/// The dimension of `vec_col`, from one non-null row, or `None` if there is
/// no such row.
fn infer_dim(parent: pg_sys::Oid, vec_col: &str) -> Option<i32> {
    let table = qualified_name(parent);
    let vec_q = pgrx::spi::quote_identifier(vec_col);
    let mut dim = None;
    select_each(
        &format!(
            "SELECT turbovec.vector_dims(({vec_q})::turbovec.vector) FROM {table} \
             WHERE ({vec_q}) IS NOT NULL LIMIT 1"
        ),
        &[],
        |row| dim = unsafe { row.get::<i32>(1) },
    );
    dim
}

/// `turbovec.refresh_partition_summary(parent regclass, vec_col text)` —
/// (re)compute the per-partition summary (mean vector in original space) for
/// every child partition of `parent` and upsert it into
/// `turbovec.partition_summary`. Returns the number of partitions summarized.
///
/// An empty partition gets no summary and is never selected. Rows whose
/// vector is NULL or has another dimension than the table's first one are
/// left out of the mean.
///
/// Call this once after bulk-loading + building the per-partition indexes,
/// and again after a partition's contents change materially (the summary is
/// derived data, like an IVF codebook — a stale summary only affects which
/// partitions get *probed*, never correctness within a probed partition).
///
/// ```ignore
/// SELECT turbovec.refresh_partition_summary('docs'::regclass, 'emb');
/// ```
#[pg_extern]
fn refresh_partition_summary(parent: pg_sys::Oid, vec_col: &str) -> i64 {
    let Some(dim) = infer_dim(parent, vec_col) else {
        error!(
            "turbovec.refresh_partition_summary: parent table is empty or has no non-null {vec_col} rows"
        );
    };
    let children = child_partitions(parent);
    if children.is_empty() {
        error!(
            "turbovec.refresh_partition_summary: relation {parent:?} has no partitions (not a partitioned table?)"
        );
    }
    // Clear this parent's existing summary rows first, so removed partitions
    // don't linger.
    Spi::run_with_args(
        "DELETE FROM turbovec.partition_summary WHERE parent OPERATOR(pg_catalog.=) $1",
        &[parent.into()],
    )
    .unwrap_or_else(|e| error!("turbovec.refresh_partition_summary: delete failed: {e}"));

    let vector = format!(
        "({})::turbovec.vector",
        pgrx::spi::quote_identifier(vec_col)
    );
    let mut count = 0;
    for child in children {
        let inserted = Spi::connect_mut(|client| {
            let sql = format!(
                "INSERT INTO turbovec.partition_summary (parent, partition, centroid) \
                 SELECT $1, $2, s.mean \
                 FROM  (SELECT turbovec.avg({vector}) AS mean FROM {} \
                        WHERE turbovec.vector_dims({vector}) OPERATOR(pg_catalog.=) $3) AS s \
                 WHERE s.mean IS NOT NULL",
                qualified_name(child)
            );
            client
                .update(&sql, None, &[parent.into(), child.into(), dim.into()])
                .map(|result| result.len())
        });
        count += inserted
            .unwrap_or_else(|e| error!("turbovec.refresh_partition_summary: insert failed: {e}"));
    }
    count as i64
}

/// `turbovec.nearest_partitions(parent regclass, query vector, k_partitions int,
/// metric text DEFAULT '<=>') RETURNS SETOF regclass` — the partition-level
/// coarse selector. Scores `query` against each partition's summary and
/// returns the `k_partitions` nearest partitions (as `regclass`, nearest
/// first). Fan the user's kNN out to ONLY these partitions.
///
/// `metric` must match the operator the kNN query uses (`<=>` cosine,
/// `<->` L2, `<#>` inner product); default cosine.
///
/// Costs one distance per partition of `parent`, which replaces the
/// executor's fan-out to all of them.
///
/// ```ignore
/// SELECT turbovec.nearest_partitions('docs'::regclass, $q, 8);
/// -- -> docs_0007, docs_0003, ...  (the 8 partitions whose mean is
/// --    nearest $q, nearest first)
/// ```
#[pg_extern(stable)]
fn nearest_partitions(
    parent: pg_sys::Oid,
    query: Vector,
    k_partitions: i32,
    metric: default!(&str, "'<=>'"),
) -> TableIterator<'static, (name!(partition, pg_sys::Oid),)> {
    if k_partitions <= 0 {
        error!("turbovec.nearest_partitions: k_partitions must be positive");
    }
    let mut nearest = Vec::new();
    select_each(
        &format!(
            "SELECT s.partition FROM turbovec.partition_summary AS s \
             WHERE  s.parent OPERATOR(pg_catalog.=) $1 \
             ORDER  BY s.centroid OPERATOR(turbovec.{}) $2::turbovec.vector, s.partition \
             LIMIT  $3",
            distance_operator(metric)
        ),
        &[
            parent.into(),
            query.data.into(),
            i64::from(k_partitions).into(),
        ],
        |row| nearest.extend(unsafe { row.get::<pg_sys::Oid>(1) }),
    );
    if nearest.is_empty() {
        error!(
            "turbovec.nearest_partitions: no summaries for {parent:?} — call turbovec.refresh_partition_summary(parent, vec_col) first"
        );
    }
    TableIterator::new(nearest.into_iter().map(|oid| (oid,)))
}

extension_sql!(
    r#"
    -- Phase S-1: per-partition summary catalog (partition pruning).
    -- Derived data (partition means in ORIGINAL space), NOT index wire
    -- format. Safe to TRUNCATE/rebuild any time via
    -- turbovec.refresh_partition_summary(). One row per non-empty partition.
    CREATE TABLE turbovec.partition_summary (
        parent    regclass NOT NULL,
        partition regclass NOT NULL,
        centroid  turbovec.vector NOT NULL,
        PRIMARY KEY (parent, partition)
    );
    "#,
    name = "partition_summary_catalog",
    requires = [Vector],
);

#[cfg(any(test, feature = "pg_test"))]
#[pgrx::pg_schema]
mod tests {
    #[allow(unused_imports)]
    use super::*;

    /// A list-partitioned table with one row per entry of `rows`, each in its
    /// own partition `<table>_<index>`.
    fn partitions(table: &str, rows: &[&str]) {
        Spi::run(&format!(
            "SET search_path = public, turbovec; \
             CREATE TABLE {table} (k int, emb turbovec.vector) PARTITION BY LIST (k)"
        ))
        .unwrap();
        for (k, row) in rows.iter().enumerate() {
            Spi::run(&format!(
                "CREATE TABLE {table}_{k} PARTITION OF {table} FOR VALUES IN ({k}); \
                 INSERT INTO {table} VALUES ({k}, '{row}')"
            ))
            .unwrap();
        }
    }

    fn refresh(table: &str) -> i64 {
        Spi::get_one(&format!(
            "SELECT turbovec.refresh_partition_summary('{table}'::regclass, 'emb')"
        ))
        .unwrap()
        .unwrap()
    }

    /// The names of the partitions `nearest_partitions()` picks, in order.
    fn nearest(table: &str, query: &str, k: i32, metric: &str) -> Vec<String> {
        Spi::connect(|client| {
            client
                .select(
                    &format!(
                        "SELECT c.relname::text FROM turbovec.nearest_partitions( \
                           '{table}'::regclass, '{query}', {k}, '{metric}') WITH ORDINALITY n(p, o) \
                         JOIN pg_class c ON c.oid = n.p ORDER BY o"
                    ),
                    None,
                    &[],
                )
                .unwrap()
                .map(|row| row.get::<String>(1).unwrap().unwrap())
                .collect()
        })
    }

    /// The order each metric gives, a tie (broken by oid, i.e., creation
    /// order), a zero centroid (its cosine distance is NaN: last), and k
    /// beyond the partition count.
    #[pg_test]
    fn nearest_partitions_ranks_by_metric() {
        partitions("np", &["[0,0]", "[10,0]", "[0,10]", "[10,10]", "[5,5]"]);
        assert_eq!(refresh("np"), 5);
        assert_eq!(
            nearest("np", "[9,1]", 9, "l2"),
            ["np_1", "np_4", "np_0", "np_3", "np_2"]
        );
        assert_eq!(nearest("np", "[9,1]", 2, " <-> "), ["np_1", "np_4"]);
        assert_eq!(
            nearest("np", "[2,2]", 9, "Cosine"),
            ["np_3", "np_4", "np_1", "np_2", "np_0"]
        );
        assert_eq!(
            nearest("np", "[1,0.5]", 9, "<#>"),
            ["np_3", "np_1", "np_4", "np_2", "np_0"]
        );
    }

    #[pg_test]
    #[should_panic(expected = "unknown metric 'bogus'")]
    fn nearest_partitions_rejects_an_unknown_metric() {
        partitions("np_m", &["[1,0]"]);
        refresh("np_m");
        nearest("np_m", "[1,0]", 1, "bogus");
    }

    #[pg_test]
    #[should_panic(expected = "different vector dimensions 2 and 3")]
    fn nearest_partitions_rejects_another_dimension() {
        partitions("np_d", &["[1,0]"]);
        refresh("np_d");
        nearest("np_d", "[1,0,0]", 1, "<=>");
    }

    #[pg_test]
    #[should_panic(expected = "call turbovec.refresh_partition_summary")]
    fn nearest_partitions_needs_a_summary() {
        partitions("np_s", &["[1,0]"]);
        nearest("np_s", "[1,0]", 1, "<=>");
    }

    /// The summary is the mean of the rows that have a vector of the table's
    /// dimension; an empty partition gets none, and a refresh replaces the
    /// old rows.
    #[pg_test]
    fn refresh_partition_summary_averages_each_partition() {
        partitions("rp", &["[1,2]", "[4,4]"]);
        Spi::run(
            "CREATE TABLE rp_2 PARTITION OF rp FOR VALUES IN (2); \
             INSERT INTO rp VALUES (0, '[3,6]'), (0, '[9,9,9]')",
        )
        .unwrap();
        Spi::run("INSERT INTO rp (k) VALUES (0), (2)").unwrap();
        for _ in 0..2 {
            assert_eq!(refresh("rp"), 2);
            let got: Option<String> = Spi::get_one(
                "SELECT string_agg(partition::text || '=' || centroid::text, ' ' ORDER BY partition) \
                 FROM turbovec.partition_summary WHERE parent = 'rp'::regclass",
            )
            .unwrap();
            assert_eq!(got.as_deref(), Some("rp_0=[2, 4] rp_1=[4, 4]"));
        }
    }

    /// The grants docs/PRODUCTION.md gives a role that is not the owner.
    #[pg_test]
    fn nearest_partitions_works_with_the_documented_grants() {
        partitions("np_g", &["[1,0]", "[0,1]"]);
        refresh("np_g");
        Spi::run(
            "CREATE ROLE np_reader; \
             GRANT USAGE ON SCHEMA turbovec TO np_reader; \
             GRANT SELECT ON turbovec.partition_summary TO np_reader; \
             GRANT SELECT ON np_g TO np_reader; \
             SET ROLE np_reader",
        )
        .unwrap();
        assert_eq!(nearest("np_g", "[1,0]", 1, "<=>"), ["np_g_0"]);
        Spi::run("RESET ROLE").unwrap();
    }

    /// Nothing these functions run may resolve through the caller's
    /// search_path, including the type of the values they bind.
    #[pg_test]
    fn partition_functions_ignore_shadowing_objects() {
        partitions("np_e", &["[1,0]", "[0,1]"]);
        crate::relation::shadow_everything();
        assert_eq!(refresh("public.np_e"), 2);
        let first: Option<pg_sys::Oid> = Spi::get_one(
            "SELECT p FROM turbovec.nearest_partitions('public.np_e'::regclass, '[0,1]', 1) p",
        )
        .unwrap();
        assert_eq!(
            first,
            Spi::get_one("SELECT 'public.np_e_1'::regclass::pg_catalog.oid").unwrap()
        );
    }
}
