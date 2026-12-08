#!/usr/bin/env bash
# REPACK (CONCURRENTLY) on a table with a turbovec index while another session
# commits writes (PostgreSQL 19+).  Reported 2026-12-07 against 2.17.0:
#   ERROR:  could not open relation with OID <the transient <idx>_repacknew>
#
# Usage: repack_concurrently.sh <pg_bindir> [index WITH options] [nrows]
#
# Starts a throwaway cluster, builds a 200k-row table with a turbovec index,
# runs REPACK (CONCURRENTLY) in session 1 and, once session 1 reports the
# 'rebuilding index' phase in pg_stat_progress_repack, commits an UPDATE of a
# non-vector column, an UPDATE of the vector, and an INSERT from session 2.
# Then it checks that REPACK succeeded, that turbovec_check is clean, and
# that every replayed row is findable through the index (its own top-1).
# Prints REPACK_OK / REPACK_FAILED and FINDABLE / MISSING, and exits non-zero
# unless all of it holds.  The replayed rows get vectors far from the corpus
# (1000 + id on every coordinate, normalised), so "its own top-1" is
# unambiguous: the corpus vectors are rounded to 3 decimals and many tie.
set -euo pipefail
BIN=${1:?usage: repack_concurrently.sh <pg_bindir> [with] [nrows]}
WITH=${2:-bit_width = 4}
N=${3:-200000}
D=$(mktemp -d "${TMPDIR:-/tmp}/tv-repack.XXXXXX")
PORT=${PORT:-5577}
"$BIN/initdb" -D "$D/data" -U postgres --no-locale -E UTF8 -A trust > /dev/null
cat >> "$D/data/postgresql.conf" <<CONF
listen_addresses = ''
unix_socket_directories = '$D'
port = $PORT
wal_level = replica
max_wal_senders = 10
max_replication_slots = 10
CONF
"$BIN/pg_ctl" -D "$D/data" -l "$D/log" -w start > /dev/null
trap '"$BIN/pg_ctl" -D "$D/data" -m fast -w stop > /dev/null 2>&1 || true' EXIT
export PGHOST=$D PGPORT=$PORT PGUSER=postgres PGDATABASE=postgres
export PGOPTIONS="-c search_path=public,turbovec"
q() { "$BIN/psql" -X -q -A -t -v ON_ERROR_STOP=1 "$@"; }
vec() { echo "('[' || (SELECT string_agg(to_char(sin(($1)*0.37+k), 'FM0.000'), ',') FROM generate_series(1,16) k) || ']')::turbovec.vector"; }

q -c "CREATE EXTENSION pg_turbovec" \
  -c "CREATE TABLE tvr (num bigint PRIMARY KEY, model text NOT NULL, e turbovec.vector)" \
  -c "INSERT INTO tvr SELECT g, 'm', $(vec g) FROM generate_series(1, $N) g" \
  -c "CREATE INDEX tvr_idx ON tvr USING turbovec (e turbovec.vec_cosine_ops) WITH ($WITH)"

# Session 1: REPACK (CONCURRENTLY), in the background.
# (`set -e` applies inside the subshell too, so record the status explicitly.)
(
    if q -c "REPACK (CONCURRENTLY) tvr" > "$D/repack.out" 2>&1; then
        echo 0 > "$D/repack.rc"
    else
        echo 1 > "$D/repack.rc"
    fi
) &
RP=$!

# Session 2: wait for the index-rebuild phase, then commit writes.
for _ in $(seq 1 1200); do
    phase=$(q -c "SELECT phase FROM pg_stat_progress_repack" 2>/dev/null || true)
    case "$phase" in *"writing new heap"* | *"rebuilding index"*) break ;; esac
    sleep 0.02
done
echo "session 2 saw phase: ${phase:-<none>}"
case "$phase" in
    *"writing new heap"* | *"rebuilding index"*) ;;
    *) echo "NOT EXERCISED: the writes did not land in a phase REPACK replays"; exit 2 ;;
esac
far() { echo "('[' || (SELECT string_agg(to_char(cos(k * $1), 'FM0.000000'), ',') FROM generate_series(1,16) k) || ']')::turbovec.vector"; }
xmin=$(q -c "UPDATE tvr SET model = 'n', e = $(far 0.7) WHERE num = 5 RETURNING xmin")
q -c "UPDATE tvr SET e = $(far 1.3) WHERE num = 6"
q -c "INSERT INTO tvr VALUES ($((N + 1)), 'i', $(far 2.9))"
wait $RP || true
rc=$(cat "$D/repack.rc")
if [ "$rc" = 0 ]; then echo REPACK_OK; else echo "REPACK_FAILED: $(tr '\n' ' ' < "$D/repack.out")"; fi
# A replayed row is re-inserted by REPACK's own transaction, so its xmin
# changes; a write that waited out REPACK's final lock keeps the writer's.
# The first write must have been replayed.  Only a successful REPACK shows it.
if [ "$rc" = 0 ] && [ "$(q -c "SELECT xmin::text = '$xmin' FROM tvr WHERE num = 5")" = t ]; then
    echo "NOT EXERCISED: REPACK did not replay the first concurrent write"
    exit 2
fi

# Index health and findability of every replayed row (each must be its own
# top-1 through the index).
q -c "SELECT 'check: is_corrupt=' || is_corrupt || ' count_matches=' || count_matches
      FROM turbovec.turbovec_check('tvr_idx'::regclass)"
found=$(q -c "SET enable_seqscan = off" -c "SET turbovec.search_k = 4096" -c "
  SELECT string_agg(b.num::text, ' ' ORDER BY b.num) FROM tvr b
   WHERE b.num IN (5, 6, $((N + 1)))
     AND (SELECT x.num FROM tvr x ORDER BY x.e <=> b.e LIMIT 1) = b.num")
echo "replayed rows findable: [$found]"
# A replayed UPDATE leaves its old row version as a dead line pointer.  A
# plain VACUUM skips index vacuuming when dead items sit on under 2% of the
# table's pages (INDEX_CLEANUP auto), so it would leave that entry in every
# index, btree included; force index cleanup, after which the index must
# hold exactly one live entry per live row.  IVF VACUUM tombstones dead
# entries rather than removing them, so live = n_vectors - tombstoned.
q -c "VACUUM (INDEX_CLEANUP on) tvr"
corrupt=$(q -c "SELECT is_corrupt OR NOT count_matches FROM turbovec.turbovec_check('tvr_idx'::regclass)")
idx_rows=$(q -c "SELECT n_vectors - round(tombstone_density * n_vectors)::bigint
                   FROM turbovec.turbovec_check('tvr_idx'::regclass)")
heap_rows=$(q -c "SELECT count(*) FROM tvr")
echo "live index entries=$idx_rows heap rows=$heap_rows corrupt=$corrupt"
ok=1
[ "$rc" = 0 ] || ok=0
if [ "$found" = "5 6 $((N + 1))" ]; then echo FINDABLE; else echo MISSING; ok=0; fi
[ "$idx_rows" = "$heap_rows" ] || { echo "LIVE INDEX ENTRIES != HEAP ROWS"; ok=0; }
[ "$corrupt" = f ] || ok=0
[ $ok = 1 ] && echo PASS
[ $ok = 1 ]
