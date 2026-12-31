#!/usr/bin/env bash
# An index build reads the vectors of deleted rows that an older snapshot may
# still see.  Large vectors live in the TOAST table, which is vacuumed and
# pruned on its own, so such a vector can disappear while the build runs.  The
# build must leave the row out, not fail.
. "$(dirname "$0")/lib.sh"
d=$(mktemp -d)
trap 'exec 7>&- 8>&- || true; find "$d" -mindepth 1 -delete; rmdir "$d"' EXIT
wait_for() { # wait_for <what> <sql returning t>
    for _ in $(seq 1 200); do [ "$(q -c "$2")" = t ] && return; sleep 0.05; done
    echo "setup: timed out waiting for $1"; cat "$d"/*.out; exit 1
}
big() { # big <seed>: 1024 dimensions, stored out of line
    echo "('[' || array_to_string(array(SELECT sin($1 * 0.37 + s * s)::float8 FROM generate_series(1, 1024) s), ',') || ']')::turbovec.vector"
}
# The index predicate runs for each row before the row is indexed.  At row 1 it
# waits for the lock, which pauses the build after it chose what counts as dead.
q -c "CREATE OR REPLACE FUNCTION gate(id int) RETURNS bool IMMUTABLE LANGUAGE plpgsql AS \$\$
      BEGIN IF id = 1 THEN PERFORM pg_advisory_xact_lock_shared(20); END IF; RETURN true; END \$\$"
n=0
for with in "emb turbovec.vec_cosine_ops) WITH (bit_width = 4" "emb turbovec.vec_cosine_ops) WITH (bit_width = 4, lists = 4" \
    "emb turbovec.vec_cosine_ops) WITH (bit_width = 1" "tokens turbovec.vec_colbert_ops) WITH (lists = 4"; do
    n=$((n + 1))
    q -c "DROP TABLE IF EXISTS dt" -c "CREATE TABLE dt (id int, emb turbovec.vector, tokens turbovec.vector[]) WITH (autovacuum_enabled = off)" \
      -c "INSERT INTO dt SELECT g, $(big g), ARRAY[$(big g)] FROM generate_series(1, 60) g"
    toast=$(q -c "SELECT reltoastrelid::regclass FROM pg_class WHERE oid = 'dt'::regclass")
    mkfifo "$d/snap$n" "$d/hold$n"
    q < "$d/snap$n" > "$d/snap.out" 2>&1 &
    exec 7> "$d/snap$n"
    echo "SET application_name = 'snap'; BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT 1;" >&7
    wait_for "the snapshot" "SELECT count(*) = 1 FROM pg_stat_activity WHERE application_name = 'snap' AND state = 'idle in transaction'"
    q < "$d/hold$n" > "$d/hold.out" 2>&1 &
    exec 8> "$d/hold$n"
    echo "SELECT pg_advisory_lock(20);" >&8
    wait_for "the lock" "SELECT count(*) = 1 FROM pg_locks WHERE locktype = 'advisory' AND granted"
    q -c "DELETE FROM dt WHERE id > 40"
    q -c "CREATE INDEX dt_idx ON dt USING turbovec ($with) WHERE gate(id)" > "$d/build.out" 2>&1 &
    build=$!
    wait_for "the build to pause" "SELECT count(*) = 1 FROM pg_locks WHERE locktype = 'advisory' AND NOT granted"
    echo "COMMIT; \\q" >&7
    exec 7>&-
    wait_for "the snapshot to end" "SELECT count(*) = 0 FROM pg_stat_activity WHERE application_name = 'snap'"
    expect "setup: VACUUM removed the vectors of the deleted rows" \
        "$(q -c "VACUUM (VERBOSE) $toast" 2>&1 | grep -cE '[^0-9]0 (are dead but not yet removable|dead row versions cannot be removed)')" "1"
    echo "\\q" >&8
    exec 8>&-
    wait "$build" || { echo "($with): build failed: $(cat "$d/build.out")"; exit 1; }
    expect "($with): live rows indexed, dead ones left out" \
        "$(q -c "SELECT n_vectors || ' ' || is_corrupt FROM turbovec.turbovec_check('dt_idx'::regclass)")" "40 false"
done
