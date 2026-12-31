//! `ambuild` and `ambuildempty` — initial index materialisation.
//!
//! v0.7 uses the table AM's `index_build_range_scan` callback rather
//! than SPI for the heap scan. This is the same path the built-in
//! btree / GIN / hash AMs use, and crucially it doesn't try to take
//! locks on the index that's currently being (re)built — SPI did,
//! and REINDEX broke as a result.

use pgrx::pg_sys;
use pgrx::prelude::*;
use turbovec::IdMapIndex;

/// Phase B-4: a disk-backed corpus spill for the out-of-core IVF
/// build. Each record is a fixed-stride `(u64 id, dim x f32 vector)`
/// row, appended in heap-scan order. The IVF build streams the
/// corpus through this file instead of holding the whole f32 corpus
/// (and a second cell-permuted copy) resident in RAM.
///
/// Backed by PG's `BufFile` temp-file machinery: the file lands in
/// `PGDATA/base/pgsql_tmp` (or a `temp_tablespaces` member), counts
/// against `temp_file_limit`, and is registered with the current
/// resource owner so it is unlinked at transaction end / on abort.
/// `Drop` also calls `BufFileClose`, which closes + unlinks the
/// segment files, so a build that errors partway (or panics) never
/// leaks a spill file. `BufFileCreateTemp(false)` makes it
/// transaction-local (not inter-xact), which is correct: the build
/// is a single transaction.
/// `BufFileWrite` shim. PG13-15 declare the pointer as `*mut
/// c_void`; PG16+ as `*const c_void`. Both return `void` (they
/// ereport on I/O failure). This casts to the right pointer type per
/// version so the build compiles across the pg13..pg18 matrix.
///
/// # Safety
/// `file` is a valid `BufFile`; `[ptr, ptr+size)` is readable.
#[inline]
unsafe fn buffile_write(file: *mut pg_sys::BufFile, ptr: *const std::ffi::c_void, size: usize) {
    #[cfg(any(feature = "pg13", feature = "pg14", feature = "pg15"))]
    pg_sys::BufFileWrite(file, ptr as *mut std::ffi::c_void, size);
    #[cfg(not(any(feature = "pg13", feature = "pg14", feature = "pg15")))]
    pg_sys::BufFileWrite(file, ptr, size);
}

/// `BufFileReadExact` shim. PG16+ ship `BufFileReadExact` (ereports
/// on a short read); PG13-15 do not, so we use `BufFileRead` (which
/// returns the bytes actually read, present on every version) and
/// ERROR ourselves on a short read. Uniform "read exactly `size`
/// bytes or error" semantics across the matrix.
///
/// # Safety
/// `file` is a valid `BufFile`; `[ptr, ptr+size)` is writable.
#[inline]
unsafe fn buffile_read_exact(file: *mut pg_sys::BufFile, ptr: *mut std::ffi::c_void, size: usize) {
    let got = pg_sys::BufFileRead(file, ptr, size);
    if got != size {
        error!(
            "turbovec ambuild (ivf): short read from corpus spill (wanted {size} bytes, got {got}) -- truncated temp file?"
        );
    }
}

struct CorpusSpill {
    /// The PG temp BufFile. Non-null between `new` and `Drop`.
    file: *mut pg_sys::BufFile,
    /// Vector dimensionality; the record stride is `8 + dim*4`.
    dim: usize,
    /// Bytes per record: `size_of::<u64>() + dim * size_of::<f32>()`.
    stride: usize,
    /// Number of records appended so far.
    rows: usize,
}

impl CorpusSpill {
    /// Create a fresh transaction-local spill file.
    ///
    /// # Safety
    /// Must run inside a transaction with a valid CurrentResourceOwner
    /// (true throughout `ambuild`).
    /// Z6: create the spill with its `BufFile` allocated in `cxt`.
    ///
    /// `BufFileCreateTemp` palloc's in the CURRENT context, and the build
    /// callback now runs inside a per-tuple context that is reset after every
    /// row. The spill is opened lazily on the first row, so allocating it
    /// there would leave a dangling `BufFile` on row two. Callers pass the
    /// long-lived build context explicitly rather than relying on whatever
    /// context happens to be current.
    unsafe fn new_in(cxt: pg_sys::MemoryContext, dim: usize) -> Self {
        let prev = pg_sys::MemoryContextSwitchTo(cxt);
        let me = Self::new(dim);
        pg_sys::MemoryContextSwitchTo(prev);
        me
    }

    unsafe fn new(dim: usize) -> Self {
        let file = pg_sys::BufFileCreateTemp(false);
        if file.is_null() {
            error!("turbovec ambuild (ivf): BufFileCreateTemp returned null");
        }
        let stride = std::mem::size_of::<u64>() + dim * std::mem::size_of::<f32>();
        CorpusSpill {
            file,
            dim,
            stride,
            rows: 0,
        }
    }

    /// Append one `(id, vector)` record. `vector.len()` must equal
    /// `dim`. Writes the 8-byte little-endian id then the dim f32s
    /// (native-endian, matching how we read them back on the same
    /// host within the same build).
    fn push(&mut self, id: u64, vector: &[f32]) {
        debug_assert_eq!(vector.len(), self.dim);
        // SAFETY: `file` is a valid BufFile for our lifetime; the two
        // writes total exactly `stride` bytes. BufFileWrite ereports
        // (PG longjmp) on I/O failure, which pgrx converts to a Rust
        // panic that unwinds through Drop -> BufFileClose.
        unsafe {
            let id_le = id.to_le_bytes();
            buffile_write(
                self.file,
                id_le.as_ptr() as *const std::ffi::c_void,
                id_le.len(),
            );
            buffile_write(
                self.file,
                vector.as_ptr() as *const std::ffi::c_void,
                self.dim * std::mem::size_of::<f32>(),
            );
        }
        self.rows += 1;
    }

    /// Sequentially read `rows` records starting at record index
    /// `start`, filling `ids[0..rows]` and the row-major
    /// `out[0..rows*dim]` vector block. Seeks to the start record
    /// then reads contiguously (the cheap path for the assign sweep).
    fn read_block(&self, start: usize, rows: usize, ids: &mut [u64], out: &mut [f32]) {
        debug_assert!(start + rows <= self.rows);
        debug_assert!(ids.len() >= rows);
        debug_assert!(out.len() >= rows * self.dim);
        unsafe {
            self.seek(start);
            for r in 0..rows {
                self.read_one_at_cursor(&mut ids[r], &mut out[r * self.dim..(r + 1) * self.dim]);
            }
        }
    }

    /// Read a single record at record index `idx` (random access).
    /// Used by the cell-order write sweep, where the permutation
    /// scatters reads across the file.
    fn read_one(&self, idx: usize, id: &mut u64, vector: &mut [f32]) {
        debug_assert!(idx < self.rows);
        debug_assert_eq!(vector.len(), self.dim);
        unsafe {
            self.seek(idx);
            self.read_one_at_cursor(id, vector);
        }
    }

    /// Seek to the byte offset of record `idx`. `BufFileSeek` with
    /// `whence = SEEK_SET` and `fileno = 0` takes an ABSOLUTE byte
    /// offset from the start of the logical stream: its internal
    /// `while (newOffset > MAX_PHYSICAL_FILESIZE)` loop walks the
    /// 1 GiB segments to find the right (segment, in-segment-offset)
    /// pair, so a single absolute offset addresses a multi-segment
    /// (> 1 GiB) spill correctly. Verified against PG's buffile.c.
    ///
    /// # Safety
    /// `file` must be valid; `idx <= rows`.
    unsafe fn seek(&self, idx: usize) {
        // SEEK_SET from <stdio.h>; not exposed by pgrx-pg-sys, and
        // its value (0) is fixed by POSIX. BufFileSeek takes the same
        // whence constants as fseek.
        const SEEK_SET: i32 = 0;
        let offset = (idx * self.stride) as pg_sys::off_t;
        // BufFileSeek(file, fileno=0, offset, SEEK_SET): position the
        // logical stream `offset` bytes from the start. BufFile maps
        // the (fileno=0, offset) pair onto its 1 GiB segments
        // internally, so a single absolute offset from segment 0 is
        // the correct addressing for our < a-few-GiB-per-row stream.
        let rc = pg_sys::BufFileSeek(self.file, 0, offset, SEEK_SET);
        if rc != 0 {
            error!("turbovec ambuild (ivf): BufFileSeek to record {idx} failed (rc={rc})");
        }
    }

    /// Read one record at the current cursor into `id` + `vector`.
    ///
    /// # Safety
    /// Cursor must be positioned at a record boundary with a full
    /// record remaining.
    unsafe fn read_one_at_cursor(&self, id: &mut u64, vector: &mut [f32]) {
        let mut idbuf = [0u8; std::mem::size_of::<u64>()];
        buffile_read_exact(
            self.file,
            idbuf.as_mut_ptr() as *mut std::ffi::c_void,
            idbuf.len(),
        );
        *id = u64::from_le_bytes(idbuf);
        buffile_read_exact(
            self.file,
            vector.as_mut_ptr() as *mut std::ffi::c_void,
            self.dim * std::mem::size_of::<f32>(),
        );
    }
}

impl Drop for CorpusSpill {
    fn drop(&mut self) {
        if !self.file.is_null() {
            // BufFileClose flushes, closes, and unlinks the temp
            // segment file(s). Runs on the normal path AND on an
            // unwinding panic (a failed build), so the spill never
            // leaks. SAFETY: `file` was created by BufFileCreateTemp
            // and not previously closed.
            unsafe { pg_sys::BufFileClose(self.file) };
            self.file = std::ptr::null_mut();
        }
    }
}

use crate::guc;
use crate::index::graph;
use crate::index::ivf;
use crate::index::{options, relfile};
use crate::kernels;
use crate::vec::Vector;

/// True once PostgreSQL has a cancel or terminate pending for this backend.
///
/// Only READS the `sig_atomic_t` pending-interrupt globals (what that type is
/// for, volatile reads so no other thread's write is optimized away), so it
/// is safe on any thread, including the rayon workers coarse training runs
/// on; it never raises.  The graph build installs the same predicate
/// (`graph_build_and_write`).
fn cancel_requested() -> bool {
    unsafe {
        std::ptr::read_volatile(std::ptr::addr_of!(pg_sys::InterruptPending)) != 0
            && (std::ptr::read_volatile(std::ptr::addr_of!(pg_sys::QueryCancelPending)) != 0
                || std::ptr::read_volatile(std::ptr::addr_of!(pg_sys::ProcDiePending)) != 0)
    }
}

/// Raise the pending cancel/terminate as PostgreSQL's own error, on the
/// backend thread, after a cancellable stage stopped early.  When interrupts
/// are held off `check_for_interrupts!` does not raise; the build cannot
/// continue without a result, so it fails instead.
fn raise_pending_interrupt<T>() -> T {
    pg_sys::check_for_interrupts!();
    error!("turbovec ambuild: coarse training was cancelled while interrupts were held off");
}

/// Resolve the IVF coarse-centroid trainer from the GUCs
/// (`turbovec.ivf_use_emeans`, `turbovec.ivf_emeans_epochs`). Must be
/// called on the backend thread -- `GucSetting::get` is not valid on a
/// rayon worker -- so the build path reads it before entering the
/// build pool and passes the result into `ivf::train_kmeans_cancellable`.
fn ivf_trainer_from_guc() -> ivf::Trainer {
    if guc::IVF_USE_EMEANS.get() {
        let epochs = guc::IVF_EMEANS_EPOCHS.get().clamp(1, 64) as usize;
        ivf::Trainer::Emeans { epochs }
    } else {
        ivf::Trainer::Lloyd
    }
}

/// Phase F-2: is this index a ColBERT / multivector token index?
///
/// Detected from the indexed attribute's type: a ColBERT index is
/// built over a `turbovec.vector[]` column (opclass `vec_colbert_ops`),
/// so attribute 1's type is an ARRAY type (`get_element_type` returns
/// a valid element OID). A single-vector index is over a scalar
/// `vector` column (`get_element_type` returns `InvalidOid`). The only
/// way to reach the turbovec AM with an array column is via the
/// `vec_colbert_ops` opclass, so "attribute type is an array" is an
/// exact discriminator.
///
/// # Safety
/// `index_relation` is a valid index relation with a populated
/// tuple descriptor (true throughout `ambuild` / `ambuildempty`).
pub(crate) unsafe fn is_colbert_index(index_relation: pg_sys::Relation) -> bool {
    let tupdesc = (*index_relation).rd_att;
    if tupdesc.is_null() {
        return false;
    }
    // PgTupleDesc handles the pg13..pg18 attr-layout differences
    // (pg18 switched to CompactAttribute), so read attribute 0
    // through it rather than touching `.attrs` directly.
    let desc = pgrx::PgTupleDesc::from_pg_unchecked(tupdesc);
    let Some(att) = desc.get(0) else {
        return false;
    };
    // get_element_type(arrayoid) -> element oid, or InvalidOid for a
    // non-array type. A non-zero element type ⇒ the indexed column is
    // an array ⇒ ColBERT.
    pg_sys::get_element_type(att.atttypid) != pg_sys::InvalidOid
}

/// v2.17.0: refuse index shapes the scan does not serve, at CREATE INDEX
/// time rather than as wrong results or a crash later.
///
/// Column 1 must be the vector (or ColBERT token-array) column: the build
/// and insert paths decode `values[0]` as one, and the filter opclasses are
/// DEFAULT for plain types, so `USING turbovec (tenant)` would otherwise be
/// accepted and then dereference an integer as a varlena.  A second key
/// column must use a `filter_*_ops` opclass (a second vector column would
/// let `ORDER BY` on it match this index, which ranks by column 1 only); it
/// must be a plain heap column (an expression has no btree to look it up
/// in); there may be only one; and only the single-vector flat, IVF and BQ
/// kinds scan with it (ColBERT has no ORDER BY scan, the graph's beam search
/// takes no slot mask).
///
/// # Safety
/// `index_relation` is the index being built, with `rd_index` populated.
unsafe fn validate_index_columns(index_relation: pg_sys::Relation, colbert: bool, graph: bool) {
    let form = (*index_relation).rd_index;
    if form.is_null() {
        return;
    }
    let name = crate::index::scan::index_relname(index_relation);
    let nkey = (*form).indnkeyatts as usize;
    if opfamily_is_filter(*(*index_relation).rd_opfamily) {
        error!(
            "turbovec index \"{name}\": the first column must be the vector column \
             (a filter column may only follow it)"
        );
    }
    if nkey < 2 {
        return;
    }
    if nkey > 2 {
        error!(
            "turbovec index \"{name}\": at most one filter column may follow the vector column ({nkey} key columns given)"
        );
    }
    if !opfamily_is_filter(*(*index_relation).rd_opfamily.add(1)) {
        error!(
            "turbovec index \"{name}\": the second column must be a filter column \
             (int2, int4, int8, text, uuid, bool or date with its filter_*_ops opclass), \
             not a second vector column"
        );
    }
    if colbert || graph {
        error!(
            "turbovec index \"{name}\": a filter column is supported on flat, IVF and 1-bit indexes, not on a {} index",
            if colbert { "ColBERT" } else { "graph" }
        );
    }
    let keys = (*form).indkey.values.as_slice((*form).indnatts as usize);
    if keys[1] <= 0 {
        error!(
            "turbovec index \"{name}\": the filter column must be a plain table column, not an expression"
        );
    }
}

