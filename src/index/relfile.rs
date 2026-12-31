//! Phase L — relfile-resident I/O for the `turbovec` AM.
//!
//! Wires [`crate::index::page`] to PostgreSQL's buffer manager.
//! All page reads / writes go through `ReadBufferExtended`,
//! `LockBuffer`, `BufferGetPage`, `MarkBufferDirty`,
//! `UnlockReleaseBuffer`. shared_buffers caches the pages
//! cluster-wide; cold scans pay one set of buffer-pool reads
//! instead of an SPI fetch + TOAST detoast + IdMapIndex parse.
//!
//! ## Concurrency
//!
//! Phase L stub takes a per-page exclusive lock on each write and a
//! shared lock on each read, mirroring the standard index-AM
//! protocol. There is no `aminsert` deferred-commit batching yet
//! (Phase K hook); each insert serialises the whole index, like the
//! SPI path. Cold-path reads, the headline win, work today.
//!
//! ## WAL
//!
//! Phase L hardening (item 1): every page write is wrapped in a
//! `GenericXLogStart` / `GenericXLogRegisterBuffer` /
//! `GenericXLogFinish` triplet, which is the recommended pattern
//! for custom AMs that don't define their own resource manager
//! (see pgvector's `hnswbuild.c`). Pages are registered with
//! `GENERIC_XLOG_FULL_IMAGE` because each write rewrites the
//! entire 8 KB page from our private byte format — there's no
//! useful diff, and the full-image flag skips the (otherwise
//! pointless) delta computation. For `RELPERSISTENCE_PERMANENT`
//! relations this emits an `XLOG_GENERIC` record; for unlogged /
//! temp relations `GenericXLogFinish` skips WAL but still writes
//! the modified page back to the buffer and marks it dirty.
//!
//! `GenericXLog` allows up to `MAX_GENERIC_XLOG_PAGES` (= 4)
//! buffers per state, so chain writes are batched in groups of 4
//! per record.
//!
//! ## Init fork (unlogged indexes)
//!
//! [`write_meta_in_fork`] accepts a `ForkNumber`. `ambuildempty`
//! calls it with `INIT_FORKNUM` so PG can copy the init fork over
//! the main fork after a crash, restoring the empty meta page
//! (Phase L hardening item 2).
//!
//! ## File size
//!
//! The file never shrinks in place.  Blocks that a VACUUM or a relocated
//! chain leaves unused are taken by later growth; REINDEX gives them back.

use pgrx::pg_sys;
use pgrx::prelude::*;

use crate::index::page::{BLCKSZ, META_BLKNO, MetaPageData, PAGE_HEADER_BYTES};

/// `LockBuffer`'s `mode` parameter type changed across PG majors:
/// `int` (i32) through PG18, and `BufferLockMode::Type` (u32) in PG19.
/// The `BUFFER_LOCK_*` constants are `u32` either way; this helper
/// coerces to whatever the current `LockBuffer` binding expects so the
/// call sites stay version-agnostic.
#[cfg(not(feature = "pg19"))]
#[inline]
pub(crate) fn lock_buffer_mode(m: u32) -> i32 {
    m as i32
}
#[cfg(feature = "pg19")]
#[inline]
pub(crate) fn lock_buffer_mode(m: u32) -> u32 {
    m
}

/// Maximum number of buffers we register with one `GenericXLog`
/// state — PG hard-codes this at `XLR_NORMAL_MAX_BLOCK_ID = 4`.
const GENERIC_XLOG_BATCH: usize = pg_sys::MAX_GENERIC_XLOG_PAGES as usize;

/// # Relfile-rewrite serialization (v1.29.1 corruption fix)
///
/// The deferred-commit `aminsert` flush ([`crate::xact::flush_to_relfile`])
/// and VACUUM's in-place shrink both REWRITE the whole relfile (meta
/// page + codes/scales/ids/rotation chains) under only a
/// `RowExclusiveLock` / `ShareUpdateExclusiveLock` heap lock — locks
/// deliberately chosen so writers don't block scanning readers
/// (who hold `AccessShareLock`). But the rewrite touches many pages
/// across several `GenericXLog` records, holding only a *per-page*
/// buffer content lock at a time; a concurrent [`read_full`] walks
/// the same chains page-by-page under per-page SHARE locks. With
/// nothing serializing the two *whole-chain* operations, a reader
/// could observe a TORN ids chain — some pages already rewritten,
/// some still old, some `PageInit`'d-to-zero mid-write — surfacing
/// as "duplicate ids (id N appears in more than one slot)" (XX001)
/// or, on the writer's own racing cold read, a `swap_remove`
/// `assert!` SIGABRT. The on-disk relfile was never corrupt (a
/// serialized `turbovec_check` always read it clean); the fault was
/// purely a read/write interleaving, which is why REINDEX "didn't
/// hold" and only quiescing the workload appeared to fix it.
///
/// We serialize the two whole-chain operations with a heavyweight
/// page lock on the META page (block 0), used purely as a rewrite
/// mutex, NOT via buffer content locks (which would deadlock against
/// the per-page locks `write_meta` / `write_chain_at` take, and
/// aren't held across the whole multi-page op). `ShareLock` (many
/// concurrent readers) conflicts with `ExclusiveLock` (one
/// rewriter) in PG's lock matrix, and same-transaction locks never
/// self-conflict — so a writer's own cold [`read_full`] (ShareLock)
/// followed by its rewrite (ExclusiveLock) in the same xact is
/// fine. The lock is heap-independent, deadlock-detected, and
/// released explicitly at the end of each operation.
///
/// This changes NO on-disk bytes (no wire-format change, no
/// REINDEX): it only adds an in-memory lock around existing reads
/// and writes.
const RELFILE_REWRITE_LOCK_BLK: pg_sys::BlockNumber = META_BLKNO;

#[cfg(any(test, feature = "pg_test"))]
thread_local! {
    /// WAL records the relfile writers may still emit; `None` = no limit.
    /// Once spent, every later page write is skipped, which leaves the file
    /// as a cancel, a killed backend or a crash at that point would.
    pub(crate) static WRITE_BUDGET: std::cell::Cell<Option<u32>> =
        const { std::cell::Cell::new(None) };
    /// Cancelled-VACUUM regression harness (operator report 2026-11-13).
    /// When `Some(k)`, the flat swap-remove loop in `vacuum.rs` aborts
    /// (returns) after `k` atomic swap-remove steps, simulating a
    /// `check_for_interrupts!()` cancel landing mid-loop. With the fix
    /// the partial result is still a clean bijection; the pre-fix code
    /// left the moved rows counted twice. `None` disables injection.
    pub(crate) static ABORT_SWAP_REMOVE_AFTER: std::cell::Cell<Option<u64>> =
        const { std::cell::Cell::new(None) };
}

/// Account for one WAL record; `false` when a test's [`WRITE_BUDGET`] is
/// spent and the write must be skipped.
#[inline]
fn may_write_record() -> bool {
    #[cfg(any(test, feature = "pg_test"))]
    {
        WRITE_BUDGET.with(|b| match b.get() {
            Some(0) => false,
            Some(n) => {
                b.set(Some(n - 1));
                true
            }
            None => true,
        })
    }
    #[cfg(not(any(test, feature = "pg_test")))]
    {
        true
    }
}

/// Marks an id that is not a heap TID: a TID fills bits 32-63 (block) and
/// 0-15 (offset), never bit 16.
const RETIRED_ID_BIT: u64 = 1 << 16;

/// The id of a dead slot whose heap TID now belongs to another row.
///
/// VACUUM tombstones an IVF index's dead slots in place, and the heap then
/// reuses their TIDs.  The new row usually belongs to another cell, so it
/// cannot take the old slot over; it is appended, and the old slot gets this
/// id, unique per slot, so that every id still names one slot.
pub(crate) fn retired_id(slot: usize) -> u64 {
    ((slot as u64) << 32) | RETIRED_ID_BIT
}

/// True for an id made by [`retired_id`].  It must never reach the heap.
pub(crate) fn is_retired_id(id: u64) -> bool {
    id & RETIRED_ID_BIT != 0
}

/// Take the shared side of the relfile-rewrite lock (a reader
/// reconstructing the in-memory index from the chains). Released
/// by [`unlock_relfile_read`].
///
/// # Safety
/// Caller must hold a relation reference and MUST pair this with
/// exactly one [`unlock_relfile_read`] on all paths (including
/// error unwinds — see [`read_full`], which brackets its body).
#[inline]

pub(crate) unsafe fn lock_relfile_read(rel: pg_sys::Relation) {
    pg_sys::LockPage(
        rel,
        RELFILE_REWRITE_LOCK_BLK,
        pg_sys::ShareLock as pg_sys::LOCKMODE,
    );
}

/// Release the shared side taken by [`lock_relfile_read`].
#[inline]
pub(crate) unsafe fn unlock_relfile_read(rel: pg_sys::Relation) {
    pg_sys::UnlockPage(
        rel,
        RELFILE_REWRITE_LOCK_BLK,
        pg_sys::ShareLock as pg_sys::LOCKMODE,
    );
}

/// Take the exclusive side of the relfile-rewrite lock (a whole-
/// relfile rewrite: build / insert-flush / vacuum-shrink). Blocks
/// until every in-flight reader has finished its [`read_full`], and
/// blocks new readers until [`unlock_relfile_write`]. Idempotent-
/// safe within one transaction (same-xact locks don't self-
/// conflict), so a caller that already holds it (nested rewrite in
/// one tx) does not deadlock.
///
/// # Safety
/// Caller must hold the appropriate heap lock (RowExclusive for the
/// insert flush, ShareUpdateExclusive for VACUUM, AccessExclusive
/// for build/REINDEX) and MUST pair this with exactly one
/// [`unlock_relfile_write`].
#[inline]
pub(crate) unsafe fn lock_relfile_write(rel: pg_sys::Relation) {
    pg_sys::LockPage(
        rel,
        RELFILE_REWRITE_LOCK_BLK,
        pg_sys::ExclusiveLock as pg_sys::LOCKMODE,
    );
}

/// Release the exclusive side taken by [`lock_relfile_write`].
#[inline]
pub(crate) unsafe fn unlock_relfile_write(rel: pg_sys::Relation) {
    pg_sys::UnlockPage(
        rel,
        RELFILE_REWRITE_LOCK_BLK,
        pg_sys::ExclusiveLock as pg_sys::LOCKMODE,
    );
}

/// True when the relation's persistence is `'p'` (PERMANENT). For
/// unlogged / temp indexes `GenericXLogFinish` skips the WAL
/// record but still writes the modified page back — we don't need
/// to branch on this ourselves.
#[allow(dead_code)]
unsafe fn rel_needs_wal(rel: pg_sys::Relation) -> bool {
    let rd_rel = (*rel).rd_rel;
    !rd_rel.is_null() && (*rd_rel).relpersistence as u8 == pg_sys::RELPERSISTENCE_PERMANENT
}

/// Convenience wrapper around `ReadBufferExtended` that
/// `LockBuffer`s and returns both the buffer and the data-region
/// slice of the page. The data region is the bytes immediately
/// after the standard `PageHeaderData` (24 bytes); we never use
/// line pointers.
///
/// `mode` is one of `pg_sys::ReadBufferMode::RBM_NORMAL`,
/// `RBM_ZERO_AND_LOCK`, etc. When passing `RBM_ZERO_AND_LOCK` the
/// buffer comes back already exclusive-locked, so we skip the
/// secondary `LockBuffer`.
///
/// # Safety
///
/// Caller must hold a relation reference; the returned buffer is
/// pinned + locked and must be released via `UnlockReleaseBuffer`.
pub(crate) unsafe fn read_block(
    rel: pg_sys::Relation,
    blkno: u32,
    exclusive: bool,
) -> pg_sys::Buffer {
    read_block_in_fork(rel, pg_sys::ForkNumber::MAIN_FORKNUM, blkno, exclusive)
}

/// Same as [`read_block`] but takes a fork. Internal helper used by
/// the init-fork path in `ambuildempty`.
unsafe fn read_block_in_fork(
    rel: pg_sys::Relation,
    fork: pg_sys::ForkNumber::Type,
    blkno: u32,
    exclusive: bool,
) -> pg_sys::Buffer {
    let buf = pg_sys::ReadBufferExtended(
        rel,
        fork,
        blkno,
        pg_sys::ReadBufferMode::RBM_NORMAL,
        std::ptr::null_mut(),
    );
    if buf == pg_sys::InvalidBuffer as pg_sys::Buffer {
        error!(
            "turbovec relfile: ReadBufferExtended returned InvalidBuffer for blk {}",
            blkno
        );
    }
    let mode = if exclusive {
        pg_sys::BUFFER_LOCK_EXCLUSIVE
    } else {
        pg_sys::BUFFER_LOCK_SHARE
    };
    pg_sys::LockBuffer(buf, lock_buffer_mode(mode));
    buf
}

/// Borrow a page's data region (bytes after the 24-byte PG page
/// header) immutably.
///
/// # Safety
///
/// `buf` must be pinned and locked.
pub(crate) unsafe fn page_data(buf: pg_sys::Buffer) -> *const u8 {
    let page = pg_sys::BufferGetPage(buf);
    page.cast::<u8>().add(PAGE_HEADER_BYTES) as *const u8
}

/// Mutable counterpart of [`page_data`]. Currently unused by
/// live code — all writers go through `GenericXLog`-managed
/// workspace pages — but kept for future direct-write callers.
///
/// # Safety
///
/// `buf` must be pinned and exclusive-locked.
#[allow(dead_code)]
pub(crate) unsafe fn page_data_mut(buf: pg_sys::Buffer) -> *mut u8 {
    let page = pg_sys::BufferGetPage(buf);
    page.cast::<u8>().add(PAGE_HEADER_BYTES)
}

/// PageInit + flag the entire data region as "used" so
/// `GenericXLogFinish` doesn't zero it as a hole. PostgreSQL's
/// generic-xlog machinery treats `[pd_lower, pd_upper)` as a free-
/// space hole (`memset 0` on apply, omitted from WAL deltas).
/// Standard AMs that use line pointers + tuples maintain
/// `pd_lower` correctly as they grow; we use the data region as a
/// private byte buffer, so we set `pd_lower = pd_upper` (the page
/// has no free space — every byte is meaningful). SP-GiST does
/// the same trick for its meta page; see `spgutils.c::SpGistInitMetapage`.
unsafe fn page_init_no_hole(page: pg_sys::Page) {
    pg_sys::PageInit(page, BLCKSZ, 0);
    let hdr = page.cast::<pg_sys::PageHeaderData>();
    // After PageInit: pd_lower = SizeOfPageHeaderData, pd_upper =
    // pd_special = BLCKSZ. Lift pd_lower up to pd_upper so there
    // is no hole.
    (*hdr).pd_lower = (*hdr).pd_upper;
}

/// Initialise a freshly-extended page with `PageInit` so the
/// standard PG header is well-formed. We never call `PageAddItem`;
/// the data region starting at byte 24 is private to us.
///
/// # Safety
///
/// `buf` must be pinned and exclusive-locked.
pub(crate) unsafe fn page_init(buf: pg_sys::Buffer) {
    let page = pg_sys::BufferGetPage(buf);
    pg_sys::PageInit(page, BLCKSZ, 0);
}

/// Extend the relation by one block. Returns a pinned + exclusive-
/// locked buffer initialised by `PageInit`.
///
/// Implementation note: pgrx-pg-sys exposes `ExtendBufferedRel` for
/// pg16+, but `ReadBufferExtended(rel, MAIN_FORKNUM, P_NEW=InvalidBlockNumber, RBM_NORMAL, NULL)`
/// is portable across pg13..pg18 and is what pgvector uses, so we
/// stick with it for the stub.
///
/// # Safety
///
/// Caller must hold a relation reference. The returned buffer must
/// be released via `MarkBufferDirty` + `UnlockReleaseBuffer`.
pub(crate) unsafe fn extend_block(rel: pg_sys::Relation) -> pg_sys::Buffer {
    extend_block_in_fork(rel, pg_sys::ForkNumber::MAIN_FORKNUM)
}

/// Fork-aware extension. The returned buffer is pinned and
/// exclusive-locked; the page contents are PG-`PageInit`'d but the
/// caller is expected to overwrite them under a `GenericXLog`
/// state to get crash-recovery for free.
unsafe fn extend_block_in_fork(
    rel: pg_sys::Relation,
    fork: pg_sys::ForkNumber::Type,
) -> pg_sys::Buffer {
    let buf = pg_sys::ReadBufferExtended(
        rel,
        fork,
        pg_sys::InvalidBlockNumber,
        pg_sys::ReadBufferMode::RBM_NORMAL,
        std::ptr::null_mut(),
    );
    if buf == pg_sys::InvalidBuffer as pg_sys::Buffer {
        error!("turbovec relfile: ReadBufferExtended(P_NEW) returned InvalidBuffer");
    }
    pg_sys::LockBuffer(buf, lock_buffer_mode(pg_sys::BUFFER_LOCK_EXCLUSIVE));
    page_init(buf);
    buf
}

/// Number of blocks currently in the index relation's main fork.
pub(crate) unsafe fn nblocks(rel: pg_sys::Relation) -> u32 {
    pg_sys::RelationGetNumberOfBlocksInFork(rel, pg_sys::ForkNumber::MAIN_FORKNUM)
}

/// Number of blocks in an arbitrary fork. Used by the init-fork
/// helpers in `ambuildempty`.
unsafe fn nblocks_in_fork(rel: pg_sys::Relation, fork: pg_sys::ForkNumber::Type) -> u32 {
    pg_sys::RelationGetNumberOfBlocksInFork(rel, fork)
}

/// Read the meta page (block 0). Returns `None` for an empty
/// relfile, e.g. immediately after `RelationCreateStorage` and
/// before our `ambuildempty` ran.
///
/// # Safety
///
/// Caller must hold a relation reference.
pub(crate) unsafe fn read_meta(rel: pg_sys::Relation) -> Option<MetaPageData> {
    if nblocks(rel) == 0 {
        return None;
    }
    let buf = read_block(rel, META_BLKNO, /*exclusive=*/ false);
    let data = page_data(buf);
    let slice = std::slice::from_raw_parts(data, BLCKSZ - PAGE_HEADER_BYTES);
    let meta = MetaPageData::decode(slice);
    pg_sys::UnlockReleaseBuffer(buf);
    match meta {
        Ok(m) => Some(m),
        Err(e) => error!("turbovec relfile: corrupt meta page: {}", e),
    }
}

/// Write or rewrite the meta page (block 0) of the main fork.
/// Extends the relation if it's empty; otherwise updates the
/// existing block in place. Wrapped in `GenericXLog` so the write
/// is durable across crashes.
///
/// # Safety
///
/// Caller must hold an exclusive relation lock or otherwise
/// guarantee no concurrent writers (ambuild always runs alone;
/// aminsert serialises via the heap-tuple lock).
pub(crate) unsafe fn write_meta(rel: pg_sys::Relation, meta: &MetaPageData) {
    write_meta_in_fork(rel, pg_sys::ForkNumber::MAIN_FORKNUM, meta);
}

/// Fork-aware variant of [`write_meta`]. Phase L hardening (item
/// 2): `ambuildempty` calls this with `INIT_FORKNUM` so unlogged
/// indexes can be reset from the init fork after a crash.
///
/// # Safety
///
/// Caller must hold an exclusive relation lock.
pub(crate) unsafe fn write_meta_in_fork(
    rel: pg_sys::Relation,
    fork: pg_sys::ForkNumber::Type,
    meta: &MetaPageData,
) {
    if !may_write_record() {
        return;
    }
    let buf = if nblocks_in_fork(rel, fork) == 0 {
        extend_block_in_fork(rel, fork)
    } else {
        read_block_in_fork(rel, fork, META_BLKNO, /*exclusive=*/ true)
    };

    let state = pg_sys::GenericXLogStart(rel);
    let page =
        pg_sys::GenericXLogRegisterBuffer(state, buf, pg_sys::GENERIC_XLOG_FULL_IMAGE as i32);
    // Re-init on the GenericXLog workspace page so partial old
    // contents (e.g. a previous larger meta layout) don't leak.
    // page_init_no_hole flags the data region as "used" so
    // GenericXLogFinish doesn't zero it.
    page_init_no_hole(page);
    let dst = page.cast::<u8>().add(PAGE_HEADER_BYTES);
    let encoded = meta.encode();
    std::ptr::copy_nonoverlapping(encoded.as_ptr(), dst, encoded.len());
    pg_sys::GenericXLogFinish(state);
    if fork == pg_sys::ForkNumber::INIT_FORKNUM {
        // Generic WAL writes no record for an unlogged relation, so this
        // page, written through shared buffers, would reach disk only at the
        // next checkpoint: a crash before it resets the index to a zeroed
        // page ("bad magic on meta page" until REINDEX).  contrib/bloom has
        // had the same bug since PostgreSQL 17 (ccadf73163c).  WAL-log the
        // page image ourselves, as built-in AMs do; a server whose generic
        // WAL already logs init forks just logs this page twice.
        pg_sys::CritSectionCount += 1;
        pg_sys::log_newpage_buffer(buf, false); // drift-ok: init-fork-fpi
        pg_sys::CritSectionCount -= 1;
    }
    pg_sys::UnlockReleaseBuffer(buf);
}

/// Write `chain_bytes` to a fixed range of blocks starting at
/// `start_blkno`. Each block is reinitialised via `PageInit` so any
/// stale contents from an earlier layout get wiped. The caller is
/// responsible for having extended the relation to at least
/// `start_blkno + pages_needed` blocks beforehand (see
/// [`extend_to`]).
///
/// # Safety
///
/// `chain_bytes.len()` must equal `n_vectors * stride`. Caller must
/// hold an exclusive relation lock.
/// How many leading pages of a chain rewrite may be skipped because
/// their on-disk contents already match what we are about to write.
///
/// Set to `usize::MAX` (no cap) in production; the tear-injection and
/// WAL tests flip it to force the old always-rewrite behaviour so the
/// fail-before/pass-after gate is exercisable.
#[cfg(any(test, feature = "pg_test"))]
pub(crate) static SKIP_UNCHANGED_PAGES: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(true);

/// Test-only counter of pages actually REGISTERED for WAL by
/// [`write_chain_at`] (i.e. not skipped as unchanged). Each registered
/// page costs a full-page image, so this is the direct driver of the WAL
/// volume the 2026-09-08 field report measured.
///
/// Counting pages rather than diffing `pg_current_wal_lsn()` is
/// deliberate: `#[pg_test]`s run concurrently against ONE cluster, so a
/// global LSN delta also picks up every other test's WAL, which made an
/// earlier version of the regression test swing between 32 KB and 1.4 MB
/// for the same operation and even report the two arms inverted. This
/// counter is per-process and deterministic.
#[cfg(any(test, feature = "pg_test"))]
pub(crate) static PAGES_WAL_LOGGED: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

