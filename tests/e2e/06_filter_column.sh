#!/usr/bin/env bash
# Filter column (2.17.0): `CREATE INDEX ... USING turbovec (emb, tenant)` plus
# a btree on tenant.  The scan narrows to the btree's matches under the
# query's snapshot, so a filtered query must follow MVCC exactly like the
# heap: another session's commit is visible to a later READ COMMITTED
# statement, its uncommitted rows are not, and a rolled-back insert never
# comes back.  The pg_test harness runs in one always-rolled-back
# transaction and cannot express any of this.
. "$(dirname "$0")/lib.sh"
q -c "DROP TABLE IF EXISTS fc" \
  -c "CREATE TABLE fc (id int PRIMARY KEY, tenant int, emb turbovec.vector)" \
  -c "INSERT INTO fc SELECT g, g % 40, $(vec g) FROM generate_series(1, 2000) g" \
  -c "CREATE INDEX fc_tenant ON fc (tenant)" \
  -c "CREATE INDEX fc_idx ON fc USING turbovec (emb turbovec.vec_cosine_ops, tenant)" \
  -c "ANALYZE fc"
# The ids of tenant <t> the filtered index scan returns, nearest to row <seed>.
filtered() {
    q -c "SET enable_seqscan = off" -c "SET enable_bitmapscan = off" -c "SET enable_sort = off" \
      -c "SELECT coalesce(string_agg(id::text, ' ' ORDER BY id), '') FROM (
            SELECT id FROM fc WHERE tenant = $1 ORDER BY emb <=> $(vec "$2") LIMIT 10) s"
}
# The mode of a filtered query, read in the SAME session (last_filter_mode()
# is per backend).
mode_of() {
    q -c "SET enable_seqscan = off" -c "SET enable_bitmapscan = off" -c "SET enable_sort = off" \
      -c "SELECT count(*) FROM (SELECT id FROM fc WHERE tenant = $1 ORDER BY emb <=> $(vec "$2") LIMIT 10) s" \
      -c "SELECT mode FROM turbovec.last_filter_mode()" | tail -1
}

# The plan must be the filtered turbovec scan, or the test proves nothing.
plan=$(q -c "SET enable_seqscan = off" -c "SET enable_bitmapscan = off" -c "SET enable_sort = off" \
         -c "EXPLAIN (COSTS OFF) SELECT id FROM fc WHERE tenant = 77 ORDER BY emb <=> $(vec 1) LIMIT 10")
echo "$plan" | grep -q "Index Scan using fc_idx" || { echo "plan is not the filtered index scan: $plan"; exit 1; }
echo "$plan" | grep -q "Index Cond: (tenant = 77)" || { echo "tenant = 77 is not an index condition: $plan"; exit 1; }

# Tenant 77 does not exist yet.
expect "no rows before any insert" "$(filtered 77 5001)" ""

# Another session commits two tenant-77 rows; an uncommitted third stays
# invisible; a rolled-back fourth never appears.
q -c "INSERT INTO fc VALUES (5001, 77, $(vec 5001)), (5002, 77, $(vec 5002))"
q -c "BEGIN" -c "INSERT INTO fc VALUES (5004, 77, $(vec 5004))" -c "ROLLBACK"
other=$(mktemp)
trap 'rm -f "$other"' EXIT
# A separate session, as a real script: psql runs `\!` through /bin/sh, which
# drops exported bash functions (see 02_read_committed.sh).
cat > "$other" <<OTHER
#!/usr/bin/env bash
set -euo pipefail
export PGOPTIONS="$PGOPTIONS"
v="('[' || array_to_string(array(SELECT sin(\$1 * 0.37 + s)::float8 FROM generate_series(1, 32) s), ',') || ']')::turbovec.vector"
psql -X -q -v ON_ERROR_STOP=1 -c "INSERT INTO fc VALUES (\$1, 77, \$v)"
OTHER
chmod +x "$other"
got=$(q <<SQL
\set ON_ERROR_STOP 1
SET enable_seqscan = off;
SET enable_bitmapscan = off;
SET enable_sort = off;
BEGIN;
INSERT INTO fc VALUES (5003, 77, $(vec 5003));
SELECT 'own:' || coalesce(string_agg(id::text, ' ' ORDER BY id), '') FROM (
  SELECT id FROM fc WHERE tenant = 77 ORDER BY emb <=> $(vec 5001) LIMIT 10) s;
\! $other 5005
SELECT 'rc:' || coalesce(string_agg(id::text, ' ' ORDER BY id), '') FROM (
  SELECT id FROM fc WHERE tenant = 77 ORDER BY emb <=> $(vec 5001) LIMIT 10) s;
ROLLBACK;
SQL
)
expect "own uncommitted insert is seen, the rolled-back row is not" \
    "$(echo "$got" | sed -n 's/^own://p')" "5001 5002 5003"
