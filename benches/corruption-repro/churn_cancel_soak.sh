#!/usr/bin/env bash
# Soak: writers insert, update and delete while VACUUM runs in a loop and
# their commits are cancelled or their connections killed at random moments,
# and the server crashes twice.
# At the end every index must hold exactly the table's rows, and answer like
# an index built from scratch, at default settings.
#
# Usage: churn_cancel_soak.sh <pg_bindir> [seconds] [writers] ["index WITH"]...
set -euo pipefail
BIN=${1:?usage: churn_cancel_soak.sh <pg_bindir> [seconds] [writers] [with...]}
SECS=${2:-120}
WRITERS=${3:-4}
shift $(($# < 3 ? $# : 3))
[ $# -gt 0 ] || set -- "bit_width = 4" "bit_width = 2" "bit_width = 4, lists = 64" "bit_width = 1" "bit_width = 1, lists = 64"
D=$(mktemp -d "${TMPDIR:-/tmp}/tv-churn.XXXXXX")
"$BIN/initdb" -D "$D/data" -U postgres --no-locale -E UTF8 -A trust > /dev/null
cat >> "$D/data/postgresql.conf" <<CONF
listen_addresses = ''
unix_socket_directories = '$D'
port = ${PORT:-5620}
autovacuum = off
max_wal_size = '8GB'
CONF
"$BIN/pg_ctl" -D "$D/data" -l "$D/log" -w start > /dev/null
finish() {
    touch "$D/stop"
    wait 2> /dev/null || true
    "$BIN/pg_ctl" -D "$D/data" -m fast -w stop > /dev/null 2>&1 || true
}
trap finish EXIT
export PGHOST=$D PGPORT=${PORT:-5620} PGUSER=postgres PGDATABASE=postgres
export PGOPTIONS="-c search_path=public,turbovec -c client_min_messages=error"
q() { "$BIN/psql" -X -q -A -t -v ON_ERROR_STOP=1 "$@"; }

# 64 well separated clusters in 256 dimensions.
q -c "CREATE EXTENSION pg_turbovec" \
  -c "CREATE FUNCTION v(c int, g bigint) RETURNS turbovec.vector LANGUAGE sql IMMUTABLE AS \$\$
        SELECT ('[' || string_agg((sin(c * 7.1 * s + s) + 0.2 * sin(g * 1.7 * s + 3 * s))::float4::text, ',') || ']')::turbovec.vector
          FROM generate_series(1, 256) s \$\$" \
  -c "CREATE SEQUENCE ids START 100001" \
  -c "CREATE TABLE t (id bigint PRIMARY KEY, c int NOT NULL, emb turbovec.vector)" \
  -c "INSERT INTO t SELECT g, g % 64, v((g % 64)::int, g) FROM generate_series(1, 6400) g"
n=0
for with in "$@"; do
    n=$((n + 1))
    q -c "CREATE INDEX t_i$n ON t USING turbovec (emb turbovec.vec_cosine_ops) WITH ($with)"
done

for w in $(seq 1 "$WRITERS"); do
    while [ ! -e "$D/stop" ]; do
        c=$((RANDOM % 64))
        PGAPPNAME=writer q -c "BEGIN" \
            -c "DELETE FROM t WHERE id IN (SELECT id FROM t WHERE id % $WRITERS = $((w - 1)) ORDER BY random() LIMIT 40)" \
            -c "INSERT INTO t SELECT i, $c, v($c, i) FROM (SELECT nextval('ids') AS i FROM generate_series(1, 40)) x" \
            -c "UPDATE t SET c = $c, emb = v($c, id + 1) WHERE id IN (SELECT id FROM t WHERE id % $WRITERS = $((w - 1)) ORDER BY random() LIMIT 5)" \
            -c "COMMIT" > /dev/null 2>&1 || true
    done &
done
while [ ! -e "$D/stop" ]; do q -c "VACUUM (INDEX_CLEANUP on) t" > /dev/null 2>&1 || true; sleep 0.3; done &
while [ ! -e "$D/stop" ]; do
    f=pg_cancel_backend; [ $((RANDOM % 3)) = 0 ] && f=pg_terminate_backend
    q -c "SELECT $f(pid) FROM pg_stat_activity WHERE query = 'COMMIT' AND state = 'active' ORDER BY random() LIMIT 1" >> "$D/kills" 2> /dev/null || true
    sleep "0.$((RANDOM % 4))$((RANDOM % 10))"
done &
while [ ! -e "$D/stop" ]; do
    q -c "SET enable_seqscan = off" -c "SELECT id FROM t ORDER BY emb <=> v($((RANDOM % 64)), 1) LIMIT 10" >> "$D/reads" 2>> "$D/read_errors" || true
done &
# Crash the server twice on the way.
for _ in 1 2; do
    sleep $((SECS / 3))
    "$BIN/pg_ctl" -D "$D/data" -m immediate -w stop > /dev/null
    "$BIN/pg_ctl" -D "$D/data" -l "$D/log" -w start > /dev/null
done
sleep $((SECS / 3))
touch "$D/stop"
wait

fail=0
[ "$(grep -c t "$D/kills")" -gt 20 ] || { echo "NOT EXERCISED: too few commits were interrupted"; fail=1; }
echo "rows=$(q -c 'SELECT count(*) FROM t') inserted=$(q -c "SELECT last_value - 100000 FROM ids") interrupted=$(grep -c t "$D/kills" || true) reads=$(wc -l < "$D/reads") read errors besides crashes=$(grep -cvE 'connection|server closed|terminat|before or while|starting up|shutting down|recovery|accepting|Consistent|crash|HINT|DETAIL|Is the server running' "$D/read_errors" || true)"
# The crashes break the readers' connections; nothing else may fail.
grep -vE "connection|server closed|terminat|before or while|starting up|shutting down|recovery|accepting|Consistent|crash|HINT|DETAIL|Is the server running" "$D/read_errors" > "$D/bad_reads" || true
[ -s "$D/bad_reads" ] && { sort "$D/bad_reads" | uniq -c | sort -rn | head -5; fail=1; }
q -c "VACUUM (INDEX_CLEANUP on) t"
n=0
for with in "$@"; do
    n=$((n + 1))
    # Hide the other indexes, then ask the soaked index and a rebuilt one.
    probe="SET enable_seqscan = off; SELECT count(*) FROM (SELECT * FROM t WHERE id > 100000 ORDER BY id DESC LIMIT 400) b
             WHERE (SELECT x.id FROM t x ORDER BY x.emb <=> b.emb LIMIT 1) = b.id"
    hide=$(q -c "SELECT string_agg(format('UPDATE pg_index SET indisvalid = false WHERE indexrelid = %s;', i.oid), ' ') FROM pg_class i WHERE relname ~ '^t_i' AND relname <> 't_i$n'")
    show="UPDATE pg_index SET indisvalid = true WHERE indexrelid IN (SELECT oid FROM pg_class WHERE relname ~ '^t_i');"
    q -c "$hide"
    soaked=$(q -c "$probe")
    state=$(q -c "SELECT round(n_vectors * (1 - tombstone_density)) || ' corrupt=' || is_corrupt || ' degraded=' || turbovec.index_is_degraded('t_i$n'::regclass) FROM turbovec.turbovec_check('t_i$n'::regclass)")
    size=$(q -c "SELECT pg_relation_size('t_i$n') / 8192")
    q -c "REINDEX INDEX t_i$n"
    rebuilt=$(q -c "$probe")
    q -c "$show"
    echo "WITH ($with): live entries=$state | own top-1 of 400 new rows: soaked=$soaked rebuilt=$rebuilt | pages: soaked=$size rebuilt=$(q -c "SELECT pg_relation_size('t_i$n') / 8192")"
    case "$state" in "$(q -c 'SELECT count(*) FROM t') corrupt=false"*) ;; *) fail=1 ;; esac
    [ "$soaked" -ge $((rebuilt - 8)) ] || fail=1
done
if grep -E "PANIC|TRAP:|was terminated by signal [^3]" "$D/log"; then fail=1; fi
[ $fail = 0 ] && echo SOAK_PASS || echo "SOAK_FAIL (cluster: $D)"
[ $fail = 0 ]