#[inline]
fn note_page_wal_logged() {
    #[cfg(any(test, feature = "pg_test"))]
    PAGES_WAL_LOGGED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

#[inline]
fn skip_unchanged_enabled() -> bool {
    #[cfg(any(test, feature = "pg_test"))]
    {
        SKIP_UNCHANGED_PAGES.load(std::sync::atomic::Ordering::Relaxed)
    }
    #[cfg(not(any(test, feature = "pg_test")))]
    {
        true
    }
}

pub(crate) unsafe fn write_chain_at(
    rel: pg_sys::Relation,
    start_blkno: u32,
    chain_bytes: &[u8],
    stride: u32,
    rows_per_page: u32,
    n_vectors: u64,
) {
    if n_vectors == 0 || rows_per_page == 0 {
        return;
    }
    debug_assert_eq!(chain_bytes.len() as u64, n_vectors * u64::from(stride));

    let bytes_per_full_page = (rows_per_page as usize) * (stride as usize);
    let total = chain_bytes.len();
    let mut written = 0usize;
    let mut blkno = start_blkno;
    let existing = nblocks(rel);

    // Process up to GENERIC_XLOG_BATCH pages per WAL record so we
    // amortise the record-header overhead while staying under PG's
    // hard cap on registered buffers per `GenericXLog` state.
    while written < total {
        // P0 (managed-PG readiness): a large in-place relfile rewrite
        // (e.g. an aminsert PreCommit flush of a big index) is many
        // GenericXLog batches of pure CPU + I/O; without polling it is
        // uninterruptible for seconds, so statement_timeout /
        // pg_cancel_backend / platform admin signals are ignored. Poll
        // at the TOP of the outer batch loop, before GenericXLogStart
        // — no buffer content lock is held here, so a cancel unwinds
        // cleanly. (Never poll between RegisterBuffer and Finish.)
        pg_sys::check_for_interrupts!();
        // The `GenericXLog` state is started LAZILY, on the first page
        // in this batch that actually needs writing. When every page in
        // a batch is skipped as unchanged (the common case for a
        // tail-append flush on a large index) we must not
        // Start/Finish an empty state, or we would emit an empty WAL
        // record per batch and give back the savings.
        let mut bufs: [pg_sys::Buffer; GENERIC_XLOG_BATCH] =
            [pg_sys::InvalidBuffer as pg_sys::Buffer; GENERIC_XLOG_BATCH];
        let mut state: *mut pg_sys::GenericXLogState = std::ptr::null_mut();
        let mut n_in_batch = 0usize;

        while n_in_batch < GENERIC_XLOG_BATCH && written < total {
            let take = bytes_per_full_page.min(total - written);
            let src = chain_bytes.as_ptr().add(written);

            // WAL amplification fix (field report 2026-09-08): every
            // flush used to re-register EVERY page of EVERY chain with
            // GENERIC_XLOG_FULL_IMAGE, so a single-row `aminsert`
            // PreCommit flush WAL-logged a full-page image of the whole
            // index -- ~500 MB of WAL per commit on an 882 MB index,
            // measured at ~42,000x the WAL of the same host with that
            // one writer stopped, and ~4.3 TB WAL/day burning through
            // NVMe endurance.
            //
            // But `reconcile_flush_image` APPENDS new slots at the end
            // and updates touched slots in place: every other page ends
            // up byte-identical to what is already on disk. So compare
            // first and skip the untouched pages -- WAL then scales with
            // bytes actually CHANGED instead of with index size, without
            // any on-disk format change (a skipped page is by definition
            // already correct).
            //
            // Correctness notes:
            //  * Only skip when the page ALREADY has our no-hole header
            //    (pd_lower == pd_upper). A page written by an older
            //    layout, freshly extended, or otherwise shaped
            //    differently is always rewritten, so we never inherit a
            //    header GenericXLogFinish would treat as a hole and zero.
            //  * Only skip a FULL page (`take == bytes_per_full_page`).
            //    The final partial page's tail is padding we always
            //    normalise by rewriting.
            //  * Skipping is invisible to crash recovery: we skip only
            //    pages whose durable contents already equal the intended
            //    contents, so replay has nothing to fix.
            let mut skipped = false;
            if skip_unchanged_enabled() && blkno < existing && take == bytes_per_full_page {
                // Shared lock is enough to compare; upgrade to the
                // exclusive write path only if it actually differs.
                let buf = read_block(rel, blkno, /*exclusive=*/ false);
                let page = pg_sys::BufferGetPage(buf);
                let hdr = page.cast::<pg_sys::PageHeaderData>();
                let no_hole = (*hdr).pd_lower == (*hdr).pd_upper;
                if no_hole {
                    let dst = page.cast::<u8>().add(PAGE_HEADER_BYTES);
                    skipped = std::slice::from_raw_parts(dst, take)
                        == std::slice::from_raw_parts(src, take);
                }
                pg_sys::UnlockReleaseBuffer(buf);
            }
            if skipped {
                written += take;
                blkno += 1;
                continue;
            }

            // Fresh-extend trailing blocks; rewrite leading blocks
            // in place. Both paths land us with a pinned +
            // exclusive-locked buffer ready for GenericXLog.
            let buf = if blkno < existing {
                read_block(rel, blkno, /*exclusive=*/ true)
            } else {
                extend_block(rel)
            };
            if state.is_null() {
                if !may_write_record() {
                    pg_sys::UnlockReleaseBuffer(buf);
                    return;
                }
                state = pg_sys::GenericXLogStart(rel);
            }
            let page = pg_sys::GenericXLogRegisterBuffer(
                state,
                buf,
                pg_sys::GENERIC_XLOG_FULL_IMAGE as i32,
            );
            // Re-init on the workspace page; old contents (from a
            // bigger prior layout) don't leak through. page_init_no_hole
            // flags the data region as "used" so GenericXLogFinish
            // doesn't zero it.
            page_init_no_hole(page);
            let dst = page.cast::<u8>().add(PAGE_HEADER_BYTES);
            std::ptr::copy_nonoverlapping(src, dst, take);

            bufs[n_in_batch] = buf;
            n_in_batch += 1;
            note_page_wal_logged();
            written += take;
            blkno += 1;
        }

        if !state.is_null() {
            pg_sys::GenericXLogFinish(state);
        }
        for buf in &bufs[..n_in_batch] {
            pg_sys::UnlockReleaseBuffer(*buf);
        }
    }
}

/// Give `meta`, a freshly planned layout, blocks that do not collide with
/// the layout the current meta page describes (see
/// [`MetaPageData::place_over`]), and make the file large enough for it.
/// Until the caller writes `meta`, the index stays readable as it was.
///
/// `in_place`: no slot holding a committed row changes.
///
/// # Safety
/// Caller must hold the exclusive rewrite lock.
unsafe fn place_chains(rel: pg_sys::Relation, meta: &mut MetaPageData, in_place: bool) {
    if let Some(mut live) = read_meta(rel).filter(|m| m.n_vectors > 0) {
        while let Some(moved) = meta.place_over(&live, in_place) {
            extend_to(rel, moved.layout_end());
            for (from, to, n) in live.tail_moves(&moved) {
                copy_blocks(rel, from, to, n);
            }
            write_meta(rel, &moved);
            live = moved;
        }
    }
    extend_to(rel, meta.layout_end().max(1));
}

/// Copy `n` whole pages from block `from` to block `to`; the ranges must not
/// overlap.
///
/// # Safety
/// Caller must hold the exclusive rewrite lock.
unsafe fn copy_blocks(rel: pg_sys::Relation, from: u32, to: u32, n: u32) {
    const PAYLOAD: usize = crate::index::page::PAYLOAD_BYTES;
    const PAGES: u32 = 256;
    for start in (0..n).step_by(PAGES as usize) {
        let pages = PAGES.min(n - start);
        let bytes = u64::from(pages) * PAYLOAD as u64;
        let chunk = read_chain(rel, from + start, 1, PAYLOAD as u32, bytes);
        write_chain_at(rel, to + start, &chunk, 1, PAYLOAD as u32, bytes);
    }
}

/// Extend the relation until `nblocks(rel) >= target`. New blocks
/// are PageInit'd and immediately released; subsequent writers can
/// pick them up via `read_block`.
///
/// # Safety
///
/// Caller must hold an exclusive relation lock.
pub(crate) unsafe fn extend_to(rel: pg_sys::Relation, target: u32) {
    while nblocks(rel) < target {
        // Wrap the extension in GenericXLog so a crash between
        // extend and the eventual write_chain_at doesn't leave us
        // with un-WAL'd zero pages on disk.
        let buf = extend_block(rel);
        let state = pg_sys::GenericXLogStart(rel);
        let page =
            pg_sys::GenericXLogRegisterBuffer(state, buf, pg_sys::GENERIC_XLOG_FULL_IMAGE as i32);
        page_init_no_hole(page);
        pg_sys::GenericXLogFinish(state);
        pg_sys::UnlockReleaseBuffer(buf);
    }
}

/// Concatenate every page in a chain into a contiguous `Vec<u8>` of
/// `n_vectors * stride` bytes. Used by `ambeginscan` to reconstruct
/// the codes / scales / ids arrays.
///
/// # Safety
///
/// Caller must hold a relation reference.
pub(crate) unsafe fn read_chain(
    rel: pg_sys::Relation,
    first_blkno: u32,
    stride: u32,
    rows_per_page: u32,
    n_vectors: u64,
) -> Vec<u8> {
    let total_bytes = (n_vectors as usize) * (stride as usize);
    let mut out = Vec::<u8>::with_capacity(total_bytes);
    if total_bytes == 0 {
        return out;
    }
    let bytes_per_full_page = (rows_per_page as usize) * (stride as usize);
    // H-NEW-2/H-NEW-3 guard: a corrupt/torn/bit-flipped meta page (bad
    // n_vectors, first_blkno, or rows_per_page) would otherwise walk
    // blkno past EOF (ReadBufferExtended(RBM_NORMAL) extends the
    // relation or errors deep in the buffer manager) AND over-allocate
    // `total_bytes` (a palloc bomb sized by the corrupt n_vectors).
    // Bound the chain against the physical relation length up front and
    // raise a clean, actionable ERROR instead. `rows_per_page == 0`
    // would divide-by-zero below, so treat it as corrupt too.
    if rows_per_page == 0 {
        pgrx::ereport!(
            pgrx::PgLogLevel::ERROR,
            pgrx::PgSqlErrorCode::ERRCODE_DATA_CORRUPTED,
            "turbovec: relfile chain has rows_per_page=0 (corrupt meta page)",
            "REINDEX INDEX to rebuild from the heap."
        );
    }
    let pages_needed = (n_vectors as usize).div_ceil(rows_per_page as usize);
    let nblk =
        pg_sys::RelationGetNumberOfBlocksInFork(rel, pg_sys::ForkNumber::MAIN_FORKNUM) as u64;
    let last_needed = first_blkno as u64 + pages_needed as u64;
    if last_needed > nblk {
        pgrx::ereport!(
            pgrx::PgLogLevel::ERROR,
            pgrx::PgSqlErrorCode::ERRCODE_DATA_CORRUPTED,
            format!(
                "turbovec: relfile chain [blk {first_blkno}, +{pages_needed} pages] runs past the relation end ({nblk} blocks) — the meta page's n_vectors/offsets are inconsistent with the physical file (corrupt or truncated index)"
            ),
            "REINDEX INDEX to rebuild from the heap."
        );
    }
    let mut remaining = total_bytes;
    let mut blkno = first_blkno;

    while remaining > 0 {
        let buf = read_block(rel, blkno, /*exclusive=*/ false);
        let take = bytes_per_full_page.min(remaining);
        let src = page_data(buf);
        let pos = out.len();
        out.set_len(pos + take);
        std::ptr::copy_nonoverlapping(src, out.as_mut_ptr().add(pos), take);
        pg_sys::UnlockReleaseBuffer(buf);
        remaining -= take;
        blkno += 1;
    }
    out
}

/// High-level helper: write a fully-built `IdMapIndex` to the
/// relation, replacing any existing pages. Skips the prepared
/// layout (no blocked chain, no inline codebook) — callers that
/// need cold-scan acceleration should go through
/// [`write_full_with_prepared`] instead.
///
/// Used today only by ambulkdelete's bookkeeping path; the build
/// + commit-flush paths route through `write_full_with_prepared`
/// so backends opening the index skip the per-backend
/// `pack::repack` and Lloyd-Max compute (Phase P).
///
/// # Safety
///
/// Caller must hold an exclusive relation lock and have ensured
/// the index isn't being concurrently scanned. ambuild satisfies
/// both; aminsert and ambulkdelete take the heap-tuple lock,
/// which is sufficient for the existing single-writer SPI path
/// and remains so here.
/// Write a complete 1-bit sign-BQ relfile: the packed sign-code chain,
/// the ids chain, the corpus-mean chain, then the meta page LAST.
///
/// Thin wrapper over [`write_full_bq_parts`] for a FLAT (`lists = 0`) BQ
/// build with no tombstones. `aminsert` and the IVF build call
/// `write_full_bq_parts` directly.
///
/// # Safety
/// Caller must hold an exclusive relation lock.
pub(crate) unsafe fn write_full_bq(
    rel: pg_sys::Relation,
    dim: u32,
    n_vectors: u64,
    packed_codes: &[u8],
    slot_to_id: &[u64],
    mean: &[f32],
    am_version: u32,
) {
    write_full_bq_parts(
        rel,
        dim,
        n_vectors,
        packed_codes,
        slot_to_id,
        mean,
        am_version,
        None,
        &[],
        0,
        /*in_place=*/ false,
    );
}

/// Write a complete IVF + 1-bit sign-BQ relfile (`WITH (lists = N,
/// bit_width = 1)`): the CELL-CONTIGUOUS packed sign codes, the ids
/// chain, the corpus mean, the coarse centroids and the cell directory,
/// then the meta page LAST.
///
/// # Safety
/// Caller must hold an exclusive relation lock.
#[allow(clippy::too_many_arguments)]
pub(crate) unsafe fn write_full_bq_ivf(
    rel: pg_sys::Relation,
    dim: u32,
    n_vectors: u64,
    packed_codes: &[u8],
    slot_to_id: &[u64],
    mean: &[f32],
    am_version: u32,
    ivf: IvfParts<'_>,
) {
    write_full_bq_parts(
        rel,
        dim,
        n_vectors,
        packed_codes,
        slot_to_id,
        mean,
        am_version,
        Some(ivf),
        &[],
        0,
        /*in_place=*/ false,
    );
}

/// Write a complete 1-bit sign-BQ relfile: the packed sign-code chain,
/// the ids chain, the corpus-mean chain, optionally the IVF
/// coarse-centroid + cell-directory chains and a tombstone bitmap, then
/// the meta page LAST.
///
/// A BQ index has no scales, codebook, rotation/TQ+ or blocked chain (see
/// [`crate::index::page::KIND_BQ`]), so this is deliberately a separate
/// writer rather than four "unless BQ" branches inside
/// `write_full_inner` — which is load-bearing for every existing index.
///
/// Meta LAST is the v1.29.4 crash-safety invariant: an interrupted write
/// leaves block 0 in its previous state (zero-filled for a fresh build),
/// so readers see the index as empty or as the previous version, never as
/// a half-written new layout.
///
/// `tombstones` re-persists an existing per-slot tombstone bitmap in the
/// SAME rewrite (pass `&[]` when there is none). This is load-bearing:
/// [`crate::index::page::MetaPageData::plan_bq`] plans a fresh meta with
/// the tombstone fields zeroed, so a rewrite that dropped the bitmap
/// would silently RESURRECT every VACUUM-deleted row — the M2 bug the
/// graph kind fixed in v2.1.0 via
/// `write_full_with_prepared_graph_and_tombstones`.
///
/// `degraded_lists` is non-zero only when an IVF+BQ index is being
/// rewritten WITHOUT its cell metadata (the `aminsert` path): it
/// preserves `lists` and stamps `ivf_degraded` so the degradation to a
/// flat Hamming scan is OBSERVABLE via
/// `turbovec.index_is_degraded()` and the scan-time WARNING, instead of
/// silently blanking the index's IVF identity. The coarse/cell-dir chain
/// OFFSETS stay zero in that case, so no reader can walk a stale chain.
///
/// # Safety
/// Caller must hold an exclusive relation lock.
pub(crate) unsafe fn write_full_bq_parts(
    rel: pg_sys::Relation,
    dim: u32,
    n_vectors: u64,
    packed_codes: &[u8],
    slot_to_id: &[u64],
    mean: &[f32],
    am_version: u32,
    ivf: Option<IvfParts<'_>>,
    tombstones: &[u8],
    degraded_lists: u32,
    in_place: bool,
) {
    let mut meta = MetaPageData::plan_bq(dim, n_vectors, am_version);
    if n_vectors > 0 {
        assert_eq!(
            packed_codes.len() as u64,
            n_vectors * u64::from(meta.stride_bytes),
            "BQ codes length must be n_vectors * dim/8"
        );
        assert_eq!(slot_to_id.len() as u64, n_vectors, "one id per slot");
        assert_eq!(mean.len(), dim as usize, "mean must be dim f32");
    }

    // IVF chains, when this is an IVF+BQ index. MUST be planned BEFORE
    // `total_blocks()` / the tombstone placement / `write_meta`, so the
    // offsets readers see are the ones we actually wrote to.
    // `set_ivf_chains` counts `bq_mean_count` in its running sum, so the
    // coarse chain lands AFTER the mean chain rather than on top of it.
    if let Some(iv) = &ivf {
        let coarse_bytes = std::mem::size_of_val(iv.coarse_centroids) as u64;
        let cell_dir_bytes = iv.cell_dir_bytes.len() as u64;
        meta.set_ivf_chains(iv.lists, coarse_bytes, cell_dir_bytes);
        assert!(
            !iv.colbert,
            "a ColBERT index cannot be 1-bit: `kind` holds one discriminator, \
             and KIND_COLBERT / KIND_BQ are mutually exclusive"
        );
    } else if degraded_lists > 0 {
        // Degraded IVF+BQ: keep `lists` so `index_was_ivf()` stays true
        // and the operator-facing degradation signal fires, but leave
        // every coarse/cell-dir OFFSET at zero so `read_coarse_centroids`
        // / `read_cell_directory` return nothing and the scan takes the
        // flat Hamming fallback deterministically (not by a length
        // coincidence).
        meta.lists = degraded_lists;
        meta.ivf_degraded = true;
    }

    // Tombstone chain LAST, exactly where `write_tombstones_and_meta`
    // places it, so the two paths agree and a re-persist never moves the
    // chain. Every preceding chain must be in this sum — including the
    // mean and the IVF chains — or the bitmap lands on top of one (the
    // v1.24.0 corruption class).
    if !tombstones.is_empty() && n_vectors > 0 {
        meta.tombstone_first = meta.layout_end();
        meta.tombstone_bytes = tombstones.len() as u64;
        meta.tombstone_count = MetaPageData::byte_pages_needed(meta.tombstone_bytes);
    }

    place_chains(rel, &mut meta, in_place);

    if n_vectors > 0 {
        write_chain_at(
            rel,
            meta.codes_first,
            packed_codes,
            meta.stride_bytes,
            meta.rows_per_codes_page,
            n_vectors,
        );
        let ids_bytes: &[u8] = std::slice::from_raw_parts(
            slot_to_id.as_ptr().cast::<u8>(),
            std::mem::size_of_val(slot_to_id),
        );
        write_chain_at(
            rel,
            meta.ids_first,
            ids_bytes,
            std::mem::size_of::<u64>() as u32,
            meta.rows_per_ids_page,
            n_vectors,
        );
        // Corpus mean: an opaque byte chain, written with the same
        // (stride = 1, rows_per_page = PAYLOAD_BYTES) convention the TQ+
        // and coarse-centroid chains already use.
        let mean_bytes: &[u8] =
            std::slice::from_raw_parts(mean.as_ptr().cast::<u8>(), std::mem::size_of_val(mean));
        write_chain_at(
            rel,
            meta.bq_mean_first,
            mean_bytes,
            1,
            crate::index::page::PAYLOAD_BYTES as u32,
            mean_bytes.len() as u64,
        );
        // IVF: coarse centroids (rotated space) + cell directory, same
        // flat-byte chain shape `write_full_inner` uses.
        if let Some(iv) = &ivf {
            if iv.lists > 0 && !iv.coarse_centroids.is_empty() {
                let coarse_buf: &[u8] = std::slice::from_raw_parts(
                    iv.coarse_centroids.as_ptr().cast::<u8>(),
                    std::mem::size_of_val(iv.coarse_centroids),
                );
                write_chain_at(
                    rel,
                    meta.coarse_first,
                    coarse_buf,
                    1,
                    crate::index::page::PAYLOAD_BYTES as u32,
                    coarse_buf.len() as u64,
                );
            }
            if iv.lists > 0 && !iv.cell_dir_bytes.is_empty() {
                write_chain_at(
                    rel,
                    meta.cell_dir_first,
                    iv.cell_dir_bytes,
                    1,
                    crate::index::page::PAYLOAD_BYTES as u32,
                    iv.cell_dir_bytes.len() as u64,
                );
            }
        }
        if meta.tombstone_count > 0 {
            write_chain_at(
                rel,
                meta.tombstone_first,
                tombstones,
                1,
                crate::index::page::PAYLOAD_BYTES as u32,
                meta.tombstone_bytes,
            );
        }
    } else {
        // Empty build: no chains, but the meta page must still exist so
        // later inserts have stable state to extend.
        meta.bq_mean_first = 0;
        meta.bq_mean_count = 0;
        meta.bq_mean_bytes = 0;
    }

    write_meta(rel, &meta);
}

/// Read the persisted corpus-mean vector of a BQ index.
///
/// # Safety
/// Caller must hold a relation reference; `meta` must be this relation's.
pub(crate) unsafe fn read_bq_mean(
    rel: pg_sys::Relation,
    meta: &crate::index::page::MetaPageData,
) -> Vec<f32> {
    // An empty index has no mean yet, even if `dim` is already set.
    if meta.n_vectors == 0 || meta.bq_mean_bytes == 0 || meta.bq_mean_first == 0 {
        return Vec::new();
    }
    let bytes = read_chain(
        rel,
        meta.bq_mean_first,
        1,
        crate::index::page::PAYLOAD_BYTES as u32,
        meta.bq_mean_bytes,
    );
    bytes
        .chunks_exact(4)
        .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect()
}

pub(crate) unsafe fn write_full(
    rel: pg_sys::Relation,
    bit_width: u8,
    dim: u32,
    n_vectors: u64,
    packed_codes: &[u8],
    scales: &[f32],
    slot_to_id: &[u64],
    am_version: u32,
) {
    write_full_inner(
        rel,
        bit_width,
        dim,
        n_vectors,
        packed_codes,
        scales,
        slot_to_id,
        am_version,
        None,
        None,
        None,
        /*degraded_lists=*/ 0,
    );
}

/// Prepared parts of an [`IdMapIndex`] required for Phase R-2's
/// persisted rotation + Lloyd-Max codebook.
///
/// Phase Q-0 (v7) note: the SIMD-blocked chain is NO LONGER persisted
/// — it's a pure function of the packed codes (`pack::repack`) and is
/// recomputed once per backend at index-open (see
/// `scan::install_whole_index`). So this struct no longer carries
/// `blocked_codes` / `n_blocks`.
///
/// wire v8 (turbovec 1.0.0): the Lloyd-Max codebook AND the rotation
/// are now deterministic functions of `(bit_width, dim)` and no longer
/// persisted — turbovec 1.0.0 derives them at index-open. The only
/// per-index codebook state that must round-trip is the TQ+ calibration
/// pair (`tqplus_shift`, `tqplus_scale`, each `dim` f32), persisted in
/// the repurposed v3 "rotation" chain as `shift ++ scale`. Both come
/// straight off `IdMapIndex` after `prepare()` via the TQ+ getters.
/// (The meta page's inline codebook slot is still stamped with the
/// DERIVED codebook — see `write_full_inner` — for forward-compat /
/// debugging, but is NOT read back.)
pub(crate) struct PreparedParts<'a> {
    /// TQ+ per-coordinate shift (`dim` f32, or empty = identity).
    pub tqplus_shift: &'a [f32],
    /// TQ+ per-coordinate scale (`dim` f32, or empty = identity).
    pub tqplus_scale: &'a [f32],
}

