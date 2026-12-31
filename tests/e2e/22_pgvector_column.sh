#!/usr/bin/env bash
# A turbovec index on a column of pgvector's own type: the query text that
# pgvector's indexes serve, exact answers, kept current by writes and VACUUM,
# and carried by pg_dump.  Needs pgvector installed.
. "$(dirname "$0")/lib.sh"
q -c "DROP DATABASE IF EXISTS pv" -c "CREATE DATABASE pv"
export PGDATABASE=pv
export PGOPTIONS="-c turbovec.search_k=4096" # `turbovec` need not be on the search_path
pvec() { local v; v=$(cvec "$1" "$2"); echo "${v%::turbovec.vector}::vector"; }
q -c "CREATE EXTENSION pg_turbovec"
err=$(q -c "SELECT turbovec.enable_pgvector()" 2>&1 || true)
echo "$err" | grep -q "pgvector is not installed" || { echo "without pgvector: $err"; exit 1; }
q -c "CREATE EXTENSION vector" -c "SELECT turbovec.enable_pgvector()" -c "SELECT turbovec.enable_pgvector()" > /dev/null
q -c "CREATE TABLE pv (id int PRIMARY KEY, tenant int, emb vector(32))" \
  -c "INSERT INTO pv SELECT g, g % 10, $(pvec g g) FROM generate_series(1, 2000) g" \
  -c "INSERT INTO pv VALUES (2001, 1, NULL)" \
  -c "CREATE INDEX ON pv (tenant)"

# top <index> <operator> <where>: the ten nearest rows and the index they came
# from, which the planner is left no choice about.
top() {
    local query
    query="SELECT id FROM pv $3 ORDER BY emb $2 $(pvec 77 77) LIMIT 10"
    q -c "SET enable_seqscan = off" -c "SET enable_sort = off" -c "SET enable_bitmapscan = off" \
      -c "SET turbovec.probes = 16" -c "EXPLAIN (COSTS OFF) $query" \
      -c "SELECT string_agg(id::text, ' ') FROM ($query) s" | grep -oE "Index Scan using $1|^[0-9 ]+$"
}
exact() { # exact <operator> <where>
    q -c "SET enable_indexscan = off" \
      -c "SELECT string_agg(id::text, ' ') FROM (SELECT id FROM pv $2 ORDER BY emb $1 $(pvec 77 77) LIMIT 10) s"
}
for case in "cosine <=> bit_width=4" "ip <#> bit_width=4" "l2 <-> bit_width=2" "l1 <+> bit_width=4" \
            "cosine <=> lists=16" "cosine <=> bit_width=1"; do
    read -r metric op with <<< "$case"
    q -c "CREATE INDEX pv_tv ON pv USING turbovec (emb vector_${metric}_ops, tenant) WITH ($with)"
    expect "$case" "$(top pv_tv "$op" "")" "Index Scan using pv_tv
$(exact "$op" "")"
    expect "$case, filtered" "$(top pv_tv "$op" "WHERE tenant = 7")" "Index Scan using pv_tv
$(exact "$op" "WHERE tenant = 7")"
    # As with pgvector's indexes, a NULL query returns some rows, not an error.
    expect "$case, NULL query" "$(q -c "SET enable_seqscan = off" -c "SELECT count(*) FROM
        (SELECT id FROM pv ORDER BY emb $op (SELECT emb FROM pv WHERE id = -1) LIMIT 5) s")" "5"
    q -c "DELETE FROM pv WHERE id = 77" -c "VACUUM pv" -c "INSERT INTO pv VALUES (77, 7, $(pvec 77 77))" \
      -c "UPDATE pv SET emb = $(pvec 3000 3000) WHERE id = 78"
    expect "$case, after writes" "$(top pv_tv "$op" "")" "Index Scan using pv_tv
$(exact "$op" "")"
    expect "$case, check" "$(clean pv_tv)" "t"
    q -c "UPDATE pv SET emb = $(pvec 78 78) WHERE id = 78" -c "DROP INDEX pv_tv"
done
# A NULL query over an empty index, and over one with only uncommitted rows.
query="SELECT 1 FROM pe ORDER BY emb <-> (SELECT emb FROM pe WHERE false) LIMIT 5"
expect "NULL query, uncommitted rows" "$(q -c "CREATE TABLE pe (emb vector(8))" \
    -c "CREATE INDEX pe_tv ON pe USING turbovec (emb vector_l2_ops)" -c "SET enable_seqscan = off" \
    -c "SELECT count(*) FROM ($query) s" -c "BEGIN" -c "INSERT INTO pe VALUES ('[1,2,3,4,5,6,7,8]')" \
    -c "EXPLAIN (COSTS OFF) $query" -c "SELECT count(*) FROM ($query) s" -c "COMMIT" |
    grep -oE "Index Scan using pe_tv|^[0-9]+$" | tr '\n' ' ')" "0 Index Scan using pe_tv 1 "

# pgvector's halfvec, through an expression.
q -c "CREATE TABLE ph AS SELECT id, emb::halfvec(32) AS h FROM pv WHERE emb IS NOT NULL" \
  -c "CREATE INDEX ph_tv ON ph USING turbovec ((h::vector(32)) vector_cosine_ops)"
query="SELECT id FROM ph ORDER BY h::vector(32) <=> $(pvec 77 77) LIMIT 1"
expect "halfvec expression" "$(q -c "SET enable_seqscan = off" -c "EXPLAIN (COSTS OFF) $query" -c "$query" |
    grep -oE "Index Scan using ph_tv|^[0-9]+$" | tr '\n' ' ')" "Index Scan using ph_tv 77 "

q -c "CREATE INDEX pv_tv ON pv USING turbovec (emb vector_cosine_ops)"
want=$(top pv_tv "<=>" "")
# An assertion-enabled pg_dump can abort on a database with both extensions: it
# has no rule for ordering two casts whose types have the same names.  Other
# builds order them by OID.
if pg_dump > "$E2E_DIR/pv.sql" 2> "$E2E_DIR/pv.err"; then
    q -c "DROP DATABASE IF EXISTS pv2" -c "CREATE DATABASE pv2"
    q -d pv2 -f "$E2E_DIR/pv.sql" > /dev/null
    expect "after dump and restore" "$(PGDATABASE=pv2 top pv_tv "<=>" "")" "$want"
    q -c "DROP DATABASE pv2"
else
    grep -q "DOTypeNameCompare: Assertion" "$E2E_DIR/pv.err" || { cat "$E2E_DIR/pv.err"; exit 1; }
    echo "pg_dump aborted on its own assertion: restore not tested"
fi
err=$(q -c "DROP EXTENSION vector" 2>&1 || true)
echo "$err" | grep -q "other objects depend on it" || { echo "DROP EXTENSION vector: $err"; exit 1; }
export PGDATABASE=postgres
q -c "DROP DATABASE pv"