/// True when `opfamily` is one of the extension's `filter_*_ops` families.
unsafe fn opfamily_is_filter(opfamily: pg_sys::Oid) -> bool {
    let tup = pg_sys::SearchSysCache1(
        pg_sys::SysCacheIdentifier::OPFAMILYOID as i32,
        pg_sys::Datum::from(opfamily),
    );
    if tup.is_null() {
        return false;
    }
    let form = pg_sys::GETSTRUCT(tup) as pg_sys::Form_pg_opfamily;
    let fname = std::ffi::CStr::from_ptr((*form).opfname.data.as_ptr()).to_bytes();
    let is_filter = fname.starts_with(b"filter_") && fname.ends_with(b"_ops");
    pg_sys::ReleaseSysCache(tup);
    is_filter
}

/// Default IVF `nlist` for a ColBERT token index built without an
/// explicit `WITH (lists = N)`. A token index has many more slots
/// than docs, so it is always IVF; this modest default lets a fresh
/// `CREATE INDEX ... (tokens vec_colbert_ops)` build real cells on a
/// small corpus without the user having to tune nlist. Production
/// corpora should set `WITH (lists ~ sqrt(n_tokens))`. The build caps
/// `lists` at the slot count, so an over-large default on a tiny
/// corpus is harmless.
const DEFAULT_COLBERT_LISTS: usize = 64;

/// State threaded through `index_build_range_scan` into our callback.
///
/// Phase W (v1.6.0): we no longer accumulate the entire heap-scan output
/// into a single `Vec<f32>` before handing it to `IdMapIndex`. At
/// 10 M × 1536-d that buffer alone was 61 GiB, the dominant offender in
/// the 121 GiB peak RSS Phase V observed. Instead we keep two bounded
/// staging buffers (`pending_flat`, `pending_ids`) sized off
/// `maintenance_work_mem`, and flush them into `IdMapIndex::add_with_ids`
/// every `chunk_rows`. The IdMapIndex's row-major `packed_codes` still
/// grows linearly (~7.7 GiB at 10 M × 1536-d × 4-bit) but the f32
/// staging buffer is capped at min(0.75 × maintenance_work_mem, 1 GiB).
///
/// `bit_width` and `cfg_bit_width` are unused inside the staging path
/// (the bit-width lives on the constructed `IdMapIndex` itself) but we
/// keep them on the state for symmetry with the eventual
/// `relfile::write_full_with_prepared` call site.
struct BuildState {
    /// The IdMapIndex under construction. We add into it incrementally
    /// from the heap-scan callback rather than at end-of-scan.
    /// `Option` because we don't know the dim until the first non-NULL
    /// row when reloptions didn't pin it.
    idx: Option<IdMapIndex>,
    /// Configured bit-width (1, 2, 4, or 8). Captured here so the
    /// callback can lazily construct `idx` once the first row pins
    /// `dim`.
    bit_width: usize,
    /// Expected dim. Set on the first non-NULL row, validated against
    /// every subsequent row. Once set, also pins `idx`.
    dim: Option<usize>,
    /// Optionally L2-normalise on insert.
    normalise: bool,
    /// Pending f32 staging buffer; flushed into `idx.add_with_ids`
    /// every `chunk_rows`. Bounded by `chunk_rows * dim * 4` bytes.
    /// Z6: the long-lived context `ambuild` runs in. Anything that must
    /// OUTLIVE a single heap tuple (the `CorpusSpill`'s palloc'd `BufFile`)
    /// is allocated here explicitly, because the callback itself runs inside
    /// `per_tuple_cxt`, which is reset after every row.
    build_cxt: pg_sys::MemoryContext,
    /// Z6: short-lived context reset after EVERY heap tuple.
    ///
    /// `Vector` is a `PostgresType` whose on-disk form is CBOR, so
    /// `FromDatum::from_datum` palloc's a decoded buffer per row. With no
    /// context management those buffers accumulated in the long-lived
    /// `ambuild` context: measured **12.07 GiB resident at drain entry** for
    /// 2M x 1024-d, of which only 1.38 GiB was the k-means reservoir. The
    /// remainder (~10.7 GiB) matches 2M x ~5125 B of CBOR varlena (9.55 GiB)
    /// -- i.e. the whole corpus was retained in decoded form, defeating the
    /// spill whose entire purpose is to avoid exactly that.
    ///
    /// `build_callback` now switches into this context and resets it per
    /// tuple, so per-row decode memory is bounded by ONE row.
    /// See benches/results/z6_buildmem_20260922/FINDINGS.md.
    per_tuple_cxt: pg_sys::MemoryContext,
    pending_flat: Vec<f32>,
    /// Pending u64 ids, parallel to `pending_flat`.
    pending_ids: Vec<u64>,
    /// How many rows trigger a flush. Computed from
    /// `maintenance_work_mem` once `dim` is known; until then the
    /// callback buffers everything (which is fine — flushing at every
    /// row before `dim` is known is impossible anyway).
    chunk_rows: usize,
    /// Number of heap tuples we were called for (alive + dead).
    heap_seen: u64,
    /// `dim` comes from the `dim` option or from a live row.
    dim_is_final: bool,
    /// A dead row was left out of the index (see [`Self::accept`]).
    skipped_dead: bool,
    /// Bounded rayon pool for the quantize phase. `add_with_ids` →
    /// `encode` fans out across this pool's threads instead of rayon's
    /// global all-cores pool. Sized from `turbovec.build_parallelism`
    /// (parity gap #2). `None` collapses to inline single-threaded
    /// encode. Held as a raw pointer rather than a borrow because
    /// `BuildState` is threaded through a `*mut c_void` FFI callback;
    /// the pool outlives every callback invocation (it lives on
    /// `ambuild`'s stack for the whole scan), so deref is sound.
    pool: *const rayon::ThreadPool,

    // ---- IVF-1 build state (only used when `lists > 0`) ----
    /// IVF coarse-cell count from `WITH (lists = N)`. `0` = flat
    /// (today's behaviour); the IVF fields below stay unused.
    lists: usize,
    /// Phase F-2: this is a ColBERT / multivector token index (the
    /// indexed column is `turbovec.vector[]`, opclass
    /// `vec_colbert_ops`). When set, `build_callback` UNNESTS each
    /// heap tuple's `vector[]` into N token slots (each tagged with
    /// the doc's TID, repeated), and the finished meta is stamped
    /// `mark_colbert()` (wire v5). A token index is always IVF
    /// (n_tokens is large; cell-contiguous layout makes OOC stage-1
    /// work), so the colbert path forces `lists > 0`. The
    /// single-vector path leaves this `false` and is UNCHANGED.
    colbert: bool,
    /// IVF-4a soft-assignment multiplicity `M` from
    /// `WITH (assign_dups = M)`. `1` = single assignment (each vector
    /// in exactly one cell); `M > 1` stores boundary vectors in their
    /// top-M nearest cells. Only consulted when `lists > 0`.
    assign_dups: usize,
    /// When `lists > 0` we no longer accumulate the full f32 corpus
    /// in RAM. Phase B-4: the (optionally normalised) vectors + ids
    /// are spilled to a PG temp file (`CorpusSpill`) during the heap
    /// scan, then streamed back in `maintenance_work_mem`-bounded
    /// chunks for assignment and cell-order quantization. This
    /// eliminates the two full-corpus f32 copies (`ivf_flat` +
    /// `perm_flat`) that OOM-killed 1M+ IVF builds. `None` until the
    /// first non-NULL row pins `dim` (the record stride needs `dim`).
    ivf_spill: Option<CorpusSpill>,
    /// Reservoir sample of ROTATED vectors for k-means training,
    /// capped at `256 * lists` rows (FAISS's rule of thumb). Filled
    /// during the scan so we don't double-scan. Row-major
    /// `sample_count * dim`.
    ivf_sample: Vec<f32>,
    /// Rows currently in `ivf_sample`.
    ivf_sample_count: usize,
    /// Total rows seen so far (for reservoir replacement probability).
    ivf_seen: u64,
    /// Deterministic RNG for reservoir sampling. Seeded from
    /// `ivf::IVF_SEED` so the sample (and thus the trained centroids)
    /// are reproducible across identical builds.
    ivf_rng: rand_chacha::ChaCha8Rng,
    /// Lazily-built rotation matrix (row-major `dim * dim`), used to
    /// rotate sampled vectors into the clustering space. Built once
    /// `dim` is known. Cells must live in the rotated space (the same
    /// space the fine quantizer + query use), so we rotate the
    /// L2-normalised vector exactly as turbovec's encode does.
    ivf_rotation: Option<Vec<f32>>,

    // ---- Phase G-2a graph build state (only used when `graph`) ----
    /// `WITH (graph = true)`: build a Vamana graph index (`KIND_GRAPH`)
    /// instead of the flat/IVF layout. Mutually exclusive with
    /// `lists > 0` (validated in `amoptions`) and with `colbert`
    /// (validated in `ambuild`). Because of that exclusivity, the
    /// graph build reuses `ivf_spill` (opened below whenever
    /// `lists > 0 || graph`) rather than a second spill field —
    /// there is never a build that needs both at once.
    graph: bool,
    /// 1-bit sign-BQ build (`bit_width = 1`). Like `graph`, reuses
    /// `ivf_spill` for the streamed heap scan, but constructs NO
    /// `IdMapIndex` at all: turbovec hard-rejects `bit_width < 2`, so the
    /// codes are produced by `onebit::pack_signs` after the scan instead.
    bq: bool,
}

impl BuildState {
    /// Compute the chunk-row threshold from PG's `maintenance_work_mem`
    /// GUC. The GUC is in **kilobytes** (PG convention — the variable
    /// is named `*_mem` but the unit is KB). We allocate 75% of it to
    /// the staging buffer (leaving headroom for the IdMapIndex's own
    /// growth and the surrounding allocator), capped at 1 GiB so a
    /// large `SET maintenance_work_mem = '8GB'` doesn't blow past the
    /// memory we were trying to bound.
    fn compute_chunk_rows(dim: usize) -> usize {
        // 1 GiB hard ceiling. Hoisted out of the function body to
        // avoid clippy::items_after_statements; the const is
        // associated with the staging-buffer policy, not the
        // function.
        const MAX_STAGING_BYTES: usize = 1024 * 1024 * 1024;
        // SAFETY: pg_sys::maintenance_work_mem is a global C int that
        // is set during postmaster startup and never goes negative.
        // Reading it from a backend is safe.
        let mwm_kb = unsafe { pg_sys::maintenance_work_mem }.max(0) as usize;
        // Saturating math because mwm_kb * 1024 could overflow on a
        // hypothetical 32-bit build; on 64-bit it can't, but be safe.
        let bytes = mwm_kb.saturating_mul(1024).saturating_mul(3) / 4;
        let chunk_bytes = bytes.min(MAX_STAGING_BYTES);
        let row_bytes = dim.saturating_mul(std::mem::size_of::<f32>()).max(1);
        (chunk_bytes / row_bytes).max(1)
    }

    /// IVF-1 sample cap: `256 * lists` rows (FAISS's rule of thumb).
    /// Bounds the k-means training set so the sample stays small
    /// regardless of corpus size (Phase W streaming spirit).
    fn ivf_sample_cap(&self) -> usize {
        self.lists.saturating_mul(256)
    }

    /// Decide whether to index a row of `row_dim` dimensions.
    ///
    /// The user can no longer see or fix a dead row, so it must not fail the
    /// build: it is left out if it does not fit, and the first live row
    /// overrides a dimension taken from dead ones.
    fn accept(&mut self, alive: bool, row_dim: usize) -> bool {
        let fits = self.dim.map_or(row_dim % 8 == 0, |d| d == row_dim);
        if !alive {
            self.skipped_dead |= !fits;
            return fits;
        }
        if !fits && !self.dim_is_final && self.dim.is_some() {
            self.forget_dead_rows();
        }
        self.dim_is_final = true;
        // A live row that does not fit is the caller's to report.
        true
    }

    /// Start over without the rows taken so far, all of them dead.
    fn forget_dead_rows(&mut self) {
        self.skipped_dead = true;
        self.dim = None;
        self.idx = None;
        self.pending_flat.clear();
        self.pending_ids.clear();
        self.ivf_spill = None;
        self.ivf_sample.clear();
        self.ivf_sample_count = 0;
        self.ivf_seen = 0;
        self.ivf_rng = rand::SeedableRng::seed_from_u64(ivf::IVF_SEED);
        self.ivf_rotation = None;
    }

    /// Reservoir-sample one NORMALISED row for k-means training. Called
    /// per accepted vector when `lists > 0`. `raw` is the raw (un-
    /// normalised) input slice; we store the L2-normalised row and defer
    /// the O(dim^2) rotation into clustering space to a single batched
    /// parallel GEMM at drain time (see `ivf_build_and_write`).
    ///
    /// Rotating per-row here was the IVF build cliff: a scalar
    /// O(dim^2) rotation per kept row, single-threaded, dominated the
    /// build (~85% at 1M/1024d). The rotation is a pure per-row linear
    /// map, so applying it once to the whole final sample via
    /// `ivf::rotate_corpus_into` (a parallel BLAS GEMM) is
    /// byte-identical -- and `rotate_corpus_bit_identical_across_pool_
    /// sizes` already gates that the GEMM matches the scalar path. Only
    /// the cheap O(dim) normalise runs on the per-row hot path now.
    ///
    /// Selection is unchanged (RNG + seen-count + cap only, independent
    /// of the row values), so the same source rows land in the same
    /// slots as before -- and thus get the same rotation at drain.
    fn ivf_reservoir_push(&mut self, raw: &[f32], dim: usize) {
        use rand::Rng;

        let cap = self.ivf_sample_cap();
        self.ivf_seen += 1;
        if self.ivf_sample_count < cap {
            let unit = kernels::normalise_to_vec(raw);
            self.ivf_sample.extend_from_slice(&unit);
            self.ivf_sample_count += 1;
        } else {
            // Classic reservoir replacement: replace a random slot
            // with probability cap / seen. Draw FIRST (unconditionally,
            // to keep the RNG stream identical), normalise only on a hit.
            let j = self.ivf_rng.gen_range(0..self.ivf_seen);
            if (j as usize) < cap {
                let unit = kernels::normalise_to_vec(raw);
                let base = (j as usize) * dim;
                self.ivf_sample[base..base + dim].copy_from_slice(&unit);
            }
        }
    }