impl PreparedParts<'_> {
    /// Byte length of the TQ+ chain this will persist (`shift ++
    /// scale`, `2*dim*4`), or 0 when TQ+ is identity/absent (either
    /// array empty). Drives `plan_with_blocked`'s chain-sizing arg.
    pub(crate) fn tqplus_chain_len(&self) -> u64 {
        if self.tqplus_shift.is_empty() || self.tqplus_scale.is_empty() {
            return 0;
        }
        (std::mem::size_of_val(self.tqplus_shift) + std::mem::size_of_val(self.tqplus_scale)) as u64
    }

    /// Concatenated little-endian TQ+ chain bytes (`shift ++ scale`),
    /// or empty when identity/absent. Matches [`read_tqplus`]'s layout.
    pub(crate) fn tqplus_chain_bytes(&self) -> Vec<u8> {
        if self.tqplus_shift.is_empty() || self.tqplus_scale.is_empty() {
            return Vec::new();
        }
        let mut out = Vec::with_capacity(self.tqplus_chain_len() as usize);
        for &v in self.tqplus_shift.iter().chain(self.tqplus_scale.iter()) {
            out.extend_from_slice(&v.to_le_bytes());
        }
        out
    }
}

/// Result of [`reconcile_flush_image`]: the image to write.
pub(crate) struct Reconciled {
    pub codes: Vec<u8>,
    pub scales: Vec<f32>,
    pub ids: Vec<u64>,
    /// Slots whose TID was reused by a row that now sits elsewhere; the
    /// caller must tombstone them.
    pub retired: Vec<usize>,
}

/// v1.29.1 corruption fix #2 (deferred-flush lost-update): compute
/// the reconciled flush image — the CURRENT on-disk state with this
/// transaction's upserts (`touched_ids`) spliced in — as owned
/// `(codes, scales, ids)` byte/f32/u64 arrays.
///
/// This is the pure core of `reconcile_and_write_flush`, factored out
/// so it is unit-testable without a live cluster. It does NOT touch
/// the relation; the caller reads `disk_*` under the exclusive rewrite
/// lock, calls this, then writes the result back under the same lock.
///
/// ## Why this exists
///
/// The pre-fix flush blindly rewrote the WHOLE relfile from the
/// mutating backend's in-memory `IdMapIndex`, which is a snapshot of
/// the on-disk state *at first-mutation time* plus this backend's
/// adds. If a concurrent VACUUM shrank the relfile (deleted dead
/// rows) between that snapshot and this commit, the blind rewrite
/// RESURRECTED the deleted rows (lost update) — the true source of
/// the "id 0 / duplicate id appears in more than one slot"
/// corruption. Reconciling against the CURRENT disk state at flush
/// preserves VACUUM's deletes AND other committed writers' adds,
/// while still landing this txn's upserts.
///
/// ## Algorithm
///
/// Start from the fresh on-disk arrays. For each `id` in
/// `touched_ids` (deduplicated, last-write-wins) look up its codes /
/// scale in the committing backend's snapshot (`snap_*`, indexed by
/// `snap_id_to_slot`):
/// * if the id is already present on disk (`disk_id_to_slot`),
///   overwrite that slot's codes + scale in place (an UPDATE);
/// * otherwise append a new slot (an INSERT).
///
/// The quantized codes are byte-identical whether encoded against the
/// disk index or the snapshot, because the Lloyd-Max codebook +
/// rotation are a deterministic pure function of `(bit_width, dim)`
/// (and the fixed `ROTATION_SEED`) — both indexes share them — so
/// splicing the snapshot's stored code bytes needs no re-encode.
///
/// `stride` is bytes-per-vector (`dim * bit_width / 8`). Returns
/// `(codes, scales, ids)` sized to the reconciled row count.
///
/// Slots below `cell_rows` belong to IVF cells and are only reached by
/// queries near their cell.  A row whose TID is already in such a slot (the
/// heap reused the TID of a vacuumed row) is appended instead, where every
/// query looks, and the old slot is retired.  Pass 0 when slot order carries
/// no meaning.
#[allow(clippy::too_many_arguments)]
pub(crate) fn reconcile_flush_image(
    stride: usize,
    disk_codes: &[u8],
    disk_scales: &[f32],
    disk_ids: &[u64],
    snap_codes: &[u8],
    snap_scales: &[f32],
    snap_ids: &[u64],
    touched_ids: &[u64],
    cell_rows: usize,
) -> Reconciled {
    use std::collections::HashMap;

    let mut out_codes = disk_codes.to_vec();
    let mut out_scales = disk_scales.to_vec();
    let mut out_ids = disk_ids.to_vec();

    // disk id -> slot (position in out_*). Mutated as we append.
    let mut disk_id_to_slot: HashMap<u64, usize> = HashMap::with_capacity(disk_ids.len());
    for (slot, &id) in disk_ids.iter().enumerate() {
        disk_id_to_slot.insert(id, slot);
    }
    // snapshot id -> slot (source of the code bytes to splice).
    let mut snap_id_to_slot: HashMap<u64, usize> = HashMap::with_capacity(snap_ids.len());
    for (slot, &id) in snap_ids.iter().enumerate() {
        snap_id_to_slot.insert(id, slot);
    }

    // Dedup touched ids, last occurrence wins (matches the in-memory
    // index's final state for a re-touched id).
    let mut seen: HashMap<u64, ()> = HashMap::with_capacity(touched_ids.len());
    // Iterate in reverse so the FIRST time we see an id is its LAST
    // upsert; skip earlier duplicates.
    let mut ordered: Vec<u64> = Vec::with_capacity(touched_ids.len());
    for &id in touched_ids.iter().rev() {
        if seen.insert(id, ()).is_none() {
            ordered.push(id);
        }
    }

    let mut retired = Vec::new();
    for &id in &ordered {
        let Some(&snap_slot) = snap_id_to_slot.get(&id) else {
            // The id was touched but is no longer in the snapshot
            // (e.g. removed later in the same txn). Nothing to splice.
            continue;
        };
        let src_codes = &snap_codes[snap_slot * stride..(snap_slot + 1) * stride];
        let src_scale = snap_scales[snap_slot];
        let mut slot = disk_id_to_slot.get(&id).copied();
        if let Some(old) = slot.filter(|&s| s < cell_rows) {
            out_ids[old] = retired_id(old);
            retired.push(old);
            slot = None;
        }
        match slot {
            Some(dst) => {
                // UPDATE in place.
                out_codes[dst * stride..(dst + 1) * stride].copy_from_slice(src_codes);
                out_scales[dst] = src_scale;
                // out_ids[dst] already == id.
            }
            None => {
                // INSERT: append a new slot.
                let dst = out_ids.len();
                out_codes.extend_from_slice(src_codes);
                out_scales.push(src_scale);
                out_ids.push(id);
                disk_id_to_slot.insert(id, dst);
            }
        }
    }

    Reconciled {
        codes: out_codes,
        scales: out_scales,
        ids: out_ids,
        retired,
    }
}

/// The `am_version` a relfile rewrite must stamp: strictly greater than the
/// version currently on disk, and never below what the writer computed.
///
/// `am_version` is half of the scan cache's freshness key
/// `(relfilenode, am_version)` (`cache::scan_lookup`). Every rewrite that
/// changes index content MUST advance it, or a backend that cached the
/// previous state keeps serving it. A deferred-commit writer computes its
/// version as `version_existing + rows` from the meta it loaded at its first
/// insert, which is stale if another writer committed in between; taking the
/// max with `disk + 1` under the exclusive rewrite lock makes every committed
/// rewrite's version unique and increasing. The version grows by one per row
/// inserted into or vacuumed from the index, and REINDEX resets it. At
/// `u32::MAX` it saturates, and sessions would keep serving what they have
/// cached; `saturating_add` only prevents it wrapping back to a small value.
pub(crate) fn next_am_version(on_disk: Option<u32>, proposed: u32) -> u32 {
    match on_disk {
        Some(d) => proposed.max(d.saturating_add(1)),
        None => proposed,
    }
}

#[cfg(test)]
mod next_am_version_tests {
    use super::next_am_version;

    #[test]
    fn overlapping_writer_is_pushed_past_the_committed_version() {
        // A and B both loaded V=1 and each inserted one row (proposed 2);
        // A committed 2, so B must stamp 3, not 2.
        assert_eq!(next_am_version(Some(2), 2), 3);
    }

    #[test]
    fn a_writer_ahead_of_disk_keeps_its_own_count() {
        // One writer, 10 rows from V=1: proposed 11 is already > disk+1.
        assert_eq!(next_am_version(Some(1), 11), 11);
    }

    #[test]
    fn no_meta_on_disk_uses_the_proposal() {
        assert_eq!(next_am_version(None, 1), 1);
    }

    #[test]
    fn never_wraps_at_u32_max() {
        assert_eq!(next_am_version(Some(u32::MAX), 5), u32::MAX);
    }
}

/// Remove from `touched_ids` the rows that are not this transaction's.
///
/// `INSERT ... ON CONFLICT` that loses a race kills its heap tuple after
/// `aminsert` has run.  VACUUM may then free the TID, and another transaction
/// may put its own row there.  Writing the lost row would give that row a
/// wrong vector, or leave an entry for an unused TID, which no later VACUUM
/// reports.  A row still owned here stays owned until the transaction ends, so
/// the answer cannot change before the write.
///
/// # Safety
/// `rel` is the open index the rows belong to.
pub(crate) unsafe fn drop_lost_rows(rel: pg_sys::Relation, touched_ids: &mut Vec<u64>) {
    let form = &*(*rel).rd_index;
    let heap = pg_sys::table_open(form.indrelid, pg_sys::AccessShareLock as pg_sys::LOCKMODE);
    // The validation pass of CREATE INDEX CONCURRENTLY inserts the rows of
    // other transactions.  It holds this lock, which keeps VACUUM away.
    let validating = !form.indisvalid
        && pg_sys::CheckRelationLockedByMe(
            heap,
            pg_sys::ShareUpdateExclusiveLock as pg_sys::LOCKMODE,
            false,
        );
    if (*(*heap).rd_rel).relam == pg_sys::HEAP_TABLE_AM_OID && !validating {
        // By block, to look up each heap page once.
        let mut by_block = touched_ids.clone();
        by_block.sort_unstable();
        by_block.dedup();
        let heap_blocks = nblocks(heap);
        let mut lost = std::collections::HashSet::<u64>::new();
        for ids in by_block.chunk_by(|a, b| a >> 32 == b >> 32) {
            pg_sys::check_for_interrupts!();
            let (block, _) = pgrx::itemptr::u64_to_item_pointer_parts(ids[0]);
            if block >= heap_blocks {
                lost.extend(ids);
                continue;
            }
            let buf = read_block(heap, block, /*exclusive=*/ false);
            let page = pg_sys::BufferGetPage(buf);
            lost.extend(ids.iter().filter(|&&id| !is_own_tuple(page, id)));
            pg_sys::UnlockReleaseBuffer(buf);
        }
        touched_ids.retain(|id| !lost.contains(id));
    }
    pg_sys::table_close(heap, pg_sys::AccessShareLock as pg_sys::LOCKMODE);
}

/// True when this transaction inserted the tuple `id` names on its heap page.
unsafe fn is_own_tuple(page: pg_sys::Page, id: u64) -> bool {
    let (_, offset) = pgrx::itemptr::u64_to_item_pointer_parts(id);
    if offset < 1 || offset > pg_sys::PageGetMaxOffsetNumber(page.cast()) {
        return false;
    }
    let item = pg_sys::PageGetItemId(page, offset);
    if (*item).lp_flags() != pg_sys::LP_NORMAL {
        return false;
    }
    let tuple = pg_sys::PageGetItem(page.cast(), item).cast::<pg_sys::HeapTupleHeaderData>();
    let xmin = pg_sys::submodules::htup::HeapTupleHeaderGetRawXmin(tuple);
    pg_sys::TransactionIdIsCurrentTransactionId(xmin)
}

/// v1.29.1 corruption fix #2: the reconcile-on-flush write path used
/// by the deferred-commit `aminsert` PreCommit callback
/// (`xact::flush_to_relfile`). Takes the EXCLUSIVE relfile-rewrite
/// lock, RE-READS the current on-disk `(codes, scales, ids)` under
/// it, splices this transaction's upserts (`touched_ids`, sourced
/// from the committing backend's snapshot arrays) onto that fresh
/// state via [`reconcile_flush_image`], and writes the reconciled
/// image back — all under the one held lock so no concurrent VACUUM
/// / flush can slip a change between the re-read and the write.
///
/// This replaces the pre-fix blind whole-relfile overwrite from the
/// backend's stale snapshot, which lost concurrent VACUUM deletes.
///
/// Falls back to a plain full write (from the snapshot) ONLY when the
/// index has NO existing on-disk rows to reconcile against (first
/// build from empty / `n_vectors == 0`) or when the on-disk meta is
/// missing — there is nothing to lose in those cases.
///
/// # Safety
/// Caller holds `RowExclusiveLock` on the heap-side relation (the
/// PreCommit path does). Takes + releases the page-level exclusive
/// rewrite lock internally.
#[allow(clippy::too_many_arguments)]
pub(crate) unsafe fn reconcile_and_write_flush(
    rel: pg_sys::Relation,
    bit_width: u8,
    dim: u32,
    snap_codes: &[u8],
    snap_scales: &[f32],
    snap_ids: &[u64],
    touched_ids: &[u64],
    am_version: u32,
    prepared: PreparedParts<'_>,
) -> FlushOutcome {
    // Take the exclusive rewrite lock for the WHOLE reconcile (read
    // current disk state -> splice -> write). Same-xact re-entry
    // (write_full_inner takes it again) does not self-conflict. The
    // lock manager auto-releases at xact end if anything below
    // longjmps.
    lock_relfile_write(rel);

    let disk_meta = read_meta(rel);
    // Two transactions can both insert the first row of an empty index with
    // different dimensions; the second to commit must not mix strides.
    if let Some(m) = disk_meta.filter(|m| m.n_vectors > 0) {
        if m.dim != dim || m.bit_width != bit_width {
            error!(
                "turbovec: cannot add {dim}-dimension, {bit_width}-bit rows to index \"{}\", which holds {}-dimension, {}-bit rows",
                crate::index::scan::index_relname(rel),
                m.dim,
                m.bit_width
            );
        }
    }
    // v2.14.1: the version this flush stamps must be STRICTLY greater than
    // what is on disk now. `am_version` is this writer's own
    // `version_existing + rows`, computed from the meta it loaded at its first
    // insert; a writer that committed in between has already stamped at least
    // that, so two overlapping writers each inserting one row would both stamp
    // V+1 and the second content change would leave the scan cache's
    // `(relfilenode, am_version)` key unchanged -- a backend that cached the
    // first commit keeps serving it. Read under the exclusive rewrite lock
    // taken above, so no other writer can slip in between.
    let am_version = next_am_version(disk_meta.as_ref().map(|m| m.am_version), am_version);
    // Phase Z1: remember whether this index was built IVF, BEFORE the
    // rewrite plans a fresh (necessarily flat) meta page. This append
    // cannot place the row in its cell without an O(n) reshuffle, so the
    // index really does degrade to a flat scan -- but `lists` must
    // survive so that degradation is REPORTABLE
    // (`turbovec.index_is_degraded()` + the throttled `ambeginscan`
    // WARNING) instead of the IVF identity being silently erased.
    // Read under the already-held exclusive rewrite lock.
    let degraded_lists = match &disk_meta {
        Some(m) if m.index_was_ivf() => m.lists,
        _ => 0,
    };

    // Phase Z5 (bounded delta): read the EXISTING coarse centroids and cell
    // directory so this flush can write them back UNCHANGED instead of
    // dropping them. That is the whole mechanism -- no format change.
    //
    // Why it is sound: `reconcile_flush_image` keeps every existing row at
    // its current slot (UPDATE writes in place) and APPENDS new rows at the
    // tail. So after this flush, slots `[0, D)` are still exactly the
    // cell-partitioned region the directory describes, and `[D, n_live)` is
    // a delta the scan searches exhaustively. `D` is the directory's own
    // `total_vectors()`, so the delta length is DERIVABLE
    // (`n_live - D`) and needs no new meta field.
    //
    // VACUUM does not disturb this: an IVF index TOMBSTONES rather than
    // swap-removing (Phase E-2), so slot indices are stable and the
    // tombstone bitmap is ANDed in separately.
    //
    // Bounded: `ivf_delta_within_bound` decides whether the delta is still
    // small enough to be worth searching exhaustively. Past the bound we
    // keep today's behaviour (drop the chains, degrade to flat, report it),
    // so the delta cannot grow unbounded and silently become an O(n) scan
    // with extra bookkeeping.
    let preserved_ivf: Option<(Vec<f32>, Vec<u8>, u32)> = match &disk_meta {
        Some(m) if m.index_was_ivf() && !m.is_degraded() => {
            let centroids = read_coarse_centroids(rel, m);
            let dir_bytes = read_cell_directory_bytes(rel, m);
            // Only carry them forward if both are INTACT for this `lists`
            // (a partial/short read means something is already wrong, and
            // re-stamping half a layout is how chains get corrupted).
            let want_centroids = (m.lists as usize) * (m.dim as usize);
            let want_dir = (m.lists as usize) * crate::index::ivf::CellEntry::ENCODED_BYTES;
            if centroids.len() == want_centroids && dir_bytes.len() == want_dir {
                Some((centroids, dir_bytes, m.lists))
            } else {
                None
            }
        }
        _ => None,
    };
    let stride = (dim as usize) * (bit_width as usize) / 8;

    // v2.14.1: carry the on-disk tombstone bitmap through this rewrite. An
    // IVF (or 1-bit) index TOMBSTONES dead slots on VACUUM rather than
    // removing them; `write_full_inner` plans a fresh meta with no
    // tombstone chain, so before this fix every insert flush silently
    // un-tombstoned every VACUUM delete and the dead rows came back in
    // results. Read under the held rewrite lock, like the chains.
    let disk_tombstones: Vec<u8> = match &disk_meta {
        Some(m) if m.n_vectors > 0 => read_tombstones(rel, m),
        _ => Vec::new(),
    };
    let disk_n: usize = disk_meta.as_ref().map_or(0, |m| m.n_vectors as usize);
    let cell_rows = preserved_ivf.as_ref().map_or(0, |(_, dir, lists)| {
        crate::index::ivf::CellDirectory::decode(dir, *lists as usize).total_vectors()
    });

    let image = match disk_meta {
        Some(m) if m.n_vectors > 0 => {
            // Re-read current on-disk chains under the held lock.
            let codes = read_chain(
                rel,
                m.codes_first,
                m.stride_bytes,
                m.rows_per_codes_page,
                m.n_vectors,
            );
            let scales_bytes = read_chain(
                rel,
                m.scales_first,
                std::mem::size_of::<f32>() as u32,
                m.rows_per_scales_page,
                m.n_vectors,
            );
            let ids_bytes = read_chain(
                rel,
                m.ids_first,
                std::mem::size_of::<u64>() as u32,
                m.rows_per_ids_page,
                m.n_vectors,
            );
            let disk_scales: Vec<f32> = scales_bytes
                .chunks_exact(4)
                .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
                .collect();
            let disk_ids: Vec<u64> = ids_bytes
                .chunks_exact(8)
                .map(|c| u64::from_le_bytes([c[0], c[1], c[2], c[3], c[4], c[5], c[6], c[7]]))
                .collect();
            // v1.29.4 corruption fix (deferred-flush GUARD, belt-and-
            // suspenders): before we splice this txn's upserts onto the
            // CURRENT on-disk ids and re-persist them, verify the on-disk
            // ids we just read are a clean bijection. If a PRE-FIX binary
            // (or any other cause) already left an id-0 / duplicate slot on
            // disk, reconciling onto it would ENTRENCH the corruption
            // (re-persist the bad slots as "real" data). Aborting the flush
            // here with an actionable REINDEX hint is retryable; silently
            // re-persisting on-disk corruption is not. The meta-LAST
            // ordering above prevents this binary from CREATING the hole;
            // this guard stops it from PROPAGATING a pre-existing one.
            // GATED to the bijective flat/single kind (`lists == 0`):
            // an IVF index (`lists > 0`) legitimately repeats an external
            // id across cells (soft-assignment to the 2nd..Mth nearest
            // cell), so `first_duplicate_id` would FALSE-POSITIVE on
            // every real IVF index and reject the first INSERT into it.
            // (The in-memory reload degrades IVF->flat on insert, but the
            // on-disk `disk_ids` we read here is still the soft-assigned
            // IVF image, so it must NOT be dup-checked.) Matches the
            // `meta.lists == 0` gate on the insert/read paths.
            if m.lists == 0 {
                if let Some(bad) = crate::index::scan::first_duplicate_id(&disk_ids) {
                    unlock_relfile_write(rel);
                    let idx_name = crate::index::scan::index_relname(rel);
                    pgrx::ereport!(
                        pgrx::PgLogLevel::ERROR,
                        pgrx::PgSqlErrorCode::ERRCODE_DATA_CORRUPTED,
                        format!(
                            "turbovec deferred-flush: refusing to reconcile onto a corrupt .tvim id table in index \"{idx_name}\" (id {bad} appears in more than one slot on disk); aborting this transaction to avoid entrenching the corruption"
                        ),
                        format!(
                            "Run `REINDEX INDEX {idx_name};` to rebuild it from the heap. This on-disk state was left by an older binary (pre-v1.29.4) whose in-place relfile rewrite could tear on `pg_terminate_backend`/cancel; v1.29.4 writes the meta page LAST so new flushes can no longer create it."
                        )
                    );
                }
            }
            reconcile_flush_image(
                stride,
                &codes,
                &disk_scales,
                &disk_ids,
                snap_codes,
                snap_scales,
                snap_ids,
                touched_ids,
                cell_rows as usize,
            )
        }
        _ => {
            // No rows on disk. That is NOT "nothing to reconcile against":
            // the disk may be empty because a VACUUM removed every row after
            // this backend loaded its snapshot, and writing the snapshot
            // as-is would resurrect all of them (v2.14.1; their heap tuples
            // are dead and the TIDs may already be reused). Reconcile
            // against an EMPTY image like any other flush, so only this
            // transaction's own upserts land. A genuinely fresh index gives
            // the same result: every row in its snapshot is a touched id.
            // Keep the snapshot rows this transaction touched, in snapshot
            // order: the same row set reconcile_flush_image would give, but
            // order-preserving (a fresh index's bulk load stays byte-identical
            // to 2.14.0) and with one set instead of two O(n) maps.
            let touched: std::collections::HashSet<u64> = touched_ids.iter().copied().collect();
            let mut oc = Vec::with_capacity(snap_codes.len());
            let mut os = Vec::with_capacity(snap_scales.len());
            let mut oi = Vec::with_capacity(snap_ids.len());
            for (slot, id) in snap_ids.iter().enumerate() {
                if touched.contains(id) {
                    oc.extend_from_slice(&snap_codes[slot * stride..(slot + 1) * stride]);
                    os.push(snap_scales[slot]);
                    oi.push(*id);
                }
            }
            Reconciled {
                codes: oc,
                scales: os,
                ids: oi,
                retired: Vec::new(),
            }
        }
    };
    let n_vectors = image.ids.len() as u64;
    let (out_codes, out_scales, out_ids) = (image.codes, image.scales, image.ids);

    // Phase Z5: decide between carrying the cell layout forward (delta) and
    // dropping it (degrade to flat, pre-Z5 behaviour).
    //
    // `cell_rows` is what the directory partitions; everything past it is the
    // append region the scan will sweep exhaustively. Keep the layout only
    // while that region is within the configured bound -- past it the sweep
    // would cost more than it saves and we are better off admitting the
    // degradation (which Z1 makes reportable).
    let ivf_carry = match &preserved_ivf {
        Some((centroids, dir_bytes, lists)) => {
            if ivf_delta_within_bound(cell_rows, n_vectors) {
                Some(IvfParts {
                    lists: *lists,
                    coarse_centroids: centroids,
                    cell_dir_bytes: dir_bytes,
                    colbert: false,
                })
            } else {
                None
            }
        }
        None => None,
    };
    // When the layout IS carried, the index is not degraded, so the Z1
    // degraded stamp must not fire (it would report a healthy index as
    // needing REINDEX and make `is_degraded()` disable the cells it just
    // preserved). `write_full_inner` ignores `degraded_lists` whenever
    // `ivf` is `Some`, but pass 0 so the intent is explicit at the call.
    let degraded_lists = if ivf_carry.is_some() {
        0
    } else {
        degraded_lists
    };

    // Existing slots keep their positions, so the disk bitmap stays valid for
    // slots `[0, disk_n)`.  A slot this transaction wrote its own row into is
    // live again, a retired slot is dead, and appended slots are live (0).
    let mut tombstones = disk_tombstones;
    if image.retired.is_empty() && tombstones.iter().all(|&b| b == 0) {
        tombstones.clear();
    } else {
        tombstones.resize((n_vectors as usize).div_ceil(8), 0);
        let touched: std::collections::HashSet<u64> = touched_ids.iter().copied().collect();
        for (slot, id) in out_ids.iter().enumerate().take(disk_n) {
            if touched.contains(id) {
                tombstones[slot / 8] &= !(1u8 << (slot % 8));
            }
        }
        for slot in image.retired {
            tombstones[slot / 8] |= 1u8 << (slot % 8);
        }
    }

    write_full_inner_with_tombstones(
        rel,
        bit_width,
        dim,
        n_vectors,
        &out_codes,
        &out_scales,
        &out_ids,
        am_version,
        Some(prepared),
        ivf_carry,
        None,
        (!tombstones.is_empty()).then_some(tombstones.as_slice()),
        degraded_lists,
        // Every slot rewritten or retired here carries the TID of a row this
        // transaction inserted, so no committed row lives in it.
        /*in_place=*/
        true,
    );

    unlock_relfile_write(rel);

    // The committing backend keeps its in-memory snapshot cached after the
    // flush. That copy is only current if the image just written IS the
    // snapshot, i.e. no other writer or VACUUM changed the index since this
    // backend loaded it. Compare the persisted ids + codes + scales with the
    // snapshot rather than reasoning about versions: a reconcile that merged
    // anyone else's change (or dropped a VACUUM'd row) differs here.
    FlushOutcome {
        stamped_version: am_version,
        carries_tombstones: !tombstones.is_empty(),
        snapshot_is_current: out_ids.as_slice() == snap_ids
            && out_codes.as_slice() == snap_codes
            && out_scales.len() == snap_scales.len()
            && out_scales
                .iter()
                .zip(snap_scales)
                .all(|(a, b)| a.to_bits() == b.to_bits()),
    }
}

