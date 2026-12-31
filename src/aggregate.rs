//! Aggregates `avg(vector)` and `sum(vector)`.
//!
//! Internal state is a running element-wise sum stored as `f64[dim]`
//! plus a `count`. Using `f64` for the accumulator matters: 1 M `f32`
//! values can lose ~3 decimal digits of precision in a naive `f32`
//! sum, and pgvector exhibits the same drift. Final coercion back to
//! `vector` happens only in the `finalfn`.
//!
//! Both aggregates are parallel-safe: `combinefn` merges two partial
//! states. We declare them via `extension_sql!` so we have full
//! control over the C-side declaration (pgrx's `#[pg_aggregate]`
//! macro is awkward for stateful types whose dim is determined at
//! runtime).
//!
//! ```ignore
//! -- Element-wise mean over a corpus.
//! SELECT avg(emb) FROM docs;
//!
//! -- Element-wise sum (e.g. for centroid computation).
//! SELECT sum(emb) FROM docs;
//!
//! -- An empty input or all-NULL input returns NULL (SQL spec).
//! SELECT avg(emb) FROM docs WHERE FALSE;  -- NULL
//!
//! -- Mixed-dim rows raise ERROR mid-aggregate:
//! SELECT avg(v) FROM (VALUES
//!     ('[1,2,3]'::turbovec.vector),
//!     ('[1,2,3,4]'::turbovec.vector)
//! ) t(v);
//! -- ERROR: vec_accum: cannot accumulate vecs of different dimensions (3 vs 4)
//! ```

use pgrx::prelude::*;
use serde::{Deserialize, Serialize};

use crate::vec::{MAX_DIM, Vector};

/// Internal state for `avg(vector)` and `sum(vector)`.
///
/// Storage is a CBOR varlena (auto-derived). The first `transfn` call
/// initialises `sum` to a zero vector of the input's dimension; later
/// calls validate dim and accumulate.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PostgresType)]
pub struct VecAccum {
    /// Element-wise running sum, in `f64`.
    pub sum: Vec<f64>,
    /// Number of values accumulated.
    pub count: i64,
}

impl VecAccum {
    fn ensure_dim(&mut self, dim: usize, op: &str) {
        if self.sum.is_empty() {
            if dim == 0 || dim > MAX_DIM {
                error!(
                    "{}: invalid vector dimension {} (must be 1..={})",
                    op, dim, MAX_DIM
                );
            }
            self.sum = vec![0.0_f64; dim];
        } else if self.sum.len() != dim {
            error!(
                "{}: cannot accumulate vecs of different dimensions ({} vs {})",
                op,
                self.sum.len(),
                dim
            );
        }
    }
}

/// `state := vec_accum(state, value)`. Accepts `Option<VecAccum>`
/// so pgrx generates a non-strict SQL function that handles the
/// initial NULL state — otherwise CREATE AGGREGATE rejects the
/// definition with "must not omit initial value when transition
/// function is strict and transition type is not compatible with
/// input type". Being non-strict, it also gets the NULL rows, which it
/// skips.
#[pg_extern(immutable, parallel_safe)]
fn vec_accum(state: Option<VecAccum>, value: Option<Vector>) -> Option<VecAccum> {
    let Some(value) = value else {
        return state;
    };
    let mut state = state.unwrap_or_default();
    state.ensure_dim(value.dim(), "vec_accum");
    for (s, v) in state.sum.iter_mut().zip(value.as_slice().iter()) {
        *s += f64::from(*v);
    }
    state.count += 1;
    Some(state)
}

/// A partial aggregate state: an element-wise sum and the number of values in
/// it.
pub(crate) trait Accum {
    fn sum_and_count(&mut self) -> (&mut Vec<f64>, &mut i64);
}

impl Accum for VecAccum {
    fn sum_and_count(&mut self) -> (&mut Vec<f64>, &mut i64) {
        (&mut self.sum, &mut self.count)
    }
}

