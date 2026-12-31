#!/usr/bin/env bash
# An index built after a row was deleted must still serve an older snapshot
# that sees the row.  And colbert_search must work, with a cold cache, while
# another session inserts, deletes and vacuums documents; an UNLOGGED ColBERT
# index must accept rows and VACUUM after a crash.
. "$(dirname "$0")/lib.sh"
for with in "bit_width = 4" "bit_width = 4, lists = 16" "bit_width = 1"; do
    mk sn "" "$with"
    q -c "DROP INDEX sn_idx"
    got=$(q <<SQL
BEGIN ISOLATION LEVEL REPEATABLE READ;
SELECT 'before:' || count(*) FROM sn WHERE id = 7;
\! psql -X -q -c "DELETE FROM sn WHERE id = 7" -c "CREATE INDEX sn_idx ON sn USING turbovec (emb turbovec.vec_cosine_ops) WITH ($with)" 2> /dev/null
SET LOCAL enable_seqscan = off;
SET LOCAL turbovec.probes = 64;
SELECT 'index:' || count(*) FROM (SELECT id FROM sn ORDER BY emb <=> $(vec 7) LIMIT 100) s WHERE id = 7;
COMMIT;
SQL
)
    expect "$with: a row deleted before the build, seen by an older snapshot" "$(echo "$got" | tr '\n' ' ')" "before:1 index:1 "
done

# Unit-length tokens: colbert_search ranks by dot product, so a document with
# longer tokens could outrank an exact match.
doc() { echo "ARRAY[turbovec.l2_normalize($(vec "$1")), turbovec.l2_normalize($(vec "($1) + 1.5"))]"; }
top() { q -c "SELECT coalesce((SELECT id FROM turbovec.colbert_search('$1'::regclass, 'id', 'tokens', $(doc "$2"), 1, 4096)), -1)"; }
q -c "DROP TABLE IF EXISTS cb" -c "CREATE TABLE cb (id bigint, tokens turbovec.vector[])" \
  -c "INSERT INTO cb SELECT g, $(doc g) FROM generate_series(1, 1000) g" \
  -c "CREATE INDEX cb_idx ON cb USING turbovec (tokens turbovec.vec_colbert_ops) WITH (lists = 8)"
stop=$(mktemp)
(
    n=2000
    while [ -e "$stop" ]; do
        q -c "INSERT INTO cb SELECT g, $(doc g) FROM generate_series($n, $((n + 2))) g" -c "DELETE FROM cb WHERE id = $((n - 1))" -c "VACUUM (INDEX_CLEANUP on) cb"
        n=$((n + 3))
    done
) > "$E2E_DIR/cb_writer.txt" 2>&1 &
writer=$!
for i in $(seq 1 25); do expect "colbert_search during writes, document $((i * 37))" "$(top cb $((i * 37)))" "$((i * 37))"; done
rm -f "$stop"
wait "$writer"
expect "the writer had no errors" "$(cat "$E2E_DIR/cb_writer.txt")" ""
expect "ColBERT index health" "$(q -c "SELECT is_corrupt FROM turbovec.turbovec_check('cb_idx'::regclass)")" "f"
q -c "INSERT INTO cb SELECT 5000, ARRAY[NULL, $(vec 5000)]" -c "REINDEX INDEX cb_idx"
expect "a NULL token survives REINDEX" "$(q -c "SELECT count(*) FROM cb WHERE id = 5000")" "1"

q -c "DROP TABLE IF EXISTS cu" -c "CREATE UNLOGGED TABLE cu (id bigint, tokens turbovec.vector[])" \
  -c "CREATE INDEX cu_idx ON cu USING turbovec (tokens turbovec.vec_colbert_ops)"
crash
start
q -c "INSERT INTO cu SELECT g, $(doc g) FROM generate_series(1, 20) g" -c "DELETE FROM cu WHERE id = 3" -c "VACUUM (INDEX_CLEANUP on) cu"
expect "UNLOGGED ColBERT after a crash" "$(top cu 9) $(q -c "SELECT is_corrupt FROM turbovec.turbovec_check('cu_idx'::regclass)")" "9 f"