/// Result of [`reconcile_and_write_flush`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FlushOutcome {
    /// The `am_version` written to the meta page.
    pub stamped_version: u32,
    /// Whether the committing backend's cached snapshot equals the image
    /// written. When false the caller must not keep serving the snapshot.
    pub snapshot_is_current: bool,
    /// Whether the written image carries a VACUUM tombstone bitmap (IVF after
    /// VACUUM). A cached `Mutable` copy cannot apply it, so even a current
    /// snapshot must not be SCANNED; it may still seed the next insert.
    pub carries_tombstones: bool,
}

/// IVF coarse-quantizer parts persisted in v4 (IVF-1). Written by
/// [`write_full_with_prepared_ivf`] when an index is built
/// `WITH (lists > 0)`.
///
/// `lists` is `nlist`; `coarse_centroids` is the row-major
/// `lists * dim` f32 coarse codebook in the **rotated** space
/// (cells live in the same space the fine quantizer and query
/// use); `cell_dir_bytes` is the packed cell directory
/// (`lists * CellEntry::ENCODED_BYTES` little-endian bytes,
/// produced by `ivf::CellDirectory::encode`).
pub(crate) struct IvfParts<'a> {
    pub lists: u32,
    pub coarse_centroids: &'a [f32],
    pub cell_dir_bytes: &'a [u8],
    /// Phase F-2: stamp the meta page as a ColBERT / multivector
    /// token index (`mark_colbert()`, wire v5) when `true`. A normal
    /// single-vector IVF build leaves this `false`, so the meta stays
    /// byte-identical to the v4 wire format.
    pub colbert: bool,
}

/// Phase G-2a graph parts, persisted by
/// [`write_full_with_prepared_graph`] when an index is built
/// `WITH (graph = true)`.
///
/// `offsets_bytes` / `neighbors_bytes` are the two concatenated CSR
/// sub-chains produced by `graph::GraphAdjacency::encode_offsets` /
/// `encode_neighbors`; `entry_point` is the slot id greedy search
/// starts from (`graph::build_vamana`'s second return value).
pub(crate) struct GraphParts<'a> {
    pub offsets_bytes: &'a [u8],
    pub neighbors_bytes: &'a [u8],
    pub entry_point: u32,
}

/// High-level helper: write a fully-built `IdMapIndex` plus the
/// prepared SIMD-blocked layout and inline codebook to the
/// relation. Backends opening the resulting v2 index skip both
/// `pack::repack` and the Lloyd-Max codebook compute on first
/// scan — the headline Phase P win.
///
/// # Safety
///
/// Same constraints as [`write_full`]: caller holds an exclusive
/// relation lock.
#[allow(clippy::too_many_arguments)]
pub(crate) unsafe fn write_full_with_prepared(
    rel: pg_sys::Relation,
    bit_width: u8,
    dim: u32,
    n_vectors: u64,
    packed_codes: &[u8],
    scales: &[f32],
    slot_to_id: &[u64],
    am_version: u32,
    prepared: PreparedParts<'_>,
) {
    write_full_inner(
        rel,
        bit_width,
        dim,
        n_vectors,
        packed_codes,
        scales,
        slot_to_id,
        am_version,
        Some(prepared),
        None,
        None,
        /*degraded_lists=*/ 0,
    );
}

/// High-level helper: same as [`write_full_with_prepared`] but also
/// persists the v4 IVF chains (coarse centroids + cell directory).
/// The caller must have already reordered `packed_codes` / `scales`
/// / `slot_to_id` into cell-contiguous order matching `ivf`'s cell
/// directory (IVF-1 build path in `build.rs`).
///
/// # Safety
///
/// Same constraints as [`write_full`]: caller holds an exclusive
/// relation lock.
#[allow(clippy::too_many_arguments)]
pub(crate) unsafe fn write_full_with_prepared_ivf(
    rel: pg_sys::Relation,
    bit_width: u8,
    dim: u32,
    n_vectors: u64,
    packed_codes: &[u8],
    scales: &[f32],
    slot_to_id: &[u64],
    am_version: u32,
    prepared: PreparedParts<'_>,
    ivf: IvfParts<'_>,
) {
    write_full_inner(
        rel,
        bit_width,
        dim,
        n_vectors,
        packed_codes,
        scales,
        slot_to_id,
        am_version,
        Some(prepared),
        Some(ivf),
        None,
        /*degraded_lists=*/ 0,
    );
}

/// High-level helper: same as [`write_full_with_prepared`] but also
/// persists the v6 graph adjacency chain (Phase G-2a). The caller
/// (the graph build path in `build.rs`) has already built the
/// `IdMapIndex`/codes/scales/ids exactly as a flat build would (a
/// graph node's vector storage is identical to a flat index's row)
/// and separately run `graph::build_vamana` over the same corpus to
/// get the adjacency + entry point.
///
/// # Safety
///
/// Same constraints as [`write_full`]: caller holds an exclusive
/// relation lock.
#[allow(clippy::too_many_arguments)]
pub(crate) unsafe fn write_full_with_prepared_graph(
    rel: pg_sys::Relation,
    bit_width: u8,
    dim: u32,
    n_vectors: u64,
    packed_codes: &[u8],
    scales: &[f32],
    slot_to_id: &[u64],
    am_version: u32,
    prepared: PreparedParts<'_>,
    graph: GraphParts<'_>,
) {
    write_full_inner(
        rel,
        bit_width,
        dim,
        n_vectors,
        packed_codes,
        scales,
        slot_to_id,
        am_version,
        Some(prepared),
        None,
        Some(graph),
        /*degraded_lists=*/ 0,
    );
}

/// C1: [`write_full_with_prepared_graph`] that ALSO re-persists the
/// per-slot tombstone bitmap in the SAME rewrite (one meta commit).
///
/// `insert_graph_row` must use this, not the two-write pair it used
/// before (`write_full_with_prepared_graph` +
/// `write_tombstones_and_meta`): the first write plans a fresh meta
/// with NO tombstone chain, so between the two commits the on-disk
/// index has silently forgotten every VACUUM delete, and a crash /
/// cancel in that window un-tombstones them permanently. Pass an
/// empty slice when the index has no tombstones.
///
/// # Safety
/// Same constraints as [`write_full`]: caller holds an exclusive
/// relation lock (and, for the C1 read-modify-write, the relfile
/// rewrite lock across the whole read -> recompute -> write).
#[allow(clippy::too_many_arguments)]
pub(crate) unsafe fn write_full_with_prepared_graph_and_tombstones(
    rel: pg_sys::Relation,
    bit_width: u8,
    dim: u32,
    n_vectors: u64,
    packed_codes: &[u8],
    scales: &[f32],
    slot_to_id: &[u64],
    am_version: u32,
    prepared: PreparedParts<'_>,
    graph: GraphParts<'_>,
    tombstones: &[u8],
) {
    write_full_inner_with_tombstones(
        rel,
        bit_width,
        dim,
        n_vectors,
        packed_codes,
        scales,
        slot_to_id,
        am_version,
        Some(prepared),
        None,
        Some(graph),
        if tombstones.is_empty() {
            None
        } else {
            Some(tombstones)
        },
        /*degraded_lists=*/ 0,
        /*in_place=*/ false,
    );
}

/// Store a ColBERT index whose rows are those of `meta` plus some at the end,
/// keeping its cells and calibration.
///
/// # Safety
/// Caller must hold the exclusive rewrite lock and have read `meta` and the
/// rows under it.
#[allow(clippy::too_many_arguments)]
pub(crate) unsafe fn append_colbert(
    rel: pg_sys::Relation,
    meta: &MetaPageData,
    dim: u32,
    packed_codes: &[u8],
    scales: &[f32],
    slot_to_id: &[u64],
    prepared: PreparedParts<'_>,
    tombstones: &[u8],
) {
    let centroids = read_coarse_centroids(rel, meta);
    let cell_dir = read_cell_directory_bytes(rel, meta);
    write_full_inner_with_tombstones(
        rel,
        meta.bit_width,
        dim,
        slot_to_id.len() as u64,
        packed_codes,
        scales,
        slot_to_id,
        meta.am_version.saturating_add(1),
        Some(prepared),
        Some(IvfParts {
            // An index that came out of a crash (init fork) has none, but only
            // an IVF index may hold a TID in several slots.
            lists: meta.lists.max(1),
            coarse_centroids: &centroids,
            cell_dir_bytes: &cell_dir,
            colbert: true,
        }),
        None,
        (!tombstones.is_empty()).then_some(tombstones),
        /*degraded_lists=*/ 0,
        /*in_place=*/ true,
    );
}

/// Layout state handed from [`write_packed_phase`] to
/// [`write_blocked_phase_and_meta`]: the planned chain offsets and
/// page counts for the row-major code / scales / ids chains, plus
/// the build-time configuration that phase 2 needs to re-plan with
/// the blocked + rotation byte sizes filled in.
///
/// **Phase W-2 (v1.7.0) introduced this split. It was reverted in
/// v1.7.1** — for the regression
/// analysis. The struct and its two helper functions
/// (`write_packed_phase`, `write_blocked_phase_and_meta`) are
/// kept as parked dead-code APIs because a future Phase W-3
/// attempt (e.g. streaming `pack::repack`) may want to revisit a
/// split-write design from a different angle. They have no
/// callers in pg_turbovec after the revert.
#[allow(dead_code)]
pub(crate) struct PackedPhaseLayout {
    /// `bit_width` from the build config; phase 2 re-plans with it.
    pub bit_width: u8,
    /// `dim` from the build config; phase 2 re-plans with it.
    pub dim: u32,
    /// `n_vectors` from the build config; phase 2 re-plans with it.
    pub n_vectors: u64,
    /// `am_version` to stamp on the final meta page.
    pub am_version: u32,
    /// First block number of the row-major codes chain (always 1
    /// today; carried explicitly so the assertion in phase 2 has
    /// something to check against).
    pub codes_first_blkno: pg_sys::BlockNumber,
    /// Number of pages in the codes chain.
    pub codes_n_pages: u32,
    /// First block number of the per-vector scales chain.
    pub scales_first_blkno: pg_sys::BlockNumber,
    /// Number of pages in the scales chain.
    pub scales_n_pages: u32,
    /// First block number of the slot-to-id chain.
    pub ids_first_blkno: pg_sys::BlockNumber,
    /// Number of pages in the ids chain.
    pub ids_n_pages: u32,
}

/// Phase 1 of the split write: serialise `(packed_codes, scales,
/// slot_to_id)` into relfile pages. The meta page is **not** yet
/// written — by deferring the meta to phase 2 we keep the
/// “meta page is the atomic-complete signal” invariant: a crash
/// between phases leaves a relfile whose block 0 is either
/// zero-filled (fresh build) or carries the previous index’s meta
/// (REINDEX); either way `ambeginscan` either treats it as empty
/// or sees the old layout. The new chains, while persisted, are
/// unreferenced until phase 2 commits the new meta.
///
/// Returns a [`PackedPhaseLayout`] handle that phase 2 must be
/// called with. Between the two calls the caller may safely drop
/// the in-memory `packed_codes` Vec (e.g. via
/// `IdMapIndex::take_packed_codes()`).
///
/// # Safety
///
/// Caller must hold an exclusive relation lock and have ensured
/// the index isn't being concurrently scanned (same constraint as
/// [`write_full`] and [`write_full_with_prepared`]).
///
/// **Parked dead code as of v1.7.1** — Phase W-2's split-write
/// design was reverted; see the [`PackedPhaseLayout`] doc comment.
#[allow(dead_code)]
pub(crate) unsafe fn write_packed_phase(
    rel: pg_sys::Relation,
    bit_width: u8,
    dim: u32,
    n_vectors: u64,
    packed_codes: &[u8],
    scales: &[f32],
    slot_to_id: &[u64],
    am_version: u32,
) -> PackedPhaseLayout {
    assert_eq!(slot_to_id.len() as u64, n_vectors);
    assert_eq!(scales.len() as u64, n_vectors);
    if n_vectors > 0 {
        let stride = MetaPageData::codes_stride(bit_width, dim) as usize;
        debug_assert_eq!(
            packed_codes.len(),
            (n_vectors as usize) * stride,
            "packed_codes length must equal n_vectors * (dim/8)*bit_width",
        );
    }

    // Plan the codes/scales/ids chains. blocked/rotation are not
    // known yet (their byte sizes depend on prepare_eager output);
    // pass 0/0/0 so phase 1 doesn't reserve space for them. The
    // resulting codes_first / scales_first / ids_first are the
    // same in this plan as in the final phase-2 plan because
    // `MetaPageData::plan_with_blocked` lays out blocked/rotation
    // AFTER ids — the row-major chain offsets are stable across
    // re-planning.
    let plan = MetaPageData::plan_with_blocked(bit_width, dim, n_vectors, am_version, 0, 0, 0);
    let layout = PackedPhaseLayout {
        bit_width,
        dim,
        n_vectors,
        am_version,
        codes_first_blkno: plan.codes_first,
        codes_n_pages: plan.codes_count,
        scales_first_blkno: plan.scales_first,
        scales_n_pages: plan.scales_count,
        ids_first_blkno: plan.ids_first,
        ids_n_pages: plan.ids_count,
    };

    if n_vectors == 0 {
        // No row chains to write. Phase 2 will plan the empty
        // layout, write the meta page, and (if needed) extend
        // block 0.
        return layout;
    }

    // Pre-extend so the chain offsets we just planned are valid
    // pages on disk before any reader could see them. Phase 2 may
    // extend further (for blocked + rotation) but never shrinks.
    let row_chain_total = 1 + layout.codes_n_pages + layout.scales_n_pages + layout.ids_n_pages;
    let existing_before = nblocks(rel);
    if existing_before < row_chain_total {
        extend_to(rel, row_chain_total);
    }

    write_chain_at(
        rel,
        layout.codes_first_blkno,
        packed_codes,
        plan.stride_bytes,
        plan.rows_per_codes_page,
        n_vectors,
    );

    // Scales chain. Reinterpret f32 slice as raw bytes.
    let scales_bytes: &[u8] =
        std::slice::from_raw_parts(scales.as_ptr().cast::<u8>(), std::mem::size_of_val(scales));
    write_chain_at(
        rel,
        layout.scales_first_blkno,
        scales_bytes,
        std::mem::size_of::<f32>() as u32,
        plan.rows_per_scales_page,
        n_vectors,
    );

    // Ids chain.
    let ids_bytes: &[u8] = std::slice::from_raw_parts(
        slot_to_id.as_ptr().cast::<u8>(),
        std::mem::size_of_val(slot_to_id),
    );
    write_chain_at(
        rel,
        layout.ids_first_blkno,
        ids_bytes,
        std::mem::size_of::<u64>() as u32,
        plan.rows_per_ids_page,
        n_vectors,
    );

    layout
}

/// Phase 2 of the split write: materialise the SIMD-blocked
/// layout, the persisted rotation matrix, and the inline
/// codebook, then write the meta page LAST. Caller must have
/// invoked [`write_packed_phase`] previously and dropped its
/// in-memory `packed_codes` Vec (or kept it; the bytes on disk
/// are already independent of the in-memory copy). After this
/// call returns the relfile is complete and visible to
/// `ambeginscan`.
///
/// Writing the meta page LAST gives us the same crash-safety
/// guarantee the standard PG index AMs (hash, gist) rely on:
/// a crash anywhere before the meta-page WAL record commits
/// leaves block 0 in its previous state (zero-filled for a
/// fresh build, the previous meta for REINDEX). Readers see
/// the index as either empty/legacy (zero magic) or as the
/// previous version, never as a half-written new layout.
///
/// The phase-2 plan re-derives the chain offsets with
/// `MetaPageData::plan_with_blocked` filled in for the actual
/// blocked/rotation byte sizes. We assert the codes / scales /
/// ids offsets match phase 1's plan; they must, because
/// `plan_with_blocked` always lays the row-major chains out
/// first, before any blocked/rotation chain.
///
/// # Safety
///
/// Same constraints as [`write_full`].
///
/// **Parked dead code as of v1.7.1** — Phase W-2's split-write
/// design was reverted; see the [`PackedPhaseLayout`] doc comment.
#[allow(dead_code)]
pub(crate) unsafe fn write_blocked_phase_and_meta(
    rel: pg_sys::Relation,
    layout: PackedPhaseLayout,
    prepared: Option<PreparedParts<'_>>,
) {
    let (_n_blocks_blocked, rotation_bytes) = match &prepared {
        Some(p) => (0u32, p.tqplus_chain_len()),
        None => (0, 0),
    };
    let mut meta = MetaPageData::plan_with_blocked(
        layout.bit_width,
        layout.dim,
        layout.n_vectors,
        layout.am_version,
        /* blocked_bytes = */ 0,
        /* n_blocks_blocked = */ 0,
        rotation_bytes,
    );
    if let Some(p) = &prepared {
        // wire v8: the inline codebook slot is stamped with the DERIVED
        // codebook (a pure fn of (bit_width, dim)); it is forward-compat
        // /debug only and is NOT read back (the reader derives it too).
        let _ = &p; // p carries only TQ+ now
        let (deriv_boundaries, deriv_centroids) =
            turbovec::expected_codebook(layout.bit_width as usize, layout.dim as usize);
        meta.set_codebook(&deriv_centroids, &deriv_boundaries);
    }

    if layout.n_vectors > 0 {
        // The phase-1 layout must agree with what plan_with_blocked
        // computes now, modulo the new blocked/rotation chains. If
        // this ever fails, plan_with_blocked has changed its chain
        // ordering and we'd be writing blocked bytes into stale
        // codes/scales/ids ranges — catch it here, not on a corrupt
        // index three months from now.
        debug_assert_eq!(meta.codes_first, layout.codes_first_blkno);
        debug_assert_eq!(meta.codes_count, layout.codes_n_pages);
        debug_assert_eq!(meta.scales_first, layout.scales_first_blkno);
        debug_assert_eq!(meta.scales_count, layout.scales_n_pages);
        debug_assert_eq!(meta.ids_first, layout.ids_first_blkno);
        debug_assert_eq!(meta.ids_count, layout.ids_n_pages);
    }

    let new_total = meta.total_blocks().max(1);
    let existing_before = nblocks(rel);
    if existing_before < new_total {
        extend_to(rel, new_total);
    }

    if layout.n_vectors > 0 {
        if let Some(p) = &prepared {
            // Phase Q-0 (v7): the SIMD-blocked chain is no longer
            // persisted. wire v8: the (repurposed) chain now carries
            // the TQ+ arrays (shift ++ scale), not a rotation matrix.
            let tqplus_buf = p.tqplus_chain_bytes();
            if !tqplus_buf.is_empty() {
                write_chain_at(
                    rel,
                    meta.rotation_first,
                    &tqplus_buf,
                    1,
                    crate::index::page::PAYLOAD_BYTES as u32,
                    tqplus_buf.len() as u64,
                );
            }
        }
    }

    // Meta page LAST: this is the atomic-complete signal. A crash
    // before this WAL record commits leaves block 0 in its
    // previous state.
    write_meta(rel, &meta);

    // Phase L hardening (item 3): release any trailing blocks left
    // over from a larger previous layout. After a shrinking
    // REINDEX or `ambulkdelete` consolidation, without this the
    // dropped rows linger as orphan pages until the next REINDEX.
    let existing_after = nblocks(rel);
    if existing_after > new_total {
        pg_sys::RelationTruncate(rel, new_total);
    }
}

