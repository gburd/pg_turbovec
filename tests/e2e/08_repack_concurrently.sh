#!/usr/bin/env bash
# REPACK (CONCURRENTLY) (PostgreSQL 19+) on a table with a turbovec index
# while another session commits writes.  REPACK replays those changes into a
# transient copy of the index, swaps the copy's storage into the original
# index and drops the copy, all before its own commit; the deferred
# commit-time write used to `index_open` the dropped copy and fail REPACK
# with "could not open relation with OID <n>".  REPACK must succeed and every
# replayed row must be findable through the index afterwards.
. "$(dirname "$0")/lib.sh"
major=$("$BIN/postgres" --version | grep -oE '[0-9]+' | head -1)
if [ "$major" -lt 19 ]; then
    echo "skip: REPACK (CONCURRENTLY) needs PostgreSQL 19 (this is $major)"
    exit 0
fi
wal=$(q -c "SHOW wal_level")
if [ "$wal" = minimal ]; then
    echo "skip: REPACK (CONCURRENTLY) needs wal_level >= replica"
    exit 0
fi
# Replayed rows get vectors far from the corpus (lib.sh `vec` packs ~28 rows
# within 0.001 cosine of each other), so "own top-1" is unambiguous.
far() { echo "('[' || array_to_string(array(SELECT cos($1 * s)::float8 FROM generate_series(1, 32) s), ',') || ']')::turbovec.vector"; }
q -c "DROP TABLE IF EXISTS rp" \
  -c "CREATE TABLE rp (id int PRIMARY KEY, model text NOT NULL, emb turbovec.vector)" \
  -c "INSERT INTO rp SELECT g, 'm', $(vec g) FROM generate_series(1, 100000) g" \
  -c "CREATE INDEX rp_idx ON rp USING turbovec (emb turbovec.vec_cosine_ops) WITH (bit_width = 4)"
out=$(mktemp)
trap 'rm -f "$out"' EXIT
( q -c "REPACK (CONCURRENTLY) rp" > "$out" 2>&1; echo "rc=$?" >> "$out" ) &
rp_pid=$!
# The writes must commit while REPACK is copying or building indexes, so it
# has to replay them; a write after that blocks on REPACK's lock and reaches
# the index through a plain insert, which tests nothing.
phase=
for _ in $(seq 1 1200); do
    phase=$(q -c "SELECT phase FROM pg_stat_progress_repack" 2>/dev/null || true)
    case "$phase" in *"writing new heap"* | *"rebuilding index"*) break ;; esac
    sleep 0.02
done
xmin=$(q -c "UPDATE rp SET model = 'n', emb = $(far 0.7) WHERE id = 5 RETURNING xmin")
q -c "INSERT INTO rp VALUES (100001, 'i', $(far 2.9))"
wait "$rp_pid" || true
# A replayed row is re-inserted by REPACK's own transaction, so its xmin
# changes; a write that waited out REPACK's final lock keeps the writer's.
# The first write is the one that must have been replayed.
expect "REPACK replayed the concurrent UPDATE (phase seen: $phase)" \
    "$(q -c "SELECT xmin::text <> '$xmin' FROM rp WHERE id = 5")" "t"
expect "REPACK (CONCURRENTLY) result" "$(grep -oE 'rc=[0-9]+|ERROR:.*' "$out" | tr '\n' ' ')" "rc=0 "
expect "replayed rows findable" "$(found rp 5 100001)" "5 100001"
# The replayed UPDATE leaves its old version as a dead line pointer, which a
# plain VACUUM leaves in every index (it skips index vacuuming for dead items
# on under 2% of pages); with index cleanup forced, the index must hold
# exactly one entry per live row.
q -c "VACUUM (INDEX_CLEANUP on) rp"
expect "index entries == heap rows" \
    "$(q -c "SELECT n_vectors FROM turbovec.turbovec_check('rp_idx'::regclass)")" "$(q -c "SELECT count(*) FROM rp")"
expect "index consistent" \
    "$(q -c "SELECT is_corrupt OR NOT count_matches FROM turbovec.turbovec_check('rp_idx'::regclass)")" "f"
