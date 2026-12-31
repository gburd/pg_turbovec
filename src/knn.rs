//! Phase 2 — function-driven ANN search backed by `turbovec::IdMapIndex`.
//!
//! v0.2.0 ships ANN as a SQL-callable function rather than a Postgres
//! index access method. The IndexAM path is staged for a later release
//! (see `docs/ARCHITECTURE.md` §6); the difference is purely
//! ergonomic — the underlying `turbovec` calls and the storage
//! semantics are identical, so promoting to an AM is mostly a
//! matter of wrapping the same code in `IndexAmRoutine` callbacks.
//!
//! Public surface:
//!
//! ```sql
//! turbovec.knn(
//!     rel       regclass,
//!     id_col    text,            -- bigint primary key column
//!     vec_col   text,            -- vector column
//!     query     vector,
//!     k         integer,
//!     bit_width integer DEFAULT 4
//! ) RETURNS TABLE(id bigint, score double precision)
//! ```
//!
//! The function is `STABLE PARALLEL SAFE`: results are deterministic
//! within a snapshot (modulo TurboQuant's internal `OnceLock`
//! initialisation, which is itself deterministic).
//!
//! The first call builds the `IdMapIndex` from the table and keeps it in
//! the backend-local cache; later calls reuse it for as long as the
//! caller sees the same rows (see `relation::row_signature`).

use pgrx::prelude::*;
use turbovec::IdMapIndex;

use crate::cache::{self, CacheKey};
use crate::guc;
use crate::relation::{Row, attnum_for, qualified_name, row_signature, select_each};
use crate::vec::Vector;

/// `turbovec.knn(rel, id_col, vec_col, query, k, bit_width, allowed)`
/// — see module documentation. The optional `allowed` parameter
/// restricts results to the given `bigint[]` of ids; passing NULL
/// (or omitting the argument) does an unfiltered search.
#[pg_extern(stable, parallel_safe)]
fn knn(
    rel: pg_sys::Oid,
    id_col: &str,
    vec_col: &str,
    query: Vector,
    k: i32,
    bit_width: default!(i32, 4),
    allowed: default!(Option<Vec<i64>>, "NULL"),
) -> TableIterator<'static, (name!(id, i64), name!(score, f64))> {
    if k <= 0 {
        error!("turbovec.knn: k must be positive (got {})", k);
    }
    if !(2..=4).contains(&bit_width) {
        error!(
            "turbovec.knn: bit_width must be 2, 3, or 4 (got {})",
            bit_width
        );
    }
    if query.dim() % 8 != 0 {
        error!(
            "turbovec.knn: query dim must be a multiple of 8 (turbovec constraint), got {}",
            query.dim()
        );
    }

    let normalise = guc::NORMALIZE_ON_INSERT.get();

    // The cache key has no room for the id column, the normalise setting, or
    // the rows the caller may see, so the signature stands for all three.
    let key = CacheKey {
        rel_oid: rel,
        attnum: attnum_for(rel, vec_col),
        bit_width: bit_width as u8,
        dim: query.dim() as u32,
    };
    let relfile = cache::current_relfilenode(rel);
    let signature = row_signature(rel, attnum_for(rel, id_col), normalise);

    let q_buf: Vec<f32> = if normalise {
        let mut out = vec![0.0_f32; query.dim()];
        crate::kernels::normalise_into(&mut out, query.as_slice());
        out
    } else {
        query.as_slice().to_vec()
    };

    if let Some(idx_arc) = signature.and_then(|s| cache::lookup(key, relfile, s)) {
        let n_live = idx_arc.read().len();
        // Over-fetch ANN candidates so the exact rerank has the true
        // nearest in hand even when the lossy quantized ranking places
        // it just outside k. This is what makes the top-k stable across
        // turbovec's layout-dependent scoring kernels (vector-major
        // permute-dot vs the classic LUT differ enough at low
        // dim / 4-bit to flip a near-tie -- see rerank_take).
        let take = rerank_take(k as usize).min(n_live);
        if take == 0 {
            return TableIterator::new(Vec::<(i64, f64)>::new());
        }
        let cand = run_search(&idx_arc.read(), &q_buf, take, allowed.as_deref());
        let result = exact_rerank(
            rel,
            id_col,
            vec_col,
            query.as_slice(),
            normalise,
            cand,
            k as usize,
        );
        return TableIterator::new(result);
    }

    // Cache miss: walk the heap via SPI, build the IdMapIndex, cache it.
    let rows = collect_via_spi(rel, id_col, vec_col, query.dim());
    if rows.is_empty() {
        return TableIterator::new(Vec::<(i64, f64)>::new());
    }

    let mut idx = IdMapIndex::new(query.dim(), bit_width as usize)
        .expect("turbovec_knn: invalid (dim, bit_width) for IdMapIndex::new");
    let mut flat: Vec<f32> = Vec::with_capacity(rows.len() * query.dim());
    let mut ids: Vec<u64> = Vec::with_capacity(rows.len());
    for (id, vector) in &rows {
        if normalise {
            push_normalised(&mut flat, vector);
        } else {
            flat.extend_from_slice(vector);
        }
        ids.push(*id as u64);
    }
    idx.add_with_ids(&flat, &ids)
        .unwrap_or_else(|e| error!("turbovec.knn: add_with_ids failed: {:?}", e));

    let take = rerank_take(k as usize).min(rows.len());
    let cand = run_search(&idx, &q_buf, take, allowed.as_deref());
    if let Some(signature) = signature {
        // Approximate bytes: packed_codes (dim*bit_width/8 per vector)
        // plus 4-byte scale, plus a 64-byte id-map overhead heuristic.
        let bytes_per_vec = (query.dim() * bit_width as usize) / 8 + 4 + 64;
        cache::insert(key, idx, bytes_per_vec * rows.len(), relfile, signature);
    }
    // Miss path already holds the raw f32 rows -- rerank from them
    // without a second SPI fetch.
    let result = exact_rerank_from_rows(&rows, query.as_slice(), normalise, cand, k as usize);

    TableIterator::new(result)
}