/// Issue #1: write an EMPTY IVF relfile (TurboQuant/flat-coded kind)
/// that is explicitly marked *degraded* rather than silently flat.
///
/// An IVF index built over zero rows (empty table, or `TRUNCATE`d and
/// reloaded) has no cells to train, so it serves as a flat scan. That
/// trade-off is fine; being SILENT about it violates the AGENTS.md
/// "degradation must be observable" rule. Stamping `ivf_degraded`
/// (with `lists` preserved) makes `index_was_ivf()` true so
/// `turbovec.index_is_degraded()` returns true and the throttled
/// `ambeginscan` WARNING fires, telling the operator to `REINDEX`
/// once the table is loaded. No chains are written, so the scan path
/// takes the flat fallback deterministically. Byte-identical to the
/// Z1 degrading-flush contract (`degraded_lists` branch of
/// `write_full_inner_with_tombstones`); `lists == 0` writes a plain
/// flat meta as before.
///
/// # Safety
/// Caller must hold an exclusive relation lock.
pub(crate) unsafe fn write_full_empty_ivf_degraded(
    rel: pg_sys::Relation,
    bit_width: u8,
    dim: u32,
    am_version: u32,
    lists: u32,
) {
    write_full_inner(
        rel,
        bit_width,
        dim,
        0,
        &[],
        &[],
        &[],
        am_version,
        None,
        None,
        None,
        lists,
    );
}

/// Issue #1, 1-bit sign-BQ twin: write an EMPTY IVF+BQ relfile marked
/// degraded. Same contract as [`write_full_empty_ivf_degraded`] via
/// `write_full_bq_parts`' `degraded_lists` branch; `lists == 0`
/// writes a plain flat-BQ meta as before.
///
/// # Safety
/// Caller must hold an exclusive relation lock.
pub(crate) unsafe fn write_full_empty_bq_ivf_degraded(
    rel: pg_sys::Relation,
    dim: u32,
    am_version: u32,
    lists: u32,
) {
    write_full_bq_parts(
        rel,
        dim,
        0,
        &[],
        &[],
        &[],
        am_version,
        None,
        &[],
        lists,
        false,
    );
}

#[allow(clippy::too_many_arguments)]
unsafe fn write_full_inner(
    rel: pg_sys::Relation,
    bit_width: u8,
    dim: u32,
    n_vectors: u64,
    packed_codes: &[u8],
    scales: &[f32],
    slot_to_id: &[u64],
    am_version: u32,
    prepared: Option<PreparedParts<'_>>,
    ivf: Option<IvfParts<'_>>,
    graph: Option<GraphParts<'_>>,
    degraded_lists: u32,
) {
    write_full_inner_with_tombstones(
        rel,
        bit_width,
        dim,
        n_vectors,
        packed_codes,
        scales,
        slot_to_id,
        am_version,
        prepared,
        ivf,
        graph,
        None,
        degraded_lists,
        /*in_place=*/ false,
    )
}

/// [`write_full_inner`] plus an OPTIONAL per-slot tombstone bitmap
/// persisted in the SAME rewrite (C1, v2.0.x): planned into the meta
/// page before the single meta write, so a crash can never land
/// between "rows written" and "tombstones re-referenced".
///
/// Before this, the graph insert path called
/// `write_full_with_prepared_graph` (which plans a fresh meta with NO
/// tombstone chain, silently un-referencing the bitmap) and then a
/// SECOND `write_tombstones_and_meta` to put it back — two meta
/// commits, with a window in between where the on-disk index has
/// forgotten every VACUUM delete. `Some(bitmap)` folds both into one
/// atomic-complete meta write; `None` preserves the previous
/// behaviour for every other caller (which carries no tombstones).
#[allow(clippy::too_many_arguments)]
unsafe fn write_full_inner_with_tombstones(
    rel: pg_sys::Relation,
    bit_width: u8,
    dim: u32,
    n_vectors: u64,
    packed_codes: &[u8],
    scales: &[f32],
    slot_to_id: &[u64],
    am_version: u32,
    prepared: Option<PreparedParts<'_>>,
    ivf: Option<IvfParts<'_>>,
    graph: Option<GraphParts<'_>>,
    tombstones: Option<&[u8]>,
    degraded_lists: u32,
    in_place: bool,
) {
    // v1.7.1 revert: restored to v1.6.0's single-pass batched-
    // GenericXLog flow. Phase W-2 (v1.7.0) split this into
    // `write_packed_phase` + `write_blocked_phase_and_meta` so
    // ambuild could drop `packed_codes` between the two halves.
    // Validation on `meh` at 10 M × 1536-d showed the split made
    // the build 53% slower (5052 → 7748 s) and used 2.7 GiB of
    // swap (vs 0 in v1.6.0) without actually lowering peak RSS
    // (the "freed" heap pages just migrated to pinned shared
    // buffers, which `ps -o rss` still counts). See
    // `benches/results/phase_w_2_validate_meh_10m_2026_05_27.json`
    // and  for the full analysis.
    // HARD PERSIST-SITE GUARD (v1.28.4): `slot_to_id` is the SINGLE
    // SOURCE OF TRUTH for the on-disk row count. These are `assert_eq!`
    // (NOT `debug_assert_eq!`) on purpose — they run in release builds
    // too, so a row-count drift (`n_vectors` disagreeing with the
    // actual ids/scales arrays) ALWAYS aborts the transaction here
    // rather than persisting a meta page that over-reads the ids chain
    // into zeroed trailing slots (which reloads as the reported
    // "duplicate ids (id 0 in more than one slot)" corruption). Do NOT
    // downgrade these to `debug_assert_eq!`. The insert-flush path
    // (`xact::flush_to_relfile`) now derives `n_vectors` from
    // `slot_to_id.len()` so it can't trip these; the guard stays as
    // defense in depth for the build/IVF/graph callers.
    assert_eq!(
        slot_to_id.len() as u64,
        n_vectors,
        "turbovec relfile write: slot_to_id.len() must equal n_vectors"
    );
    assert_eq!(
        scales.len() as u64,
        n_vectors,
        "turbovec relfile write: scales.len() must equal n_vectors"
    );

    // v1.29.1 corruption fix #4 (LAST-LINE-OF-DEFENSE persist guard):
    // for the bijective flat/single kind (NOT IVF, whose soft-assign
    // legitimately repeats ids across cells; NOT graph, whose
    // slot_to_id is 0..n synthetic slot ids), a duplicate external id
    // OR an id-0 slot is exactly the reported corruption signature
    // ("id N appears in more than one slot"; a real CTID never encodes
    // to 0, so an id-0 slot is always zeroed trailing bytes). If any
    // upstream race were EVER to hand a bad slot_to_id to the persist
    // path, abort the transaction HERE rather than write it to disk
    // and serve it. This is a `error!` (release-active) not a
    // `debug_assert!` on purpose — it must hold in production. It is
    // O(n) over the ids (a HashSet build) and runs once per whole-
    // relfile rewrite, dwarfed by the page I/O it guards.
    // ponytail: O(n) HashSet per flush; acceptable next to the ~200MB
    // rewrite it guards. Skip for IVF/graph where dups/synthetic ids
    // are legal.
    if ivf.is_none() && graph.is_none() && n_vectors > 0 {
        use std::collections::HashSet;
        let mut seen: HashSet<u64> = HashSet::with_capacity(slot_to_id.len());
        for (slot, &id) in slot_to_id.iter().enumerate() {
            if id == 0 {
                error!(
                    "turbovec relfile write: refusing to persist id 0 at slot {slot} \
                     (a real CTID never encodes to 0 — this is the zeroed-trailing-slot \
                     corruption signature). Aborting the transaction to protect the index."
                );
            }
            if !seen.insert(id) {
                error!(
                    "turbovec relfile write: refusing to persist DUPLICATE id {id} \
                     (appears in more than one slot; slot {slot}) for a bijective \
                     flat/single index. Aborting the transaction to protect the index."
                );
            }
        }
    }
    // v1.29.1 corruption fix: take the EXCLUSIVE side of the relfile-
    // rewrite lock for the ENTIRE multi-page rewrite below. This
    // blocks any concurrent reader ([`read_full`] / [`read_ids_only`],
    // which take the ShareLock) from observing the meta page + chains
    // in a half-rewritten (torn) state. Released at the bottom of
    // this function on success, and auto-released by the lock manager
    // if anything below `error!`s (longjmp) or the tx aborts. Same-
    // xact re-entry (e.g. VACUUM already holds it, or a build) does
    // not self-conflict. See `lock_relfile_write`.
    lock_relfile_write(rel);

    // Phase Q-0 (v7): the SIMD-blocked chain is no longer persisted
    // (it's recomputed from the packed codes at index-open), so we
    // always plan a ZERO-length blocked chain regardless of
    // `prepared`. wire v8: the (repurposed v3) chain now carries the
    // TQ+ arrays (shift ++ scale), NOT a rotation matrix — the
    // rotation is derived from (bit_width, dim) by turbovec 1.0.0.
    let rotation_bytes = match &prepared {
        Some(p) => p.tqplus_chain_len(),
        None => 0,
    };
    let mut meta = MetaPageData::plan_with_blocked(
        bit_width,
        dim,
        n_vectors,
        am_version,
        /* blocked_bytes = */ 0,
        /* n_blocks_blocked = */ 0,
        rotation_bytes,
    );
    if let Some(p) = &prepared {
        // wire v8: the inline codebook slot is stamped with the DERIVED
        // codebook (a pure fn of (bit_width, dim)); it is forward-compat
        // /debug only and is NOT read back (the reader derives it too).
        let _ = &p; // p carries only TQ+ now
        let (deriv_boundaries, deriv_centroids) =
            turbovec::expected_codebook(bit_width as usize, dim as usize);
        meta.set_codebook(&deriv_centroids, &deriv_boundaries);
    }
    // v4 IVF: lay the coarse-centroid + cell-directory chains out
    // after the rotation chain and stamp `lists`. Must happen before
    // `total_blocks()` / `write_meta` so the planned offsets are on
    // the meta page readers see. A `lists == 0` (or `None`) build is
    // a no-op here, leaving the meta byte-identical to the v3 flat
    // layout modulo the version byte.
    if let Some(iv) = &ivf {
        let coarse_bytes = std::mem::size_of_val(iv.coarse_centroids) as u64;
        let cell_dir_bytes = iv.cell_dir_bytes.len() as u64;
        meta.set_ivf_chains(iv.lists, coarse_bytes, cell_dir_bytes);
        // Phase F-2: stamp the ColBERT / multivector kind (wire v5).
        // Done AFTER set_ivf_chains so the chain layout is identical
        // to a single-vector IVF index — only the discriminator byte
        // changes. A non-colbert build leaves the meta at v4.
        if iv.colbert {
            meta.mark_colbert();
        }
    } else if degraded_lists > 0 {
        // Phase Z1: a DEGRADING write of an index that was built IVF
        // (the deferred-commit `aminsert` flush -- see
        // `reconcile_and_write_flush`). Keep `lists` so
        // `index_was_ivf()` stays true and the operator-facing
        // signals fire (`turbovec.index_is_degraded()` plus the
        // throttled `ambeginscan` WARNING), but leave every
        // coarse/cell-dir OFFSET at zero so `read_coarse_centroids`
        // / `read_cell_directory` return nothing and the scan takes
        // the flat fallback DETERMINISTICALLY (not by a length
        // coincidence). Byte-for-byte the same contract the 1-bit BQ
        // path already implements in `write_full_bq_parts`; before
        // Z1 this branch did not exist, so `lists` came back 0 and
        // the degradation was invisible.
        //
        // NOTE: no chain is added or moved here -- only two meta
        // scalars change -- so no running-sum/chain-offset audit is
        // implicated (this project's recurrent corruption class).
        meta.lists = degraded_lists;
        meta.ivf_degraded = true;
    }
    // v6 graph (Phase G-2a): lay the adjacency chain out after EVERY
    // prior chain (including the IVF chains above, though a graph
    // build never sets `lists > 0` in practice — `set_graph_chain`
    // computes its offset from whatever chains preceded it, so this
    // is correct either way) and stamp `kind = KIND_GRAPH` + bump
    // `version` to 6. A `None` graph (the ordinary flat/IVF/ColBERT
    // build) is a no-op here, leaving the meta unchanged.
    // C1: the tombstone chain must be planned BEFORE the graph chain,
    // because `set_graph_chain` derives `graph_first` from every prior
    // chain's page count INCLUDING `tombstone_count` (and
    // `write_tombstones_and_meta` symmetrically places the tombstone
    // chain after `graph_count`). Only one of the two orders can be
    // used consistently; the graph-last order is what a freshly built
    // graph index already has on disk when it later gets vacuumed
    // (build: no tombstones -> graph_first right after the row chains;
    // vacuum: tombstone chain appended after graph_count). Re-persisting
    // the tombstones here with the SAME "tombstones last" placement
    // keeps every already-on-disk layout valid, so we plan the graph
    // chain first and then append the tombstone chain after it.
    if let Some(g) = &graph {
        meta.set_graph_chain(
            g.offsets_bytes.len() as u64,
            g.neighbors_bytes.len() as u64,
            g.entry_point,
        );
    }
    // C1: plan the tombstone chain LAST (after the graph chain), the
    // same position `write_tombstones_and_meta` uses, so the two paths
    // agree on the layout and a re-persist never moves the chain.
    let tombstone_buf: &[u8] = tombstones.unwrap_or(&[]);
    if !tombstone_buf.is_empty() {
        meta.tombstone_first = meta.layout_end();
        meta.tombstone_bytes = tombstone_buf.len() as u64;
        meta.tombstone_count = MetaPageData::byte_pages_needed(meta.tombstone_bytes);
    }
    place_chains(rel, &mut meta, in_place);

    // Chains first, meta page last.  Every chain write polls for interrupts,
    // and page writes are not undone when a transaction aborts, so until the
    // meta page is written the index must read as it did before.  That holds
    // because `place_chains` kept the chains off every block the current meta
    // page points to.
    if n_vectors > 0 {
        write_chain_at(
            rel,
            meta.codes_first,
            packed_codes,
            meta.stride_bytes,
            meta.rows_per_codes_page,
            n_vectors,
        );

        // Scales chain. Reinterpret f32 slice as raw bytes.
        let scales_bytes: &[u8] =
            std::slice::from_raw_parts(scales.as_ptr().cast::<u8>(), std::mem::size_of_val(scales));
        write_chain_at(
            rel,
            meta.scales_first,
            scales_bytes,
            std::mem::size_of::<f32>() as u32,
            meta.rows_per_scales_page,
            n_vectors,
        );

        // Ids chain.
        let ids_bytes: &[u8] = std::slice::from_raw_parts(
            slot_to_id.as_ptr().cast::<u8>(),
            std::mem::size_of_val(slot_to_id),
        );
        write_chain_at(
            rel,
            meta.ids_first,
            ids_bytes,
            std::mem::size_of::<u64>() as u32,
            meta.rows_per_ids_page,
            n_vectors,
        );

        // v3: persisted rotation matrix. Stored as a flat-byte
        // chain (stride = 1, rows_per_page = PAYLOAD_BYTES). The
        // consumer
        // (`turbovec::IdMapIndex::from_id_map_parts_with_prepared`)
        // pre-fills the rotation `OnceLock` from these bytes and
        // skips the per-backend QR decomposition that dominates
        // warm-scan latency at large dim.
        //
        // Phase Q-0 (v7): the SIMD-blocked chain is NO LONGER
        // written here — it's recomputed from the packed codes at
        // index-open via `pack::repack` (halving the on-disk
        // footprint). wire v8: the (repurposed v3) chain now carries
        // the TQ+ arrays (shift ++ scale), NOT a rotation matrix; the
        // codebook + rotation are derived from (bit_width, dim) at
        // index-open by turbovec 1.0.0. The inline codebook slot is
        // still stamped (set_codebook above) for forward-compat.
        if let Some(p) = &prepared {
            let tqplus_buf = p.tqplus_chain_bytes();
            if !tqplus_buf.is_empty() {
                write_chain_at(
                    rel,
                    meta.rotation_first,
                    &tqplus_buf,
                    1,
                    crate::index::page::PAYLOAD_BYTES as u32,
                    tqplus_buf.len() as u64,
                );
            }
        }

        // v4 IVF: coarse centroids (f32, rotated space) + cell
        // directory. Same flat-byte chain shape as blocked/rotation.
        // Only written when lists > 0 (the chains were planned by
        // set_ivf_chains above).
        if let Some(iv) = &ivf {
            if iv.lists > 0 && !iv.coarse_centroids.is_empty() {
                let coarse_buf: &[u8] = std::slice::from_raw_parts(
                    iv.coarse_centroids.as_ptr().cast::<u8>(),
                    std::mem::size_of_val(iv.coarse_centroids),
                );
                write_chain_at(
                    rel,
                    meta.coarse_first,
                    coarse_buf,
                    1,
                    crate::index::page::PAYLOAD_BYTES as u32,
                    coarse_buf.len() as u64,
                );
            }
            if iv.lists > 0 && !iv.cell_dir_bytes.is_empty() {
                write_chain_at(
                    rel,
                    meta.cell_dir_first,
                    iv.cell_dir_bytes,
                    1,
                    crate::index::page::PAYLOAD_BYTES as u32,
                    iv.cell_dir_bytes.len() as u64,
                );
            }
        }

        // v6 graph (Phase G-2a): adjacency chain, two concatenated
        // flat byte sub-chains (offsets then neighbors). Only written
        // when this is a graph build (the chain was planned by
        // set_graph_chain above).
        if let Some(g) = &graph {
            if !g.offsets_bytes.is_empty() || !g.neighbors_bytes.is_empty() {
                let mut combined =
                    Vec::with_capacity(g.offsets_bytes.len() + g.neighbors_bytes.len());
                combined.extend_from_slice(g.offsets_bytes);
                combined.extend_from_slice(g.neighbors_bytes);
                write_chain_at(
                    rel,
                    meta.graph_first,
                    &combined,
                    1,
                    crate::index::page::PAYLOAD_BYTES as u32,
                    combined.len() as u64,
                );
            }
        }

        // C1: the tombstone bitmap, in the SAME rewrite (before the
        // single meta write), so a graph insert can never leave a
        // window where the index has forgotten its VACUUM deletes.
        if !tombstone_buf.is_empty() {
            write_chain_at(
                rel,
                meta.tombstone_first,
                tombstone_buf,
                1,
                crate::index::page::PAYLOAD_BYTES as u32,
                tombstone_buf.len() as u64,
            );
        }
    }

    write_meta(rel, &meta);

    // v1.29.1 corruption fix: the whole-relfile rewrite is complete
    // and internally consistent; release the exclusive rewrite lock
    // so waiting readers proceed against the fully-written chains.
    unlock_relfile_write(rel);
}

/// In-place swap-remove on a single chain: copy the row at slot
/// `from` to slot `to`, leaving the contents of slot `from` as
/// dead-but-still-on-disk bytes. The caller is expected to lower
/// `n_vectors` (in the meta page) so the now-trailing slot is no
/// longer addressed.
///
/// Both same-page (one buffer, intra-page byte copy) and cross-
/// page (one source-read + one destination-write) cases are
/// handled. The destination write is wrapped in a `GenericXLog`
/// state so the page change is WAL-logged. The source page is not
/// dirtied — its bytes at `from_slot` are simply ignored once the
/// meta page commits the smaller `n_vectors`.
///
/// `from_slot` and `to_slot` are 0-based slot indices over the
/// whole chain (page index = slot / rows_per_page,
/// intra-page offset = (slot mod rows_per_page) * stride).
/// `from_slot == to_slot` is a no-op.
///
/// # Safety
///
/// Caller must hold an exclusive relation lock and have ensured
/// the chain extends at least up to `max(from_slot, to_slot) + 1`
/// rows. Both slots must be within the existing chain length.
// Now only exercised by the swap-remove regression tests: the
// production flat-VACUUM path moved to the atomic
// `swap_remove_slot_and_shrink`, which folds the move and the
// `n_vectors` shrink into one GenericXLog record.
#[cfg_attr(not(any(test, feature = "pg_test")), allow(dead_code))]
pub(crate) unsafe fn copy_slot_in_chain(
    rel: pg_sys::Relation,
    first_blkno: u32,
    stride: u32,
    rows_per_page: u32,
    from_slot: u64,
    to_slot: u64,
) {
    if from_slot == to_slot {
        return;
    }
    debug_assert!(rows_per_page > 0);
    debug_assert!(stride > 0);

    let rpp = u64::from(rows_per_page);
    let stride_us = stride as usize;

    let src_page_idx = (from_slot / rpp) as u32;
    let dst_page_idx = (to_slot / rpp) as u32;
    let src_off = ((from_slot % rpp) as usize) * stride_us;
    let dst_off = ((to_slot % rpp) as usize) * stride_us;
    let src_blkno = first_blkno + src_page_idx;
    let dst_blkno = first_blkno + dst_page_idx;

    if src_blkno == dst_blkno {
        // Same page: register once, ptr::copy (handles overlap),
        // finish. Cheaper than a separate read.
        let buf = read_block(rel, src_blkno, /*exclusive=*/ true);
        let state = pg_sys::GenericXLogStart(rel);
        let page =
            pg_sys::GenericXLogRegisterBuffer(state, buf, pg_sys::GENERIC_XLOG_FULL_IMAGE as i32);
        let data = page.cast::<u8>().add(PAGE_HEADER_BYTES);
        std::ptr::copy(data.add(src_off), data.add(dst_off), stride_us);
        pg_sys::GenericXLogFinish(state);
        pg_sys::UnlockReleaseBuffer(buf);
        return;
    }

    // Different pages: copy out of the source under a shared
    // lock (no modification, no WAL), then register the
    // destination under an exclusive lock and overwrite the
    // single row. We deliberately avoid registering both buffers
    // in a single GenericXLog state because (a) the source isn't
    // dirty and would force an unnecessary FPW, (b) it keeps the
    // batch slot count comfortably under MAX_GENERIC_XLOG_PAGES.
    let mut row = vec![0u8; stride_us];
    let src_buf = read_block(rel, src_blkno, /*exclusive=*/ false);
    let src_data = page_data(src_buf);
    std::ptr::copy_nonoverlapping(src_data.add(src_off), row.as_mut_ptr(), stride_us);
    pg_sys::UnlockReleaseBuffer(src_buf);

    let dst_buf = read_block(rel, dst_blkno, /*exclusive=*/ true);
    let state = pg_sys::GenericXLogStart(rel);
    let page =
        pg_sys::GenericXLogRegisterBuffer(state, dst_buf, pg_sys::GENERIC_XLOG_FULL_IMAGE as i32);
    // NOTE: do NOT call page_init_no_hole here. The destination
    // page was previously written via write_chain_at, which set
    // pd_lower = pd_upper. PageInit would reset that and zero
    // every byte we're trying to preserve.
    let dst_data = page.cast::<u8>().add(PAGE_HEADER_BYTES);
    std::ptr::copy_nonoverlapping(row.as_ptr(), dst_data.add(dst_off), stride_us);
    pg_sys::GenericXLogFinish(state);
    pg_sys::UnlockReleaseBuffer(dst_buf);
}

