#!/usr/bin/env bash
# A session that still runs an older library must get an error, not too few
# rows, once the catalog has operators that library does not know (2.19.0).  A
# copy of the library with the new handler symbol renamed stands in for it.
. "$(dirname "$0")/lib.sh"
lib=$("$BIN/pg_config" --pkglibdir)/pg_turbovec.so
base=$("$BIN/pg_config" --sharedir)/extension/pg_turbovec--2.0.0.sql
cp "$lib" "$E2E_DIR/new.so"
LC_ALL=C sed 's/turbovec_index_handler_v2_19/turbovec_index_handler_vX_XX/g' "$lib" > "$E2E_DIR/old.so"
chmod 755 "$E2E_DIR/old.so"
# A session keeps the file that it loaded, so replace it, don't overwrite it.
use() { cp "$E2E_DIR/$1.so" "$lib.tmp" && mv "$lib.tmp" "$lib"; }
trap 'use new; rm -f "$base"' EXIT
cp "$(dirname "$0")/base/pg_turbovec--2.0.0.sql" "$base"

use old
q -c "DROP DATABASE IF EXISTS ol" -c "CREATE DATABASE ol"
export PGDATABASE=ol
q -c "CREATE EXTENSION pg_turbovec VERSION '2.0.0'" -c "ALTER EXTENSION pg_turbovec UPDATE TO '2.18.0'" \
  -c "CREATE TABLE ol (id int PRIMARY KEY, t int, emb turbovec.vector)" \
  -c "INSERT INTO ol SELECT g, g % 10, $(vec g) FROM generate_series(1, 500) g" \
  -c "CREATE INDEX ON ol (t)" \
  -c "CREATE INDEX ol_idx ON ol USING turbovec (emb turbovec.vec_cosine_ops, t)" -c "ANALYZE ol"

err=$(q -c "ALTER EXTENSION pg_turbovec UPDATE" 2>&1 || true)
echo "$err" | grep -q "could not find function" || { echo "the update ran with the old library: $err"; exit 1; }

# One session loads the old library and has a cursor open on the index while
# another, with the new library, updates the extension.  The update must wait
# for the cursor: PostgreSQL would keep the old handler for an index in use.
cat > "$E2E_DIR/update.sh" <<UPDATE
cp "$E2E_DIR/new.so" "$lib.tmp" && mv "$lib.tmp" "$lib"
psql -X -q -v ON_ERROR_STOP=1 -c "ALTER EXTENSION pg_turbovec UPDATE"
touch "$E2E_DIR/updated"
UPDATE
query="SELECT count(*) FROM (SELECT id FROM ol WHERE t > 3 ORDER BY emb <=> $(vec 1) LIMIT 5) s;"
plan="SET enable_seqscan = off; SET enable_bitmapscan = off; SET enable_sort = off;"
got=$(psql -X -q -A -t 2>&1 <<SQL
$plan
BEGIN;
DECLARE c CURSOR FOR SELECT 'cursor' FROM ol ORDER BY emb <=> $(vec 1);
FETCH 1 FROM c;
\! bash $E2E_DIR/update.sh > $E2E_DIR/update.log 2>&1 &
SELECT pg_sleep(2);
\! test -e $E2E_DIR/updated && echo 'the update did not wait'
$query
COMMIT;
\! for i in \$(seq 100); do test -e $E2E_DIR/updated && break; sleep 0.1; done; cat $E2E_DIR/update.log
$query
SQL
)
expect "with the old library, before the update" "$(echo "$got" | grep -v '^$' | head -2 | tr '\n' ' ')" "cursor 5 "
echo "$got" | tail -1 | grep -q 'could not find function "turbovec_index_handler_v2_19"' || {
    echo "with the old library, after the update, want an error: $got"; exit 1; }
expect "with the new library" "$(q -c "$plan" -c "$query")" "5"
export PGDATABASE=postgres
q -c "DROP DATABASE ol"