/// Dispatch on whether the caller supplied an allowlist. Translates
/// the bigint[] to the u64 buffer the kernel expects, dropping NULL
/// entries.
fn run_search(
    idx: &IdMapIndex,
    query: &[f32],
    k: usize,
    allowed: Option<&[i64]>,
) -> Vec<(i64, f64)> {
    if k == 0 || idx.is_empty() {
        return Vec::new();
    }
    match allowed {
        None => {
            let (scores, hit_ids) = crate::cache::bounded(|| idx.search(query, k));
            hit_ids
                .iter()
                .zip(scores.iter())
                .map(|(id, s)| (*id as i64, f64::from(*s)))
                .collect()
        }
        Some(allow) => {
            let mut buf: Vec<u64> = allow.iter().map(|v| *v as u64).collect();
            buf.sort_unstable();
            buf.dedup();
            if buf.is_empty() {
                return Vec::new();
            }
            let take = k.min(buf.len());
            // wire v8 / turbovec 1.0.0: search_with_allowlist now returns
            // Result (AllowlistEmpty / UnknownId). buf is non-empty
            // (guarded above) and its ids come from the caller's allow
            // set; an unknown id is a caller error, surfaced clearly.
            // The error!() stays on the backend thread, outside the pool.
            let (scores, hit_ids) =
                crate::cache::bounded(|| idx.search_with_allowlist(query, take, Some(&buf)))
                    .unwrap_or_else(|e| error!("turbovec.knn: allowlist search failed: {:?}", e));
            hit_ids
                .iter()
                .zip(scores.iter())
                .map(|(id, s)| (*id as i64, f64::from(*s)))
                .collect()
        }
    }
}

/// Candidate over-fetch floor for the exact rerank. turbovec's
/// quantized ANN score is layout-dependent (the vector-major
/// permute-dot kernel and the classic LUT kernel are selected by CPU
/// feature — avx512vnni/vbmi — and differ enough at low dim / 4-bit to
/// place the true nearest just outside a small `k`, or to flip a
/// near-tie: e.g. for query [1,0,..] the exact match and a [0.9,0.1,..]
/// row land ~0.006 apart in true cosine, within the classic kernel's
/// 4-bit error). Fetching a wider candidate set and reranking the
/// survivors by EXACT cosine makes the returned top-k identical on
/// every host regardless of which kernel scored the codes. 64 is ample
/// for the toy corpora these knn() correctness tests use and negligible
/// at scale (the exact rerank is O(cand * dim)); an explicit larger `k`
/// always wins.
const RERANK_CANDIDATE_FLOOR: usize = 64;