/// Atomically move one live tail slot into a dead hole AND lower the
/// meta's `n_vectors`, in a SINGLE `GenericXLog` record.
///
/// This is the crash- and cancel-safe primitive for the flat VACUUM
/// swap-remove. The previous code moved `last -> dead_slot` with three
/// independent `copy_slot_in_chain` calls (each its own durable WAL
/// record) and lowered `n_vectors` only after the whole loop. A cancel
/// (`check_for_interrupts!()`) or a crash between a move and the final
/// shrink left the moved row counted at BOTH its new slot and its old
/// tail slot -- the "id N appears in more than one slot" corruption a
/// routine autovacuum lock-conflict cancellation hits (operator report
/// 2026-11-13). Folding the three destination-page writes and the meta
/// shrink into one record makes every durable state bijective: the
/// image either has the row moved AND the count lowered, or neither.
///
/// `old` is the meta as it stood before this step; `new_n_vectors` is
/// the post-move live count (`old.n_vectors - 1` for one dead slot,
/// i.e. the new `alive`). The codes/scales/ids chain layout is
/// preserved (only `n_vectors` and the derived `*_count` page counts
/// change, exactly as `write_meta_shrink_in_place` computes them), so
/// the swap-removed slots stay at their on-disk positions for reads.
/// `new_am_version` bumps the scan-cache freshness key.
///
/// The four registered buffers are the meta page (block 0) and the
/// codes/scales/ids DESTINATION pages, which live in distinct chains
/// (all `*_first > 0`, each a separate block), so no buffer is
/// registered twice and the count stays at `MAX_GENERIC_XLOG_PAGES`.
/// When `from_slot == to_slot` (the dead slot IS the last live slot)
/// no row moves and only the meta page is registered.
///
/// # Safety
/// Caller must hold the exclusive relfile-rewrite lock. `from_slot`
/// and `to_slot` must be `< old.n_vectors`.
pub(crate) unsafe fn swap_remove_slot_and_shrink(
    rel: pg_sys::Relation,
    old: &MetaPageData,
    from_slot: u64,
    to_slot: u64,
    new_n_vectors: u64,
    new_am_version: u32,
) {
    // Read the three source rows into locals FIRST, under shared
    // locks, with no WAL -- exactly as `copy_slot_in_chain`'s
    // different-page branch does (the source isn't dirtied, so it
    // never forces a full-page image). Skipped entirely when the dead
    // slot is already the last live slot (nothing to move).
    let moving = from_slot != to_slot;
    let chains: [(u32, u32, u32); 3] = [
        (old.codes_first, old.stride_bytes, old.rows_per_codes_page),
        (
            old.scales_first,
            std::mem::size_of::<f32>() as u32,
            old.rows_per_scales_page,
        ),
        (
            old.ids_first,
            std::mem::size_of::<u64>() as u32,
            old.rows_per_ids_page,
        ),
    ];
    // Per chain: (dst_blkno, dst_off, row_bytes).
    let mut plan: [(u32, usize, Vec<u8>); 3] = Default::default();
    if moving {
        for (i, &(first, stride, rpp)) in chains.iter().enumerate() {
            let rpp64 = u64::from(rpp);
            let stride_us = stride as usize;
            let src_blkno = first + (from_slot / rpp64) as u32;
            let dst_blkno = first + (to_slot / rpp64) as u32;
            let src_off = ((from_slot % rpp64) as usize) * stride_us;
            let dst_off = ((to_slot % rpp64) as usize) * stride_us;
            let mut row = vec![0u8; stride_us];
            let src_buf = read_block(rel, src_blkno, /*exclusive=*/ false);
            let src_data = page_data(src_buf);
            std::ptr::copy_nonoverlapping(src_data.add(src_off), row.as_mut_ptr(), stride_us);
            pg_sys::UnlockReleaseBuffer(src_buf);
            plan[i] = (dst_blkno, dst_off, row);
        }
    }

    // Build the shrunk meta exactly as `write_meta_shrink_in_place`
    // would, so this path and the planner agree on chain page counts.
    let new_meta = meta_shrunk(old, new_n_vectors, new_am_version);

    // One GenericXLog record: the meta page plus (when moving) the
    // three destination pages. Register the meta first (block 0), then
    // the distinct destination blocks.
    let state = pg_sys::GenericXLogStart(rel);
    let meta_buf = read_block(rel, META_BLKNO, /*exclusive=*/ true);
    let meta_page =
        pg_sys::GenericXLogRegisterBuffer(state, meta_buf, pg_sys::GENERIC_XLOG_FULL_IMAGE as i32);
    page_init_no_hole(meta_page);
    let meta_dst = meta_page.cast::<u8>().add(PAGE_HEADER_BYTES);
    let encoded = new_meta.encode();
    std::ptr::copy_nonoverlapping(encoded.as_ptr(), meta_dst, encoded.len());

    let mut dst_bufs: Vec<pg_sys::Buffer> = Vec::with_capacity(3);
    if moving {
        for (dst_blkno, dst_off, row) in &plan {
            let dst_buf = read_block(rel, *dst_blkno, /*exclusive=*/ true);
            let page = pg_sys::GenericXLogRegisterBuffer(
                state,
                dst_buf,
                pg_sys::GENERIC_XLOG_FULL_IMAGE as i32,
            );
            // Do NOT page_init here: the destination page already
            // carries live rows whose bytes must be preserved (only
            // one row is overwritten).
            let dst_data = page.cast::<u8>().add(PAGE_HEADER_BYTES);
            std::ptr::copy_nonoverlapping(row.as_ptr(), dst_data.add(*dst_off), row.len());
            dst_bufs.push(dst_buf);
        }
    }

    pg_sys::GenericXLogFinish(state);
    for b in dst_bufs {
        pg_sys::UnlockReleaseBuffer(b);
    }
    pg_sys::UnlockReleaseBuffer(meta_buf);
}

/// The meta page a flat swap-remove leaves after shrinking to
/// `new_n_vectors`. Factored out of `write_meta_shrink_in_place` so
/// the per-step atomic primitive stamps a byte-identical meta.
fn meta_shrunk(old: &MetaPageData, new_n_vectors: u64, new_am_version: u32) -> MetaPageData {
    MetaPageData {
        n_vectors: new_n_vectors,
        am_version: new_am_version,
        codes_count: MetaPageData::padded_pages_needed(new_n_vectors, old.rows_per_codes_page),
        scales_count: MetaPageData::padded_pages_needed(new_n_vectors, old.rows_per_scales_page),
        ids_count: MetaPageData::padded_pages_needed(new_n_vectors, old.rows_per_ids_page),
        blocked_first: 0,
        blocked_count: 0,
        blocked_bytes: 0,
        n_blocks_blocked: 0,
        codebook_n_levels: 0,
        centroids: [0.0; crate::index::page::MAX_CODEBOOK_LEVELS],
        boundaries: [0.0; crate::index::page::MAX_CODEBOOK_LEVELS - 1],
        ..*old
    }
}

/// Read the ids chain (only) into a `Vec<u64>`. Cheaper than
/// `read_full` for the ambulkdelete callback walk, which only
/// needs ids to feed into the dead-tuple callback. ~8 MiB on a
/// 1 M-row index versus ~200 MiB for the full read.
///
/// # Safety
///
/// Caller must hold a relation reference.
/// Validate the per-vector `scales` chain WITHOUT reconstructing an
/// index, returning `Err(reason)` on the first bad value.
///
/// This exists because `turbovec_check()` used to read only the meta
/// page + the ids chain, deliberately skipping "the much larger
/// codes/scales chains". A field report (2026-09-05, an IVF index of
/// ~2.18M vectors) showed that assumption is unsafe: the scales chain
/// was the ONLY damaged region — every KNN scan died with turbovec's
/// `InvalidScaleValue { slot: 1, value: -2.559434e22 }` while
/// `turbovec_check()` reported `is_corrupt = false`, so the operator's
/// automated self-heal never fired. Internal self-consistency of
/// meta+ids is NOT evidence of scannability.
///
/// The scales chain is the CHEAP one: one f32 per vector (~8.4 MB at
/// 2.18M vectors) versus the codes chain's `dim * bit_width / 8` bytes
/// each, so validating it keeps the checker pollable. The rules mirror
/// what `TurboQuantIndex::from_parts` enforces (finite, non-negative,
/// within a sane magnitude), which is exactly the gate the scan path
/// hits — so a pass here means the scan's own scale check will pass too.
///
/// `MAX_SANE_SCALE` is deliberately our own generous bound rather than
/// turbovec's `io::MAX_VECTOR_SCALE` (which is `pub(crate)` upstream and
/// so not importable); it is set to the same 1e22 so the two agree, and
/// the reported corruption (`-2.6e22`) violates BOTH sign and magnitude.
///
/// # Safety
/// Caller must hold a relation reference; take the shared rewrite lock
/// around this if the result must be consistent with a meta/ids read.
pub(crate) unsafe fn validate_scales(
    rel: pg_sys::Relation,
    meta: &MetaPageData,
) -> Result<(), String> {
    /// Same value as turbovec's private `io::MAX_VECTOR_SCALE`.
    const MAX_SANE_SCALE: f32 = 1e22;

    if meta.n_vectors == 0 {
        return Ok(());
    }
    let bytes = read_chain(
        rel,
        meta.scales_first,
        std::mem::size_of::<f32>() as u32,
        meta.rows_per_scales_page,
        meta.n_vectors,
    );
    let want = meta.n_vectors as usize;
    let got = bytes.len() / std::mem::size_of::<f32>();
    if got < want {
        return Err(format!(
            "scales chain is short: {got} values on disk for n_vectors {want}"
        ));
    }
    for (slot, c) in bytes.chunks_exact(4).take(want).enumerate() {
        let s = f32::from_le_bytes([c[0], c[1], c[2], c[3]]);
        if !s.is_finite() || s < 0.0 || s > MAX_SANE_SCALE {
            return Err(format!(
                "invalid scale at slot {slot}: {s} (a scale must be finite, \
                 non-negative and <= {MAX_SANE_SCALE:e}); every index scan \
                 will fail until this is rebuilt"
            ));
        }
    }
    Ok(())
}

pub(crate) unsafe fn read_ids_only(rel: pg_sys::Relation, meta: &MetaPageData) -> Vec<u64> {
    if meta.n_vectors == 0 {
        return Vec::new();
    }
    read_consistent(rel, |cur| read_ids(rel, cur)).map_or_else(Vec::new, |(_, ids)| ids)
}

/// The ids chain `meta` describes.
///
/// # Safety
/// As for [`read_rows`].
pub(crate) unsafe fn read_ids(rel: pg_sys::Relation, meta: &MetaPageData) -> Vec<u64> {
    read_chain(
        rel,
        meta.ids_first,
        std::mem::size_of::<u64>() as u32,
        meta.rows_per_ids_page,
        meta.n_vectors,
    )
    .chunks_exact(8)
    .map(|c| u64::from_le_bytes([c[0], c[1], c[2], c[3], c[4], c[5], c[6], c[7]]))
    .collect()
}

/// Gather a set of contiguous slot ranges out of the codes chain
/// into one compact, gapless `Vec<u8>` THROUGH THE BUFFER MANAGER,
/// reading ONLY the pages backing the requested ranges. This is the
/// out-of-core (Phase B-1) gather fallback used when the relfile
/// can't be mmapped (e.g. a freshly-built index in the same
/// transaction before its dirty buffers are flushed to the segment
/// file). It reads each range's slots page-by-page via
/// `ReadBufferExtended`, so the resident codes are bounded by the
/// gathered ranges (`probes * cell_size`), not the whole chain.
///
/// `ranges` are `(slot_start, slot_count)` pairs into the chain.
/// `stride` is the per-slot byte width; `rows_per_page` the number
/// of slots per chain page. The output is the concatenation of each
/// range's bytes in the given order, length `sum(count) * stride`.
///
/// # Safety
///
/// Caller must hold a relation reference for the duration.
pub(crate) unsafe fn gather_codes_ranges(
    rel: pg_sys::Relation,
    first_blkno: u32,
    stride: u32,
    rows_per_page: u32,
    ranges: &[(u64, u64)],
) -> Vec<u8> {
    let stride_us = stride as usize;
    let rpp = rows_per_page as u64;
    if stride_us == 0 || rpp == 0 {
        return Vec::new();
    }
    let total_slots: u64 = ranges.iter().map(|&(_, c)| c).sum();
    let mut out = Vec::<u8>::with_capacity(total_slots as usize * stride_us);
    for &(start, count) in ranges {
        let end = start + count;
        let mut slot = start;
        while slot < end {
            let page_idx = slot / rpp;
            let in_page = (slot % rpp) as usize;
            let blkno = first_blkno + page_idx as u32;
            let slots_left_on_page = rpp - slot % rpp;
            let take_slots = slots_left_on_page.min(end - slot) as usize;
            let buf = read_block(rel, blkno, /*exclusive=*/ false);
            let src = page_data(buf).add(in_page * stride_us);
            let pos = out.len();
            out.set_len(pos + take_slots * stride_us);
            std::ptr::copy_nonoverlapping(src, out.as_mut_ptr().add(pos), take_slots * stride_us);
            pg_sys::UnlockReleaseBuffer(buf);
            slot += take_slots as u64;
        }
    }
    out
}

/// Read the scales chain (only) into a `Vec<f32>`. The out-of-core
/// IVF path (Phase B-1) keeps scales resident (4 B/vec, small) so
/// the per-query gather pulls only the codes off the mmap; reading
/// scales alone avoids slurping the O(n) codes chain that
/// `read_full` would.
///
/// # Safety
///
/// Caller must hold a relation reference.
pub(crate) unsafe fn read_scales_only(rel: pg_sys::Relation, meta: &MetaPageData) -> Vec<f32> {
    if meta.n_vectors == 0 {
        return Vec::new();
    }
    let scales_bytes = read_chain(
        rel,
        meta.scales_first,
        std::mem::size_of::<f32>() as u32,
        meta.rows_per_scales_page,
        meta.n_vectors,
    );
    scales_bytes
        .chunks_exact(4)
        .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect()
}

/// Rewrite the meta page in place with a smaller `n_vectors` and
/// a bumped `am_version`. Used by `ambulkdelete`'s FLAT path after
/// walking the page chains and swap-removing dead rows. The chain
/// offsets (`codes_first`, `scales_first`, `ids_first`,
/// `rows_per_*_page`, `stride_bytes`) are preserved so existing
/// on-disk row positions remain valid for survivors.
///
/// **IVF indexes do NOT use this path.** Swap-remove moves the global
/// last slot into a deleted hole, which crosses cell boundaries and
/// breaks the cell directory's contiguity invariant — that is the
/// Phase E-2 degradation landmine. The IVF VACUUM path instead
/// tombstones dead slots via [`write_tombstones_and_meta`], leaving
/// `n_vectors` and the cell layout untouched. This function is kept
/// for the flat (`lists == 0`) path and as a documented last-resort
/// safety net; if ever called on an IVF index it preserves `lists`
/// and the IVF chain offsets and flips `ivf_degraded` so the
/// degradation is observable (`is_degraded()` true) rather than
/// silent.
///
/// `*_count` fields are recomputed from the new `n_vectors` for
/// consistency, but readers ignore them — they walk the chain by
/// `n_vectors` only.
///
/// **Phase P / v2 invariant:** the prepared SIMD-blocked chain
/// (`blocked_first` / `blocked_count` / `blocked_bytes`) and the
/// inline codebook (`codebook_n_levels` + `centroids` +
/// `boundaries`) are *not* updated by the swap-remove pass; the
/// blocked layout was derived from the old `packed_codes` and no
/// longer matches the post-swap order. Leaving it on disk would
/// give readers wrong search results until the next `REINDEX`.
///
/// We blank out the prepared-layout fields here so
/// `MetaPageData::has_prepared_layout()` returns false and
/// readers fall back to per-backend `pack::repack`. The on-disk
/// blocked-chain pages are left where they are.
///
/// # Safety
///
/// Caller must hold an exclusive relation lock.
// Retained for the swap-remove regression tests + as a readable
// reference for the meta layout a shrink leaves; the production
// flat-VACUUM path now shrinks `n_vectors` incrementally inside
// `swap_remove_slot_and_shrink` (atomic with each move), so this
// whole-shrink-after-the-loop writer is no longer on the hot path.
#[cfg_attr(not(any(test, feature = "pg_test")), allow(dead_code))]
pub(crate) unsafe fn write_meta_shrink_in_place(
    rel: pg_sys::Relation,
    old: &MetaPageData,
    new_n_vectors: u64,
    new_am_version: u32,
) {
    let new_meta = MetaPageData {
        n_vectors: new_n_vectors,
        am_version: new_am_version,
        // MUST use the same padding as `plan_with_blocked`, or this path
        // and the planner would disagree about where the chains AFTER
        // these start (the v1.24.0 graph corruption was exactly that
        // class of block-offset mismatch).
        codes_count: MetaPageData::padded_pages_needed(new_n_vectors, old.rows_per_codes_page),
        scales_count: MetaPageData::padded_pages_needed(new_n_vectors, old.rows_per_scales_page),
        ids_count: MetaPageData::padded_pages_needed(new_n_vectors, old.rows_per_ids_page),
        // Phase P: invalidate the prepared layout. The blocked
        // chain on disk is now stale (old slot order); readers
        // see has_prepared_layout() == false and fall back to
        // per-backend repack until the next full rewrite. We
        // bump version to VERSION so the meta page itself stays
        // current (it's still v3-shaped on the wire).
        blocked_first: 0,
        blocked_count: 0,
        blocked_bytes: 0,
        n_blocks_blocked: 0,
        codebook_n_levels: 0,
        centroids: [0.0; crate::index::page::MAX_CODEBOOK_LEVELS],
        boundaries: [0.0; crate::index::page::MAX_CODEBOOK_LEVELS - 1],
        // wire v8: the (repurposed v3 rotation) chain now carries the
        // per-index TQ+ calibration (`tqplus_shift ++ tqplus_scale`),
        // which is NOT derivable from (bit_width, dim) and MUST survive
        // a shrink for search to stay correct. We keep the existing
        // rotation_first / rotation_count / rotation_dim (now the TQ+
        // chain locator) intact via `..*old` — the TQ+ arrays are
        // per-index, not per-row, so a row-count shrink does not touch
        // them. `read_tqplus` reads this chain back after a vacuum.
        // (The rotation itself IS a deterministic fn of dim and is
        // derived at index-open, never persisted.) Do NOT zero these
        // fields on shrink: it would drop TQ+ and corrupt decode.
        //
        // IVF (Phase E-2): the swap-remove path only runs for FLAT
        // indexes now (`lists == 0`); the IVF path tombstones instead
        // of swap-removing, preserving cell contiguity (see
        // `vacuum.rs`). If this is ever called on an IVF index as a
        // last-resort safety net, we DELIBERATELY KEEP `lists` and the
        // coarse/cell chain offsets so the degradation is observable
        // (`index_was_ivf()` stays true) and flip `ivf_degraded` so
        // `is_degraded()` reports the latency cliff to the operator,
        // rather than silently blanking the IVF identity. The scan
        // path treats `ivf_degraded` as "take the flat fallback".
        ivf_degraded: old.index_was_ivf(),
        ..*old
    };
    write_meta(rel, &new_meta);
}

/// Run `read` on the current meta page such that the meta page and every
/// chain `read` follows belong to one committed state of the index.
/// Returns that meta page and the result, or `None` without a meta page.
///
/// NB: `read` may run more than once, must not read the meta page itself,
/// and must report bad data in its result rather than raise an error.
///
/// # Safety
/// Caller must hold a relation reference.
pub(crate) unsafe fn read_consistent<T>(
    rel: pg_sys::Relation,
    read: impl Fn(&MetaPageData) -> T,
) -> Option<(MetaPageData, T)> {
    if pg_sys::RecoveryInProgress() {
        return read_consistent_in_recovery(rel, read);
    }
    lock_relfile_read(rel);
    let result = read_meta(rel).map(|meta| {
        let value = read(&meta);
        (meta, value)
    });
    unlock_relfile_read(rel);
    result
}

/// [`read_consistent`] on a standby, where WAL replay does not take the
/// rewrite lock.
///
/// Replay of an insert leaves every row a reader already follows in place,
/// so most attempts can be kept: the test is that no chain moved and that
/// the slots still hold the same ids.  What fails it is a VACUUM moving rows
/// or a relocation.  A graph insert rewrites the links of earlier rows, so for
/// a graph index the meta page must not have changed at all.
///
/// After a few such failures, hold the meta page's content lock during the
/// read: every record that changes rows a reader follows comes with or after a
/// meta page change, so replay waits.  That cannot deadlock, because a record
/// that needs the meta page and other pages locks the meta page first.  It is
/// the last resort because it delays replay and cannot be cancelled.  It does
/// not pile up: while replay waits, the other readers' attempts succeed.
unsafe fn read_consistent_in_recovery<T>(
    rel: pg_sys::Relation,
    read: impl Fn(&MetaPageData) -> T,
) -> Option<(MetaPageData, T)> {
    for _ in 0..5 {
        pg_sys::check_for_interrupts!();
        let meta = read_meta(rel)?;
        let ids = read_ids(rel, &meta);
        let value = read(&meta);
        let now = read_meta(rel)?;
        let same_rows = now == meta
            || !meta.is_graph()
                && now.n_vectors >= meta.n_vectors
                && now.same_layout(&meta)
                && read_ids(rel, &meta) == ids;
        if same_rows {
            return Some((meta, value));
        }
    }
    if nblocks(rel) == 0 {
        return None;
    }
    let buf = read_block(rel, META_BLKNO, /*exclusive=*/ false);
    let page = std::slice::from_raw_parts(page_data(buf), BLCKSZ - PAGE_HEADER_BYTES);
    let result = MetaPageData::decode(page).map(|meta| {
        let value = read(&meta);
        (meta, value)
    });
    pg_sys::UnlockReleaseBuffer(buf);
    Some(result.unwrap_or_else(|e| error!("turbovec relfile: corrupt meta page: {}", e)))
}

