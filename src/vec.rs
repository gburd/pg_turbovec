//! The `vector` SQL type — variable-dimension `f32` vector.
//!
//! Stored as a CBOR-encoded varlena, which is not pgvector's layout.  The index
//! reads pgvector's own `vector` columns too ([`Vector::from_index_datum`]).
//!
//! Text representation: `'[1, 2, 3]'` — a bracketed comma-separated
//! list of finite IEEE-754 single-precision floats. Whitespace is
//! tolerated. NaN/±Inf are rejected at parse time, mirroring pgvector.

use core::ffi::CStr;

use pgrx::prelude::*;
use pgrx::{InOutFuncs, StringInfo};
use serde::{Deserialize, Serialize};

/// Hard cap on dimensionality, matching pgvector. The varlena page
/// limit and TOAST chunking effectively cap us much lower for in-line
/// storage, but values up to this dimension are accepted.
pub const MAX_DIM: usize = 16_000;

/// A turbovec `vector` value — a variable-dimension `f32` vector.
///
/// Stored on disk as a CBOR-encoded varlena (Phase 1). The Rust
/// representation is a heap-allocated `::std::vec::Vec<f32>`; FromDatum/IntoDatum
/// pay one serde round-trip per call. For Phase 2 we replace this
/// with a zero-copy `&[f32]` over a hand-rolled varlena layout.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, PostgresType)]
#[inoutfuncs]
pub struct Vector {
    /// Per-coordinate values. Always finite.
    pub data: ::std::vec::Vec<f32>,
}

impl Vector {
    /// Build a vector from an owned `::std::vec::Vec<f32>`, validating that all
    /// values are finite and that the dimension is in `1..=MAX_DIM`.
    /// Raises a Postgres `ERROR` on violation.
    #[must_use]
    pub fn from_vec(data: ::std::vec::Vec<f32>) -> Self {
        if data.is_empty() {
            error!("vector must have at least one dimension");
        }
        if data.len() > MAX_DIM {
            error!("vector cannot have more than {} dimensions", MAX_DIM);
        }
        for (i, v) in data.iter().enumerate() {
            if !v.is_finite() {
                error!("vector value at index {} is not finite ({})", i, v);
            }
        }
        Self { data }
    }

    /// Number of dimensions.
    #[must_use]
    #[inline]
    pub fn dim(&self) -> usize {
        self.data.len()
    }

    /// Borrow the underlying `f32` slice.
    #[must_use]
    #[inline]
    pub fn as_slice(&self) -> &[f32] {
        &self.data
    }

    /// Decode the value of an indexed column or of an `ORDER BY` operand,
    /// which is either ours or pgvector's `vector` (see `enable_pgvector()`).
    ///
    /// No value of ours can be taken for pgvector's: ours starts with the CBOR
    /// for "map of one entry, text key", which read as pgvector's leading
    /// dimension count is out of range.
    ///
    /// # Safety
    /// `datum` is a non-NULL value of one of the two types.
    pub(crate) unsafe fn from_index_datum(datum: pg_sys::Datum) -> Self {
        let stored = datum.cast_mut_ptr();
        let value = pg_sys::pg_detoast_datum_packed(stored);
        let vector = match parse_pgvector(pgrx::varlena::varlena_to_byte_slice(value)) {
            Some(data) => Self { data },
            None => pgrx::FromDatum::from_datum(pg_sys::Datum::from(value), false)
                .expect("the value is not NULL"),
        };
        // An INSERT calls this in a memory context that lives as long as the
        // statement.
        if value != stored {
            pg_sys::pfree(value.cast());
        }
        vector
    }

    /// Assert that `self` and `other` have the same dimensionality;
    /// raise a Postgres ERROR otherwise.
    #[inline]
    pub(crate) fn check_same_dim(&self, other: &Vector, op: &str) {
        if self.dim() != other.dim() {
            error!(
                "different vector dimensions {} and {} for operator '{}'",
                self.dim(),
                other.dim(),
                op
            );
        }
    }
}

impl InOutFuncs for Vector {
    fn input(input: &CStr) -> Self {
        let s = input
            .to_str()
            .unwrap_or_else(|e| error!("vector input is not valid UTF-8: {}", e));
        match parse_vec(s) {
            Ok(v) => Vector::from_vec(v),
            Err(msg) => error!("invalid vector input '{}': {}", excerpt(s), msg),
        }
    }