/// The number of ANN candidates to pull before the exact rerank: at
/// least `k`, at least the floor.
fn rerank_take(k: usize) -> usize {
    k.max(RERANK_CANDIDATE_FLOOR)
}

/// Exact cosine (higher = nearer, matching turbovec's score
/// convention and `ORDER BY score DESC`). When `normalise` is set the
/// stored vectors were unit-normalised at insert, so normalise `v` the
/// same way; the query is normalised by the caller. Accumulate in f64
/// for a stable, platform-independent ordering. A zero-norm vector
/// scores 0 (degenerate but finite).
fn exact_cosine(query: &[f32], v: &[f32], normalise: bool) -> f64 {
    if v.len() != query.len() {
        return f64::NEG_INFINITY;
    }
    let mut dot = 0.0_f64;
    let mut vn = 0.0_f64;
    for (q, x) in query.iter().zip(v.iter()) {
        let xf = f64::from(*x);
        dot += f64::from(*q) * xf;
        vn += xf * xf;
    }
    if normalise {
        if vn == 0.0 {
            return 0.0;
        }
        dot / vn.sqrt()
    } else {
        dot
    }
}

/// Re-rank ANN `candidates` by exact cosine against `query`, fetching
/// each candidate's true vector via SPI, and return the top-`k`
/// `(id, exact_score)` in descending score order. Used on the
/// cache-hit path, where the raw vectors are not already in hand.
///
/// The exact score REPLACES the quantized score in the result, so
/// `ORDER BY score DESC` downstream sees the true ranking. Ties break
/// by ascending id for determinism.
fn exact_rerank(
    rel: pg_sys::Oid,
    id_col: &str,
    vec_col: &str,
    query_raw: &[f32],
    normalise: bool,
    candidates: Vec<(i64, f64)>,
    k: usize,
) -> Vec<(i64, f64)> {
    if candidates.is_empty() || k == 0 {
        return Vec::new();
    }
    // Normalise the query the same way the corpus was, so the exact
    // cosine is comparable to the stored unit vectors.
    let q_norm: Vec<f32> = if normalise {
        let mut out = vec![0.0_f32; query_raw.len()];
        crate::kernels::normalise_into(&mut out, query_raw);
        out
    } else {
        query_raw.to_vec()
    };

    let ids: Vec<i64> = candidates.iter().map(|(id, _)| *id).collect();
    let vecs = fetch_vectors_by_id(rel, id_col, vec_col, &ids, query_raw.len());

    let mut scored: Vec<(i64, f64)> = candidates
        .into_iter()
        .filter_map(|(id, _quant)| {
            vecs.get(&id)
                .map(|v| (id, exact_cosine(&q_norm, v, normalise)))
        })
        .collect();
    scored.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.0.cmp(&b.0))
    });
    scored.truncate(k);
    scored
}

/// Cache-miss variant of [`exact_rerank`]: the raw `(id, vector)` rows
/// are already collected, so rerank from them directly without a
/// second SPI round-trip.
fn exact_rerank_from_rows(
    rows: &[(i64, Vec<f32>)],
    query_raw: &[f32],
    normalise: bool,
    candidates: Vec<(i64, f64)>,
    k: usize,
) -> Vec<(i64, f64)> {
    if candidates.is_empty() || k == 0 {
        return Vec::new();
    }
    let q_norm: Vec<f32> = if normalise {
        let mut out = vec![0.0_f32; query_raw.len()];
        crate::kernels::normalise_into(&mut out, query_raw);
        out
    } else {
        query_raw.to_vec()
    };
    let by_id: std::collections::HashMap<i64, &[f32]> =
        rows.iter().map(|(id, v)| (*id, v.as_slice())).collect();

    let mut scored: Vec<(i64, f64)> = candidates
        .into_iter()
        .filter_map(|(id, _quant)| {
            by_id
                .get(&id)
                .map(|v| (id, exact_cosine(&q_norm, v, normalise)))
        })
        .collect();
    scored.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.0.cmp(&b.0))
    });
    scored.truncate(k);
    scored
}