/// Read every chain back into Rust-owned buffers. Returns
/// `(meta, packed_codes, scales, slot_to_id)` where `meta` is a
/// snapshot of the meta page RE-READ atomically under the shared
/// relfile-rewrite lock alongside the chains.
///
/// v1.29.1 corruption fix: the passed-in `meta_hint` is used ONLY
/// for the `n_vectors == 0` fast path. All chain reads — AND the
/// `meta` returned to the caller — come from a snapshot re-read
/// under the lock. This closes the stale-meta race: a caller reads
/// the meta page separately (in `ambeginscan` / `aminsert`) and
/// then calls `read_full`; without re-reading under the lock, a
/// concurrent rewrite completing in that window would leave the
/// caller reading the NEW chains with STALE offsets / `n_vectors`,
/// over-reading into zeroed or adjacent-chain pages (surfacing as
/// the reported "duplicate ids ... id 0 appears in more than one
/// slot"). Callers MUST size the reconstructed index from the
/// RETURNED `meta`, not their pre-read hint.
///
/// # Safety
///
/// Caller must hold a relation reference.
pub(crate) unsafe fn read_full_consistent(
    rel: pg_sys::Relation,
    meta_hint: &MetaPageData,
) -> (MetaPageData, Vec<u8>, Vec<f32>, Vec<u64>) {
    if meta_hint.n_vectors == 0 {
        return (*meta_hint, Vec::new(), Vec::new(), Vec::new());
    }
    match read_consistent(rel, |meta| read_rows(rel, meta)) {
        Some((meta, (codes, scales, ids))) => (meta, codes, scales, ids),
        None => (*meta_hint, Vec::new(), Vec::new(), Vec::new()),
    }
}

/// The codes, scales and ids chains `meta` describes.
///
/// # Safety
/// Caller must hold the rewrite lock, or call this from
/// [`read_consistent`].
pub(crate) unsafe fn read_rows(
    rel: pg_sys::Relation,
    meta: &MetaPageData,
) -> (Vec<u8>, Vec<f32>, Vec<u64>) {
    let n = meta.n_vectors;
    let codes = read_chain(
        rel,
        meta.codes_first,
        meta.stride_bytes,
        meta.rows_per_codes_page,
        n,
    );
    (codes, read_scales_only(rel, meta), read_ids(rel, meta))
}

/// Back-compat wrapper: [`read_full_consistent`] but dropping the
/// returned meta, for the handful of callers (tests, colbert,
/// ambulkdelete bookkeeping) that only need the buffers and whose
/// own `meta` snapshot is already taken under a lock that excludes
/// a concurrent rewrite (AccessExclusive/ShareUpdateExclusive). New
/// scan/insert code should prefer `read_full_consistent` and size
/// the index from the RETURNED meta.
///
/// # Safety
/// Caller must hold a relation reference.
pub(crate) unsafe fn read_full(
    rel: pg_sys::Relation,
    meta: &MetaPageData,
) -> (Vec<u8>, Vec<f32>, Vec<u64>) {
    let (_m, codes, scales, ids) = read_full_consistent(rel, meta);
    (codes, scales, ids)
}

/// Read the prepared SIMD-blocked layout from a pre-v7 blocked
/// chain. Returns the raw byte buffer; caller is expected to know
/// `n_blocks` from the meta page.
///
/// Returns an empty vector when no blocked chain is present
/// (signalled by `meta.blocked_bytes == 0`). Phase Q-0 (v7) NO
/// LONGER persists the blocked chain — the install path recomputes
/// it via `pack::repack` — so on a v7 index this always returns
/// empty. Kept (`#[allow(dead_code)]`) for the pre-v7 round-trip
/// tests and as documentation of the retired chain shape.
///
/// # Safety
///
/// Caller must hold a relation reference.
#[allow(dead_code)]
pub(crate) unsafe fn read_blocked(rel: pg_sys::Relation, meta: &MetaPageData) -> Vec<u8> {
    if meta.blocked_bytes == 0 || meta.blocked_first == 0 {
        return Vec::new();
    }
    read_chain(
        rel,
        meta.blocked_first,
        1,
        crate::index::page::PAYLOAD_BYTES as u32,
        meta.blocked_bytes,
    )
}

/// Read the persisted TQ+ calibration arrays from the (repurposed
/// v3 "rotation") chain. Returns `(tqplus_shift, tqplus_scale)`, each
/// a `dim`-length `Vec<f32>`, ready to feed straight into
/// `turbovec::TurboQuantIndex::from_parts` (or the IdMapIndex twin).
///
/// wire v8 (turbovec 1.0.0): the codebook + rotation are derived from
/// `(bit_width, dim)` and no longer persisted; the only per-index
/// codebook state that must round-trip is the TQ+ pair, laid out in
/// this chain as `tqplus_shift (dim f32) ++ tqplus_scale (dim f32)`
/// = `2*dim*4` bytes. `meta.rotation_dim` is the `dim` the pair was
/// built for (`rotation_count`/`rotation_first` locate the chain).
///
/// Returns `(empty, empty)` for an empty index or one persisted with
/// identity/absent TQ+ (`meta.rotation_count == 0`); in that case the
/// index behaves as un-calibrated TQ (from_parts fills identity TQ+).
///
/// # Safety
///
/// Caller must hold a relation reference.
pub(crate) unsafe fn read_tqplus(
    rel: pg_sys::Relation,
    meta: &MetaPageData,
) -> (Vec<f32>, Vec<f32>) {
    if meta.rotation_count == 0 || meta.rotation_first == 0 || meta.rotation_dim == 0 {
        return (Vec::new(), Vec::new());
    }
    let dim = meta.rotation_dim as usize;
    let n_elems = 2 * dim; // shift ++ scale
    let n_bytes = (n_elems * std::mem::size_of::<f32>()) as u64;
    let bytes = read_chain(
        rel,
        meta.rotation_first,
        1,
        crate::index::page::PAYLOAD_BYTES as u32,
        n_bytes,
    );
    debug_assert_eq!(bytes.len(), n_bytes as usize);
    let all: Vec<f32> = bytes
        .chunks_exact(4)
        .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect();
    let (shift, scale) = all.split_at(dim);
    (shift.to_vec(), scale.to_vec())
}

/// Read the v4 coarse-centroid chain into a row-major `lists * dim`
/// `Vec<f32>` (rotated space). Returns an empty vector for flat
/// (v3, or v4 `lists == 0`) indexes.
///
/// # Safety
///
/// Caller must hold a relation reference.
pub(crate) unsafe fn read_coarse_centroids(rel: pg_sys::Relation, meta: &MetaPageData) -> Vec<f32> {
    if meta.lists == 0 || meta.coarse_first == 0 || meta.coarse_count == 0 {
        return Vec::new();
    }
    let n_elems = (meta.lists as usize) * (meta.dim as usize);
    let n_bytes = (n_elems * std::mem::size_of::<f32>()) as u64;
    let bytes = read_chain(
        rel,
        meta.coarse_first,
        1,
        crate::index::page::PAYLOAD_BYTES as u32,
        n_bytes,
    );
    debug_assert_eq!(bytes.len(), n_bytes as usize);
    bytes
        .chunks_exact(4)
        .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect()
}

/// Read the v4 cell directory into an [`crate::index::ivf::CellDirectory`].
/// Returns `None` for flat (v3, or v4 `lists == 0`) indexes.
///
/// # Safety
///
/// Caller must hold a relation reference.
/// Phase Z5: is the append region still small enough to sweep exhaustively?
///
/// `cell_rows` is the number of rows the cell directory partitions;
/// `total_rows` is every live slot. The difference is the delta -- rows that
/// were appended by `aminsert` and therefore belong to no cell.
///
/// The scan searches probed cells PLUS the whole delta, so results stay
/// exact and only latency is at stake. Cost is linear in the delta, which is
/// what `turbovec.ivf_max_delta_pct` bounds (as a percent of `cell_rows`).
/// `0` disables the delta, restoring pre-Z5 behaviour where any insert
/// degrades the index to flat.
///
/// Pure so it can be unit-tested without a relation.
pub(crate) fn delta_within_bound(cell_rows: u64, total_rows: u64, max_pct: i32) -> bool {
    if max_pct <= 0 {
        return false;
    }
    // Nothing partitioned means there is no cell layout worth keeping.
    if cell_rows == 0 {
        return false;
    }
    // Fewer rows than the directory claims is an INCONSISTENCY, not a delta
    // (rows cannot vanish from a cell without a rewrite). Refuse to carry a
    // layout we cannot explain.
    if total_rows < cell_rows {
        return false;
    }
    let delta = total_rows - cell_rows;
    // Compare in integers scaled by 100 to avoid float rounding at the bound.
    delta.saturating_mul(100) <= cell_rows.saturating_mul(max_pct as u64)
}

/// [`delta_within_bound`] against the live `turbovec.ivf_max_delta_pct`.
fn ivf_delta_within_bound(cell_rows: u64, total_rows: u64) -> bool {
    delta_within_bound(cell_rows, total_rows, crate::guc::IVF_MAX_DELTA_PCT.get())
}

/// Raw bytes of the cell-directory chain, exactly as persisted.
///
/// Phase Z5: the reconcile flush writes these back UNCHANGED to preserve the
/// cell layout across an append, so it needs the bytes rather than a decoded
/// directory. Shared with [`read_cell_directory`] so there is ONE definition
/// of where the chain starts and how long it is -- a second copy of that
/// arithmetic is how chain offsets drift apart.
///
/// Returns an empty vec when this index has no cell directory.
pub(crate) unsafe fn read_cell_directory_bytes(
    rel: pg_sys::Relation,
    meta: &MetaPageData,
) -> Vec<u8> {
    use crate::index::ivf::CellEntry;
    if meta.lists == 0 || meta.cell_dir_first == 0 || meta.cell_dir_count == 0 {
        return Vec::new();
    }
    let n_bytes = ((meta.lists as usize) * CellEntry::ENCODED_BYTES) as u64;
    read_chain(
        rel,
        meta.cell_dir_first,
        1,
        crate::index::page::PAYLOAD_BYTES as u32,
        n_bytes,
    )
}

pub(crate) unsafe fn read_cell_directory(
    rel: pg_sys::Relation,
    meta: &MetaPageData,
) -> Option<crate::index::ivf::CellDirectory> {
    use crate::index::ivf::{CellDirectory, CellEntry};
    if meta.lists == 0 || meta.cell_dir_first == 0 || meta.cell_dir_count == 0 {
        return None;
    }
    let lists = meta.lists as usize;
    let bytes = read_cell_directory_bytes(rel, meta);
    debug_assert_eq!(bytes.len(), lists * CellEntry::ENCODED_BYTES);
    Some(CellDirectory::decode(&bytes, lists))
}

/// Read the v6 graph adjacency chain (Phase G-2a) into a
/// [`crate::index::graph::GraphAdjacency`]. Returns `None` for a
/// non-graph index (`kind != KIND_GRAPH`) or an empty (0-row) graph
/// build.
///
/// # Safety
///
/// Caller must hold a relation reference.
pub(crate) unsafe fn read_graph_adjacency(
    rel: pg_sys::Relation,
    meta: &MetaPageData,
) -> Option<crate::index::graph::GraphAdjacency> {
    match try_read_graph_adjacency(rel, meta) {
        Ok(g) => g,
        Err(e) => error!("turbovec relfile: corrupt graph adjacency chain: {}", e),
    }
}

/// Non-fatal counterpart of [`read_graph_adjacency`]: returns the
/// decode failure as an `Err(reason)` instead of raising an ERROR.
/// `Ok(None)` means "this index has no graph adjacency" (non-graph
/// kind, or a 0-row graph build).
///
/// BUG#5: `turbovec_check` is a MONITORING function — it must be able
/// to report `is_corrupt = true` with a reason on a malformed
/// adjacency rather than blowing up the operator's health query. The
/// scan/insert/vacuum paths keep the ERROR policy (they cannot
/// continue with a broken graph), so both policies share this one
/// decode implementation.
pub(crate) unsafe fn try_read_graph_adjacency(
    rel: pg_sys::Relation,
    meta: &MetaPageData,
) -> Result<Option<crate::index::graph::GraphAdjacency>, String> {
    use crate::index::graph::GraphAdjacency;
    if !meta.has_graph() {
        return Ok(None);
    }
    let n = meta.n_vectors as usize;
    let total_bytes = meta.graph_offsets_bytes + meta.graph_neighbors_bytes;
    // Bound the chain against the physical relation BEFORE calling
    // `read_chain`, which raises a hard ERROR on a past-EOF walk. A
    // truncated/torn relfile is exactly the corruption this function
    // must be able to REPORT.
    let pages = MetaPageData::byte_pages_needed(total_bytes) as u64;
    let nblk = nblocks(rel) as u64;
    if meta.graph_first as u64 + pages > nblk {
        return Err(format!(
            "graph adjacency chain [blk {}, +{} pages] runs past the relation end ({} blocks)",
            meta.graph_first, pages, nblk
        ));
    }
    let combined = read_chain(
        rel,
        meta.graph_first,
        1,
        crate::index::page::PAYLOAD_BYTES as u32,
        total_bytes,
    );
    debug_assert_eq!(combined.len(), total_bytes as usize);
    let split = meta.graph_offsets_bytes as usize;
    if split > combined.len() {
        return Err("offsets_bytes exceeds chain length".to_string());
    }
    let (offsets_bytes, neighbors_bytes) = combined.split_at(split);
    GraphAdjacency::decode(offsets_bytes, neighbors_bytes, n).map(Some)
}

/// Read the v4 E-2 tombstone bitmap (one bit per slot, LSB-first;
/// bit set ⇒ slot is dead). Returns an empty vector when the index
/// has no tombstone chain (`tombstone_bytes == 0`), i.e. nothing has
/// been deleted yet — callers treat that as "all slots live".
///
/// # Safety
///
/// Caller must hold a relation reference.
pub(crate) unsafe fn read_tombstones(rel: pg_sys::Relation, meta: &MetaPageData) -> Vec<u8> {
    if meta.tombstone_bytes == 0 || meta.tombstone_first == 0 || meta.tombstone_count == 0 {
        return Vec::new();
    }
    read_chain(
        rel,
        meta.tombstone_first,
        1,
        crate::index::page::PAYLOAD_BYTES as u32,
        meta.tombstone_bytes,
    )
}

/// Append-or-rewrite the per-slot tombstone bitmap chain at the END
/// of the relation, then rewrite the meta page LAST so it points at
/// the new chain. Used by the IVF VACUUM path (`vacuum.rs`) to mark
/// dead slots WITHOUT moving any rows, so the cell-contiguous layout
/// and the cell directory stay valid and the index keeps serving IVF
/// scans (`has_ivf()` stays true).
///
/// `bitmap` is `ceil(n_vectors / 8)` bytes. The chain is laid out
/// after every existing chain (it's the last thing in the file), so
/// it never disturbs the codes/scales/ids/coarse/cell-dir chains.
/// On a repeat vacuum we reuse the existing chain blocks in place
/// when they're big enough, extending only if the bitmap grew (it
/// never does for a fixed `n_vectors`, but a re-cluster could change
/// it). `new_am_version` drives the per-backend cache freshness
/// check so the next scan re-reads the bitmap.
///
/// # Safety
///
/// Caller must hold an exclusive relation lock.
pub(crate) unsafe fn write_tombstones_and_meta(
    rel: pg_sys::Relation,
    old: &MetaPageData,
    bitmap: &[u8],
    new_am_version: u32,
) {
    let tombstone_bytes = bitmap.len() as u64;
    let tombstone_count = MetaPageData::byte_pages_needed(tombstone_bytes);
    // The tombstone chain is the last chain in the file: reuse its blocks, or
    // start it behind every other chain on the first VACUUM.  Writing it in
    // place before the meta page is safe: it only gains bits for rows that
    // are dead to everyone.
    let tombstone_first = if old.tombstone_first != 0 {
        old.tombstone_first
    } else {
        old.layout_end()
    };

    // Ensure the relation has room for the chain before we write the
    // meta page that references it.
    let needed_total = tombstone_first + tombstone_count;
    if nblocks(rel) < needed_total {
        extend_to(rel, needed_total);
    }

    // Write the bitmap as a flat byte chain (stride 1, PAYLOAD_BYTES
    // rows/page), same shape as the blocked / rotation / coarse
    // chains.
    if tombstone_bytes > 0 {
        write_chain_at(
            rel,
            tombstone_first,
            bitmap,
            1,
            crate::index::page::PAYLOAD_BYTES as u32,
            tombstone_bytes,
        );
    }

    // Meta page LAST (atomic-complete signal). We KEEP every IVF
    // field intact (lists, coarse/cell chains) so the index stays
    // IVF; we only stamp the tombstone chain offsets + the bumped
    // am_version. Tombstoning never DEGRADES an index, but it must not
    // HEAL one either: v2.14.1 found this hard-coded `false`, so the
    // first VACUUM of an IVF index that had degraded to a flat scan wiped
    // `ivf_degraded`, `turbovec.index_is_degraded()` reported it healthy,
    // and the flat fallback stopped applying tombstones. Carry it.
    let new_meta = MetaPageData {
        am_version: new_am_version,
        tombstone_first,
        tombstone_count,
        tombstone_bytes,
        ..*old
    };
    write_meta(rel, &new_meta);
}

/// Test-only helper: forge the on-disk meta-page version byte to
/// `version`, leaving every other byte untouched. Used by the
/// upgrade-path #[pg_test]s in `src/lib.rs` to simulate an index
/// built under a pre-Phase-R-2 wire format without having to keep
/// old binaries around.
///
/// Unlike a real REINDEX, this leaves the v2/v3 chain offsets on
/// disk; that's intentional, because the legacy detection path in
/// `ambeginscan` only inspects `MetaPageData::version`, and we
/// want the test to exercise that exact predicate.
///
/// # Safety
///
/// Caller must hold an exclusive relation lock and have ensured
/// the relation has at least one block (the meta page). Only
/// compiled into the cargo-test / pgrx-test build.
#[cfg(any(test, feature = "pg_test"))]
pub(crate) unsafe fn force_meta_version(rel: pg_sys::Relation, version: u8) {
    assert!(
        nblocks(rel) > 0,
        "force_meta_version: relation has no blocks"
    );
    let buf = read_block(rel, META_BLKNO, /*exclusive=*/ true);
    let state = pg_sys::GenericXLogStart(rel);
    let page =
        pg_sys::GenericXLogRegisterBuffer(state, buf, pg_sys::GENERIC_XLOG_FULL_IMAGE as i32);
    // Byte layout: PG_HEADER (24) + magic (4) + version (1).
    // Patch only the version byte; the surrounding chain offsets
    // and codebook stay valid so the decoder accepts the page.
    let version_byte = page.cast::<u8>().add(PAGE_HEADER_BYTES + 4);
    *version_byte = version;
    pg_sys::GenericXLogFinish(state);
    pg_sys::UnlockReleaseBuffer(buf);
}

/// Test-only helper: blank the v4 IVF meta fields (`lists`,
/// `coarse_first/count`, `cell_dir_first/count`) in place, leaving
/// the version byte at 4 and every other field untouched. This
/// simulates a vacuum-degraded IVF index: `write_meta_shrink_in_place`
/// blanks exactly these fields after a swap-remove (cell contiguity
/// breaks), so the index keeps its v4 codes/scales/ids but reports
/// `has_ivf() == false` and must be scanned via the flat fallback.
///
/// The five u32 fields are packed contiguously at payload offset
/// `v4_base = 224` (see `MetaPageData::decode`); on the page they
/// start at `PAGE_HEADER_BYTES + 224`. Zeroing 5 * 4 = 20 bytes
/// clears all of them.
///
/// # Safety
///
/// Caller must hold an exclusive relation lock and have ensured the
/// relation has at least one block. Only compiled into the test
/// build.
#[cfg(any(test, feature = "pg_test"))]
pub(crate) unsafe fn force_meta_blank_ivf(rel: pg_sys::Relation) {
    assert!(
        nblocks(rel) > 0,
        "force_meta_blank_ivf: relation has no blocks"
    );
    let buf = read_block(rel, META_BLKNO, /*exclusive=*/ true);
    let state = pg_sys::GenericXLogStart(rel);
    let page =
        pg_sys::GenericXLogRegisterBuffer(state, buf, pg_sys::GENERIC_XLOG_FULL_IMAGE as i32);
    // v4 IVF fields: payload offset 224, 5 contiguous u32s = 20 bytes.
    const V4_BASE: usize = 224;
    let ivf_fields = page.cast::<u8>().add(PAGE_HEADER_BYTES + V4_BASE);
    std::ptr::write_bytes(ivf_fields, 0u8, 20);
    pg_sys::GenericXLogFinish(state);
    pg_sys::UnlockReleaseBuffer(buf);
}

/// Test-only helper: set the v4 E-2 `ivf_degraded` flag byte to 1 in
/// place, KEEPING `lists` and every IVF chain offset intact. This
/// simulates the degrade-to-flat *safety net* (the new
/// `write_meta_shrink_in_place` behaviour for an IVF index): the
/// index still reports `index_was_ivf() == true` and `lists > 0`,
/// but `is_degraded()` is now true and the scan takes the flat
/// fallback while emitting the throttled WARNING. The byte lives at
/// payload offset `e2_base = 244` (page offset `PAGE_HEADER_BYTES +
/// 244`).
///
/// # Safety
///
/// Caller must hold an exclusive relation lock and have ensured the
/// relation has at least one block. Only compiled into the test build.
#[cfg(any(test, feature = "pg_test"))]
pub(crate) unsafe fn force_meta_set_degraded(rel: pg_sys::Relation) {
    assert!(
        nblocks(rel) > 0,
        "force_meta_set_degraded: relation has no blocks"
    );
    let buf = read_block(rel, META_BLKNO, /*exclusive=*/ true);
    let state = pg_sys::GenericXLogStart(rel);
    let page =
        pg_sys::GenericXLogRegisterBuffer(state, buf, pg_sys::GENERIC_XLOG_FULL_IMAGE as i32);
    // E-2 fields begin at payload offset 244 (ivf_degraded is the
    // first byte).
    const E2_BASE: usize = 244;
    let degraded_byte = page.cast::<u8>().add(PAGE_HEADER_BYTES + E2_BASE);
    *degraded_byte = 1u8;
    pg_sys::GenericXLogFinish(state);
    pg_sys::UnlockReleaseBuffer(buf);
}

/// Test-only helper (BUG#5): overwrite one `u32` inside the persisted
/// graph adjacency chain, simulating a torn write / the C1
/// concurrent-insert corruption. `word_index` counts `u32`s from the
/// START of the chain, so `0..=n` addresses the offsets sub-array and
/// `n + 1 + e` addresses neighbor edge `e`. Returns the previous
/// value.
///
/// The chain is a flat byte chain (stride 1, `PAYLOAD_BYTES` per
/// page) starting at `meta.graph_first`, so the target byte offset is
/// split into (page, offset-within-page) the same way `read_chain` /
/// `write_chain_at` walk it. A `u32` can straddle a page boundary, so
/// the write is done byte-by-byte.
///
/// # Safety
///
/// Caller must hold an exclusive relation lock. Only compiled into
/// the cargo-test / pgrx-test build — nothing in the shipped binary
/// can corrupt an adjacency on purpose.
#[cfg(any(test, feature = "pg_test"))]
pub(crate) unsafe fn force_corrupt_graph_word(
    rel: pg_sys::Relation,
    meta: &MetaPageData,
    word_index: usize,
    value: u32,
) -> u32 {
    let total_bytes = (meta.graph_offsets_bytes + meta.graph_neighbors_bytes) as usize;
    let start = word_index * 4;
    assert!(
        start + 4 <= total_bytes,
        "force_corrupt_graph_word: word {word_index} is past the chain ({total_bytes} bytes)"
    );
    let payload = crate::index::page::PAYLOAD_BYTES;
    let new = value.to_le_bytes();
    let mut old = [0u8; 4];
    for i in 0..4 {
        let byte_off = start + i;
        let blkno = meta.graph_first + (byte_off / payload) as u32;
        let within = byte_off % payload;
        let buf = read_block(rel, blkno, /*exclusive=*/ true);
        let state = pg_sys::GenericXLogStart(rel);
        let page =
            pg_sys::GenericXLogRegisterBuffer(state, buf, pg_sys::GENERIC_XLOG_FULL_IMAGE as i32);
        let p = page.cast::<u8>().add(PAGE_HEADER_BYTES + within);
        old[i] = *p;
        *p = new[i];
        pg_sys::GenericXLogFinish(state);
        pg_sys::UnlockReleaseBuffer(buf);
    }
    u32::from_le_bytes(old)
}

