#!/usr/bin/env bash
# INSERT ... ON CONFLICT that loses a race leaves a dead heap tuple after the
# index was told about it.  VACUUM frees its TID while the losing transaction
# is still open, another session's row takes the TID and commits, and then
# the loser commits.  The other session's row must keep its own vector.  The
# loser's vector is on the opposite side of the corpus from the rows that take
# its TID (`vec` walks around a circle), out of reach of a small window.
. "$(dirname "$0")/lib.sh"
q -c "DROP TABLE IF EXISTS lc" -c "CREATE TABLE lc (id int, k text, emb turbovec.vector) WITH (autovacuum_enabled = off)" \
  -c "INSERT INTO lc SELECT g, 'k' || g, $(vec g) FROM generate_series(1, 300) g" \
  -c "CREATE INDEX lc_idx ON lc USING turbovec (emb turbovec.vec_cosine_ops) WITH (bit_width = 4)" \
  -c "CREATE OR REPLACE FUNCTION lc_key(k text) RETURNS text IMMUTABLE LANGUAGE plpgsql AS \$\$
      BEGIN
        -- In the losing session: the first call checks for a conflict, the
        -- second builds the index entry.  Wait in between.
        IF current_setting('lc.calls', true) <> '' THEN
          PERFORM set_config('lc.calls', (current_setting('lc.calls')::int + 1)::text, false);
          IF current_setting('lc.calls')::int = 2 THEN PERFORM pg_advisory_lock(17); END IF;
        END IF;
        RETURN k;
      END \$\$" \
  -c "CREATE UNIQUE INDEX lc_k ON lc (lc_key(k))"
d=$(mktemp -d)
trap 'exec 7>&- 8>&- || true; find "$d" -mindepth 1 -delete; rmdir "$d"' EXIT
mkfifo "$d/hold" "$d/lose"
q < "$d/hold" > "$d/hold.out" 2>&1 &
q < "$d/lose" > "$d/lose.out" 2>&1 &
exec 7> "$d/hold" 8> "$d/lose"
wait_for() { # wait_for <what> <sql returning t>
    for _ in $(seq 1 200); do [ "$(q -c "$2")" = t ] && return; sleep 0.05; done
    echo "setup: timed out waiting for $1"; cat "$d"/*.out; exit 1
}
echo "SELECT pg_advisory_lock(17);" >&7
wait_for "the lock" "SELECT count(*) = 1 FROM pg_locks WHERE locktype = 'advisory' AND granted"
echo "SET application_name = 'loser'; SET lc.calls = '0'; BEGIN; INSERT INTO lc VALUES (900, 'same', $(vec 1010.5)) ON CONFLICT DO NOTHING;" >&8
wait_for "the insert to block" "SELECT count(*) = 1 FROM pg_locks WHERE locktype = 'advisory' AND NOT granted"
q -c "INSERT INTO lc VALUES (901, 'same', $(vec 901))"
echo "SELECT pg_advisory_unlock(17);" >&7
wait_for "the insert to lose" "SELECT count(*) = 1 FROM pg_stat_activity WHERE application_name = 'loser' AND state = 'idle in transaction'"
expect "setup: the insert lost" "$(q -c "SELECT string_agg(id::text, ' ') FROM lc WHERE k = 'same'")" "901"
q -c "VACUUM (INDEX_CLEANUP on, TRUNCATE off) lc"
q -c "INSERT INTO lc SELECT g, 'n' || g, $(vec g) FROM generate_series(1001, 1003) g"
expect "setup: a new row took the freed TID" \
    "$(q -c "SELECT count(*) FROM lc WHERE id > 1000 AND ctid < (SELECT ctid FROM lc WHERE id = 901)")" "1"
echo "COMMIT;" >&8
exec 8>&-
wait_for "the loser to end" "SELECT count(*) = 0 FROM pg_stat_activity WHERE application_name = 'loser'"
expect "each row is found by its own vector" \
    "$(PGOPTIONS="$PGOPTIONS -c turbovec.search_k=60" found lc 1 300 901 1001 1002 1003)" "1 300 901 1001 1002 1003"
expect "index entries == heap rows" \
    "$(q -c "SELECT n_vectors || ' ' || is_corrupt FROM turbovec.turbovec_check('lc_idx'::regclass)")" "$(q -c "SELECT count(*) || ' false' FROM lc")"

# The same race, but nobody takes the TID: the loser must not leave an entry
# VACUUM will never remove.  And with a taker, the loser's own query must
# already see the taker's row under its own vector.
race() { # race <key>: a lost insert, vacuumed, its transaction still open
    mkfifo "$d/lose$1" "$d/hold$1"
    q < "$d/hold$1" > "$d/hold$1.out" 2>&1 &
    q < "$d/lose$1" > "$d/lose$1.out" 2>&1 &
    exec 7> "$d/hold$1" 8> "$d/lose$1"
    echo "SELECT pg_advisory_lock(17);" >&7
    wait_for "the lock" "SELECT count(*) = 1 FROM pg_locks WHERE locktype = 'advisory' AND granted"
    echo "SET application_name = 'loser'; SET lc.calls = '0'; BEGIN; INSERT INTO lc VALUES (902, 'race$1', $(vec 1010.5)) ON CONFLICT DO NOTHING;" >&8
    wait_for "the insert to block" "SELECT count(*) = 1 FROM pg_locks WHERE locktype = 'advisory' AND NOT granted"
    q -c "INSERT INTO lc VALUES (903, 'race$1', $(vec 903))"
    echo "SELECT pg_advisory_unlock(17);" >&7
    wait_for "the insert to lose" "SELECT count(*) = 1 FROM pg_stat_activity WHERE application_name = 'loser' AND state = 'idle in transaction'"
    q -c "VACUUM (INDEX_CLEANUP on, TRUNCATE off) lc"
}
race A
echo "COMMIT;" >&8
exec 8>&-
wait_for "the loser to end" "SELECT count(*) = 0 FROM pg_stat_activity WHERE application_name = 'loser'"
q -c "VACUUM (INDEX_CLEANUP on) lc"
expect "no entry is left for a freed TID" \
    "$(q -c "SELECT n_vectors FROM turbovec.turbovec_check('lc_idx'::regclass)")" "$(q -c "SELECT count(*) FROM lc")"

race B
q -c "INSERT INTO lc SELECT g, 'm' || g, $(vec "(g - 1000.2)") FROM generate_series(2001, 2003) g"
cat >&8 <<SQL
SET enable_seqscan = off;
SET turbovec.search_k = 60;
SELECT 'own:' || string_agg(b.id::text, ' ' ORDER BY b.id) FROM lc b
 WHERE b.id > 2000 AND (SELECT x.id FROM lc x ORDER BY x.emb <=> b.emb LIMIT 1) = b.id;
COMMIT;
SQL
exec 8>&-
wait_for "the loser to end" "SELECT count(*) = 0 FROM pg_stat_activity WHERE application_name = 'loser'"
expect "the loser's own query" "$(grep '^own:' "$d/loseB.out")" "own:2001 2002 2003"