/// Fetch the true `real[]` vectors for a set of ids in one SPI query,
/// keyed by id. Rows whose dim mismatches or are non-finite are
/// skipped (the caller then drops that candidate from the rerank).
fn fetch_vectors_by_id(
    rel: pg_sys::Oid,
    id_col: &str,
    vec_col: &str,
    ids: &[i64],
    expected_dim: usize,
) -> std::collections::HashMap<i64, Vec<f32>> {
    let mut out: std::collections::HashMap<i64, Vec<f32>> = std::collections::HashMap::new();
    if ids.is_empty() {
        return out;
    }
    let qualified = qualified_name(rel);
    let id_q = pgrx::spi::quote_identifier(id_col);
    let vec_q = pgrx::spi::quote_identifier(vec_col);
    // Pass the candidate ids as a bigint[] and filter with = ANY.
    let sql = format!(
        "SELECT ({id_q})::bigint, \
                ({vec_q})::turbovec.vector::real[] \
         FROM   {qualified} \
         WHERE  ({id_q}) OPERATOR(pg_catalog.=) ANY($1) AND ({vec_q}) IS NOT NULL"
    );
    select_each(&sql, &[ids.to_vec().into()], |row| {
        if let Some((id, values)) = id_and_vector(row, expected_dim) {
            out.insert(id, values);
        }
    });
    out
}

/// Decode a `(bigint, real[])` row, or `None` if a column is NULL or the
/// vector is not `expected_dim` finite values.
fn id_and_vector(row: &Row, expected_dim: usize) -> Option<(i64, Vec<f32>)> {
    let (id, arr) = unsafe { (row.get::<i64>(1)?, row.get::<Vec<Option<f32>>>(2)?) };
    if arr.len() != expected_dim {
        return None;
    }
    let values: Vec<f32> = arr.into_iter().map(|v| v.unwrap_or(f32::NAN)).collect();
    values.iter().all(|v| v.is_finite()).then_some((id, values))
}

/// Append a unit-normalised copy of `src` to `dst`. If `src` is the
/// zero vector it is appended unchanged (the kernel will produce a
/// sensible-but-degenerate result; we avoid emitting NaNs).
fn push_normalised(dst: &mut Vec<f32>, src: &[f32]) {
    let mut acc: f64 = 0.0;
    for x in src {
        acc += f64::from(*x) * f64::from(*x);
    }
    if acc == 0.0 {
        dst.extend_from_slice(src);
        return;
    }
    let inv = (1.0_f64 / acc.sqrt()) as f32;
    for x in src {
        dst.push(*x * inv);
    }
}

/// Pull `(id, vector)` rows out of the relation via SPI. Skips rows
/// with NULL id, NULL vector, or vectors whose dim does not match
/// `expected_dim`.
fn collect_via_spi(
    rel: pg_sys::Oid,
    id_col: &str,
    vec_col: &str,
    expected_dim: usize,
) -> Vec<(i64, Vec<f32>)> {
    let qualified = qualified_name(rel);

    // Quote the user-supplied column identifiers defensively.
    let id_q = pgrx::spi::quote_identifier(id_col);
    let vec_q = pgrx::spi::quote_identifier(vec_col);

    let sql = format!(
        "SELECT ({id_q})::bigint, \
                ({vec_q})::turbovec.vector::real[] \
         FROM   {qualified} \
         WHERE  ({id_q}) IS NOT NULL AND ({vec_q}) IS NOT NULL"
    );

    let mut out: Vec<(i64, Vec<f32>)> = Vec::new();
    select_each(&sql, &[], |row| {
        out.extend(id_and_vector(row, expected_dim));
    });
    out
}

#[cfg(any(test, feature = "pg_test"))]
#[pgrx::pg_schema]
mod tests {
    #[allow(unused_imports)]
    use super::*;