/// Test-only: overwrite one f32 of the persisted `scales` chain and
/// return the previous value, so a `#[pg_test]` can prove
/// `turbovec_check()` DETECTS a scan-fatal scales fault (the
/// 2026-09-05 field report: an IVF index whose only damaged region was
/// the scales chain failed 100% of scans while the checker said
/// `is_corrupt = false`). Straddles page boundaries a byte at a time,
/// like [`force_corrupt_graph_word`].
///
/// # Safety
/// Caller must hold an exclusive-enough relation lock; this WRITES pages.
#[cfg(any(test, feature = "pg_test"))]
pub(crate) unsafe fn force_corrupt_scale(
    rel: pg_sys::Relation,
    meta: &MetaPageData,
    slot: usize,
    value: f32,
) -> f32 {
    assert!(
        (slot as u64) < meta.n_vectors,
        "force_corrupt_scale: slot {slot} is past n_vectors {}",
        meta.n_vectors
    );
    let payload = crate::index::page::PAYLOAD_BYTES;
    let start = slot * std::mem::size_of::<f32>();
    let new = value.to_le_bytes();
    let mut old = [0u8; 4];
    for i in 0..4 {
        let byte_off = start + i;
        let blkno = meta.scales_first + (byte_off / payload) as u32;
        let within = byte_off % payload;
        let buf = read_block(rel, blkno, /*exclusive=*/ true);
        let state = pg_sys::GenericXLogStart(rel);
        let page =
            pg_sys::GenericXLogRegisterBuffer(state, buf, pg_sys::GENERIC_XLOG_FULL_IMAGE as i32);
        let p = page.cast::<u8>().add(PAGE_HEADER_BYTES + within);
        old[i] = *p;
        *p = new[i];
        pg_sys::GenericXLogFinish(state);
        pg_sys::UnlockReleaseBuffer(buf);
    }
    f32::from_le_bytes(old)
}

#[cfg(test)]
mod reconcile_tests {
    use super::reconcile_flush_image;

    /// Phase Z5: the delta bound decides whether an appended tail is still
    /// worth sweeping exhaustively, or the index should admit degradation.
    #[test]
    fn delta_bound_accepts_small_appends_and_rejects_large() {
        assert!(
            super::delta_within_bound(1000, 1000, 10),
            "no delta is fine"
        );
        assert!(
            super::delta_within_bound(1000, 1050, 10),
            "5% is within 10%"
        );
        assert!(
            super::delta_within_bound(1000, 1100, 10),
            "exactly 10% is IN"
        );
        assert!(
            !super::delta_within_bound(1000, 1101, 10),
            "just over 10% is OUT -- the sweep would cost more than it saves"
        );
        assert!(
            !super::delta_within_bound(1000, 2000, 10),
            "100% is far out"
        );
    }

    /// `0` disables the delta entirely, restoring pre-Z5 behaviour where any
    /// insert degrades the index to flat. Operators who prefer the old
    /// contract must be able to get it back exactly.
    #[test]
    fn delta_bound_zero_disables_the_delta() {
        assert!(
            !super::delta_within_bound(1000, 1000, 0),
            "0 disables even an empty delta"
        );
        assert!(!super::delta_within_bound(1000, 1001, 0));
        assert!(!super::delta_within_bound(1000, 2000, 0));
    }

    /// Refuse to carry a layout we cannot explain. Fewer live rows than the
    /// directory partitions is an INCONSISTENCY, not a delta -- rows cannot
    /// leave a cell without a rewrite -- and a mask built from it would
    /// address slots that do not exist.
    #[test]
    fn delta_bound_rejects_inconsistent_and_empty_layouts() {
        assert!(
            !super::delta_within_bound(1000, 999, 10),
            "fewer rows than partitioned is inconsistent, not a delta"
        );
        assert!(
            !super::delta_within_bound(0, 100, 10),
            "nothing partitioned means there is no cell layout worth keeping"
        );
        assert!(
            super::delta_within_bound(1, 2, 100),
            "delta == cell_rows at 100%"
        );
        assert!(
            !super::delta_within_bound(1, 3, 100),
            "2x cell_rows exceeds 100%"
        );
    }

    // v1.29.1 corruption fix #2 (deferred-flush lost-update) gate.
    // These run under plain `cargo test --lib` (no PostgreSQL cluster).
    // They assert the pure reconcile core preserves a concurrent
    // VACUUM's deletes while landing this txn's upserts. A blind
    // whole-snapshot overwrite (the pre-fix behaviour) fails
    // `vacuum_delete_is_not_resurrected`.

    // 1 byte/vec stride for these tiny fixtures (codes are opaque here).
    fn v(id: u64) -> u8 {
        // deterministic "code" for an id, so we can assert which slot
        // holds which id's data.
        (id & 0xff) as u8
    }

    #[test]
    fn upsert_new_id_appends_onto_current_disk() {
        // Disk currently has ids [10, 11]. Txn inserted id 12.
        let disk_codes = vec![v(10), v(11)];
        let disk_scales = vec![10.0f32, 11.0];
        let disk_ids = vec![10u64, 11];
        // Snapshot (this backend's index) has [10, 11, 12].
        let snap_codes = vec![v(10), v(11), v(12)];
        let snap_scales = vec![10.0f32, 11.0, 12.0];
        let snap_ids = vec![10u64, 11, 12];
        let touched = vec![12u64];
        let merged = reconcile_flush_image(
            1,
            &disk_codes,
            &disk_scales,
            &disk_ids,
            &snap_codes,
            &snap_scales,
            &snap_ids,
            &touched,
            0,
        );
        let (c, s, i) = (merged.codes, merged.scales, merged.ids);
        assert_eq!(i, vec![10, 11, 12]);
        assert_eq!(c, vec![v(10), v(11), v(12)]);
        assert_eq!(s, vec![10.0, 11.0, 12.0]);
    }

    #[test]
    fn vacuum_delete_is_not_resurrected() {
        // THE regression. This backend loaded disk when it had
        // [10, 11, 12, 13] (its snapshot), then inserted 99. Meanwhile
        // a concurrent VACUUM deleted 11 and 12, so CURRENT disk is
        // [10, 13]. Reconcile must produce [10, 13, 99] — NOT resurrect
        // 11/12. A blind snapshot overwrite would write
        // [10, 11, 12, 13, 99], resurrecting the deleted rows.
        let disk_codes = vec![v(10), v(13)];
        let disk_scales = vec![10.0f32, 13.0];
        let disk_ids = vec![10u64, 13];
        let snap_codes = vec![v(10), v(11), v(12), v(13), v(99)];
        let snap_scales = vec![10.0f32, 11.0, 12.0, 13.0, 99.0];
        let snap_ids = vec![10u64, 11, 12, 13, 99];
        let touched = vec![99u64];
        let merged = reconcile_flush_image(
            1,
            &disk_codes,
            &disk_scales,
            &disk_ids,
            &snap_codes,
            &snap_scales,
            &snap_ids,
            &touched,
            0,
        );
        let (c, s, i) = (merged.codes, merged.scales, merged.ids);
        assert_eq!(
            i,
            vec![10, 13, 99],
            "vacuum-deleted 11 and 12 must stay deleted"
        );
        assert_eq!(c, vec![v(10), v(13), v(99)]);
        assert_eq!(s, vec![10.0, 13.0, 99.0]);
        // No duplicate ids, no resurrection.
        assert!(!i.contains(&11));
        assert!(!i.contains(&12));
    }

    #[test]
    fn on_conflict_update_overwrites_in_place_no_dup() {
        // Disk has [10, 11]. Txn ON-CONFLICT-updated id 11 (new codes)
        // and inserted id 12. Reconcile: 11 updated in place (no dup),
        // 12 appended.
        let disk_codes = vec![v(10), v(11)];
        let disk_scales = vec![10.0f32, 11.0];
        let disk_ids = vec![10u64, 11];
        // Snapshot's slot for 11 carries NEW code 0xAB, scale 111.0.
        let snap_codes = vec![v(10), 0xAB, v(12)];
        let snap_scales = vec![10.0f32, 111.0, 12.0];
        let snap_ids = vec![10u64, 11, 12];
        let touched = vec![11u64, 12u64];
        let merged = reconcile_flush_image(
            1,
            &disk_codes,
            &disk_scales,
            &disk_ids,
            &snap_codes,
            &snap_scales,
            &snap_ids,
            &touched,
            0,
        );
        let (c, s, i) = (merged.codes, merged.scales, merged.ids);
        assert_eq!(i, vec![10, 11, 12]);
        assert_eq!(
            c,
            vec![v(10), 0xAB, v(12)],
            "id 11's codes updated in place"
        );
        assert_eq!(s, vec![10.0, 111.0, 12.0]);
        // exactly one slot for id 11 (no duplicate).
        assert_eq!(i.iter().filter(|&&x| x == 11).count(), 1);
    }

    #[test]
    fn duplicate_touched_id_last_write_wins() {
        // id 12 touched twice in the txn (insert then re-add). The
        // snapshot holds its final state; reconcile must land exactly
        // one slot for it.
        let disk_codes: Vec<u8> = vec![v(10)];
        let disk_scales = vec![10.0f32];
        let disk_ids = vec![10u64];
        let snap_codes = vec![v(10), 0xCD];
        let snap_scales = vec![10.0f32, 12.5];
        let snap_ids = vec![10u64, 12];
        let touched = vec![12u64, 12u64, 12u64];
        let merged = reconcile_flush_image(
            1,
            &disk_codes,
            &disk_scales,
            &disk_ids,
            &snap_codes,
            &snap_scales,
            &snap_ids,
            &touched,
            0,
        );
        let (c, s, i) = (merged.codes, merged.scales, merged.ids);
        assert_eq!(i, vec![10, 12]);
        assert_eq!(c, vec![v(10), 0xCD]);
        assert_eq!(s, vec![10.0, 12.5]);
        assert_eq!(i.iter().filter(|&&x| x == 12).count(), 1);
    }
    /// The heap reused the TID of a vacuumed row.  In a cell, the new row
    /// must not take the old row's slot: queries near it probe other cells.
    #[test]
    fn a_reused_tid_leaves_its_old_cell() {
        let disk = (
            vec![v(10), v(11), v(12)],
            vec![10.0f32, 11.0, 12.0],
            vec![10u64, 11, 12],
        );
        let snap = (
            vec![v(10), 0xEE, 0xDD],
            vec![10.0f32, 1.5, 2.5],
            vec![10u64, 11, 12],
        );
        // Slots 0 and 1 are in cells, slot 2 is in the append region.
        let m = reconcile_flush_image(
            1,
            &disk.0,
            &disk.1,
            &disk.2,
            &snap.0,
            &snap.1,
            &snap.2,
            &[11, 12],
            2,
        );
        assert_eq!(m.retired, vec![1]);
        assert!(super::is_retired_id(m.ids[1]));
        assert_eq!((m.ids[0], m.ids[2], m.ids[3]), (10, 12, 11));
        assert_eq!(m.codes, vec![v(10), v(11), 0xDD, 0xEE]);
        assert_eq!(m.scales, vec![10.0, 11.0, 2.5, 1.5]);
    }

    #[test]
    fn retired_ids_are_unique_and_never_a_tid() {
        assert_ne!(super::retired_id(0), super::retired_id(1));
        assert!(super::is_retired_id(super::retired_id(0)));
        let last_tid = (u64::from(u32::MAX - 1) << 32) | 0xffff;
        assert!(!super::is_retired_id(last_tid));
    }
}

#[cfg(any(test, feature = "pg_test"))]
#[pgrx::pg_schema]
mod tests {
    use super::*;
    use std::collections::HashSet;

    const DIM: usize = 256;

    fn vec_sql(seed: &str) -> String {
        format!(
            "('[' || (SELECT string_agg(cos(({seed}) * 0.013 * s + s * s)::float4::text, ',') \
                        FROM generate_series(1, {DIM}) s) || ']')::turbovec.vector"
        )
    }

    fn insert(ids: std::ops::Range<i64>, colbert: bool) {
        let v = vec_sql("g");
        let v = if colbert {
            format!("ARRAY[{v}, {}]", vec_sql("-g"))
        } else {
            v
        };
        Spi::run(&format!(
            "INSERT INTO t_int SELECT g, {v} FROM generate_series({}, {}) g",
            ids.start,
            ids.end - 1
        ))
        .unwrap();
    }

    fn index_oid() -> pg_sys::Oid {
        Spi::get_one("SELECT 't_int_idx'::regclass::oid")
            .unwrap()
            .unwrap()
    }

    /// The heap TIDs of the committed rows, as index ids.
    fn heap_tids() -> HashSet<u64> {
        Spi::connect(|c| {
            c.select("SELECT ctid FROM t_int", None, &[])
                .unwrap()
                .map(|r| pgrx::itemptr::item_pointer_to_u64(r.get(1).unwrap().unwrap()))
                .collect()
        })
    }

    /// Everything a new backend reads from the index: it must be intact and
    /// hold every row of the heap, each with the code it had before.
    fn assert_intact(what: &str, before: &std::collections::HashMap<u64, Vec<u8>>) {
        crate::cache::invalidate_all();
        let bad: Option<String> = Spi::get_one(
            "SELECT (SELECT coalesce(reason, 'row counts differ') \
                       FROM turbovec.turbovec_check('t_int_idx'::regclass) \
                      WHERE is_corrupt OR NOT count_matches)",
        )
        .unwrap();
        assert_eq!(bad, None, "{what}");
        let now = live_codes();
        for (tid, code) in before {
            assert_eq!(now.get(tid), Some(code), "{what}: row {tid:x} changed");
        }
    }

    /// Codes of every live slot, by id (slots of one id are concatenated).
    fn live_codes() -> std::collections::HashMap<u64, Vec<u8>> {
        unsafe {
            let rel = pg_sys::index_open(index_oid(), pg_sys::AccessShareLock as i32);
            let (meta, (codes, ids, dead)) = read_consistent(rel, |m| {
                let codes = read_chain(
                    rel,
                    m.codes_first,
                    m.stride_bytes,
                    m.rows_per_codes_page,
                    m.n_vectors,
                );
                if m.is_graph() {
                    let adjacency = read_graph_adjacency(rel, m).expect("adjacency");
                    adjacency.validate(m.graph_entry_point).expect("graph");
                }
                if m.is_bq() {
                    assert_eq!(read_bq_mean(rel, m).len(), DIM);
                } else {
                    validate_scales(rel, m).expect("scales");
                }
                (codes, read_ids(rel, m), read_tombstones(rel, m))
            })
            .expect("meta page");
            pg_sys::index_close(rel, pg_sys::AccessShareLock as i32);
            let stride = meta.stride_bytes as usize;
            let mut out: std::collections::HashMap<u64, Vec<u8>> = Default::default();
            for (slot, id) in ids.iter().enumerate() {
                if dead.get(slot / 8).is_none_or(|b| b >> (slot % 8) & 1 == 0) {
                    out.entry(*id)
                        .or_default()
                        .extend_from_slice(&codes[slot * stride..(slot + 1) * stride]);
                }
            }
            out
        }
    }

    fn vacuum(dead: &HashSet<u64>) {
        unsafe extern "C-unwind" fn is_dead(
            tid: pg_sys::ItemPointer,
            state: *mut std::ffi::c_void,
        ) -> bool {
            (*state.cast::<HashSet<u64>>()).contains(&pgrx::itemptr::item_pointer_to_u64(*tid))
        }
        unsafe {
            let rel = pg_sys::index_open(index_oid(), pg_sys::RowExclusiveLock as i32);
            let mut info: pg_sys::IndexVacuumInfo = std::mem::zeroed();
            info.index = rel;
            crate::index::vacuum::ambulkdelete(
                &mut info,
                std::ptr::null_mut(),
                Some(is_dead),
                std::ptr::from_ref(dead).cast_mut().cast(),
            );
            pg_sys::index_close(rel, pg_sys::RowExclusiveLock as i32);
        }
    }

    /// Insert `n` rows in a subtransaction that is cut off after each number
    /// of WAL records in turn and rolled back, until one attempt gets
    /// through.  The committed rows must stay readable after every attempt.
    fn cut_off_everywhere(what: &str, first: i64, n: i64, colbert: bool) -> u32 {
        let heap = heap_tids();
        let before: std::collections::HashMap<_, _> = live_codes()
            .into_iter()
            .filter(|(id, _)| heap.contains(id))
            .collect();
        assert_eq!(before.len(), heap.len(), "{what}: setup");
        for records in 0..200 {
            unsafe { pg_sys::BeginInternalSubTransaction(std::ptr::null()) };
            WRITE_BUDGET.with(|b| b.set(Some(records)));
            insert(first..first + n, colbert);
            crate::xact::flush_pending();
            let left = WRITE_BUDGET.with(|b| b.replace(None));
            unsafe { pg_sys::RollbackAndReleaseCurrentSubTransaction() };
            assert_intact(&format!("{what}, cut off after {records} records"), &before);
            if left != Some(0) {
                return records;
            }
        }
        panic!("{what}: the write never finished");
    }

    /// A cancel, a lost connection or a crash can stop a commit between any
    /// two WAL records of the index write.  Grow an index through several
    /// page boundaries, `step` rows per write, and stop it at every record.
    /// `rows` fill the codes chain's last page exactly, so the first write
    /// already needs the block behind it.
    fn stop_every_write(with: &str, rows: i64, step: i64) {
        Spi::run("SET search_path = public, turbovec; SET client_min_messages = error").unwrap();
        let colbert = with.contains("lists = 4");
        let (ty, ops) = if colbert {
            ("turbovec.vector[]", "vec_colbert_ops")
        } else {
            ("turbovec.vector", "vec_cosine_ops")
        };
        Spi::run(&format!("CREATE TABLE t_int (id bigint, emb {ty})")).unwrap();
        insert(1..rows + 1, colbert);
        Spi::run(&format!(
            "CREATE INDEX t_int_idx ON t_int USING turbovec (emb {ops}) WITH ({with})"
        ))
        .unwrap();
        let mut longest = 0;
        for round in 1..=2 {
            longest = longest.max(cut_off_everywhere(with, 10_000, step, colbert));
            insert(1_000 * round..1_000 * round + step * 8, colbert);
            crate::xact::flush_pending();
        }
        if !with.contains("graph") {
            let dead: HashSet<u64> = heap_tids().into_iter().take(40).collect();
            for tid in &dead {
                let (block, offset) = pgrx::itemptr::u64_to_item_pointer_parts(*tid);
                Spi::run(&format!(
                    "DELETE FROM t_int WHERE ctid = '({block},{offset})'"
                ))
                .unwrap();
            }
            vacuum(&dead);
            cut_off_everywhere(&format!("{with}, after VACUUM"), 10_000, step, colbert);
        }
        assert!(longest >= 3, "the writes were too short to test: {longest}");
    }

    #[pg_test]
    fn an_interrupted_write_keeps_a_4_bit_index() {
        stop_every_write("bit_width = 4", 315, 90);
    }

    #[pg_test]
    fn an_interrupted_write_keeps_a_2_bit_index() {
        stop_every_write("bit_width = 2", 381, 90);
    }

    #[pg_test]
    fn an_interrupted_write_keeps_an_ivf_index() {
        stop_every_write("bit_width = 4, lists = 8", 315, 90);
    }

    #[pg_test]
    fn an_interrupted_write_keeps_a_1_bit_index() {
        stop_every_write("bit_width = 1", 510, 2);
    }

    #[pg_test]
    fn an_interrupted_write_keeps_a_1_bit_ivf_index() {
        stop_every_write("bit_width = 1, lists = 8", 510, 2);
    }

    #[pg_test]
    fn an_interrupted_write_keeps_a_graph_index() {
        stop_every_write("bit_width = 4, graph = true", 126, 2);
    }

    #[pg_test]
    fn an_interrupted_write_keeps_a_colbert_index() {
        stop_every_write("bit_width = 4, lists = 4", 315, 2);
    }

    /// The reused-TID path writes in place: stop it at every record too.
    #[pg_test]
    fn an_interrupted_write_of_a_reused_tid_leaves_the_index_as_it_was() {
        Spi::run("SET search_path = public, turbovec; SET client_min_messages = error").unwrap();
        Spi::run("CREATE TABLE t_int (id bigint, emb turbovec.vector)").unwrap();
        insert(1..401, false);
        Spi::run(
            "CREATE INDEX t_int_idx ON t_int USING turbovec (emb vec_cosine_ops) \
             WITH (bit_width = 4, lists = 8)",
        )
        .unwrap();
        let tid: pg_sys::ItemPointerData =
            Spi::get_one("DELETE FROM t_int WHERE id = 200 RETURNING ctid")
                .unwrap()
                .unwrap();
        let tid = pgrx::itemptr::item_pointer_to_u64(tid);
        vacuum(&HashSet::from([tid]));
        let before = live_codes();
        assert_eq!(before.len(), 399);
        for records in 0..50 {
            crate::cache::invalidate_all();
            WRITE_BUDGET.with(|b| b.set(Some(records)));
            unsafe {
                let rel = pg_sys::index_open(index_oid(), pg_sys::RowExclusiveLock as i32);
                let (mut idx, _, version) =
                    crate::index::insert::load_mutable_from_disk(rel, 4, DIM);
                pg_sys::index_close(rel, pg_sys::RowExclusiveLock as i32);
                let v: Vec<f32> = (0..DIM).map(|j| ((j * j) as f32 * 0.7).sin()).collect();
                let v = crate::kernels::normalise_to_vec(&v);
                idx.remove(tid);
                idx.add_with_ids(&v, &[tid]).unwrap();
                let state = crate::cache::PersistState {
                    bit_width: 4,
                    dim: DIM as i32,
                    n_vectors: idx.len() as i64,
                    version: version + 1,
                    live_ids: idx.slot_to_id().to_vec(),
                    touched_ids: vec![tid],
                    touched_subxacts: vec![1],
                };
                crate::xact::flush_to_relfile_for_test(index_oid(), &idx, &state);
            }
            let left = WRITE_BUDGET.with(|b| b.replace(None));
            assert_intact(
                &format!("reused TID, cut off after {records} records"),
                &before,
            );
            if left != Some(0) {
                assert!(
                    live_codes().contains_key(&tid),
                    "the new row is in the index"
                );
                let slots: Option<i64> = Spi::get_one(
                    "SELECT n_vectors FROM turbovec.turbovec_check('t_int_idx'::regclass)",
                )
                .unwrap();
                assert_eq!(
                    slots,
                    Some(401),
                    "the new row is appended, not put in the old cell"
                );
                return;
            }
        }
        panic!("the write never finished");
    }
}
