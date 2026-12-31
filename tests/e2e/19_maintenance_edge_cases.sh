#!/usr/bin/env bash
# Rare states of the server that maintenance and queries must survive:
# a snapshot whose subtransaction list overflowed, a parallel VACUUM, an index
# build that meets deleted rows of another dimension, a ColBERT index too new
# for the caller's snapshot, and a 1-bit index reset by a crash.
. "$(dirname "$0")/lib.sh"
d=$(mktemp -d)
trap 'exec 7>&- 8>&- || true; find "$d" -mindepth 1 -delete; rmdir "$d"' EXIT
mkfifo "$d/a" "$d/b"
wait_for() { # wait_for <what> <sql returning t>
    for _ in $(seq 1 200); do [ "$(q -c "$2")" = t ] && return; sleep 0.05; done
    echo "setup: timed out waiting for $1"; cat "$d"/*.out; exit 1
}
idle() { wait_for "$1" "SELECT count(*) = 1 FROM pg_stat_activity WHERE application_name = '$1' AND state = 'idle in transaction'"; }

# One session with a savepoint, then one with more than 64 of them.
q -c "DROP TABLE IF EXISTS sx, kx" -c "CREATE TABLE sx (i int)" -c "CREATE TABLE kx (id bigint, emb turbovec.vector)" \
  -c "INSERT INTO kx SELECT g, $(vec g) FROM generate_series(1, 200) g"
q < "$d/a" > "$d/a.out" 2>&1 &
exec 7> "$d/a"
echo "SET application_name = 'few'; BEGIN; SAVEPOINT s; INSERT INTO sx VALUES (1);" >&7
idle few
q < "$d/b" > "$d/b.out" 2>&1 &
exec 8> "$d/b"
echo "SET application_name = 'many'; BEGIN; DO \$\$ BEGIN FOR i IN 1..100 LOOP BEGIN INSERT INTO sx VALUES (i); EXCEPTION WHEN division_by_zero THEN NULL; END; END LOOP; END \$\$;" >&8
idle many
# A snapshot lists only transactions older than the newest one that ended.
q -c "INSERT INTO sx VALUES (0)"
expect "knn() under an overflowed snapshot" \
    "$(q -c "SELECT id FROM turbovec.knn('kx'::regclass, 'id', 'emb', $(vec 7), 1)" 2>&1)" "7"
echo "ROLLBACK;" >&7
echo "ROLLBACK;" >&8
exec 7>&- 8>&-
wait

# Two btrees large enough for parallel workers, and enough deleted rows to
# free pages of the vector index.
q -c "DROP TABLE IF EXISTS pv" -c "CREATE TABLE pv (id int PRIMARY KEY, n int, emb turbovec.vector) WITH (autovacuum_enabled = off)" \
  -c "INSERT INTO pv SELECT g, g, $(vec g) FROM generate_series(1, 40000) g" -c "CREATE INDEX pv_n ON pv (n)" \
  -c "CREATE INDEX pv_idx ON pv USING turbovec (emb turbovec.vec_cosine_ops) WITH (bit_width = 4)" \
  -c "CREATE INDEX pv_bq ON pv USING turbovec (emb turbovec.vec_cosine_ops) WITH (bit_width = 1)" \
  -c "DELETE FROM pv WHERE id > 5000"
expect "parallel VACUUM" "$(q -c "VACUUM (PARALLEL 2, INDEX_CLEANUP on) pv" 2>&1)" ""
for i in pv_idx pv_bq; do
    expect "$i after a parallel VACUUM" "$(live $i) $(clean $i)" "5000 t"
done

# Rows padded to a valid dimension in the transaction that builds the index.
for with in "bit_width = 4" "bit_width = 4, lists = 8" "bit_width = 1"; do
    q -c "DROP TABLE IF EXISTS pd" -c "CREATE TABLE pd (id int, emb turbovec.vector)" \
      -c "INSERT INTO pd SELECT g, ('[' || g || ',1,2]')::turbovec.vector FROM generate_series(1, 300) g"
    expect "WITH ($with): build after padding" "$(q -c "BEGIN" -c "UPDATE pd SET emb = $(vec id)" \
        -c "CREATE INDEX pd_idx ON pd USING turbovec (emb turbovec.vec_cosine_ops) WITH ($with)" -c "COMMIT" 2>&1 | grep -v NOTICE | grep ERROR || true)" ""
    expect "WITH ($with): padded rows findable" "$(PGOPTIONS="$PGOPTIONS -c turbovec.probes=64" found pd 1 150 300)" "1 150 300"
done

q -c "DROP TABLE IF EXISTS pc" -c "CREATE TABLE pc (id bigint, tokens turbovec.vector[])" \
  -c "INSERT INTO pc SELECT g, ARRAY[('[' || g || ',1,2]')::turbovec.vector] FROM generate_series(1, 50) g"
expect "ColBERT: build after padding" "$(q -c "BEGIN" -c "UPDATE pc SET tokens = ARRAY[turbovec.l2_normalize($(vec id))]" \
    -c "CREATE INDEX pc_idx ON pc USING turbovec (tokens turbovec.vec_colbert_ops) WITH (lists = 4)" -c "COMMIT" 2>&1 | grep ERROR || true)" ""
expect "ColBERT: padded documents findable" \
    "$(q -c "SELECT id FROM turbovec.colbert_search('pc'::regclass, 'id', 'tokens', ARRAY[turbovec.l2_normalize($(vec 9))], 1, 64)")" "9"

# Dead rows alone do not decide the dimension.
q -c "DROP TABLE IF EXISTS dd" -c "CREATE TABLE dd (id int, emb turbovec.vector)" -c "INSERT INTO dd VALUES (1, '[1,2,3,4,5,6,7,8]')"
expect "another dimension after deleting every row" "$(q -c "BEGIN" -c "DELETE FROM dd" \
    -c "CREATE INDEX dd_idx ON dd USING turbovec (emb turbovec.vec_cosine_ops)" -c "INSERT INTO dd VALUES (2, $(vec 2))" -c "COMMIT" 2>&1 | grep ERROR || true)" ""

# REINDEX when the first rows of the table are the dead ones: an older snapshot
# keeps using the index, so it must hold them.  (Reading `rd` first would lock
# its index and block the REINDEX.)
for rows in 5 400; do
    mk rd "" "bit_width = 4"
    q -c "DELETE FROM rd WHERE id > 400" -c "VACUUM rd"
    got=$(q <<SQL
BEGIN ISOLATION LEVEL REPEATABLE READ;
SELECT 'snapshot' FROM kx LIMIT 1;
\! psql -X -q -c "DELETE FROM rd WHERE id <= $rows" -c "REINDEX INDEX rd_idx"
SET LOCAL enable_seqscan = off;
SELECT 'top:' || id FROM rd ORDER BY emb <=> $(vec 3) LIMIT 1;
COMMIT;
SQL
)
    expect "REINDEX after deleting the first $rows rows, older snapshot" "$(echo "$got" | tr '\n' ' ')" "snapshot top:3 "
done

# A HOT update of the tokens before the ColBERT index exists.  The shortlist must
# be short to notice, so the documents are far apart (how near ties rank depends
# on the CPU), and the new tokens point away from the old ones.
tok() { echo "ARRAY[turbovec.l2_normalize($(cvec "$1" "$1"))]"; }
q -c "DROP TABLE IF EXISTS cx" -c "CREATE TABLE cx (id bigint, tokens turbovec.vector[]) WITH (fillfactor = 50)" \
  -c "INSERT INTO cx SELECT g, $(tok g) FROM generate_series(1, 300) g"
got=$(q <<SQL
BEGIN ISOLATION LEVEL REPEATABLE READ;
SELECT 'rows:' || count(*) FROM cx;
\! psql -X -q -c "UPDATE cx SET tokens = ARRAY[turbovec.l2_normalize($(cvec 7 7 | sed 's|/ 2147483648|/ -2147483648|'))] WHERE id = 7" -c "CREATE INDEX cx_idx ON cx USING turbovec (tokens turbovec.vec_colbert_ops) WITH (lists = 4)" 2> /dev/null
SELECT 'first:' || id FROM turbovec.colbert_search('cx'::regclass, 'id', 'tokens', $(tok 7), 1, 8);
COMMIT;
SQL
)
expect "setup: the update broke a HOT chain" "$(q -c "SELECT indcheckxmin FROM pg_index WHERE indexrelid = 'cx_idx'::regclass")" "t"
expect "colbert_search under an older snapshot" "$(echo "$got" | tr '\n' ' ')" "rows:300 first:7 "

q -c "DROP TABLE IF EXISTS ub" -c "CREATE UNLOGGED TABLE ub (id int, emb turbovec.vector)" \
  -c "CREATE INDEX ub_idx ON ub USING turbovec (emb turbovec.vec_cosine_ops) WITH (bit_width = 1, dim = 32)"
crash
start
expect "turbovec_check on an empty 1-bit index after a crash" \
    "$(q -c "SELECT n_vectors || ' ' || is_corrupt FROM turbovec.turbovec_check('ub_idx'::regclass)" 2>&1)" "0 false"
q -c "INSERT INTO ub VALUES (1, $(vec 1))"
expect "and it takes rows" "$(found ub 1)" "1"

# A vacuumed table makes an index-only scan look free, but this index cannot
# count: with sequential scans disabled the planner must still use one.
mk ct "" "bit_width = 4"
q -c "VACUUM ANALYZE ct"
for sql in "SELECT count(*) FROM ct" "SELECT count(*) FROM (SELECT * FROM ct) s" "SELECT count(*) FROM ct WHERE emb IS NOT NULL"; do
    expect "enable_seqscan = off: $sql" "$(q -c "SET enable_seqscan = off" -c "$sql" 2>&1)" "2000"
done
q -c "CREATE TABLE cp AS SELECT id, id % 10 AS tenant, emb FROM ct" \
  -c "CREATE INDEX cp_idx ON cp USING turbovec (emb turbovec.vec_cosine_ops) WHERE tenant = 5" -c "VACUUM ANALYZE cp"
expect "enable_seqscan = off: the predicate of a partial index" \
    "$(q -c "SET enable_seqscan = off" -c "SELECT id FROM cp WHERE tenant = 5" 2>&1 | wc -l)" "200"