    fn output(&self, buffer: &mut StringInfo) {
        // Format: '[1, 2, 3]'. Use Rust's default f32 formatting,
        // which round-trips through f32::from_str.
        buffer.push('[');
        let mut first = true;
        for v in &self.data {
            if !first {
                buffer.push_str(", ");
            }
            first = false;
            // Use {} which prints the shortest round-trippable form.
            buffer.push_str(&format!("{}", v));
        }
        buffer.push(']');
    }
}

/// The elements of a pgvector `vector`, given its bytes after the varlena
/// header: `int16 dim`, `int16 unused` (zero), `float4[dim]`.
fn parse_pgvector(bytes: &[u8]) -> Option<::std::vec::Vec<f32>> {
    let (header, elements) = bytes.split_at_checked(4)?;
    let dim = usize::try_from(i16::from_ne_bytes([header[0], header[1]])).ok()?;
    if !(1..=MAX_DIM).contains(&dim) || header[2..] != [0, 0] || elements.len() != dim * 4 {
        return None;
    }
    Some(
        elements
            .chunks_exact(4)
            .map(|b| f32::from_ne_bytes([b[0], b[1], b[2], b[3]]))
            .collect(),
    )
}

/// The start of rejected input, for its error message: input can be up to 1 GB
/// long, and the message goes to the client and the server log.
pub(crate) fn excerpt(s: &str) -> String {
    match s.char_indices().nth(64) {
        Some((end, _)) => format!("{}...", &s[..end]),
        None => s.to_string(),
    }
}

/// Parse a `'[a, b, c]'`-formatted vector literal of at most [`MAX_DIM`]
/// values.
pub(crate) fn parse_vec(s: &str) -> Result<::std::vec::Vec<f32>, String> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return Err("empty input".to_string());
    }
    let stripped = trimmed
        .strip_prefix('[')
        .ok_or_else(|| "expected '[' at start".to_string())?
        .strip_suffix(']')
        .ok_or_else(|| "expected ']' at end".to_string())?;
    let body = stripped.trim();
    if body.is_empty() {
        return Err("vector must have at least one dimension".to_string());
    }
    let mut out = Vec::with_capacity(8);
    for (i, tok) in body.split(',').enumerate() {
        if i == MAX_DIM {
            return Err(format!("cannot have more than {MAX_DIM} dimensions"));
        }
        let tok = tok.trim();
        if tok.is_empty() {
            return Err(format!("empty value at position {}", i));
        }
        let v: f32 = tok.parse().map_err(|e| format!("position {}: {}", i, e))?;
        if !v.is_finite() {
            return Err(format!(
                "position {}: value '{}' is not a finite number",
                i,
                excerpt(tok)
            ));
        }
        out.push(v);
    }
    Ok(out)
}

#[cfg(any(test, feature = "pg_test"))]
#[pgrx::pg_schema]
mod tests {
    #[allow(unused_imports)]
    use super::*;

    /// SQL NULL is a value of every type here: a NULL literal, an INSERT, and
    /// an UPDATE all go through the input function (COPY does too, see
    /// tests/e2e/09_dump_restore.sh).
    #[pg_test]
    fn null_is_accepted_by_every_type() {
        for ty in ["vector", "halfvec", "sparsevec", "bitvec"] {
            Spi::run(&format!(
                "CREATE TEMP TABLE null_{ty} (id int, v turbovec.{ty}); \
                 INSERT INTO null_{ty} VALUES (1, NULL), (2, NULL); \
                 UPDATE null_{ty} SET v = NULL WHERE id = 2"
            ))
            .unwrap();
            let nulls: Option<i64> = Spi::get_one(&format!(
                "SELECT count(*) FROM null_{ty} WHERE v IS NULL AND NULL::turbovec.{ty} IS NULL"
            ))
            .unwrap();
            assert_eq!(nulls, Some(2), "{ty}");
        }
    }