    /// Drain `pending_flat` / `pending_ids` into the IdMapIndex and
    /// release the staging memory back to the allocator. The
    /// `shrink_to_fit` calls are load-bearing: without them, the
    /// staging buffers would stay sized at the peak and Phase W's
    /// memory cap would only apply to the *first* chunk.
    fn flush(&mut self) {
        if self.pending_ids.is_empty() {
            return;
        }
        let idx = self
            .idx
            .as_mut()
            .expect("turbovec ambuild: flush called before idx was constructed");
        // Run the per-vector quantize (turbovec's rayon-parallel
        // `encode`) inside the GUC-sized build pool when present.
        // SAFETY: `pool` either is null or points at a `ThreadPool`
        // that lives on `ambuild`'s stack for the entire scan, which
        // strictly outlives this callback-driven flush.
        let pool: Option<&rayon::ThreadPool> = unsafe { self.pool.as_ref() };
        let pending_flat = &self.pending_flat;
        let pending_ids = &self.pending_ids;
        let res = super::build_pool::install(pool, || idx.add_with_ids(pending_flat, pending_ids));
        if let Err(e) = res {
            error!("turbovec ambuild: add_with_ids failed: {:?}", e);
        }
        self.pending_flat.clear();
        self.pending_flat.shrink_to_fit();
        self.pending_ids.clear();
        self.pending_ids.shrink_to_fit();
    }
}

/// `ambuild`: scan the heap, build the IdMapIndex, persist it.
///
/// # Safety
///
/// Caller is PostgreSQL's index machinery. The two `Relation`
/// pointers are valid for the duration of the call; the
/// `IndexInfo` pointer too. We must return a palloc'd
/// `IndexBuildResult` populated with row counts.
#[pgrx::pg_guard]
pub(crate) unsafe extern "C-unwind" fn ambuild(
    heap_relation: pg_sys::Relation,
    index_relation: pg_sys::Relation,
    index_info: *mut pg_sys::IndexInfo,
) -> *mut pg_sys::IndexBuildResult {
    let result = pg_sys::palloc0(std::mem::size_of::<pg_sys::IndexBuildResult>())
        as *mut pg_sys::IndexBuildResult;
    if result.is_null() {
        error!("turbovec: failed to allocate IndexBuildResult");
    }

    let (cfg_bit_width, cfg_dim, cfg_lists, cfg_assign_dups, cfg_graph) =
        options::read(index_relation);
    // bit_width = 1 (sign binary quantization / BQ) takes a distinct
    // code path: turbovec's IdMapIndex hard-rejects bit_width < 2, so BQ
    // is its own scheme (sign bits + Hamming), not TurboQuant-at-1-bit.
    // Dispatched below, after the corpus has been spilled, by
    // `bq_build_and_write` (flat) or `bq_ivf_build_and_write`
    // (`WITH (lists = N)`). `graph = true` with bit_width = 1 is rejected
    // by the reloption validator (the Vamana scorer is not wired for
    // Hamming).
    let indexrelid = (*index_relation).rd_id;
    let normalise = guc::NORMALIZE_ON_INSERT.get();

    // Drop any cached per-backend entry for this `rel_oid`. A REINDEX
    // rebuilds the relfile under a new relfilenode while keeping the
    // same `rel_oid`, so a cached entry (especially a dirty one with
    // unflushed mutations) now describes the OLD relfile; splicing it
    // onto the fresh relfile would persist stale ids.  A dirty entry is
    // set aside in case the rebuild's subtransaction rolls back (see
    // `invalidate_for_rebuild`). Harmless when nothing is cached (the
    // common first-build case).
    crate::cache::invalidate_for_rebuild(indexrelid);

    let lists = cfg_lists.max(0) as usize;
    let assign_dups = cfg_assign_dups.clamp(1, options::MAX_ASSIGN_DUPS) as usize;

    // Phase F-2: detect the ColBERT / multivector token index kind
    // from the indexed column type (an array ⇒ `vec_colbert_ops`). A
    // token index is intrinsically IVF (n_tokens is large; the
    // cell-contiguous layout is what makes the out-of-core stage-1
    // token search work), so when the user didn't pin `lists` we
    // default it to a sane nlist. `assign_dups` is honoured as-is.
    let colbert = is_colbert_index(index_relation);
    validate_index_columns(index_relation, colbert, cfg_graph);
    if cfg_graph && colbert {
        error!(
            "turbovec ambuild: graph = true is not supported for a ColBERT/multivector index (vec_colbert_ops); a graph index is single-vector only"
        );
    }
    let lists = if colbert && lists == 0 {
        // Default nlist for a colbert build that didn't specify
        // `WITH (lists = N)`. A token index has many more slots than
        // docs; a modest fixed default keeps small synthetic corpora
        // (the tests) building real cells while staying well under
        // MAX_LISTS. Production users tune via WITH (lists = ...).
        DEFAULT_COLBERT_LISTS
    } else {
        lists
    };

    let initial_dim = if cfg_dim > 0 {
        if (cfg_dim as usize) % 8 != 0 {
            error!(
                "turbovec ambuild: dim must be a multiple of 8 (got {})",
                cfg_dim
            );
        }
        Some(cfg_dim as usize)
    } else {
        None
    };

    // Z6: per-tuple context for the heap scan. Created as a child of the
    // current (ambuild) context so it is destroyed automatically if anything
    // below longjmps.
    let per_tuple_cxt = pg_sys::AllocSetContextCreateExtended(
        pg_sys::CurrentMemoryContext,
        c"turbovec ambuild per-tuple".as_ptr(),
        pg_sys::ALLOCSET_SMALL_MINSIZE as usize,
        pg_sys::ALLOCSET_SMALL_INITSIZE as usize,
        pg_sys::ALLOCSET_SMALL_MAXSIZE as usize,
    );

    let mut state = BuildState {
        idx: None,
        bit_width: cfg_bit_width as usize,
        dim: initial_dim,
        normalise,
        build_cxt: pg_sys::CurrentMemoryContext,
        per_tuple_cxt,
        pending_flat: Vec::new(),
        pending_ids: Vec::new(),
        // Lazily computed from `dim` on the first chunk; if dim was
        // pinned via reloptions we can compute it up front.
        chunk_rows: usize::MAX,
        heap_seen: 0,
        dim_is_final: initial_dim.is_some(),
        skipped_dead: false,
        pool: std::ptr::null(),
        ivf_spill: None,
        ivf_sample: Vec::new(),
        ivf_sample_count: 0,
        ivf_seen: 0,
        ivf_rng: <rand_chacha::ChaCha8Rng as rand::SeedableRng>::seed_from_u64(ivf::IVF_SEED),
        ivf_rotation: None,
        lists,
        colbert,
        assign_dups,
        graph: cfg_graph,
        bq: cfg_bit_width == 1,
    };
    // Parity gap #2: a bounded rayon pool sized from
    // `turbovec.build_parallelism` (auto = max_parallel_maintenance_workers
    // + 1). The encode and repack phases `install` onto it. `None` =
    // single thread; we run inline. The pool lives on this stack frame
    // for the whole scan, so the raw pointer stashed on `state` stays
    // valid for every `build_callback` / `flush` invocation.
    let build_pool = super::build_pool::make_pool();
    state.pool = build_pool
        .as_ref()
        .map_or(std::ptr::null(), |p| p as *const rayon::ThreadPool);
    if let Some(d) = state.dim {
        // Pre-construct the IdMapIndex when reloptions pinned the dim.
        // Otherwise we wait for the first non-NULL row and construct
        // there. Either way the per-row callback path is identical.
        //
        // A 1-bit sign-BQ build constructs NO IdMapIndex: turbovec rejects
        // bit_width < 2 in both constructors, so this would ERROR with
        // BitWidthOutOfRange(1) before the BQ encode path is ever reached.
        if !state.bq {
            state.idx = Some(
                IdMapIndex::new(d, cfg_bit_width as usize)
                    .expect("turbovec ambuild: invalid (dim, bit_width) for IdMapIndex::new"),
            );
        }
        state.chunk_rows = BuildState::compute_chunk_rows(d);
        // IVF: build the rotation matrix up front so sampled vectors
        // can be rotated into the clustering space during the scan.
        // Phase G-2a: a graph build also opens the disk spill (it
        // needs the same streamed-heap-scan pattern to avoid a
        // resident f32 copy during the scan), but does NOT need the
        // rotation matrix -- the graph is built in the raw
        // L2-normalised vector space, not the IVF clustering space
        // (see the module doc on `graph.rs`).
        //
        // An IVF + 1-bit BQ build needs the spill but NOT the rotation
        // either: its coarse cells live in the raw L2-normalised space
        // (see `bq_ivf_build_and_write`), because a BQ index has no
        // rotated fine-quantizer space to match.
        if state.lists > 0 || state.graph || state.bq {
            // Phase B-4: open the disk spill now that the record
            // stride (8 + d*4) is known. The heap scan streams every
            // accepted vector into it instead of `ivf_flat`.
            state.ivf_spill = Some(CorpusSpill::new_in(state.build_cxt, d));
        }
        if state.lists > 0 && !state.bq {
            state.ivf_rotation = Some(crate::index::ivf::materialize_rotation_matrix(d));
        }
    }

    // Pull the table AM's index_build_range_scan and invoke it with
    // our callback. This is functionally `table_index_build_scan` in
    // C — the static inline helper that pgrx-pg-sys doesn't expose
    // as a Rust function.
    let table_am = (*heap_relation).rd_tableam;
    if table_am.is_null() {
        error!("turbovec ambuild: heap relation has no table AM");
    }
    let scan_fn = (*table_am)
        .index_build_range_scan
        .unwrap_or_else(|| error!("turbovec ambuild: table AM lacks index_build_range_scan"));

    let n_seen = scan_fn(
        heap_relation,
        index_relation,
        index_info,
        /* allow_sync   */ true,
        /* anyvisible   */ false,
        /* progress     */ true,
        /* start_blockno */ 0,
        /* numblocks    */ pg_sys::InvalidBlockNumber,
        Some(build_callback),
        (&mut state) as *mut BuildState as *mut std::ffi::c_void,
        std::ptr::null_mut(),
    );
    state.heap_seen = n_seen as u64;
    // An index of nothing but dead rows would reject other dimensions until
    // the next VACUUM.  REINDEX must keep them: it leaves a valid index open to
    // the snapshots that see them.
    if state.dim.is_some() && !state.dim_is_final && !pg_sys::ReindexIsProcessingIndex(indexrelid) {
        state.forget_dead_rows();
    }
    if state.skipped_dead {
        // Keeps snapshots that still see the skipped rows off this index.
        (*index_info).ii_BrokenHotChain = true;
    }

    // v2.10.2: tell the user the ANN path exists.
    //
    // `lists` defaults to 0, so a plain `CREATE INDEX ... USING turbovec`
    // builds a FLAT exact scan and nothing anywhere says that an approximate,
    // cell-pruned IVF layer is one reloption away. At least one evaluator
    // concluded from a default build that pg_turbovec "does not support ANN"
    // and chose another extension -- a discoverability failure, not a
    // misreading.
    //
    // Deliberately a NOTICE, not a WARNING: flat is a legitimate and often
    // BETTER choice (measured: at 1M x 1024-d with the default bit_width = 4,
    // flat is 6.08 ms at recall 1.000 while lists = 1024 is 62 % slower and
    // capped at 0.959). We are surfacing an option, not diagnosing a fault --
    // so this must not look like something to fix. The threshold keeps it off
    // small indexes, where flat is unambiguously right and the message would
    // be noise.
    const ANN_HINT_MIN_ROWS: u64 = 100_000;
    if state.lists == 0 && !state.graph && !state.colbert && state.heap_seen >= ANN_HINT_MIN_ROWS {
        pgrx::ereport!(
            pgrx::PgLogLevel::NOTICE,
            pgrx::PgSqlErrorCode::ERRCODE_SUCCESSFUL_COMPLETION,
            format!(
                "turbovec: built a FLAT (exact) index over {} rows",
                state.heap_seen
            ),
            "Flat is an exact O(n) scan (recall@10 = 1.000). For approximate cell-pruned search, rebuild WITH (lists = N), N ~ sqrt(row count). Flat is often FASTER and more accurate at this scale -- see the Choosing lists section of the README before switching."
        );
    }

    // Drain any rows the heap scan left in the staging buffers.
    // (Phase W: heap scan flushes whenever `pending_ids.len() >=
    // chunk_rows`; the trailing partial chunk is flushed here.)
    state.flush();

    // If the heap was empty and dim was not pinned, write an
    // empty meta page so subsequent aminserts have stable state
    // to extend.
    let Some(dim) = state.dim else {
        // Empty heap AND no pinned dim. A 1-bit build must still write a
        // BQ-shaped meta page: writing the flat shape here would leave
        // `kind = KIND_SINGLE`, and the first aminsert would then extend
        // it down the TurboQuant path (which rejects bit_width = 1) rather
        // than the BQ one.
        //
        // Issue #1: an empty IVF request (`lists > 0`) reaches HERE when
        // the column's dim is unpinned, SHORT of `ivf_build_and_write`'s
        // own empty branch. Stamp it degraded (lists preserved) so the
        // silent-flat case is reported whether or not dim was pinned.
        if cfg_bit_width == 1 {
            if state.lists > 0 {
                relfile::write_full_empty_bq_ivf_degraded(
                    index_relation,
                    /*dim=*/ 0,
                    /*am_version=*/ 1,
                    state.lists as u32,
                );
            } else {
                relfile::write_full_bq(index_relation, /*dim=*/ 0, 0, &[], &[], &[], 1);
            }
        } else if state.lists > 0 {
            relfile::write_full_empty_ivf_degraded(
                index_relation,
                cfg_bit_width as u8,
                /*dim=*/ 0,
                /*am_version=*/ 1,
                state.lists as u32,
            );
        } else {
            relfile::write_full(
                index_relation,
                cfg_bit_width as u8,
                /*dim=*/ 0,
                /*n_vectors=*/ 0,
                &[],
                &[],
                &[],
                /*am_version=*/ 1,
            );
        }
        let _ = indexrelid;
        (*result).heap_tuples = state.heap_seen as f64;
        (*result).index_tuples = 0.0;
        return result;
    };

    // 1-bit sign-BQ build path. Must come BEFORE the IVF/graph
    // branches: it is a distinct encode scheme (sign bits + Hamming),
    // not a variant of the TurboQuant quantize+pack those paths run.
    // `lists > 0` composes the two: cell-contiguous sign codes plus the
    // coarse-centroid + cell-directory chains.
    if cfg_bit_width == 1 {
        let n_built = if state.lists > 0 {
            bq_ivf_build_and_write(index_relation, &mut state, dim, build_pool.as_ref())
        } else {
            bq_build_and_write(index_relation, &mut state, dim)
        };
        let _ = indexrelid;
        (*result).heap_tuples = state.heap_seen as f64;
        (*result).index_tuples = n_built as f64;
        return result;
    }

    // IVF-1 build path: train coarse centroids, assign, permute the
    // flat corpus cell-contiguous, then run the EXISTING
    // quantize+pack on the permuted order. The scan path stays flat
    // in IVF-1; we persist cells purely to prove the v3->v4 wire
    // change round-trips (cell-restricted search is IVF-2).
    if state.lists > 0 {
        let n_built = ivf_build_and_write(
            index_relation,
            &mut state,
            dim,
            cfg_bit_width as u8,
            build_pool.as_ref(),
        );
        let _ = indexrelid;
        (*result).heap_tuples = state.heap_seen as f64;
        (*result).index_tuples = n_built as f64;
        return result;
    }

    // Phase G-2a graph build path (`WITH (graph = true)`): stream the
    // spilled corpus back into one resident row-major f32 buffer
    // (Phase G-2's RAM-resident design), quantize it exactly like a
    // flat build, run `graph::build_vamana` over the same resident
    // buffer, and persist codes/scales/ids + the adjacency chain via
    // the v6 relfile path.
    if state.graph {
        let n_built = graph_build_and_write(
            index_relation,
            &mut state,
            dim,
            cfg_bit_width as u8,
            build_pool.as_ref(),
        );
        let _ = indexrelid;
        (*result).heap_tuples = state.heap_seen as f64;
        (*result).index_tuples = n_built as f64;
        return result;
    }

    // The IdMapIndex was either pre-constructed (dim pinned by
    // reloptions) or built lazily by the callback when the first
    // non-NULL row arrived. If `state.dim` is set we must have an
    // `idx`.
    let idx = state
        .idx
        .take()
        .expect("turbovec ambuild: state.dim is set but state.idx is None");
    let n_vectors = idx.slot_to_id().len() as i64;
    // Phase P: pre-bake the SIMD-blocked layout and the
    // Lloyd-Max codebook now, while we own the freshly-built
    // index. Persisting them alongside the row-major codes
    // means every backend opening this index for the first
    // time skips the per-backend ~12–15 s `pack::repack` and
    // ~5–8 s codebook compute. The prepare step is not free
    // here, but ambuild is the right place to pay it: it
    // already runs once per index and at the only point
    // where we definitively know n_vectors won't change
    // until the next mutation.
    //
    // v1.7.1 revert note: Phase W-2 (v1.7.0) split this into
    // write_packed_phase + take_packed_codes + prepare_eager +
    // write_blocked_phase_and_meta in an attempt to avoid
    // packed_codes and blocked being co-resident. Validation
    // on `meh` at 10 M × 1536-d showed the split made the
    // build 53% slower with no actual RSS reduction (the
    // "freed" heap pages just migrate to pinned shared
    // buffers, which `ps -o rss` still counts). Reverted to
    // the v1.6.0 single-call path. See the validation JSON at
    // `benches/results/phase_w_2_validate_meh_10m_2026_05_27.json`.
    if n_vectors > 0 {
        // Phase R-2 + parity gap #2: prepare_eager builds the
        // SIMD-blocked layout (`pack::repack`) and the Lloyd-Max
        // codebook. We run it under the same GUC-sized pool so that
        // (a) the codebook's per-coord work and any future
        // parallelised repack inherit the bounded pool rather than
        // rayon's global all-cores pool, and (b) the pool's threads
        // are reused for this phase instead of falling back to the
        // global pool mid-build. The blocked layout is a deterministic
        // function of the (already-deterministic) row-major codes, so
        // this stays byte-identical to a serial build regardless of
        // pool size.
        super::build_pool::install(build_pool.as_ref(), || idx.prepare());
        // also drive the rotation `OnceLock` so we
        // can persist the matrix alongside the codes. The
        // rotation is a deterministic function of `(dim,
        // ROTATION_SEED)` whose lazy QR was the warm-scan
        // hotspot Phase R diagnosed (~64% self time at
        // dim = 1536). Computing it once here — we already pay
        // QR on the first search of every backend in the
        // pre-Phase-R-2 path — lets every backend reading the
        // index skip it forever.
        // wire v8: persist only the per-index TQ+ pair (empty =
        // identity today); codebook + rotation are derived at open.
        let prepared = relfile::PreparedParts {
            tqplus_shift: idx.tqplus_shift(),
            tqplus_scale: idx.tqplus_scale(),
        };
        relfile::write_full_with_prepared(
            index_relation,
            cfg_bit_width as u8,
            dim as u32,
            n_vectors as u64,
            idx.packed_codes(),
            idx.scales(),
            idx.slot_to_id(),
            1,
            prepared,
        );
    } else {
        // Empty index: no prepared layout to persist.
        relfile::write_full(
            index_relation,
            cfg_bit_width as u8,
            dim as u32,
            0,
            idx.packed_codes(),
            idx.scales(),
            idx.slot_to_id(),
            1,
        );
    }
    let _ = indexrelid;

    (*result).heap_tuples = state.heap_seen as f64;
    (*result).index_tuples = n_vectors as f64;
    result
}

