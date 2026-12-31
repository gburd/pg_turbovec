#!/usr/bin/env bash
# pg_dump into a new database: every row comes back, NULL vectors included,
# and an index of each kind gives the same answers over the restored rows.
. "$(dirname "$0")/lib.sh"
token() { echo "turbovec.l2_normalize($(vec "$1"))"; } # ColBERT tokens have unit length
# A database of its own, because pg_dump takes all of it.
q -c "DROP DATABASE IF EXISTS dr_source" -c "CREATE DATABASE dr_source"
export PGDATABASE=dr_source
q -c "CREATE EXTENSION pg_turbovec" \
  -c "CREATE TABLE dr (id int PRIMARY KEY, tenant int, emb turbovec.vector)" \
  -c "INSERT INTO dr SELECT g, g % 10, $(vec g) FROM generate_series(1, 2000) g" \
  -c "INSERT INTO dr (id, tenant) SELECT g, g % 10 FROM generate_series(2001, 2020) g" \
  -c "CREATE TABLE dr_docs (id bigint, tokens turbovec.vector[])" \
  -c "INSERT INTO dr_docs SELECT g, ARRAY[$(token g), $(token "(g + 5000)")] FROM generate_series(1, 200) g" \
  -c "INSERT INTO dr_docs (id) VALUES (201)" \
  -c "CREATE TABLE dr_types (id int, v turbovec.vector, h turbovec.halfvec, s turbovec.sparsevec, b turbovec.bitvec)" \
  -c "INSERT INTO dr_types VALUES (1, '[1,-2.5]', '[1,-2.5]', '{1:1.5}/9', '101')" -c "INSERT INTO dr_types (id) VALUES (2)" \
  -c "CREATE INDEX dr_docs_colbert ON dr_docs USING turbovec (tokens turbovec.vec_colbert_ops)" \
  -c "CREATE INDEX dr_tenant ON dr (tenant)" \
  -c "CREATE INDEX dr_flat ON dr USING turbovec (emb turbovec.vec_cosine_ops)" \
  -c "CREATE INDEX dr_ivf ON dr USING turbovec (emb turbovec.vec_cosine_ops) WITH (lists = 16)" \
  -c "CREATE INDEX dr_1bit ON dr USING turbovec (emb turbovec.vec_cosine_ops) WITH (bit_width = 1)" \
  -c "CREATE INDEX dr_filter ON dr USING turbovec (emb turbovec.vec_cosine_ops, tenant)"

# top <db> <index> <where>: the ten nearest rows, read through <index>.  The
# other turbovec indexes are dropped for the one query, so that the planner
# has no choice, and EXPLAIN proves which one it used.
top() {
    local drops=() i query
    query="SELECT id FROM dr $3 ORDER BY emb <=> $(vec 1234) LIMIT 10"
    for i in dr_flat dr_ivf dr_1bit dr_filter; do
        [ "$i" = "$2" ] || drops+=(-c "DROP INDEX $i")
    done
    q -d "$1" -c "SET enable_seqscan = off" -c "SET enable_bitmapscan = off" -c "SET enable_sort = off" \
      -c "SET turbovec.probes = 16" -c "BEGIN" "${drops[@]}" \
      -c "EXPLAIN (COSTS OFF) $query" -c "SELECT string_agg(id::text, ' ') FROM ($query) s" -c "ROLLBACK" |
        grep -oE "Index Scan using [a-z0-9_]+|^[0-9 ]+$"
}
answers() { # answers <db>: one query per index kind
    top "$1" dr_flat ""
    top "$1" dr_ivf ""
    top "$1" dr_1bit ""
    top "$1" dr_filter "WHERE tenant = 4"
    q -d "$1" -c "SELECT 'colbert', string_agg(id || ':' || score, ' ') FROM turbovec.colbert_search(
        'dr_docs'::regclass, 'id', 'tokens', ARRAY[$(token 77)], 5)"
}
rows() { # rows <db>: a checksum of all rows, and the NULLs
    q -d "$1" -c "SELECT count(*), count(*) - count(emb), md5(string_agg(dr::text, ',' ORDER BY id)) FROM dr" \
      -c "SELECT count(*), count(*) - count(tokens), md5(string_agg(d::text, ',' ORDER BY id)) FROM dr_docs d" \
      -c "SELECT string_agg(t::text, ' ' ORDER BY id) FROM dr_types t"
}

want_rows=$(rows dr_source)
want=$(answers dr_source)
expect "each kind answers from its own index" \
    "$(echo "$want" | grep -oE 'using [a-z0-9_]+|^colbert' | tr '\n' ' ')" \
    "using dr_flat using dr_ivf using dr_1bit using dr_filter colbert "
expect "the 1234th row is its own nearest neighbour, and the 77th doc" \
    "$(echo "$want" | grep -cE '^1234 |^colbert\|77:')" "5"

q -c "DROP DATABASE IF EXISTS dr_restored" -c "CREATE DATABASE dr_restored"
pg_dump > "$E2E_DIR/dr.sql"
q -d dr_restored -f "$E2E_DIR/dr.sql" > /dev/null
expect "rows after restore" "$(rows dr_restored)" "$want_rows"
expect "answers after restore" "$(answers dr_restored)" "$want"
export PGDATABASE=postgres
q -c "DROP DATABASE dr_restored" -c "DROP DATABASE dr_source"