    /// Whatever its dimension, a value of ours is not taken for pgvector's.
    #[pg_test]
    fn our_layout_is_not_taken_for_pgvector() {
        for dim in [1, 8, 1536, MAX_DIM] {
            let ours = Vector {
                data: vec![0.5; dim],
            };
            let datum = pgrx::IntoDatum::into_datum(ours.clone()).unwrap();
            unsafe {
                let bytes = pgrx::varlena::varlena_to_byte_slice(datum.cast_mut_ptr());
                assert_eq!(parse_pgvector(bytes), None, "dim {dim}");
                assert_eq!(Vector::from_index_datum(datum), ours, "dim {dim}");
            }
        }
    }

    /// The message of the ERROR that evaluating `expr` raises.
    fn error_of(expr: &str) -> String {
        Spi::run(&format!(
            "DO $do$ BEGIN PERFORM {expr}; PERFORM set_config('tv.err', 'no error', false); \
             EXCEPTION WHEN OTHERS THEN PERFORM set_config('tv.err', SQLERRM, false); END $do$"
        ))
        .unwrap();
        Spi::get_one("SELECT current_setting('tv.err')")
            .unwrap()
            .unwrap()
    }

    /// A rejected literal is quoted only in part, so a huge one does not go
    /// to the client and the server log in full.
    #[pg_test]
    fn rejected_literal_is_truncated_in_the_error() {
        for expr in [
            "('[' || repeat('1,', 50000) || '1]')::turbovec.vector",
            "('[' || repeat('1,', 50000) || '1]')::turbovec.halfvec",
            "turbovec.to_vec('[' || repeat('1,', 50000) || '1]')",
            "('[' || repeat('9', 50000) || ']')::turbovec.vector",
            "('[' || repeat('x', 50000) || ']')::turbovec.vector",
            "('{' || repeat('1:1,', 50000) || '1:1}/9')::turbovec.sparsevec",
            "('{' || repeat('x', 50000) || '}/9')::turbovec.sparsevec",
            "('{' || repeat('x', 50000) || ':1}/9')::turbovec.sparsevec",
            "('{1:' || repeat('x', 50000) || '}/9')::turbovec.sparsevec",
            "('{1:1}/' || repeat('x', 50000))::turbovec.sparsevec",
        ] {
            let err = error_of(expr);
            assert!(err.contains("invalid"), "{expr}: {err}");
            assert!(err.len() < 300, "{expr}: {} bytes", err.len());
        }
    }

    /// Parsing stops at the first value past the limit: the garbage after it
    /// is never reached.
    #[test]
    fn parse_stops_at_max_dim() {
        let ones = vec!["1"; MAX_DIM].join(",");
        assert_eq!(parse_vec(&format!("[{ones}]")).unwrap().len(), MAX_DIM);
        let err = parse_vec(&format!("[{ones},1,garbage]")).unwrap_err();
        assert!(err.contains("more than 16000 dimensions"), "{err}");
    }

    #[test]
    fn parse_pgvector_checks_the_whole_layout() {
        let pgvector = |dim: i16, unused: i16, data: &[f32]| {
            let mut b = [dim.to_ne_bytes(), unused.to_ne_bytes()].concat();
            data.iter().for_each(|x| b.extend(x.to_ne_bytes()));
            b
        };
        assert_eq!(
            parse_pgvector(&pgvector(2, 0, &[1.5, -2.0])),
            Some(vec![1.5, -2.0])
        );
        for bad in [
            pgvector(0, 0, &[]),
            pgvector(-1, 0, &[1.0]),
            pgvector(2, 0, &[1.0]),
            pgvector(1, 7, &[1.0]),
            pgvector(16_001, 0, &vec![0.0; 16_001]),
            vec![1, 0],
        ] {
            assert_eq!(parse_pgvector(&bad), None);
        }
    }

    #[test]
    fn parse_basic() {
        assert_eq!(parse_vec("[1, 2, 3]").unwrap(), vec![1.0, 2.0, 3.0]);
        assert_eq!(parse_vec("[ 1.5,-2.0 , 3 ]").unwrap(), vec![1.5, -2.0, 3.0]);
    }

    #[test]
    fn parse_rejects() {
        assert!(parse_vec("").is_err());
        assert!(parse_vec("1, 2, 3").is_err());
        assert!(parse_vec("[1, 2,]").is_err());
        assert!(parse_vec("[]").is_err());
        assert!(parse_vec("[NaN]").is_err());
        assert!(parse_vec("[inf]").is_err());
    }
}