/// Row-block size for the batched IVF assignment GEMM. We bound the
/// transient rotated row-block by 75% of `maintenance_work_mem`
/// (the same policy `compute_chunk_rows` uses for the flat staging
/// buffer), capped at 64k rows so a large `maintenance_work_mem`
/// doesn't make one GEMM tile absurdly tall. At dim = 1024 a 64k-row
/// block is ~256 MiB of f32; the full 1M-row rotated corpus would be
/// 4 GiB, so chunking keeps peak bounded. Floor of 1 row.
fn ivf_assign_block_rows(dim: usize) -> usize {
    const MAX_BLOCK_ROWS: usize = 64 * 1024;
    // Reuse the staging-buffer sizing: 75% of maintenance_work_mem,
    // capped at 1 GiB, divided by the per-row f32 byte cost.
    let by_mem = BuildState::compute_chunk_rows(dim);
    by_mem.clamp(1, MAX_BLOCK_ROWS)
}

/// Rows per PARALLEL work-chunk inside the assign sweep. The
/// normalise -> rotate -> assign of a block is split into row-chunks
/// of this size, one rayon task each, so the many-core box actually
/// gets used at high dim (the fix for the build cliff: a 960-d
/// single-threaded rotate+assign was ~18x slower than the 128-d
/// case). Each chunk is independent (per-row ops + per-chunk
/// Parallelism::None GEMMs), so the result is bit-identical to the
/// serial path regardless of chunk size or thread count.
///
/// Sizing: large enough to amortise per-chunk GEMM setup + scratch
/// alloc, small enough to give the pool many tasks. ~2048 rows at
/// low dim, scaled down as dim grows so a chunk's transient scratch
/// (norm + rot = 2*chunk_rows*dim f32) stays modest (~a few MiB).
fn ivf_par_chunk_rows(dim: usize) -> usize {
    // Target ~4 MiB of transient f32 scratch per chunk
    // (2 buffers * rows * dim * 4 bytes  <=  ~4 MiB).
    let target = (4 * 1024 * 1024) / (2 * dim.max(1) * 4);
    target.clamp(256, 4096)
}

