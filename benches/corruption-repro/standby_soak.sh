#!/usr/bin/env bash
# Soak: a hot standby answers queries, each on a new connection so that each
# loads the index, while the primary inserts, deletes, and vacuums.  Rows that
# never change must always be found, and no query may fail.
#
# Usage: standby_soak.sh <pg_bindir> [seconds] ["index WITH"]...
set -euo pipefail
BIN=${1:?usage: standby_soak.sh <pg_bindir> [seconds] [with...]}
SECS=${2:-60}
shift $(($# < 2 ? $# : 2))
[ $# -gt 0 ] || set -- "bit_width = 4" "bit_width = 4, lists = 16" "bit_width = 1"
D=$(mktemp -d "${TMPDIR:-/tmp}/tv-standby.XXXXXX")
P=${PORT:-5640}
S=$((P + 1))
"$BIN/initdb" -D "$D/p" -U postgres --no-locale -E UTF8 -A trust > /dev/null
cat >> "$D/p/postgresql.conf" <<CONF
listen_addresses = ''
unix_socket_directories = '$D'
port = $P
autovacuum = off
wal_level = replica
max_standby_streaming_delay = -1
CONF
echo "local replication all trust" >> "$D/p/pg_hba.conf"
"$BIN/pg_ctl" -D "$D/p" -l "$D/plog" -w start > /dev/null
finish() {
    touch "$D/stop"
    wait 2> /dev/null || true
    "$BIN/pg_ctl" -D "$D/s" -m fast -w stop > /dev/null 2>&1 || true
    "$BIN/pg_ctl" -D "$D/p" -m fast -w stop > /dev/null 2>&1 || true
}
trap finish EXIT
export PGHOST=$D PGUSER=postgres PGDATABASE=postgres
export PGOPTIONS="-c search_path=public,turbovec -c client_min_messages=error -c turbovec.search_k=512"
q() { local port=$1; shift; "$BIN/psql" -X -q -A -t -v ON_ERROR_STOP=1 -p "$port" "$@"; }
q "$P" -c "CREATE EXTENSION pg_turbovec" \
  -c "CREATE FUNCTION v(g bigint) RETURNS turbovec.vector LANGUAGE sql IMMUTABLE AS \$\$
        SELECT ('[' || string_agg(cos(g * 0.013 * s + s * s)::float4::text, ',') || ']')::turbovec.vector FROM generate_series(1, 768) s \$\$"
"$BIN/pg_basebackup" -h "$D" -p "$P" -U postgres -D "$D/s" -R -X stream
sed -i "s/^port = $P/port = $S/" "$D/s/postgresql.conf"
"$BIN/pg_ctl" -D "$D/s" -l "$D/slog" -w start > /dev/null

fail=0
for with in "$@"; do
    q "$P" -c "DROP TABLE IF EXISTS t" -c "CREATE TABLE t (id bigint PRIMARY KEY, emb turbovec.vector)" \
        -c "INSERT INTO t SELECT g, v(g) FROM generate_series(1, 2000) g" \
        -c "CREATE INDEX t_i ON t USING turbovec (emb turbovec.vec_cosine_ops) WITH ($with)" -c "CHECKPOINT"
    lsn=$(q "$P" -c "SELECT pg_current_wal_lsn()")
    until [ "$(q "$S" -c "SELECT pg_last_wal_replay_lsn() >= '$lsn'")" = t ]; do sleep 0.1; done
    rm -f "$D/stop" "$D"/r.*
    (
        n=100000
        while [ ! -e "$D/stop" ]; do
            q "$P" -c "INSERT INTO t SELECT g, v(g) FROM generate_series($n, $((n + 14))) g"
            n=$((n + 15))
            if [ $((n % 4)) = 0 ]; then
                q "$P" -c "DELETE FROM t WHERE id > 2000 AND id < $((n - 200))" -c "VACUUM (INDEX_CLEANUP on, TRUNCATE off) t"
            fi
            echo "$n" > "$D/n"
        done
    ) &
    for r in 1 2 3 4; do
        while [ ! -e "$D/stop" ]; do
            id=$((RANDOM % 2000 + 1))
            timeout 60 "$BIN/psql" -X -q -A -t -p "$S" -c "SET enable_seqscan = off" \
                -c "SELECT coalesce((SELECT id FROM t ORDER BY emb <=> v($id) LIMIT 1) = $id, false)" >> "$D/r.$r" 2>&1 || echo "FAILED rc=$?" >> "$D/r.$r"
        done &
    done
    sleep "$SECS"
    touch "$D/stop"
    wait
    ok=$(cat "$D"/r.* | grep -c '^t$' || true)
    bad=$(cat "$D"/r.* | grep -vc '^t$' || true)
    commits=$((($(cat "$D/n") - 100000) / 15))
    echo "WITH ($with): commits=$commits queries ok=$ok wrong or failed=$bad"
    cat "$D"/r.* | grep -v '^t$' | sed 's/[0-9]\{3,\}/N/g' | cut -c1-160 | sort | uniq -c | sort -rn | head -4 || true
    if [ "$bad" != 0 ] || [ "$ok" -lt 100 ] || [ "$commits" -lt 20 ]; then fail=1; fi
done
lsn=$(q "$P" -c "SELECT pg_current_wal_lsn()")
for _ in $(seq 1 300); do [ "$(q "$S" -c "SELECT pg_last_wal_replay_lsn() >= '$lsn'")" = t ] && break; sleep 0.1; done
expect=$(q "$P" -c "SELECT n_vectors, is_corrupt FROM turbovec.turbovec_check('t_i'::regclass)")
got=$(q "$S" -c "SELECT n_vectors, is_corrupt FROM turbovec.turbovec_check('t_i'::regclass)")
echo "after replay: primary $expect, standby $got"
[ "$expect" = "$got" ] || fail=1
[ $fail = 0 ] && echo STANDBY_PASS || echo "STANDBY_FAIL (cluster: $D)"
[ $fail = 0 ]