    /// The ids `turbovec.knn()` returns for `[1,0,0,0,0,0,0,0]`, best first.
    fn knn_ids(rel: &str, id_col: &str, k: i32) -> Vec<i64> {
        Spi::connect(|client| {
            client
                .select(
                    &format!(
                        "SELECT id FROM turbovec.knn('{rel}'::regclass, '{id_col}', 'emb', \
                         '[1,0,0,0,0,0,0,0]', {k}) ORDER BY score DESC, id"
                    ),
                    None,
                    &[],
                )
                .unwrap()
                .map(|row| row.get::<i64>(1).unwrap().unwrap())
                .collect()
        })
    }

    /// Three rows at increasing angles from the query of [`knn_ids`].
    fn three_rows(table: &str) {
        Spi::run(&format!(
            "CREATE TABLE {table} (id bigint, legacy_id bigint, tenant int, emb turbovec.vector); \
             INSERT INTO {table} VALUES \
               (1, 101, 1, '[1,0,0,0,0,0,0,0]'), \
               (2, 102, 2, '[1,1,0,0,0,0,0,0]'), \
               (3, 103, 2, '[0,1,0,0,0,0,0,0]')"
        ))
        .unwrap();
    }

    /// A cached index holds the ids of ONE id column.
    #[pg_test]
    fn knn_cache_is_per_id_column() {
        three_rows("kc_id");
        assert_eq!(knn_ids("kc_id", "id", 3), [1, 2, 3]);
        assert_eq!(knn_ids("kc_id", "legacy_id", 3), [101, 102, 103]);
        assert_eq!(knn_ids("kc_id", "id", 3), [1, 2, 3]);
    }

    /// An index built from normalised vectors must not answer for
    /// un-normalised ones.  Row 1000 has the largest inner product but the
    /// worst angle, so it is outside the candidates of a cosine ranking.
    #[pg_test]
    fn knn_cache_is_per_normalize_setting() {
        many_rows("kc_norm");
        Spi::run("INSERT INTO kc_norm VALUES (1000, '[100,900,0,0,0,0,0,0]')").unwrap();
        assert_eq!(knn_ids("kc_norm", "id", 1), [1]);
        Spi::run("SET turbovec.normalize_on_insert = off").unwrap();
        assert_eq!(knn_ids("kc_norm", "id", 1), [1000]);
    }

    /// Rows with the same count but other visibility: each tenant gets its
    /// own rows, whether the policy depends on a setting or on the role.
    #[pg_test]
    fn knn_cache_follows_row_security() {
        three_rows("kc_rls");
        Spi::run(
            "INSERT INTO kc_rls VALUES (4, 104, 1, '[1,2,0,0,0,0,0,0]'); \
             CREATE ROLE kc_a; CREATE ROLE kc_b; \
             GRANT USAGE ON SCHEMA turbovec TO kc_a, kc_b; \
             GRANT SELECT ON kc_rls TO kc_a, kc_b; \
             ALTER TABLE kc_rls ENABLE ROW LEVEL SECURITY; \
             CREATE POLICY by_setting ON kc_rls TO kc_a \
               USING (tenant = current_setting('kc.tenant')::int); \
             CREATE POLICY by_role ON kc_rls TO kc_b USING (tenant = 2)",
        )
        .unwrap();
        Spi::run("SET kc.tenant = 1; SET ROLE kc_a").unwrap();
        assert_eq!(knn_ids("kc_rls", "id", 3), [1, 4]);
        Spi::run("SET kc.tenant = 2").unwrap();
        assert_eq!(knn_ids("kc_rls", "id", 3), [2, 3]);
        Spi::run("SET kc.tenant = 1").unwrap();
        assert_eq!(knn_ids("kc_rls", "id", 3), [1, 4]);
        Spi::run("SET ROLE kc_b").unwrap();
        assert_eq!(knn_ids("kc_rls", "id", 3), [2, 3]);
        Spi::run("RESET ROLE").unwrap();
    }

    /// A role with SELECT on the two columns only can search.
    #[pg_test]
    fn knn_works_with_column_privileges() {
        three_rows("kc_col");
        Spi::run(
            "CREATE ROLE kc_c; GRANT USAGE ON SCHEMA turbovec TO kc_c; \
             GRANT SELECT (id, emb) ON kc_col TO kc_c; SET ROLE kc_c",
        )
        .unwrap();
        assert_eq!(knn_ids("kc_col", "id", 3), [1, 2, 3]);
        assert_eq!(knn_ids("kc_col", "id", 3), [1, 2, 3]);
        Spi::run("RESET ROLE").unwrap();
    }