/// IVF-1 build finisher (`lists > 0`). Phase B-4: an OUT-OF-CORE
/// streaming build. Trains coarse centroids on the bounded reservoir
/// sample, assigns every vector to its cell(s) in a streamed sweep
/// over the disk spill (keeping only the per-row cell-id assignment
/// array, not a corpus copy), computes the stable cell-contiguous
/// permutation, then feeds the quantizer in cell order by re-reading
/// the spill at the permuted offsets in `maintenance_work_mem`-bounded
/// chunks. Persists codes/scales/ids (cell-contiguous) plus the
/// coarse centroids (f32) and the cell directory via the v4 relfile
/// path.
///
/// The full f32 corpus is NEVER resident: it lives on `state.ivf_spill`
/// and only a bounded row-block / read-chunk is in RAM at a time. The
/// assignment, permutation (stable sort) and quantize order are
/// identical to the in-RAM path, so the on-disk bytes are unchanged.
///
/// Returns the number of vectors written. Consumes `state.ivf_spill`
/// and `state.ivf_sample`.
///
/// # Safety
///
/// `index_relation` is a valid, exclusively-held index relation
/// (ambuild holds it for the whole build).
unsafe fn ivf_build_and_write(
    index_relation: pg_sys::Relation,
    state: &mut BuildState,
    dim: usize,
    bit_width: u8,
    build_pool: Option<&rayon::ThreadPool>,
) -> usize {
    // ponytail: one-off profiling instrument for the v1.22.1
    // build-cliff investigation ("which stage dominates post-GEMM-fix").
    // Gated on an env var (not a GUC -- this is a diagnostic, not a
    // supported feature) so it costs nothing in the default path: a
    // few Instant::now() calls + a stderr eprintln per stage. No SQL
    // surface, no wire impact. Upgrade path if this proves generally
    // useful: promote to a real `turbovec.build_trace` GUC.
    let trace = std::env::var_os("TURBOVEC_BUILD_TRACE").is_some();
    let t_start = std::time::Instant::now();
    macro_rules! trace_stage {
        ($label:expr, $t0:expr) => {
            if trace {
                // Z6: report PRIVATE memory at each stage boundary, not just
                // wall time. Peak build memory was mis-attributed for three
                // sessions because the only signal was a process-wide total
                // (which also includes `shared_buffers`, inflating it). With
                // this line the 2M x 1024-d peak resolved immediately: 85 % of
                // it is resident when `1_train_kmeans` ends, BEFORE any
                // corpus streaming -- so the drain was never the problem.
                // See benches/results/z6_buildmem_20260922/FINDINGS.md.
                let priv_gib = std::fs::read_to_string("/proc/self/smaps_rollup")
                    .ok()
                    .and_then(|t| {
                        t.lines()
                            .find(|l| l.starts_with("Private_Dirty:"))
                            .and_then(|l| l.split_whitespace().nth(1))
                            .and_then(|v| v.parse::<u64>().ok())
                    })
                    .map_or(f64::NAN, |kb| (kb as f64) / 1048576.0);
                eprintln!(
                    "[turbovec build trace] {:<24} {:>8.3}s  private={:.2}GiB",
                    $label,
                    $t0.elapsed().as_secs_f64(),
                    priv_gib
                );
            }
        };
    }
    // The spill is the authoritative corpus now; its row count is
    // the number of distinct heap vectors seen.
    let spill = state
        .ivf_spill
        .take()
        .expect("ivf_build_and_write: spill not opened");
    let n_vectors = spill.rows;

    // Empty corpus: an IVF index over zero rows has no cells to
    // train, so it serves as a flat scan. Issue #1: mark it DEGRADED
    // (preserving the requested `lists`) rather than writing a silent
    // flat meta, so `turbovec.index_is_degraded()` and the scan
    // WARNING tell the operator to REINDEX once the table is loaded.
    // (The spill drops here, unlinking the temp file.)
    if n_vectors == 0 {
        relfile::write_full_empty_ivf_degraded(
            index_relation,
            bit_width,
            dim as u32,
            1,
            state.lists as u32,
        );
        return 0;
    }

    // `lists` can exceed the corpus size; cap it so we never train
    // more centroids than we have points (k-means handles n < k, but
    // an over-large nlist wastes cells). Keep at least 1.
    let lists = state.lists.min(n_vectors).max(1);

    let rotation = state
        .ivf_rotation
        .take()
        .expect("ivf_build_and_write: rotation matrix not built");

    // 1. Train coarse centroids on the (rotated) reservoir sample.
    //    Deterministic: seeded k-means++ + Lloyd's (see ivf.rs).
    let mut sample = std::mem::take(&mut state.ivf_sample);
    let sample_count = state.ivf_sample_count;
    // The reservoir stored NORMALISED-but-unrotated rows (the per-row
    // scalar rotation was the build cliff, ~85% of the build). Rotate
    // the whole sample into clustering space now, in ONE parallel BLAS
    // GEMM -- byte-identical to the old per-row scalar rotation
    // (gated by `rotate_corpus_bit_identical_across_pool_sizes`), but
    // O(sample_count) parallel GEMM instead of O(kept rows) scalar
    // O(dim^2) rotations. `sample` is exactly `sample_count * dim`.
    if sample_count > 0 {
        // Z6: `rotate_corpus_into` is a GEMM with `Parallelism::Rayon(0)`,
        // so its internal tiling -- and therefore its floating-point
        // reduction order -- depends on the ROW COUNT `m`. Rotating the
        // reservoir in row-blocks is therefore NOT bit-identical to rotating
        // it whole: `rotate_corpus_is_not_row_block_shape_invariant` records this; CI caught it
        // at rows_per=1, which is exactly why the guard was written before
        // the optimisation was trusted.
        //
        // So the shape must stay fixed. What we CAN remove is the full
        // `sample.clone()`: allocate the destination once, rotate
        // whole-array into it, then swap. That is still two buffers live at
        // the peak, but it drops the clone's memcpy and makes the ownership
        // obvious. The real reservoir-memory win has to come from shrinking
        // the sample cap (`ivf_sample_cap`), not from reshaping the GEMM.
        let mut rotated = vec![0.0f32; sample_count * dim];
        {
            let src = &sample;
            let dst = &mut rotated;
            super::build_pool::install(build_pool, || {
                ivf::rotate_corpus_into(src, &rotation, sample_count, dim, dst)
            });
        }
        sample = rotated;
    }
    if trace {
        eprintln!(
            "[turbovec build trace]   train_kmeans: sample_count={sample_count} lists={lists} dim={dim} pool_threads={}",
            build_pool.map_or(1, |p| p.current_num_threads())
        );
    }
    // Z6: report memory AT DRAIN ENTRY, before any training.
    //
    // `trace_stage!` reports CUMULATIVE process private memory, not a
    // per-stage delta. Without this marker the first stage
    // (`1_train_kmeans`) appears to account for everything allocated since
    // `ambuild` began -- including the whole scan that wrote the spill and
    // filled the reservoir. That misattribution sent one investigation at
    // `train_kmeans` when the memory may have been resident before it ran.
    // See benches/results/z6_buildmem_20260922/FINDINGS.md.
    trace_stage!("0_at_drain_entry", t_start);

    let t0 = std::time::Instant::now();
    // P0 (managed-PG readiness): poll at each build-stage boundary.
    // No buffer lock is held between stages. This makes a large
    // `CREATE INDEX` cancellable at stage granularity (k-means /
    // assign-sweep / encode / persist); coarse training itself polls
    // `cancel_requested` once per Lloyd iteration / e-means batch.
    pg_sys::check_for_interrupts!();
    // Read the trainer GUCs on the BACKEND thread (GucSetting::get must
    // not run on a rayon worker; see guc.rs). e-means is the default.
    let trainer = ivf_trainer_from_guc();
    let model = super::build_pool::install(build_pool, || {
        ivf::train_kmeans_cancellable(
            &sample,
            sample_count,
            lists,
            dim,
            trainer,
            &cancel_requested,
        )
    });
    let model = model.unwrap_or_else(raise_pending_interrupt);
    drop(sample);
    trace_stage!("1_train_kmeans", t0);

    // 2. Assign every vector to its nearest centroid in a STREAMED
    //    sweep over the disk spill. We read row-blocks (bounded by
    //    maintenance_work_mem), GEMM-rotate + GEMM-assign each block,
    //    and keep ONLY the per-row cell-id assignment array
    //    (`Vec<Vec<u32>>`, ~tiny) -- never a corpus copy. The spill
    //    stores the already-(optionally-)normalised vectors the heap
    //    scan wrote; we re-normalise each block exactly as the
    //    in-RAM path did (idempotent when normalise_on_insert is on,
    //    and matching the old `flat` re-normalise when it's off) so
    //    the assignment space is byte-identical.
    let block_rows = ivf_assign_block_rows(dim);
    // IVF-4a: soft assignment when assign_dups > 1. Cap at lists.
    let assign_dups = state.assign_dups.clamp(1, lists);
    // Per-vector cell lists (nearest-first, length 1..=assign_dups).
    // For single assignment (assign_dups == 1) each inner vec has
    // exactly one cell, so the downstream soft permutation reduces to
    // the single permutation bit-for-bit (verified by
    // ivf_build_permutation_soft_expands_duplicates's M=1 case).
    pg_sys::check_for_interrupts!(); // stage boundary; no lock held
    let t0 = std::time::Instant::now();
    let assignments: Vec<Vec<u32>> = {
        let mut assignments: Vec<Vec<u32>> = Vec::with_capacity(n_vectors);
        // Reused per-block scratch: spill-read block + id sink (ids
        // discarded in pass 2). The normalise/rotate scratch is now
        // per-chunk thread-local inside the parallel map (below).
        let mut raw_block = vec![0.0f32; block_rows * dim];
        let mut id_sink = vec![0u64; block_rows];
        let mut start = 0usize;
        while start < n_vectors {
            let rows = (n_vectors - start).min(block_rows);
            // Sequential read of this block straight from the spill.
            // Done on THIS thread (BufFile is not thread-safe and
            // `*mut BufFile` is not Send), outside the pool.
            spill.read_block(
                start,
                rows,
                &mut id_sink[..rows],
                &mut raw_block[..rows * dim],
            );
            // The parallel kernels (normalise -> rotate GEMM ->
            // batched assign) run on the bounded build pool; their
            // inputs are plain `&[f32]` (Send), so the spill never
            // crosses into the pool.
            let raw = &raw_block[..rows * dim];
            let model_centroids = &model.centroids;
            let rotation_ref = &rotation;
            // Row-blocked PARALLEL normalise -> rotate -> assign on the
            // build pool. Every row is independent (normalise is
            // per-row; rotate is out[i] = norm[i] @ R^T with no
            // cross-row reduction; batched_assign_soft's cross term is
            // corpus @ C^T with a per-row candidate pick). Slicing the
            // block into row-chunks, processing each chunk on its own
            // thread, and concatenating in row order is BIT-IDENTICAL
            // to the serial path (per-chunk GEMMs stay
            // Parallelism::None; parallelism is ACROSS chunks, so no
            // single output element changes). This fixes the high-dim
            // build cliff (at 960-d the normalise/rotate/assign ran
            // single-threaded on a many-core box). Byte-identity is
            // guarded by ivf_streaming_build_determinism_byte_identical.
            let par_chunk_rows = ivf_par_chunk_rows(dim);
            // Explicit, ordered chunk starts: rayon's indexed `collect`
            // preserves input order, so concatenating the per-chunk
            // assignment vecs reproduces exact row order.
            let chunk_starts: Vec<usize> = (0..rows).step_by(par_chunk_rows).collect();
            let block_assign: Vec<Vec<Vec<u32>>> = super::build_pool::install(build_pool, || {
                use rayon::prelude::*;
                chunk_starts
                    .par_iter()
                    .map(|&chunk_start| {
                        let chunk_rows = par_chunk_rows.min(rows - chunk_start);
                        let chunk_raw = &raw[chunk_start * dim..(chunk_start + chunk_rows) * dim];
                        // Per-chunk thread-local scratch (no sharing).
                        let mut norm = vec![0.0f32; chunk_rows * dim];
                        let mut rot = vec![0.0f32; chunk_rows * dim];
                        for r in 0..chunk_rows {
                            let src = &chunk_raw[r * dim..(r + 1) * dim];
                            kernels::normalise_into(&mut norm[r * dim..(r + 1) * dim], src);
                        }
                        ivf::rotate_corpus_into(&norm, rotation_ref, chunk_rows, dim, &mut rot);
                        ivf::batched_assign_soft(
                            &rot,
                            model_centroids,
                            chunk_rows,
                            lists,
                            dim,
                            assign_dups,
                        )
                    })
                    .collect()
            });
            // Concatenate in chunk order, then per-vector order.
            for chunk in block_assign {
                assignments.extend(chunk);
            }
            start += rows;
        }
        assignments
    };
    trace_stage!("2_assign_sweep", t0);

    // 3. Stable cell-contiguous permutation + cell directory. With
    //    soft assignment a vector's old index appears once per cell
    //    it landed in, so `permutation` is non-injective and the
    //    directory partitions the EXPANDED slot count (>= n_vectors).
    let t0 = std::time::Instant::now();
    let (permutation, directory) = ivf::build_permutation_soft(&assignments, lists);
    let n_slots = permutation.len();
    debug_assert!(directory.validate_partition(n_slots as u64).is_ok());
    debug_assert!(n_slots >= n_vectors, "soft expansion never shrinks");
    drop(assignments);
    trace_stage!("3_build_permutation", t0);

    // 4 + 5. Build `perm_ids` (the real external ids in cell order,
    //    with soft-assign duplicates) from the spill's id column, and
    //    feed the quantizer in cell order by re-reading the spill at
    //    the permuted offsets in bounded chunks. We NEVER materialise
    //    `perm_flat` whole: only one `chunk_rows`-row block of
    //    cell-ordered vectors is resident at a time. `add_with_ids`
    //    is incremental and order-preserving, so feeding the slots in
    //    contiguous chunks (synthetic ids start_slot..start_slot+rows)
    //    produces byte-identical packed_codes/scales to one big add.
    //
    //    CRITICAL: `IdMapIndex::add_with_ids` enforces UNIQUE ids, but
    //    soft assignment puts a boundary vector's real id in multiple
    //    slots. So we feed SYNTHETIC unique slot-ids (0..n_slots) and
    //    persist the REAL external ids (`perm_ids`, with duplicates)
    //    into the relfile ids chain separately (below). The scan maps
    //    slots through the persisted real ids and dedups returned
    //    TIDs across probed cells. For assign_dups == 1 perm_ids has
    //    no duplicates, behaviour-identical to before.
    let mut perm_ids = vec![0u64; n_slots];
    let mut idx = IdMapIndex::new(dim, bit_width as usize)
        .expect("turbovec ambuild (ivf): invalid (dim, bit_width)");
    // Bounded cell-order read chunk for the streamed feed: same
    // sizing as the assign block (mwm-bounded). One chunk of f32
    // (chunk_rows * dim * 4) + the growing QUANTIZED packed_codes
    // are the only large RAM terms; the full f32 corpus stays on the
    // spill.
    //
    // DETERMINISM / chunk-invariance: turbovec locks the TQ+
    // per-coord calibration on the FIRST `add_with_ids` batch (it
    // fits empirical quantiles over that batch, then reuses them for
    // all later adds). So the first batch's *size* is part of the
    // on-disk bytes. To keep the relfile byte-identical regardless of
    // `maintenance_work_mem`, we prime calibration with a FIXED-size
    // cell-ordered prefix (`IVF_CALIB_ROWS`, independent of mwm) as
    // the first add, then stream the remainder in mwm-bounded chunks.
    // The prefix is deterministic (cell-order + stable sort), so the
    // calibration is a fixed function of (table, lists, assign_dups)
    // alone -- not of the chunk size. The calibration buffer is
    // bounded (IVF_CALIB_ROWS * dim * 4).
    //
    // `IVF_CALIB_ROWS` is comfortably above turbovec's
    // `TQPLUS_MIN_SAMPLES` (1000), so the prefix yields a stable
    // calibration; capped so the priming buffer stays small even at
    // large dim.
    const IVF_CALIB_ROWS: usize = 16 * 1024;
    let chunk_rows = block_rows;
    let calib_rows = IVF_CALIB_ROWS.min(n_slots);
    // First buffer must hold the larger of the calibration prefix and
    // a normal stream chunk.
    let first_cap = calib_rows.max(chunk_rows);
    pg_sys::check_for_interrupts!(); // stage boundary; no lock held
    let t0 = std::time::Instant::now();
    {
        let mut chunk_flat = vec![0.0f32; first_cap * dim];
        let mut chunk_ids = vec![0u64; first_cap];
        let mut new_slot = 0usize;
        while new_slot < n_slots {
            // First batch is the fixed calibration prefix; subsequent
            // batches are mwm-bounded stream chunks.
            let want = if new_slot == 0 {
                calib_rows
            } else {
                chunk_rows
            };
            let rows = (n_slots - new_slot).min(want);
            // Random-access reads of this chunk's cell-ordered
            // vectors + real ids from the spill, on THIS thread.
            for r in 0..rows {
                let old_idx = permutation[new_slot + r] as usize;
                let mut id = 0u64;
                spill.read_one(old_idx, &mut id, &mut chunk_flat[r * dim..(r + 1) * dim]);
                perm_ids[new_slot + r] = id;
                // Synthetic contiguous slot id for the IdMapIndex.
                chunk_ids[r] = (new_slot + r) as u64;
            }
            // The encode fan-out runs on the bounded build pool; its
            // inputs are plain slices (Send).
            let flat_chunk = &chunk_flat[..rows * dim];
            let id_chunk = &chunk_ids[..rows];
            super::build_pool::install(build_pool, || {
                idx.add_with_ids(flat_chunk, id_chunk)
                    .expect("turbovec ambuild (ivf): add_with_ids failed");
            });
            new_slot += rows;
        }
    }
    trace_stage!("4_quantize_encode", t0);
    // The spill is no longer needed; drop it now (unlinks the temp
    // file) before the prepare_eager + write, freeing disk early.
    drop(spill);
    drop(permutation);

    let built = idx.slot_to_id().len();
    debug_assert_eq!(built, n_slots);

    pg_sys::check_for_interrupts!(); // stage boundary; no lock held
    let t0 = std::time::Instant::now();
    super::build_pool::install(build_pool, || idx.prepare());

    let prepared = relfile::PreparedParts {
        // wire v8: persist only the per-index TQ+ pair.
        tqplus_shift: idx.tqplus_shift(),
        tqplus_scale: idx.tqplus_scale(),
    };
    // Coarse centroids are already in the rotated space (trained on
    // rotated samples); persist as-is. The cell directory packs the
    // per-cell (code_offset, n_vectors) ranges.
    let cell_dir_bytes = directory.encode();
    let ivf_parts = relfile::IvfParts {
        lists: lists as u32,
        coarse_centroids: &model.centroids,
        cell_dir_bytes: &cell_dir_bytes,
        colbert: state.colbert,
    };
    relfile::write_full_with_prepared_ivf(
        index_relation,
        bit_width,
        dim as u32,
        // The persisted codes/scales/ids/slot_to_id are all n_slots
        // long (>= distinct n_vectors under soft assignment); the
        // meta's n_vectors field is the on-disk row count the scan
        // validates against, so it must be n_slots.
        n_slots as u64,
        idx.packed_codes(),
        idx.scales(),
        // Real external ids (with duplicates for soft-assigned
        // boundary vectors), NOT idx.slot_to_id() (which is the
        // synthetic 0..n_slots). This is the authoritative
        // slot -> external-id table the scan maps through.
        &perm_ids,
        1,
        prepared,
        ivf_parts,
    );
    trace_stage!("5_prepare_and_persist", t0);
    trace_stage!("TOTAL", t_start);

    built
}

/// Phase G-2a graph build finisher (`WITH (graph = true)`). Streams
/// the spilled corpus back into ONE resident row-major f32 buffer
/// (Phase G-2's RAM-resident design — the graph kind explicitly
/// trades pure out-of-core for HNSW-matching latency), quantizes it via the EXISTING
/// `IdMapIndex::add_with_ids` path (a graph node's vector storage is
/// IDENTICAL to a flat index's row — no new encode path), builds the
/// Vamana adjacency over the SAME resident buffer
/// (`graph::build_vamana`), and persists codes/scales/ids + the
/// adjacency chain via [`relfile::write_full_with_prepared_graph`].
///
/// Unlike the IVF build, this does NOT stream the quantize step in
/// small chunks: `build_vamana` itself needs the whole corpus
/// resident (per-node greedy search touches arbitrary rows), so
/// there is no memory-bound win to chasing a chunked quantize once
/// that buffer already has to exist. `ambuild`'s existing streamed
/// HEAP SCAN (into the spill) is what Phase W-style memory bounding
/// still buys us: the spill, not a second RAM copy, is what's built
/// up during the scan.
///
/// Returns the number of vectors written. Consumes `state.ivf_spill`.
///
/// # Safety
///
/// `index_relation` is a valid, exclusively-held index relation
/// (ambuild holds it for the whole build).
/// 1-bit sign-BQ build (`WITH (bit_width = 1)`).
///
/// Bypasses `IdMapIndex` entirely: turbovec hard-rejects `bit_width < 2`
/// in both constructors, so 1-bit is a distinct scheme (sign binary
/// quantization) rather than TurboQuant-at-1-bit. See
/// `docs/ONEBIT_BQ.md` for why, and `onebit.rs` for the primitives.
///
/// Steps: read the spilled corpus back resident, compute the per-dim
/// corpus mean, centre each vector by it, take sign bits. The centring is
/// the load-bearing part -- the naive sign-at-zero rule sets every bit on
/// dense-positive data (GIST measured R@10 = 0.0), so the mean is
/// persisted and applied to queries too.
unsafe fn bq_build_and_write(
    index_relation: pg_sys::Relation,
    state: &mut BuildState,
    dim: usize,
) -> usize {
    use crate::index::onebit;

    let spill = state
        .ivf_spill
        .take()
        .expect("bq_build_and_write: spill not opened");
    let n_vectors = spill.rows;
    if n_vectors == 0 {
        // Empty build: a BQ-shaped meta page with no chains, so later
        // inserts have stable state to extend.
        relfile::write_full_bq(index_relation, dim as u32, 0, &[], &[], &[], 1);
        return 0;
    }

    pg_sys::check_for_interrupts!(); // stage boundary; no lock held
    let mut flat = vec![0.0f32; n_vectors * dim];
    let mut ids = vec![0u64; n_vectors];
    spill.read_block(0, n_vectors, &mut ids, &mut flat);
    drop(spill);

    let mean = onebit::corpus_mean(&flat, dim);
    let stride = onebit::codes_stride(dim);
    let mut centered_all = Vec::with_capacity(n_vectors * dim);
    for row in flat.chunks_exact(dim) {
        centered_all.extend_from_slice(&onebit::center(row, &mean));
    }
    drop(flat);

    // The footgun guard, checked on the CENTERED corpus -- which is the
    // only meaningful place to check it. A dense-positive corpus IS
    // degenerate raw (every sign bit is 1) but is perfectly indexable
    // after centering, which is the whole point of persisting the mean;
    // checking raw data here would reject exactly the corpora this
    // feature exists to handle. What genuinely cannot be indexed is a
    // corpus still collapsed AFTER centering (constant or
    // near-constant): every code is identical, Hamming is uniformly 0,
    // and the index would silently return arbitrary rows.
    pg_sys::check_for_interrupts!(); // stage boundary; no lock held
    if onebit::is_degenerate(&centered_all, dim) {
        error!(
            "turbovec: bit_width = 1 (binary quantization) cannot index this corpus -- \
             every vector has the same sign pattern even after mean-centering, so Hamming \
             distance carries no signal (a constant or near-constant corpus). \
             Use bit_width = 2, 3, or 4 instead."
        );
    }

    let mut codes = Vec::with_capacity(n_vectors * stride);
    for centered in centered_all.chunks_exact(dim) {
        codes.extend_from_slice(&onebit::pack_signs(centered));
    }
    debug_assert_eq!(codes.len(), n_vectors * stride);
    drop(centered_all);

    pg_sys::check_for_interrupts!(); // stage boundary; no lock held
    relfile::write_full_bq(
        index_relation,
        dim as u32,
        n_vectors as u64,
        &codes,
        &ids,
        &mean,
        1,
    );
    n_vectors
}