expect "READ COMMITTED: another session's later commit is seen" \
    "$(echo "$got" | sed -n 's/^rc://p')" "5001 5002 5003 5005"
expect "after rollback, new backend" "$(filtered 77 5001)" "5001 5002 5005"
expect "filter mode" "$(mode_of 77 5001)" "exact"

# The exact filtered top-10 at the DEFAULT candidate window (lib.sh widens
# search_k for its membership checks; reset it here).  Tenant 7 has 50 rows,
# fewer than filter_exact_max, so the scan scores all of them: exact.  Then
# force the masked path (filter_exact_max = 0) and check it still returns
# only tenant 7 rows.  A post-filtered search at search_k = 32 over 2,000
# rows would return about one tenant-7 row, so both checks fail without the
# filter column.
want=$(q -c "SET enable_indexscan = off" -c "SET enable_bitmapscan = off" \
         -c "SELECT string_agg(id::text, ' ' ORDER BY id) FROM (
               SELECT id FROM fc WHERE tenant = 7 ORDER BY emb <=> $(vec 1234) LIMIT 10) s")
expect "exact filtered top-10 at the default window" \
    "$(PGOPTIONS="-c search_path=public,turbovec" filtered 7 1234)" "$want"
masked=$(PGOPTIONS="-c search_path=public,turbovec -c turbovec.filter_exact_max=0" \
    q -c "SET enable_seqscan = off" -c "SET enable_bitmapscan = off" -c "SET enable_sort = off" \
      -c "SELECT count(*) FILTER (WHERE tenant = 7) || '/' || count(*) FROM (
            SELECT id, tenant FROM fc WHERE tenant = 7 ORDER BY emb <=> $(vec 1234) LIMIT 10) s" \
      -c "SELECT mode FROM turbovec.last_filter_mode()")
expect "masked path: ten tenant-7 rows" "$(echo "$masked" | head -1)" "10/10"
expect "masked path mode" "$(echo "$masked" | tail -1)" "masked"

# Arrays and ranges are index conditions too, and follow MVCC the same way.
q -c "INSERT INTO fc VALUES (5011, 81, $(vec 5011)), (5012, 82, $(vec 5012)), (5013, 90, $(vec 5013))"
where() { # where <condition>: the ids it returns, from an index scan that used it
    local plan
    plan=$(q -c "SET enable_seqscan = off" -c "SET enable_bitmapscan = off" -c "SET enable_sort = off" \
             -c "EXPLAIN (COSTS OFF) SELECT id FROM fc WHERE $1 ORDER BY emb <=> $(vec 5011) LIMIT 10")
    echo "$plan" | grep -q "Index Cond" || { echo "not an index condition: $plan" >&2; return 1; }
    q -c "SET enable_seqscan = off" -c "SET enable_bitmapscan = off" -c "SET enable_sort = off" \
      -c "SELECT coalesce(string_agg(id::text, ' ' ORDER BY id), '') FROM (
            SELECT id FROM fc WHERE $1 ORDER BY emb <=> $(vec 5011) LIMIT 10) s"
}
expect "IN list" "$(where "tenant IN (81, 90, 99)")" "5011 5013"
expect "range" "$(where "tenant > 80 AND tenant <= 82")" "5011 5012"
q -c "UPDATE fc SET tenant = 83 WHERE id = 5011" -c "DELETE FROM fc WHERE id = 5012"
expect "range after an update and a delete" "$(where "tenant BETWEEN 81 AND 83")" "5011"
expect "IN list no longer matches the updated row" "$(where "tenant IN (81, 82)")" ""

# A prepared statement's generic plan takes its bounds and array at run time.
expect "generic plan" "$(q -c "SET enable_seqscan = off" -c "SET enable_bitmapscan = off" -c "SET enable_sort = off" \
    -c "SET plan_cache_mode = force_generic_plan" \
    -c "PREPARE p(int[], int) AS SELECT id FROM fc WHERE tenant = ANY (\$1) AND tenant < \$2 ORDER BY emb <=> $(vec 5011) LIMIT 10" \
    -c "EXECUTE p('{83,90}', 90)" -c "EXECUTE p('{83,90}', 91)" -c "EXECUTE p(NULL, 91)" | sort | tr '\n' ' ')" "5011 5011 5013 "
