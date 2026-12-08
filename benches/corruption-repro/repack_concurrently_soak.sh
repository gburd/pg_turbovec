#!/usr/bin/env bash
# Soak: REPACK (CONCURRENTLY) in a loop while writers insert, update and
# delete (PostgreSQL 19+).  After every round, an exhaustive index scan must
# reach every live row, a sample of writer rows must each be its own top-1,
# and turbovec_check must be clean.
#
# Usage: repack_concurrently_soak.sh <pg_bindir> [rounds] [writers] [index WITH]
set -euo pipefail
BIN=${1:?usage: repack_concurrently_soak.sh <pg_bindir> [rounds] [writers] [with]}
ROUNDS=${2:-10}
WRITERS=${3:-4}
WITH=${4:-bit_width = 4}
D=$(mktemp -d "${TMPDIR:-/tmp}/tv-repack-soak.XXXXXX")
PORT=${PORT:-5578}
"$BIN/initdb" -D "$D/data" -U postgres --no-locale -E UTF8 -A trust > /dev/null
cat >> "$D/data/postgresql.conf" <<CONF
listen_addresses = ''
unix_socket_directories = '$D'
port = $PORT
wal_level = replica
max_connections = 50
CONF
"$BIN/pg_ctl" -D "$D/data" -l "$D/log" -w start > /dev/null
stop_all() {
    touch "$D/stop"
    wait 2> /dev/null || true
    "$BIN/pg_ctl" -D "$D/data" -m fast -w stop > /dev/null 2>&1 || true
}
trap stop_all EXIT
export PGHOST=$D PGPORT=$PORT PGUSER=postgres PGDATABASE=postgres
export PGOPTIONS="-c search_path=public,turbovec"
q() { "$BIN/psql" -X -q -A -t -v ON_ERROR_STOP=1 "$@"; }
vec() { echo "('[' || (SELECT string_agg(to_char(cos(k * ($1) * 0.001), 'FM0.000000'), ',') FROM generate_series(1,16) k) || ']')::turbovec.vector"; }

q -c "CREATE EXTENSION pg_turbovec" -c "CREATE EXTENSION pageinspect" \
  -c "CREATE TABLE s (id bigint PRIMARY KEY, w int NOT NULL DEFAULT 0, e turbovec.vector)" \
  -c "INSERT INTO s SELECT g, 0, $(vec g) FROM generate_series(1, 50000) g" \
  -c "CREATE INDEX s_idx ON s USING turbovec (e turbovec.vec_cosine_ops) WITH ($WITH)"

# Writers: each owns ids w*10^6 .. and loops insert / update / delete.
for w in $(seq 1 "$WRITERS"); do
    (
        i=0
        while [ ! -e "$D/stop" ]; do
            i=$((i + 1))
            id=$((w * 1000000 + i))
            q -c "INSERT INTO s VALUES ($id, $w, $(vec "$id"))" 2> /dev/null || true
            # Updated vectors use half-integer seeds, disjoint from every
            # inserted row's integer seed, so no two rows share a vector and
            # "own top-1" is unambiguous.
            q -c "UPDATE s SET w = w + 1, e = $(vec "$id + 0.5") WHERE id = $((w * 1000000 + i / 2 + 1))" 2> /dev/null || true
            if [ $((i % 5)) = 0 ]; then
                q -c "DELETE FROM s WHERE id = $((w * 1000000 + i - 3))" 2> /dev/null || true
            fi
        done
    ) &
done

fail=0
# Completeness: one index scan with an exhaustive window must return every
# live row (dead entries are dropped by the heap visibility check).
# Correctness: a sample of writer rows must each come back as its own
# nearest neighbour (or tie with an identical vector, up to rounding), which
# catches a row indexed under the wrong vector.
exh="SET enable_seqscan = off; SET turbovec.search_k = 100000; SET turbovec.probes = 65536;"
for r in $(seq 1 "$ROUNDS"); do
    # NO_REPACK=1: the same writer load and checks with a sleep instead of
    # REPACK, to separate REPACK's effect from the writers'.
    if [ "${NO_REPACK:-0}" = 1 ]; then
        sleep 8
    elif ! out=$(q -c "REPACK (CONCURRENTLY) s" 2>&1); then
        echo "round $r: REPACK FAILED: $out"
        fail=1
        break
    fi
    bad=$(q -c "SELECT is_corrupt OR NOT count_matches FROM turbovec.turbovec_check('s_idx'::regclass)")
    unreached=$(q -c "$exh" -c "
      SELECT (SELECT count(*) FROM s) - count(DISTINCT id)
        FROM (SELECT id FROM s ORDER BY e <=> (SELECT e FROM s WHERE id = 1) LIMIT 100000) x")
    misses=$(q -c "$exh" -c "
      SELECT count(*) FILTER (WHERE t.id <> b.id AND (t.e <=> b.e) > 1e-12) || '/' || count(*)
        FROM (SELECT * FROM s WHERE id > 1000000 ORDER BY random() LIMIT 200) b
        CROSS JOIN LATERAL (SELECT x.id, x.e FROM s x ORDER BY x.e <=> b.e LIMIT 1) t")
    echo "round $r: rows=$(q -c 'SELECT count(*) FROM s') corrupt=$bad unreached-by-index=$unreached" \
         "sample-not-own-top1=$misses"
    [ "$bad" = f ] || fail=1
    [ "$unreached" = 0 ] || fail=1
    case "$misses" in 0/*) ;; *) fail=1 ;; esac
    [ $fail = 0 ] || break
done
touch "$D/stop"
wait 2> /dev/null || true
if grep -qE "PANIC|TRAP:|terminated by signal" "$D/log"; then
    echo "server log: a backend crashed"
    fail=1
fi
[ $fail = 0 ] && echo SOAK_PASS || echo SOAK_FAIL
[ $fail = 0 ]