/// IVF + 1-bit sign-BQ build (`WITH (lists = N, bit_width = 1)`).
///
/// Composes the two: train coarse centroids on the bounded reservoir
/// sample, assign every vector to its cell(s) in a streamed sweep over
/// the disk spill, compute the stable cell-contiguous permutation, then
/// pack SIGN CODES in cell order. Persists the cell-contiguous codes +
/// ids + the corpus mean + the coarse centroids + the cell directory.
/// The scan probes only `turbovec.probes` cells and runs Hamming within
/// them (`cache::BqIndex::search_masked`).
///
/// ## Two deliberate differences from [`ivf_build_and_write`]
///
/// 1. **No rotation.** A TurboQuant IVF index trains its cells in the
///    ROTATED space because that is the space its per-vector fine
///    quantizer encodes in, and the coarse and fine spaces must agree. A
///    BQ index has no rotated fine space — its code is the sign of the
///    centred raw coordinate — so rotating would be pure cost (an
///    O(dim^2) materialize + a GEMM per block + a `rotate_query` per
///    scan) with nothing to align to. Cells therefore live in the raw
///    L2-normalised space, and `scan::ivf_setup_and_search` skips the
///    rotation for a BQ handle to match. `state.ivf_rotation` is never
///    built for this path (see the two sites in `ambuild` /
///    `build_callback`).
/// 2. **No `IdMapIndex`.** turbovec hard-rejects `bit_width < 2`, so
///    there is no quantizer to feed and no synthetic-slot-id dance: the
///    persisted ids ARE `perm_ids` (with soft-assign duplicates), and the
///    codes come straight from `onebit::pack_signs`.
///
/// The corpus mean is accumulated during the assign sweep (free — the
/// same blocks are already resident) over the spill in SPILL order, so it
/// is BIT-IDENTICAL to what `bq_build_and_write` would compute for the
/// same corpus: the cell permutation cannot change the mean.
///
/// Returns the number of SLOTS written (`>= n_vectors` under soft
/// assignment). Consumes `state.ivf_spill` and `state.ivf_sample`.
///
/// # Safety
/// `index_relation` is a valid, exclusively-held index relation.
unsafe fn bq_ivf_build_and_write(
    index_relation: pg_sys::Relation,
    state: &mut BuildState,
    dim: usize,
    build_pool: Option<&rayon::ThreadPool>,
) -> usize {
    use crate::index::onebit;

    let spill = state
        .ivf_spill
        .take()
        .expect("bq_ivf_build_and_write: spill not opened");
    let n_vectors = spill.rows;
    if n_vectors == 0 {
        // Empty IVF+BQ build: no cells over zero rows. Issue #1: mark
        // DEGRADED (preserving `lists`) rather than a silent flat-BQ
        // meta, so the operator-facing degradation signals fire and
        // later inserts still have stable state to extend.
        relfile::write_full_empty_bq_ivf_degraded(
            index_relation,
            dim as u32,
            1,
            state.lists as u32,
        );
        return 0;
    }

    // Never train more centroids than we have points.
    let lists = state.lists.min(n_vectors).max(1);
    let assign_dups = state.assign_dups.clamp(1, lists);

    // 1. Train coarse centroids on the reservoir sample. The reservoir
    //    stored L2-NORMALISED, UNROTATED rows (`ivf_reservoir_push`), and
    //    unlike the TurboQuant path we do NOT rotate them — see the doc
    //    comment. Deterministic: seeded k-means++ + Lloyd's.
    let sample = std::mem::take(&mut state.ivf_sample);
    let sample_count = state.ivf_sample_count;
    pg_sys::check_for_interrupts!(); // stage boundary; no lock held
    let trainer = ivf_trainer_from_guc();
    let model = super::build_pool::install(build_pool, || {
        ivf::train_kmeans_cancellable(
            &sample,
            sample_count,
            lists,
            dim,
            trainer,
            &cancel_requested,
        )
    });
    let model = model.unwrap_or_else(raise_pending_interrupt);
    drop(sample);

    // 2. Streamed assign sweep + corpus-mean accumulation in ONE pass.
    //    Only a bounded row-block is resident; the corpus lives on the
    //    spill. The mean is accumulated from the SPILLED values (which is
    //    what the codes are taken relative to), while the ASSIGNMENT uses
    //    the always-L2-normalised block — exactly the split the
    //    TurboQuant IVF path uses, and what the scan mirrors (the coarse
    //    probe always normalises; the query centring follows the
    //    `normalize_on_insert` GUC).
    let block_rows = ivf_assign_block_rows(dim);
    pg_sys::check_for_interrupts!(); // stage boundary; no lock held
    let mut mean_sums = vec![0.0f64; dim];
    let assignments: Vec<Vec<u32>> = {
        let mut assignments: Vec<Vec<u32>> = Vec::with_capacity(n_vectors);
        let mut raw_block = vec![0.0f32; block_rows * dim];
        let mut id_sink = vec![0u64; block_rows];
        let mut start = 0usize;
        while start < n_vectors {
            let rows = (n_vectors - start).min(block_rows);
            spill.read_block(
                start,
                rows,
                &mut id_sink[..rows],
                &mut raw_block[..rows * dim],
            );
            let raw = &raw_block[..rows * dim];
            // Mean: accumulate in spill order so the result is
            // bit-identical to the flat BQ build's whole-corpus mean.
            onebit::accumulate_sums(&mut mean_sums, raw, dim);
            let model_centroids = &model.centroids;
            let par_chunk_rows = ivf_par_chunk_rows(dim);
            let chunk_starts: Vec<usize> = (0..rows).step_by(par_chunk_rows).collect();
            let block_assign: Vec<Vec<Vec<u32>>> = super::build_pool::install(build_pool, || {
                use rayon::prelude::*;
                chunk_starts
                    .par_iter()
                    .map(|&chunk_start| {
                        let chunk_rows = par_chunk_rows.min(rows - chunk_start);
                        let chunk_raw = &raw[chunk_start * dim..(chunk_start + chunk_rows) * dim];
                        let mut norm = vec![0.0f32; chunk_rows * dim];
                        for r in 0..chunk_rows {
                            let src = &chunk_raw[r * dim..(r + 1) * dim];
                            kernels::normalise_into(&mut norm[r * dim..(r + 1) * dim], src);
                        }
                        // No rotation: cells live in the normalised space.
                        ivf::batched_assign_soft(
                            &norm,
                            model_centroids,
                            chunk_rows,
                            lists,
                            dim,
                            assign_dups,
                        )
                    })
                    .collect()
            });
            for chunk in block_assign {
                assignments.extend(chunk);
            }
            start += rows;
        }
        assignments
    };
    let mean = onebit::finish_mean(&mean_sums, n_vectors);

    // 3. Stable cell-contiguous permutation + cell directory.
    pg_sys::check_for_interrupts!(); // stage boundary; no lock held
    let (permutation, directory) = ivf::build_permutation_soft(&assignments, lists);
    let n_slots = permutation.len();
    debug_assert!(directory.validate_partition(n_slots as u64).is_ok());
    debug_assert!(n_slots >= n_vectors, "soft expansion never shrinks");
    drop(assignments);

    // 4. Pack sign codes in CELL ORDER, streaming the permuted reads back
    //    off the spill in bounded chunks. Only the codes buffer
    //    (`n_slots * dim/8`) and one chunk of f32 are resident; the codes
    //    buffer is the thing we must persist regardless.
    let stride = onebit::codes_stride(dim);
    pg_sys::check_for_interrupts!(); // stage boundary; no lock held
    let mut codes = Vec::with_capacity(n_slots * stride);
    let mut perm_ids = vec![0u64; n_slots];
    {
        let chunk_rows = block_rows;
        let mut chunk_flat = vec![0.0f32; chunk_rows * dim];
        let mut slot = 0usize;
        while slot < n_slots {
            let rows = (n_slots - slot).min(chunk_rows);
            for r in 0..rows {
                let old_idx = permutation[slot + r] as usize;
                let mut id = 0u64;
                spill.read_one(old_idx, &mut id, &mut chunk_flat[r * dim..(r + 1) * dim]);
                perm_ids[slot + r] = id;
            }
            for r in 0..rows {
                let centered = onebit::center(&chunk_flat[r * dim..(r + 1) * dim], &mean);
                codes.extend_from_slice(&onebit::pack_signs(&centered));
            }
            slot += rows;
        }
    }
    debug_assert_eq!(codes.len(), n_slots * stride);
    drop(spill);
    drop(permutation);

    // The footgun guard, on the PACKED codes (the streamable form — this
    // path never has the whole centered f32 corpus resident). Exactly
    // equivalent to `is_degenerate` on the centered corpus, since
    // `pack_signs` is a per-row pure function. See `bq_build_and_write`
    // for why the check must be on the CENTERED data.
    pg_sys::check_for_interrupts!(); // stage boundary; no lock held
    if onebit::codes_are_degenerate(&codes, stride, n_slots) {
        error!(
            "turbovec: bit_width = 1 (binary quantization) cannot index this corpus -- \
             every vector has the same sign pattern even after mean-centering, so Hamming \
             distance carries no signal (a constant or near-constant corpus). \
             Use bit_width = 2, 3, or 4 instead."
        );
    }

    let cell_dir_bytes = directory.encode();
    let ivf_parts = relfile::IvfParts {
        lists: lists as u32,
        // Coarse centroids are in the raw L2-normalised space (NOT
        // rotated) for a BQ index -- the scan's coarse probe must use the
        // same space. See the doc comment.
        coarse_centroids: &model.centroids,
        cell_dir_bytes: &cell_dir_bytes,
        // A ColBERT index is never 1-bit: `kind` carries one
        // discriminator and KIND_COLBERT / KIND_BQ are exclusive.
        colbert: false,
    };
    pg_sys::check_for_interrupts!(); // stage boundary; no lock held
    relfile::write_full_bq_ivf(
        index_relation,
        dim as u32,
        // The persisted codes/ids are n_slots long (>= distinct
        // n_vectors under soft assignment); the meta's n_vectors field is
        // the on-disk row count the scan validates against, so it must be
        // n_slots -- same convention as `ivf_build_and_write`.
        n_slots as u64,
        &codes,
        &perm_ids,
        &mean,
        1,
        ivf_parts,
    );
    n_slots
}