    /// 200 rows, more than the exact rerank looks at, whose angle from the
    /// query of [`knn_ids`] grows with the id.
    fn many_rows(table: &str) {
        Spi::run(&format!(
            "CREATE TABLE {table} (id bigint, emb turbovec.vector); \
             INSERT INTO {table} SELECT g, ('[1,' || g / 50.0 || ',0,0,0,0,0,0]')::turbovec.vector \
               FROM generate_series(1, 200) g"
        ))
        .unwrap();
    }

    /// An UPDATE, or a DELETE and an INSERT, leaves the row count alone.
    #[pg_test]
    fn knn_sees_changes_that_keep_the_row_count() {
        many_rows("kc_upd");
        assert_eq!(knn_ids("kc_upd", "id", 1), [1]);
        Spi::run("UPDATE kc_upd SET emb = '[1,0,0,0,0,0,0,0]' WHERE id = 150").unwrap();
        assert_eq!(knn_ids("kc_upd", "id", 2), [150, 1]);
        Spi::run("DELETE FROM kc_upd WHERE id = 150").unwrap();
        Spi::run("INSERT INTO kc_upd VALUES (500, '[1,0.001,0,0,0,0,0,0]')").unwrap();
        assert_eq!(knn_ids("kc_upd", "id", 2), [500, 1]);
    }

    /// Rows replaced after an in-place TRUNCATE can take the very same ctid
    /// and xmin when the transaction also created the table.
    #[pg_test]
    fn knn_sees_rows_replaced_in_the_creating_transaction() {
        many_rows("kc_trunc");
        assert_eq!(knn_ids("kc_trunc", "id", 1), [1]);
        Spi::run(
            "TRUNCATE kc_trunc; INSERT INTO kc_trunc \
             SELECT g, ('[1,' || (201 - g) / 50.0 || ',0,0,0,0,0,0]')::turbovec.vector \
               FROM generate_series(1, 200) g",
        )
        .unwrap();
        assert_eq!(knn_ids("kc_trunc", "id", 1), [200]);
    }

    /// A view has no row versions to watch, so its index is never reused.
    #[pg_test]
    fn knn_on_a_view_sees_updates() {
        many_rows("kc_base");
        Spi::run("CREATE VIEW kc_view AS SELECT * FROM kc_base").unwrap();
        assert_eq!(knn_ids("kc_view", "id", 1), [1]);
        Spi::run("UPDATE kc_base SET emb = '[1,0,0,0,0,0,0,0]' WHERE id = 150").unwrap();
        assert_eq!(knn_ids("kc_view", "id", 1), [150]);
    }

    /// The rows of a partitioned table live in its partitions.
    #[pg_test]
    fn knn_on_a_partitioned_table_sees_updates() {
        many_rows("kc_part_1");
        Spi::run(
            "CREATE TABLE kc_part (id bigint, emb turbovec.vector) PARTITION BY RANGE (id); \
             ALTER TABLE kc_part ATTACH PARTITION kc_part_1 FOR VALUES FROM (0) TO (1000)",
        )
        .unwrap();
        assert_eq!(knn_ids("kc_part", "id", 1), [1]);
        Spi::run("UPDATE kc_part SET emb = '[1,0,0,0,0,0,0,0]' WHERE id = 150").unwrap();
        assert_eq!(knn_ids("kc_part", "id", 1), [150]);
    }

    /// Nothing `knn()` runs may resolve through the caller's search_path.
    #[pg_test]
    fn knn_ignores_shadowing_objects() {
        three_rows("kc_evil");
        crate::relation::shadow_everything();
        assert_eq!(knn_ids("public.kc_evil", "id", 3), [1, 2, 3]);
        assert_eq!(knn_ids("public.kc_evil", "id", 3), [1, 2, 3]);
        Spi::run("CREATE VIEW public.kc_evil_view AS SELECT * FROM public.kc_evil").unwrap();
        assert_eq!(knn_ids("public.kc_evil_view", "id", 3), [1, 2, 3]);
    }
}