/// Merge two partial states, for the combine function named `op`.
pub(crate) fn combine<S: Accum>(op: &str, s1: Option<S>, s2: Option<S>) -> Option<S> {
    let (mut a, mut b) = match (s1, s2) {
        (Some(a), Some(b)) => (a, b),
        (a, b) => return a.or(b),
    };
    if *a.sum_and_count().1 == 0 {
        return Some(b);
    }
    let (b_sum, b_count) = b.sum_and_count();
    if *b_count == 0 {
        return Some(a);
    }
    let (a_sum, a_count) = a.sum_and_count();
    if a_sum.len() != b_sum.len() {
        error!(
            "{op}: cannot merge accumulators of different dimensions ({} vs {})",
            a_sum.len(),
            b_sum.len()
        );
    }
    for (x, y) in a_sum.iter_mut().zip(b_sum.iter()) {
        *x += *y;
    }
    *a_count += *b_count;
    Some(a)
}

/// `state := vec_combine(s1, s2)` for parallel aggregation.
/// Both operands are nullable for symmetry with the SQL machinery.
#[pg_extern(immutable, parallel_safe)]
fn vec_combine(s1: Option<VecAccum>, s2: Option<VecAccum>) -> Option<VecAccum> {
    combine("vec_combine", s1, s2)
}

/// Final function for `avg(vector)` — divides the running sum by
/// `count`, then narrows from `f64` back to `f32`.
#[pg_extern(immutable, parallel_safe)]
fn vec_avg_finalfn(state: VecAccum) -> Option<Vector> {
    if state.count == 0 {
        return None;
    }
    let count = state.count as f64;
    let data: Vec<f32> = state.sum.iter().map(|s| (*s / count) as f32).collect();
    Some(Vector::from_vec(data))
}

/// Final function for `sum(vector)` — narrows the running `f64` sum
/// back to `f32`.
#[pg_extern(immutable, parallel_safe)]
fn vec_sum_finalfn(state: VecAccum) -> Option<Vector> {
    if state.count == 0 {
        return None;
    }
    let data: Vec<f32> = state.sum.iter().map(|s| *s as f32).collect();
    Some(Vector::from_vec(data))
}

extension_sql!(
    r"
    CREATE AGGREGATE avg(vector) (
        SFUNC = vec_accum,
        STYPE = VecAccum,
        FINALFUNC = vec_avg_finalfn,
        COMBINEFUNC = vec_combine,
        PARALLEL = SAFE
    );

    CREATE AGGREGATE sum(vector) (
        SFUNC = vec_accum,
        STYPE = VecAccum,
        FINALFUNC = vec_sum_finalfn,
        COMBINEFUNC = vec_combine,
        PARALLEL = SAFE
    );
    ",
    name = "vec_aggregates",
    requires = [
        VecAccum,
        vec_accum,
        vec_combine,
        vec_avg_finalfn,
        vec_sum_finalfn
    ]
);

#[cfg(any(test, feature = "pg_test"))]
#[pgrx::pg_schema]
mod tests {
    #[allow(unused_imports)]
    use super::*;

    /// NULL rows are skipped wherever they come, and an input of only NULLs
    /// gives NULL, for every aggregate on every type.
    #[pg_test]
    fn aggregates_skip_null_rows() {
        for (call, a, b, want) in [
            ("avg(v::turbovec.vector)", "[1,2]", "[3,6]", "[2, 4]"),
            ("sum(v::turbovec.vector)", "[1,2]", "[3,6]", "[4, 8]"),
            ("avg(v::turbovec.halfvec)", "[1,2]", "[3,6]", "[2, 4]"),
            ("sum(v::turbovec.halfvec)", "[1,2]", "[3,6]", "[4, 8]"),
            (
                "sum(v::turbovec.sparsevec)",
                "{1:1}/2",
                "{1:1,2:3}/2",
                "{1:2,2:3}/2",
            ),
        ] {
            let got: Option<String> = Spi::get_one(&format!(
                "SELECT turbovec.{call}::text FROM (VALUES (NULL), ('{a}'), (NULL), ('{b}')) t(v)"
            ))
            .unwrap();
            assert_eq!(got.as_deref(), Some(want), "{call}");
            let got: Option<String> = Spi::get_one(&format!(
                "SELECT turbovec.{call}::text FROM (VALUES (NULL::text), (NULL)) t(v)"
            ))
            .unwrap();
            assert_eq!(got, None, "{call} over NULLs only");
        }
    }
}