unsafe fn graph_build_and_write(
    index_relation: pg_sys::Relation,
    state: &mut BuildState,
    dim: usize,
    bit_width: u8,
    build_pool: Option<&rayon::ThreadPool>,
) -> usize {
    let spill = state
        .ivf_spill
        .take()
        .expect("graph_build_and_write: spill not opened");
    let n_vectors = spill.rows;

    // Empty corpus: write an empty (flat-shaped, kind = KIND_SINGLE)
    // meta page. There is no graph to navigate over zero rows, and a
    // reader never dereferences `has_graph()` for an empty index
    // regardless of `kind` -- but writing plain `write_full` keeps
    // this path identical to every other kind's empty-build case
    // (simplest correct behaviour, not a special graph-empty format).
    if n_vectors == 0 {
        relfile::write_full(index_relation, bit_width, dim as u32, 0, &[], &[], &[], 1);
        return 0;
    }

    // Read the WHOLE spill back into one resident row-major f32
    // buffer (Phase G-2's RAM-resident design) and the parallel real
    // external ids. Bounded by `n_vectors * dim * 4` bytes -- exactly
    // the corpus size the Vamana build needs resident regardless.
    //
    // FINDING#2 (v2.0.x): poll for interrupts at every graph-build
    // STAGE BOUNDARY, mirroring the flat/IVF path above
    // (`ivf_build_and_write`'s four `check_for_interrupts!()` calls).
    // Before this the graph build had ZERO polls, so a query-cancel or
    // `pg_terminate_backend` during a large `CREATE INDEX ... WITH
    // (graph = true)` could not take effect until the whole build
    // finished, and `pg_ctl stop -m fast` hung behind it (the rayon
    // workers of the partitioned build sit in a futex wait, which is
    // not itself interruptible).
    //
    // The polls are deliberately on the DRIVER thread, between stages,
    // and never inside a rayon worker: `check_for_interrupts!()`
    // longjmps, and a longjmp out of a rayon worker thread would
    // unwind past the pool's join point with the driver still parked
    // (and out of a non-PG thread, where the PG error stack does not
    // even belong). No buffer lock is held at any of these points.
    // Finer-grained polling inside `build_vamana`'s per-node loop needs
    // an interrupt callback threaded into the Postgres-free `graph`
    // module (same tracked follow-up the IVF Lloyd loop has); stage
    // granularity is the lock-free first increment and is what makes
    // the build cancellable.
    pg_sys::check_for_interrupts!(); // stage boundary; no lock held
    let mut flat = vec![0.0f32; n_vectors * dim];
    let mut ids = vec![0u64; n_vectors];
    spill.read_block(0, n_vectors, &mut ids, &mut flat);
    drop(spill);

    // Quantize via the EXISTING IdMapIndex path, fed with SYNTHETIC
    // contiguous slot ids (0..n_vectors) so `add_with_ids` accepts
    // the batch (a graph build never has duplicate slot ids the way
    // IVF soft-assignment does), then persist the REAL external ids
    // separately -- same split `ivf_build_and_write` uses for
    // soft-assign duplicates, kept here for symmetry even though a
    // graph build's slot ids and external ids happen to already be
    // in the same order (no permutation).
    pg_sys::check_for_interrupts!(); // stage boundary; no lock held
    let mut idx = IdMapIndex::new(dim, bit_width as usize)
        .expect("turbovec ambuild (graph): invalid (dim, bit_width)");
    let synthetic_ids: Vec<u64> = (0..n_vectors as u64).collect();
    super::build_pool::install(build_pool, || {
        idx.add_with_ids(&flat, &synthetic_ids)
            .expect("turbovec ambuild (graph): add_with_ids failed");
    });

    // Build the Vamana adjacency over the SAME resident buffer, in
    // the raw L2-normalised vector space (see the module doc on
    // `graph.rs` for why no rotation is needed here, unlike IVF).
    // Phase G-2d(a): pick the single-pass or the partitioned/merge
    // parallel build from `turbovec.graph_build_partitions` (auto
    // derives P from the corpus size + build-pool budget). Both emit
    // the identical on-disk CSR shape (no wire change); the
    // partitioned build is what lets the graph kind scale to millions
    // of rows (the single-pass build is inherently serial).
    pg_sys::check_for_interrupts!(); // stage boundary; no lock held
    let partitions =
        crate::guc::graph_build_partitions(n_vectors, super::build_pool::resolve_pool_size());
    // FINDING#2: install the driver-thread interrupt hook so the
    // Postgres-free `graph` module can poll INSIDE the build too (every
    // 256 nodes of the serial pass, and at each stage boundary of the
    // partitioned pass). The guard uninstalls it when this scope ends.
    // `graph::check_interrupts` is a no-op on any thread without the
    // hook in its TLS, i.e. on every rayon worker, so the longjmp can
    // only ever happen on this (the backend's own) thread.
    let _interrupt_guard = graph::install_interrupt_hook(|| {
        pg_sys::check_for_interrupts!();
    });
    // Companion to the TLS hook above, for the PARALLEL build. The hook
    // is invisible to rayon workers by design (a worker must never
    // longjmp out of the pool) -- but that also meant the driver, parked
    // in rayon's `join` for the whole parallel phase, could not reach a
    // poll either: a `pg_cancel_backend()` on a 10M-node partitioned
    // build was measured ignored for >13 minutes with 32 threads at 100%
    // CPU while `pg_stat_activity` showed `wait_event = NULL` (it looked
    // idle). This installs a cheap, thread-safe predicate the WORKERS can
    // consult so they stop producing work at their next safe point; the
    // driver then raises the real error at its own poll once the phase
    // collapses. `graph` stays Postgres-free -- only this closure touches
    // pg_sys, and it only READS PG's sig_atomic_t pending-interrupt
    // globals (exactly what that type is for), never calling a PG API.
    let _abort_guard = graph::install_abort_predicate(cancel_requested);
    let (adjacency, entry_point) = super::build_pool::install(build_pool, || {
        if partitions <= 1 {
            graph::build_vamana(&flat, n_vectors, dim)
        } else {
            graph::build_vamana_partitioned(&flat, n_vectors, dim, partitions)
        }
    });
    // The parallel phase may have bailed early on a pending cancel (the
    // workers cannot raise). Now that we are back on the backend thread,
    // honour it here -- this longjmps out of the build with PG's own
    // cancel/terminate error rather than persisting a half-built graph.
    pg_sys::check_for_interrupts!();
    drop(flat);

    pg_sys::check_for_interrupts!(); // stage boundary; no lock held
    super::build_pool::install(build_pool, || idx.prepare());

    let prepared = relfile::PreparedParts {
        // wire v8: persist only the per-index TQ+ pair.
        tqplus_shift: idx.tqplus_shift(),
        tqplus_scale: idx.tqplus_scale(),
    };
    let offsets_bytes = adjacency.encode_offsets();
    let neighbors_bytes = adjacency.encode_neighbors();
    let graph_parts = relfile::GraphParts {
        offsets_bytes: &offsets_bytes,
        neighbors_bytes: &neighbors_bytes,
        entry_point,
    };
    // Last stage boundary before the (lock-taking) persist: after this
    // point `write_full_with_prepared_graph` holds the relfile rewrite
    // lock and polls its own interrupts per GenericXLog batch inside
    // `write_chain_at`, so a cancel here is the last one that costs
    // nothing.
    pg_sys::check_for_interrupts!(); // stage boundary; no lock held
    relfile::write_full_with_prepared_graph(
        index_relation,
        bit_width,
        dim as u32,
        n_vectors as u64,
        idx.packed_codes(),
        idx.scales(),
        &ids,
        1,
        prepared,
        graph_parts,
    );

    n_vectors
}

/// Phase F-2: ColBERT token-index unnest, called from
/// `build_callback` when `state.colbert`. Decodes the heap tuple's
/// `turbovec.vector[]` (the doc's per-token vectors), pins the dim
/// from the first token, lazily opens the rotation matrix + disk
/// spill (identical to the single-vector IVF first-row path), then
/// spills one record per token tagged with the doc's TID (`tid`,
/// repeated across all the doc's tokens) and reservoir-samples each
/// token for k-means. Tokens are processed in ARRAY ORDER, so the
/// on-disk token order is deterministic.
///
/// # Safety
/// `state` is the live `BuildState`; `datum` is the indexed
/// `vector[]` value for this tuple (non-NULL, checked by the caller).
unsafe fn colbert_build_callback(
    state: &mut BuildState,
    tid: pg_sys::ItemPointerData,
    datum: pg_sys::Datum,
    alive: bool,
) {
    let tokens: Vec<Vector> = <Vec<Option<Vector>> as pgrx::FromDatum>::from_datum(datum, false)
        .unwrap_or_default()
        .into_iter()
        .flatten()
        .filter(|t| t.dim() > 0)
        .collect();
    let Some(row_dim) = tokens.first().map(Vector::dim) else {
        return;
    };
    if !alive && tokens.iter().any(|t| t.dim() != row_dim) {
        state.skipped_dead = true;
        return;
    }
    if !state.accept(alive, row_dim) {
        return;
    }
    let id = pgrx::itemptr::item_pointer_to_u64(tid);
    for tok in &tokens {
        let row_dim = tok.dim();
        if row_dim % 8 != 0 {
            error!(
                "turbovec ambuild (colbert): token dim must be a multiple of 8 (got {})",
                row_dim
            );
        }
        match state.dim {
            Some(d) if d != row_dim => {
                error!(
                    "turbovec ambuild (colbert): dim mismatch — first token had dim {}, this token has {}",
                    d, row_dim
                );
            }
            None => {
                state.dim = Some(row_dim);
                state.idx = Some(
                    IdMapIndex::new(row_dim, state.bit_width)
                        .expect("turbovec ambuild (colbert): invalid (dim, bit_width)"),
                );
                state.chunk_rows = BuildState::compute_chunk_rows(row_dim);
                // A colbert index is always IVF (lists > 0), so open
                // the rotation matrix + disk spill on the first token,
                // exactly as the single-vector IVF path does.
                if state.ivf_rotation.is_none() {
                    state.ivf_rotation =
                        Some(crate::index::ivf::materialize_rotation_matrix(row_dim));
                    state.ivf_spill = Some(CorpusSpill::new_in(state.build_cxt, row_dim));
                }
            }
            _ => {}
        }
        let spill = state
            .ivf_spill
            .as_mut()
            .expect("turbovec ambuild (colbert): spill not opened before first token");
        if state.normalise {
            let mut buf = vec![0.0_f32; row_dim];
            kernels::normalise_into(&mut buf, tok.as_slice());
            spill.push(id, &buf);
        } else {
            spill.push(id, tok.as_slice());
        }
        // Reservoir sample the rotated, L2-normalised token (cells
        // live in the rotated unit-sphere space), regardless of the
        // normalise GUC — mirrors the single-vector IVF reservoir.
        state.ivf_reservoir_push(tok.as_slice(), row_dim);
    }
}

/// Per-tuple callback invoked by `index_build_range_scan`.
///
/// `tuple_is_alive` is false for a row that is deleted but still visible to
/// some older snapshot.  It is indexed all the same, or a transaction holding
/// that snapshot would miss the row; VACUUM removes the entry later.  The
/// exceptions are a row that does not fit (see [`BuildState::accept`]) and one
/// whose value is gone (see [`fetch_dead_value`]).
///
/// Z6: per-tuple memory-context wrapper around [`build_callback_inner`].
///
/// `Vector` is a `PostgresType` stored as CBOR, so `FromDatum::from_datum`
/// palloc's a decoded buffer for every row. With no context management those
/// buffers accumulated in the long-lived `ambuild` context: **12.07 GiB was
/// resident at drain entry** for 2M x 1024-d, of which only 1.38 GiB was the
/// k-means reservoir. The ~10.7 GiB remainder matches 2M x ~5125 B of CBOR
/// varlena (9.55 GiB) -- the entire corpus retained in decoded form, which
/// defeats the `CorpusSpill` whose whole purpose is to avoid that.
///
/// The inner callback has six early-return paths; doing the
/// switch/restore/reset inline would mean six chances to get it wrong. This
/// wrapper owns it in ONE place instead.
///
/// See `benches/results/z6_buildmem_20260922/FINDINGS.md`.
unsafe extern "C-unwind" fn build_callback(
    _index_relation: pg_sys::Relation,
    tid: pg_sys::ItemPointer,
    values: *mut pg_sys::Datum,
    isnull: *mut bool,
    tuple_is_alive: bool,
    state_ptr: *mut std::ffi::c_void,
) {
    let state = &mut *(state_ptr as *mut BuildState);
    let old_cxt = pg_sys::MemoryContextSwitchTo(state.per_tuple_cxt);
    build_callback_inner(tid, values, isnull, tuple_is_alive, state_ptr);
    pg_sys::MemoryContextSwitchTo(old_cxt);
    // O(1) on a context holding one row's worth of chunks.
    pg_sys::MemoryContextReset(state.per_tuple_cxt);
}

/// The value of a dead row, copied out of the TOAST table, or `None` if it is
/// no longer there.
///
/// The TOAST table is vacuumed on its own schedule, so the value can go while
/// the row itself still counts as recently dead.  By then no snapshot of this
/// database sees the row.
unsafe fn fetch_dead_value(datum: pg_sys::Datum) -> Option<pg_sys::Datum> {
    let value = datum.cast_mut_ptr::<pg_sys::varlena>();
    if !pgrx::varlena::varatt_is_1b_e(value) {
        return Some(datum);
    }
    // Only a subtransaction can recover from the error a missing value raises.
    let cxt = pg_sys::CurrentMemoryContext;
    let owner = pg_sys::CurrentResourceOwner;
    pg_sys::BeginInternalSubTransaction(std::ptr::null());
    pg_sys::MemoryContextSwitchTo(cxt);
    let fetched = PgTryBuilder::new(|| Some(pg_sys::pg_detoast_datum_packed(value)))
        .catch_when(PgSqlErrorCode::ERRCODE_DATA_CORRUPTED, |_| None)
        .execute();
    if fetched.is_some() {
        pg_sys::ReleaseCurrentSubTransaction();
    } else {
        pg_sys::RollbackAndReleaseCurrentSubTransaction();
    }
    pg_sys::MemoryContextSwitchTo(cxt);
    pg_sys::CurrentResourceOwner = owner;
    fetched.map(pg_sys::Datum::from)
}

unsafe fn build_callback_inner(
    tid: pg_sys::ItemPointer,
    values: *mut pg_sys::Datum,
    isnull: *mut bool,
    alive: bool,
    state_ptr: *mut std::ffi::c_void,
) {
    let state = &mut *(state_ptr as *mut BuildState);
    if *isnull {
        return;
    }
    let mut datum = *values;
    if !alive {
        let Some(fetched) = fetch_dead_value(datum) else {
            state.skipped_dead = true;
            return;
        };
        datum = fetched;
    }

    // Phase F-2: ColBERT token index. The indexed value is a
    // `turbovec.vector[]` (the doc's token arrays); unnest it into N
    // token slots, each tagged with THIS doc's TID (repeated). The
    // IVF soft-assign machinery already handles many-slots-one-id, so
    // we feed the spill one record per token with the doc TID as the
    // external id, and reservoir-sample each token for k-means. Token
    // order = array order (determinism). All other build state
    // (spill, sample, rotation) is shared with the single-vector IVF
    // path and was opened the same way.
    if state.colbert {
        colbert_build_callback(state, *tid, datum, alive);
        return;
    }

    let value: Option<Vector> = pgrx::FromDatum::from_datum(datum, false);
    let Some(value) = value else {
        return;
    };

    let row_dim = value.dim();
    if row_dim == 0 || !state.accept(alive, row_dim) {
        return;
    }
    if row_dim % 8 != 0 {
        error!(
            "turbovec ambuild: dim must be a multiple of 8 (got {})",
            row_dim
        );
    }
    match state.dim {
        Some(d) if d != row_dim => {
            error!(
                "turbovec ambuild: dim mismatch — first row had dim {}, this row has {}",
                d, row_dim
            );
        }
        None => {
            state.dim = Some(row_dim);
            // First non-NULL row pinning the dim. Lazily construct
            // the IdMapIndex and compute the chunk threshold now.
            // (Not for a 1-bit BQ build -- see the eager site above.)
            if !state.bq {
                state.idx = Some(
                    IdMapIndex::new(row_dim, state.bit_width)
                        .expect("turbovec ambuild: invalid (dim, bit_width) for IdMapIndex::new"),
                );
            }
            state.chunk_rows = BuildState::compute_chunk_rows(row_dim);
            // IVF / graph / 1-bit BQ: open the disk spill now that the
            // record stride (8 + dim*4) is known. Mirrors the eager
            // (dim-pinned-by-reloptions) site in `ambuild`.
            if (state.lists > 0 || state.graph || state.bq) && state.ivf_spill.is_none() {
                state.ivf_spill = Some(CorpusSpill::new_in(state.build_cxt, row_dim));
            }
            // The IVF rotation matrix puts reservoir samples in the
            // clustering space -- needed only for a TurboQuant IVF build.
            // A graph build works in the raw L2-normalised space (see the
            // module doc on `graph.rs`), and so does an IVF + 1-bit BQ
            // build (see `bq_ivf_build_and_write`).
            if state.lists > 0 && !state.bq && state.ivf_rotation.is_none() {
                state.ivf_rotation = Some(crate::index::ivf::materialize_rotation_matrix(row_dim));
            }
        }
        _ => {}
    }

    let id = pgrx::itemptr::item_pointer_to_u64(*tid);

    // IVF-1 build path (`lists > 0`): Phase B-4 spills each
    // (optionally normalised) vector + id to the disk-backed
    // `CorpusSpill` instead of accumulating the full f32 corpus in
    // RAM. We also reservoir-sample the ROTATED vector for k-means.
    // The train + streamed assign + cell-order quantize + IVF persist
    // happens at end-of-scan in `ambuild` -> `ivf_build_and_write`,
    // re-reading the spill in bounded chunks.
    if state.lists > 0 {
        let spill = state
            .ivf_spill
            .as_mut()
            .expect("turbovec ambuild (ivf): spill not opened before first row");
        if state.normalise {
            let mut buf = vec![0.0_f32; row_dim];
            kernels::normalise_into(&mut buf, value.as_slice());
            spill.push(id, &buf);
        } else {
            spill.push(id, value.as_slice());
        }
        // Reservoir sample always rotates the L2-normalised vector
        // (cells live in the rotated unit-sphere space, matching
        // turbovec's encode), regardless of the `normalise` GUC.
        state.ivf_reservoir_push(value.as_slice(), row_dim);
        return;
    }

    // Phase G-2a graph build path (`WITH (graph = true)`): same
    // streamed disk spill as IVF, no coarse sample / rotation. The
    // Vamana build + quantize-and-persist happens at end-of-scan in
    // `ambuild` -> `graph_build_and_write`.
    // A 1-bit sign-BQ build takes the SAME early return: it must see the
    // whole corpus before it can compute the mean it centres by, and it
    // never feeds `pending_ids`/`flush()` (which require an IdMapIndex a
    // BQ build deliberately does not construct).
    if state.graph || state.bq {
        let spill = state
            .ivf_spill
            .as_mut()
            .expect("turbovec ambuild (graph/1-bit): spill not opened before first row");
        if state.normalise {
            let mut buf = vec![0.0_f32; row_dim];
            kernels::normalise_into(&mut buf, value.as_slice());
            spill.push(id, &buf);
        } else {
            spill.push(id, value.as_slice());
        }
        return;
    }

    if state.normalise {
        let mut buf = vec![0.0_f32; row_dim];
        kernels::normalise_into(&mut buf, value.as_slice());
        state.pending_flat.extend_from_slice(&buf);
    } else {
        state.pending_flat.extend_from_slice(value.as_slice());
    }
    state.pending_ids.push(id);

    // Phase W: flush whenever the staging buffer reaches the
    // configured chunk size. Caps peak staging memory at
    // O(min(maintenance_work_mem, 1 GiB)) instead of
    // O(n_vectors * dim * 4 bytes).
    if state.pending_ids.len() >= state.chunk_rows {
        state.flush();
    }
}

/// `ambuildempty`: called only for **unlogged** indexes; PG uses
/// it to initialise the INIT fork (`INIT_FORKNUM`) so the index
/// can be reset after a crash. Logged indexes (the common case)
/// never invoke this callback — PG calls `ambuild` instead.
///
/// Phase L hardening (item 2): we allocate a single empty meta
/// page in `INIT_FORKNUM` and WAL-log it via `GenericXLog`.
/// After a crash PG copies the init fork over the main fork,
/// restoring the index to a known-empty state. This matches
/// pgvector's `HnswBuildEmpty` pattern.
#[pgrx::pg_guard]
pub(crate) unsafe extern "C-unwind" fn ambuildempty(index_relation: pg_sys::Relation) {
    let (bw, dim, _lists, _assign_dups, _graph) = options::read(index_relation);

    // Plan an empty layout. dim may be 0 if the user didn't
    // pin it via reloptions — the meta page records 0/0/0,
    // which our reader handles as "empty index".
    let dim_u32 = if dim > 0 { dim as u32 } else { 0 };
    if dim_u32 % 8 == 0 {
        // A 1-bit sign-BQ index must get a BQ-SHAPED meta page here, for the
        // same reason `ambuild`'s empty-heap path does: `plan` stamps
        // `kind = KIND_SINGLE`, and after a crash PG copies this init fork
        // over the main fork -- so the first `aminsert` would then take the
        // TurboQuant path, whose `IdMapIndex::new(dim, 1)` turbovec rejects.
        // (Latent since v2.6.0, reachable only for an UNLOGGED 1-bit index
        // after a crash, which is why no test caught it.)
        let mut meta = if bw == 1 {
            crate::index::page::MetaPageData::plan_bq(
                dim_u32, /*n_vectors=*/ 0, /*am_version=*/ 1,
            )
        } else {
            crate::index::page::MetaPageData::plan(
                bw as u8, dim_u32, /*n_vectors=*/ 0, /*am_version=*/ 1,
            )
        };
        // Issue #1: an empty IVF index (UNLOGGED init fork here) is a
        // silent flat scan; mark it degraded so the signal matches the
        // logged `ambuild` empty path (lists preserved, no chains).
        if _lists > 0 {
            meta.lists = _lists as u32;
            meta.ivf_degraded = true;
        }
        relfile::write_meta_in_fork(index_relation, pg_sys::ForkNumber::INIT_FORKNUM, &meta);
    }
    // If dim was supplied as a non-multiple-of-8 we silently
    // skip the init-fork write; the next ambuild will error
    // with a more informative message.
}

#[cfg(test)]
mod reservoir_tests {
    // Proves the v1.27.2 lazy-rotation refactor of `ivf_reservoir_push`
    // is byte-identical to the old eager version: the reservoir
    // selection depends only on the RNG stream + seen-count + cap, not
    // on the rotated values, so paying `rotate_unit` only for kept rows
    // yields the identical sample buffer. This is the correctness gate
    // for the fix that turns the O(n*dim^2) rotation into O(cap*dim^2).
    use rand::Rng;
    use rand_chacha::ChaCha8Rng;

    fn rotate(rotation: &[f32], unit: &[f32], dim: usize) -> Vec<f32> {
        let mut out = vec![0.0f32; dim];
        for (k, o) in out.iter_mut().enumerate() {
            let rrow = &rotation[k * dim..(k + 1) * dim];
            out_val(o, rrow, unit, dim);
        }
        out
    }
    fn out_val(o: &mut f32, rrow: &[f32], unit: &[f32], dim: usize) {
        let mut s = 0.0f32;
        for j in 0..dim {
            s += rrow[j] * unit[j];
        }
        *o = s;
    }

    // EAGER: rotate every row, then decide (the old code).
    fn eager(rows: &[Vec<f32>], rotation: &[f32], dim: usize, cap: usize, seed: u64) -> Vec<f32> {
        let mut rng = <ChaCha8Rng as rand::SeedableRng>::seed_from_u64(seed);
        let mut sample: Vec<f32> = Vec::new();
        let mut count = 0usize;
        let mut seen = 0u64;
        for raw in rows {
            let rotated = rotate(rotation, raw, dim); // always
            seen += 1;
            if count < cap {
                sample.extend_from_slice(&rotated);
                count += 1;
            } else {
                let j = rng.gen_range(0..seen);
                if (j as usize) < cap {
                    let base = (j as usize) * dim;
                    sample[base..base + dim].copy_from_slice(&rotated);
                }
            }
        }
        sample
    }

    // LAZY: decide first, rotate only on keep (an intermediate design).
    fn lazy(rows: &[Vec<f32>], rotation: &[f32], dim: usize, cap: usize, seed: u64) -> Vec<f32> {
        let mut rng = <ChaCha8Rng as rand::SeedableRng>::seed_from_u64(seed);
        let mut sample: Vec<f32> = Vec::new();
        let mut count = 0usize;
        let mut seen = 0u64;
        for raw in rows {
            seen += 1;
            if count < cap {
                let rotated = rotate(rotation, raw, dim);
                sample.extend_from_slice(&rotated);
                count += 1;
            } else {
                let j = rng.gen_range(0..seen); // draw first, unconditionally
                if (j as usize) < cap {
                    let rotated = rotate(rotation, raw, dim);
                    let base = (j as usize) * dim;
                    sample[base..base + dim].copy_from_slice(&rotated);
                }
            }
        }
        sample
    }

    // DEFERRED (the v1.27.3 production path): store the UNROTATED row
    // in the reservoir; batch-rotate the whole final sample once at
    // drain. Byte-identical to `eager`: same rows selected (RNG
    // unchanged), same rotation applied.
    fn deferred(
        rows: &[Vec<f32>],
        rotation: &[f32],
        dim: usize,
        cap: usize,
        seed: u64,
    ) -> Vec<f32> {
        let mut rng = <ChaCha8Rng as rand::SeedableRng>::seed_from_u64(seed);
        let mut sample: Vec<f32> = Vec::new();
        let mut count = 0usize;
        let mut seen = 0u64;
        for raw in rows {
            seen += 1;
            if count < cap {
                sample.extend_from_slice(raw); // store unrotated
                count += 1;
            } else {
                let j = rng.gen_range(0..seen);
                if (j as usize) < cap {
                    let base = (j as usize) * dim;
                    sample[base..base + dim].copy_from_slice(raw);
                }
            }
        }
        // Batch-rotate the whole sample at drain (models the GEMM: the
        // same per-row rotation, applied once each at the end).
        let mut out = vec![0.0f32; count * dim];
        for i in 0..count {
            let r = rotate(rotation, &sample[i * dim..(i + 1) * dim], dim);
            out[i * dim..(i + 1) * dim].copy_from_slice(&r);
        }
        out
    }

    #[test]
    fn lazy_rotation_is_byte_identical_to_eager() {
        let dim = 8usize;
        // deterministic rotation matrix + rows (unit vectors already;
        // the rotation is a pure linear map, exact-equality is fine).
        let rotation: Vec<f32> = (0..dim * dim)
            .map(|i| ((i % 7) as f32) * 0.125 - 0.5)
            .collect();
        for &(n, lists) in &[(50usize, 1usize), (500, 2), (5000, 4), (12345, 3)] {
            let cap = lists * 256 / 32; // small cap so replacement path is exercised
            let cap = cap.max(4);
            let rows: Vec<Vec<f32>> = (0..n)
                .map(|r| {
                    (0..dim)
                        .map(|d| (((r * 31 + d * 17) % 13) as f32) - 6.0)
                        .collect()
                })
                .collect();
            for &seed in &[1u64, 42, 999999] {
                let e = eager(&rows, &rotation, dim, cap, seed);
                let l = lazy(&rows, &rotation, dim, cap, seed);
                assert_eq!(
                    e.len(),
                    l.len(),
                    "sample length differs n={n} cap={cap} seed={seed}"
                );
                assert_eq!(
                    e.iter().map(|f| f.to_bits()).collect::<Vec<_>>(),
                    l.iter().map(|f| f.to_bits()).collect::<Vec<_>>(),
                    "eager vs lazy reservoir sample differs n={n} cap={cap} seed={seed}"
                );
            }
        }
    }

    /// The v1.27.3 build-cliff fix: the reservoir stores UNROTATED
    /// rows and the whole sample is rotated once at drain via a
    /// parallel GEMM (`ivf::rotate_corpus_into`). This gate proves the
    /// deferred/batched rotation yields a byte-identical sample to the
    /// original rotate-every-row-in-push path -- the rows selected are
    /// RNG-determined (value-independent), so the same rows get the
    /// same rotation, just applied once at the end instead of per push.
    #[test]
    fn deferred_batch_rotation_is_byte_identical_to_eager() {
        let dim = 8usize;
        let rotation: Vec<f32> = (0..dim * dim)
            .map(|i| ((i % 7) as f32) * 0.125 - 0.5)
            .collect();
        for &(n, lists) in &[(50usize, 1usize), (500, 2), (5000, 4), (12345, 3)] {
            let cap = (lists * 256 / 32).max(4);
            let rows: Vec<Vec<f32>> = (0..n)
                .map(|r| {
                    (0..dim)
                        .map(|d| (((r * 31 + d * 17) % 13) as f32) - 6.0)
                        .collect()
                })
                .collect();
            for &seed in &[1u64, 42, 999999] {
                let e = eager(&rows, &rotation, dim, cap, seed);
                let d = deferred(&rows, &rotation, dim, cap, seed);
                assert_eq!(
                    e.iter().map(|f| f.to_bits()).collect::<Vec<_>>(),
                    d.iter().map(|f| f.to_bits()).collect::<Vec<_>>(),
                    "eager vs deferred-batch reservoir sample differs n={n} cap={cap} seed={seed}"
                );
            }
        }
    }
}

#[cfg(any(test, feature = "pg_test"))]
#[pgrx::pg_schema]
mod tests {
    use super::*;
    use crate::tests::{filter_make_corpus, use_turbovec};

    /// Build an IVF index with a cancel already pending and interrupts held.
    /// Holding them keeps the heap scan's `CHECK_FOR_INTERRUPTS` from raising
    /// first, so only the training poll can stop the build, and it reports
    /// that with its own message.  PostgreSQL's error recovery clears both
    /// the pending cancel and the hold.
    fn build_with_pending_cancel(table: &str, with: &str) {
        use_turbovec();
        filter_make_corpus(table);
        unsafe {
            pg_sys::InterruptHoldoffCount += 1;
            pg_sys::QueryCancelPending = 1;
            pg_sys::InterruptPending = 1;
        }
        Spi::run(&format!(
            "CREATE INDEX ON {table} USING turbovec (emb vec_cosine_ops) WITH ({with})"
        ))
        .unwrap();
        unsafe {
            pg_sys::InterruptPending = 0;
            pg_sys::QueryCancelPending = 0;
            pg_sys::InterruptHoldoffCount -= 1;
        }
    }

    #[pg_test]
    #[should_panic(expected = "coarse training was cancelled")]
    fn ivf_build_polls_for_interrupts() {
        build_with_pending_cancel("ivf_cancel", "bit_width = 4, lists = 16");
    }

    #[pg_test]
    #[should_panic(expected = "coarse training was cancelled")]
    fn onebit_ivf_build_polls_for_interrupts() {
        Spi::run("SET turbovec.ivf_use_emeans = off").unwrap();
        build_with_pending_cancel("bqi_cancel", "bit_width = 1, lists = 16");
    }

    #[pg_test]
    #[should_panic(expected = "not on a ColBERT index")]
    fn filter_column_refused_on_colbert() {
        use_turbovec();
        Spi::run("CREATE TABLE fc_cb (id bigint, tokens vector[])").unwrap();
        Spi::run("CREATE INDEX ON fc_cb USING turbovec (tokens vec_colbert_ops, id)").unwrap();
    }

    #[pg_test]
    #[should_panic(expected = "not on a graph index")]
    fn filter_column_refused_on_graph() {
        use_turbovec();
        filter_make_corpus("fc_gr");
        Spi::run(
            "CREATE INDEX ON fc_gr USING turbovec (emb vec_cosine_ops, tenant) \
             WITH (graph = true)",
        )
        .unwrap();
    }
}
